//! iOS: Apple's Voice Processing I/O unit (`kAudioUnitSubType_VoiceProcessingIO`), one unit for both directions. Bus 0
//! plays and bus 1 records, so the unit's echo canceller takes as its reference exactly what bus 0 plays. Its
//! processing is never bypassed: echo cancellation, its noise suppression, and its automatic gain control, asked for
//! explicitly. Nothing mutes its output or its input. Both client formats are mono 32-bit float, interleaved, at the
//! session's rate when the unit is created.
//!
//! Bus 1 is read by a callback of this file's own (`heard`), registered on the global scope of element 1 as WebRTC's
//! voice-processing unit does: it renders each slice into a buffer kept for the largest slice the unit says it hands
//! (`kAudioUnitProperty_MaximumFramesPerSlice`), so nothing is allocated on the audio thread; a larger slice is missed,
//! never grown into. Neither callback lets a panic cross into the system.
//!
//! The unit plays at the system's voice-call level, lower than the media level the call played at before:
//! [`PLAYBACK_GAIN_DB`] raises what it is handed. Other apps' audio is ducked as little as the system allows (iOS 17 and
//! later; before, it is ducked as the system does by default).
//!
//! The unit goes on across route changes (a headset, a car kit, the loudspeaker override, the session's category or
//! mode), as voice-processing units do; such a change is said as [`UnitEvent::Changed`]. It is
//! [`UnitEvent::Rerouted`], to be made again, when the media services are lost or reset (which invalidates every audio
//! unit of the process), when no route fits the category, or when the hardware now runs at another rate than the unit
//! was made for (a Bluetooth hands-free headset at 16 kHz): a unit made at the new rate then matches it, so a change
//! makes it again once. An interruption stops the unit without a word; whoever watches its callbacks opens it again.
//!
//! This is plain audio-unit and audio-session work: it starts no system call (no CallKit, no LiveCommunicationKit), so the
//! system's call interface never shows.

use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr::NonNull;

use block2::RcBlock;
use coreaudio::audio_unit::audio_format::LinearPcmFlags;
use coreaudio::audio_unit::render_callback::{data, Args};
use coreaudio::audio_unit::{AudioUnit, Element, IOType, SampleFormat, Scope, StreamFormat};
use objc2::rc::Retained;
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2_audio_toolbox::{
    kAUVoiceIOProperty_BypassVoiceProcessing, kAUVoiceIOProperty_OtherAudioDuckingConfiguration,
    kAUVoiceIOProperty_VoiceProcessingEnableAGC, kAudioOutputUnitProperty_EnableIO,
    kAudioOutputUnitProperty_SetInputCallback, kAudioUnitErr_CannotDoInCurrentContext,
    kAudioUnitErr_TooManyFramesToProcess, kAudioUnitProperty_MaximumFramesPerSlice,
    kAudioUnitProperty_ShouldAllocateBuffer, kAudioUnitProperty_StreamFormat,
    AURenderCallbackStruct, AUVoiceIOOtherAudioDuckingConfiguration,
    AUVoiceIOOtherAudioDuckingLevel, AudioUnitRender, AudioUnitRenderActionFlags,
};
use objc2_avf_audio::{
    AVAudioSession, AVAudioSessionMediaServicesWereLostNotification,
    AVAudioSessionMediaServicesWereResetNotification, AVAudioSessionRouteChangeNotification,
    AVAudioSessionRouteChangeReason, AVAudioSessionRouteChangeReasonKey,
};
use objc2_core_audio_types::{AudioBuffer, AudioBufferList, AudioTimeStamp};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSNumber};

use super::{
    after_route_change, client_rate, slice, Capture, Events, Recorded, Render, UnitEvent, VoiceUnit,
};
use crate::failure::Failure;

/// How much what the unit plays is raised, in decibels, before it is handed to it (the operator's to tune after
/// listening on devices). Apple documents that the voice-chat modes play lower than the media level, and the unit plays
/// at the voice-call level whatever the session's mode: the call used to play at the loudspeaker's full media level.
/// +6 dB (twice the amplitude) makes up a good part of that without the limiter that follows it flattening speech:
/// replies are synthesised with peaks near full scale, so only their loudest moments are held down. The unit's echo
/// canceller takes what it plays, after this gain, as its reference, so the echo of the raised level is cancelled too.
const PLAYBACK_GAIN_DB: f32 = 6.0;

/// The largest slice the unit is asked to hand at once, in frames: Apple's value for a unit that must keep running
/// with the screen locked (QA1606). What the unit answers back is what the recording buffer holds.
const MAX_FRAMES_PER_SLICE: u32 = 4_096;

/// How much other apps' audio is ducked while the unit runs: as little as the system allows, and only while someone
/// speaks (advanced ducking). The system's default ducks it heavily for the whole call.
const DUCKING: AUVoiceIOOtherAudioDuckingConfiguration = AUVoiceIOOtherAudioDuckingConfiguration {
    mEnableAdvancedDucking: 1,
    mDuckingLevel: AUVoiceIOOtherAudioDuckingLevel::Min,
};

/// The voice-processing unit of a call, what records from it, and the watch on its route.
pub(crate) struct Os {
    unit: AudioUnit,
    rate: u32,
    /// The largest slice the unit hands at once, in frames: what a recording buffer holds.
    frames: u32,
    /// What bus 1's callback records into, while it records. Freed only once the unit no longer calls it.
    listener: Option<Box<Listener>>,
    /// Whether it plays: started, and started again after a change of what it records.
    playing: bool,
    _route: Route,
}

impl VoiceUnit for Os {
    const PLAYBACK_GAIN_DB: f32 = PLAYBACK_GAIN_DB;

    fn open(events: Events) -> Result<Option<Self>, String> {
        // SAFETY: a read of the shared session's current rate.
        let rate = client_rate(unsafe { AVAudioSession::sharedInstance().sampleRate() });
        let mut unit = AudioUnit::new_uninitialized(IOType::VoiceProcessingIO)
            .map_err(|error| failed("create", &error))?;
        set(
            &mut unit,
            kAudioOutputUnitProperty_EnableIO,
            Scope::Output,
            Element::Output,
            &1u32,
            "enable-output",
        )?;
        set(
            &mut unit,
            kAudioOutputUnitProperty_EnableIO,
            Scope::Input,
            Element::Input,
            &0u32,
            "disable-input",
        )?;
        set(
            &mut unit,
            kAudioUnitProperty_StreamFormat,
            Scope::Input,
            Element::Output,
            &format(rate),
            "output-format",
        )?;
        // Bus 1 renders into this file's own buffer, never one the unit allocates.
        set(
            &mut unit,
            kAudioUnitProperty_ShouldAllocateBuffer,
            Scope::Output,
            Element::Input,
            &0u32,
            "allocate",
        )?;
        set(
            &mut unit,
            kAudioUnitProperty_MaximumFramesPerSlice,
            Scope::Global,
            Element::Output,
            &MAX_FRAMES_PER_SLICE,
            "slice",
        )?;
        let frames: u32 = unit
            .get_property(
                kAudioUnitProperty_MaximumFramesPerSlice,
                Scope::Global,
                Element::Output,
            )
            .map_err(|error| failed("slice", &error))?;
        // The unit's own processing, all of it: never bypassed, and its gain control on (its default, said explicitly).
        set(
            &mut unit,
            kAUVoiceIOProperty_BypassVoiceProcessing,
            Scope::Global,
            Element::Output,
            &0u32,
            "processing",
        )?;
        set(
            &mut unit,
            kAUVoiceIOProperty_VoiceProcessingEnableAGC,
            Scope::Global,
            Element::Output,
            &1u32,
            "agc",
        )?;
        tracing::info!(rate, frames, "the voice-processing unit was created");
        Ok(Some(Self {
            unit,
            rate,
            frames: frames.max(1),
            listener: None,
            playing: false,
            _route: Route::watch(&events, rate),
        }))
    }

    fn rate(&self) -> u32 {
        self.rate
    }

    fn record(&mut self, capture: Option<Capture>) -> Result<(), String> {
        if capture.is_none() && self.listener.is_none() {
            return Ok(());
        }
        // Bus 1 is enabled or disabled only while the unit is uninitialised; what it plays waits in its ring meanwhile.
        let playing = self.playing;
        if playing {
            self.halt();
        }
        let changed = match capture {
            Some(capture) => self.listen(capture),
            None => self.deafen(),
        };
        let started = if playing { self.start() } else { Ok(()) };
        changed.and(started)
    }

    fn play(&mut self, mut render: Render) -> Result<(), String> {
        self.unit
            .set_render_callback(move |args: Args<data::Raw>| {
                // SAFETY: the unit hands the buffer list to fill, valid for this call.
                let samples = unsafe { first_buffer(args.data.data) };
                catch_unwind(AssertUnwindSafe(|| render(samples))).map_err(|_| ())
            })
            .map_err(|error| failed("render-callback", &error))?;
        self.start()
    }
}

impl Os {
    /// Enables bus 1, recording into `capture` through a buffer of [`Os::frames`]. The unit is uninitialised; a
    /// listener it had before is freed once the new one is registered in its place.
    fn listen(&mut self, capture: Capture) -> Result<(), String> {
        set(
            &mut self.unit,
            kAudioOutputUnitProperty_EnableIO,
            Scope::Input,
            Element::Input,
            &1u32,
            "enable-input",
        )?;
        set(
            &mut self.unit,
            kAudioUnitProperty_StreamFormat,
            Scope::Output,
            Element::Input,
            &format(self.rate),
            "input-format",
        )?;
        let mut listener = Box::new(Listener {
            unit: *self.unit.as_ref(),
            buffer: vec![0.0; self.frames as usize].into_boxed_slice(),
            capture,
        });
        let callback = AURenderCallbackStruct {
            inputProc: Some(heard),
            inputProcRefCon: std::ptr::from_mut::<Listener>(&mut *listener).cast::<c_void>(),
        };
        set(
            &mut self.unit,
            kAudioOutputUnitProperty_SetInputCallback,
            Scope::Global,
            Element::Input,
            &callback,
            "input-callback",
        )?;
        self.listener = Some(listener);
        Ok(())
    }

    /// Disables bus 1, forgets its callback, then frees what it recorded into. The unit is uninitialised.
    fn deafen(&mut self) -> Result<(), String> {
        set(
            &mut self.unit,
            kAudioOutputUnitProperty_EnableIO,
            Scope::Input,
            Element::Input,
            &0u32,
            "disable-input",
        )?;
        self.forget_listener()
    }

    /// Clears bus 1's callback where [`Os::listen`] registered it, and frees its listener.
    fn forget_listener(&mut self) -> Result<(), String> {
        let none = AURenderCallbackStruct {
            inputProc: None,
            inputProcRefCon: std::ptr::null_mut(),
        };
        set(
            &mut self.unit,
            kAudioOutputUnitProperty_SetInputCallback,
            Scope::Global,
            Element::Input,
            &none,
            "input-callback",
        )?;
        self.listener = None;
        Ok(())
    }

    /// Initialises and starts the unit, with other apps ducked as little as the system allows.
    fn start(&mut self) -> Result<(), String> {
        self.unit
            .initialize()
            .map_err(|error| failed("initialize", &error))?;
        // iOS 17 and later; an earlier system does not know the property, and ducks as it does by default.
        if let Err(error) = self.unit.set_property(
            kAUVoiceIOProperty_OtherAudioDuckingConfiguration,
            Scope::Global,
            Element::Output,
            Some(&DUCKING),
        ) {
            tracing::debug!(
                os_error.code = error.as_os_status(),
                "the voice-processing unit kept the system's ducking of other audio"
            );
        }
        self.unit.start().map_err(|error| failed("start", &error))?;
        self.playing = true;
        Ok(())
    }

    /// Stops and uninitialises the unit: once this returns, it calls neither callback.
    fn halt(&mut self) {
        // Either can only fail on a unit already stopped or uninitialised, which is what is wanted.
        let _ = self.unit.stop();
        let _ = self.unit.uninitialize();
        self.playing = false;
    }
}

impl Drop for Os {
    /// The unit stops and forgets bus 1's callback before the listener it points at is freed.
    fn drop(&mut self) {
        self.halt();
        if self.listener.is_some() && self.forget_listener().is_err() {
            // The stopped unit never calls it again; it is not freed while the unit could still point at it.
            std::mem::forget(self.listener.take());
        }
    }
}

/// What bus 1's callback renders into and hands on: the unit's handle, a buffer for the largest slice, and the capture.
struct Listener {
    unit: objc2_audio_toolbox::AudioUnit,
    buffer: Box<[f32]>,
    capture: Capture,
}

impl Listener {
    /// Renders `frames` of bus 1 into the buffer and hands them on; a slice that does not fit, or that the unit
    /// refuses, is missed and its status returned. Allocates nothing.
    fn hear(
        &mut self,
        flags: NonNull<AudioUnitRenderActionFlags>,
        time: NonNull<AudioTimeStamp>,
        bus: u32,
        frames: u32,
    ) -> i32 {
        let Some(samples) = slice(&mut self.buffer, frames) else {
            (self.capture)(Recorded::Missed);
            return kAudioUnitErr_TooManyFramesToProcess;
        };
        let bytes = std::mem::size_of_val(samples);
        let mut list = AudioBufferList {
            mNumberBuffers: 1,
            mBuffers: [AudioBuffer {
                mNumberChannels: 1,
                mDataByteSize: u32::try_from(bytes).unwrap_or(u32::MAX),
                mData: samples.as_mut_ptr().cast::<c_void>(),
            }],
        };
        // SAFETY: the unit's handle, valid while it calls this; the list describes `samples`, which outlives the call.
        let status = unsafe {
            AudioUnitRender(
                self.unit,
                flags.as_ptr(),
                time,
                bus,
                frames,
                NonNull::from(&mut list),
            )
        };
        if status != 0 {
            (self.capture)(Recorded::Missed);
            return status;
        }
        let rendered = list.mBuffers[0].mDataByteSize as usize / std::mem::size_of::<f32>();
        let samples = samples.get(..rendered).unwrap_or(samples);
        (self.capture)(Recorded::Samples(samples));
        0
    }
}

/// Bus 1's callback: the unit has recorded `frames`, to be rendered from it now.
///
/// # Safety
///
/// `listener` is the [`Listener`] [`Os::listen`] registered, alive until the unit no longer calls this, and used by
/// nothing else meanwhile.
unsafe extern "C-unwind" fn heard(
    listener: NonNull<c_void>,
    flags: NonNull<AudioUnitRenderActionFlags>,
    time: NonNull<AudioTimeStamp>,
    bus: u32,
    frames: u32,
    _data: *mut AudioBufferList,
) -> i32 {
    // SAFETY: as this function's contract says.
    let listener = unsafe { listener.cast::<Listener>().as_mut() };
    catch_unwind(AssertUnwindSafe(|| listener.hear(flags, time, bus, frames)))
        .unwrap_or(kAudioUnitErr_CannotDoInCurrentContext)
}

/// Mono 32-bit float, interleaved, at `rate`: what the call plays and records.
fn format(rate: u32) -> objc2_core_audio_types::AudioStreamBasicDescription {
    StreamFormat {
        sample_rate: f64::from(rate),
        sample_format: SampleFormat::F32,
        flags: LinearPcmFlags::IS_FLOAT | LinearPcmFlags::IS_PACKED,
        channels: 1,
    }
    .to_asbd()
}

/// Sets one property of `unit`; `step` names it if the system refuses.
fn set<T>(
    unit: &mut AudioUnit,
    id: u32,
    scope: Scope,
    element: Element,
    value: &T,
    step: &str,
) -> Result<(), String> {
    unit.set_property(id, scope, element, Some(value))
        .map_err(|error| failed(step, &error))
}

/// The samples of the first buffer of `list` (mono: the only one), or none when there is none.
///
/// # Safety
///
/// `list` is null or the buffer list a callback of the unit was handed, valid for that call, its data 32-bit floats.
unsafe fn first_buffer<'a>(list: *mut AudioBufferList) -> &'a mut [f32] {
    if list.is_null() || (*list).mNumberBuffers == 0 {
        return &mut [];
    }
    let buffer = std::ptr::read_unaligned(std::ptr::addr_of!((*list).mBuffers[0]));
    if buffer.mData.is_null() {
        return &mut [];
    }
    std::slice::from_raw_parts_mut(
        buffer.mData.cast::<f32>(),
        buffer.mDataByteSize as usize / std::mem::size_of::<f32>(),
    )
}

/// Logs the refused `step` with the system's status (`os_error.code`) and returns the stable code.
fn failed(step: &str, error: &coreaudio::Error) -> String {
    tracing::warn!(
        error.type = Failure::VoiceUnit.code(),
        step,
        os_error.code = error.as_os_status(),
        "the voice-processing unit refused a step, so the call cannot use the audio"
    );
    "audio-device-failed".into()
}

/// The session's notifications about the unit's route, observed while the unit lives.
struct Route {
    observers: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
}

impl Route {
    /// Tells `events` what the route's changes, and the media services' loss and reset, mean for a unit made for
    /// `rate`. Only the session is read here, never the unit, which may be going away on another thread.
    fn watch(events: &Events, rate: u32) -> Self {
        let center = NSNotificationCenter::defaultCenter();
        let mut observers = Vec::new();
        let changes = {
            let events = events.clone();
            RcBlock::new(move |notification: NonNull<NSNotification>| {
                // SAFETY: the center hands a notification valid for the block's call.
                let notification = unsafe { notification.as_ref() };
                // SAFETY: a read of the shared session's current rate.
                let session = unsafe { AVAudioSession::sharedInstance().sampleRate() };
                events(after_route_change(no_route(notification), rate, session));
            })
        };
        let services = {
            let events = events.clone();
            RcBlock::new(move |_: NonNull<NSNotification>| events(UnitEvent::Rerouted))
        };
        // SAFETY: Apple's notification names, linked from AVFAudio.
        let named = unsafe {
            [
                (AVAudioSessionRouteChangeNotification, &changes),
                (AVAudioSessionMediaServicesWereLostNotification, &services),
                (AVAudioSessionMediaServicesWereResetNotification, &services),
            ]
        };
        for (name, block) in named {
            if let Some(name) = name {
                // SAFETY: the block takes the notification the center hands it; the observer is removed on drop.
                observers.push(unsafe {
                    center.addObserverForName_object_queue_usingBlock(Some(name), None, None, block)
                });
            }
        }
        Self { observers }
    }
}

impl Drop for Route {
    fn drop(&mut self) {
        let center = NSNotificationCenter::defaultCenter();
        for observer in &self.observers {
            // SAFETY: an observer this center returned.
            unsafe { center.removeObserver(observer.as_ref()) };
        }
    }
}

/// Whether a route change says that no route fits the session's category any more.
fn no_route(notification: &NSNotification) -> bool {
    // SAFETY: Apple's key, linked from AVFAudio.
    let key = unsafe { AVAudioSessionRouteChangeReasonKey };
    notification
        .userInfo()
        .zip(key)
        .and_then(|(info, key)| info.objectForKey(key))
        .and_then(|value| value.downcast::<NSNumber>().ok())
        .is_some_and(|number| {
            AVAudioSessionRouteChangeReason(number.unsignedIntegerValue())
                == AVAudioSessionRouteChangeReason::NoSuitableRouteForCategory
        })
}
