//! iOS: Apple's Voice Processing I/O unit (`kAudioUnitSubType_VoiceProcessingIO`), one unit for both directions. Bus 0
//! plays and bus 1 records, so the unit's echo canceller takes as its reference exactly what bus 0 plays. Its
//! processing is never bypassed: echo cancellation, its noise suppression, and its automatic gain control, asked for
//! explicitly. Nothing mutes its output or its input. Both client formats are mono 32-bit float, interleaved, at the
//! session's rate when the unit is created; the unit converts to and from the hardware's, so a route at another rate (a
//! Bluetooth hands-free headset) changes nothing here.
//!
//! The unit plays at the system's voice-call level, lower than the media level the call played at before:
//! [`PLAYBACK_GAIN_DB`] raises what it is handed. Other apps' audio is ducked as little as the system allows (iOS 17 and
//! later; before, it is ducked as the system does by default).
//!
//! The unit goes on across route changes (a headset, a car kit, the loudspeaker override, the session's category or
//! mode), as voice-processing units do; such a change is said as [`UnitEvent::Changed`]. Only the media services
//! being lost or reset, which invalidates every audio unit of the process, or no route fitting the category, is
//! [`UnitEvent::Rerouted`]. An interruption stops the unit without a word; whoever watches its callbacks opens it again.
//!
//! This is plain audio-unit and audio-session work: it starts no system call (no CallKit, no LiveCommunicationKit), so the
//! system's call interface never shows.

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
    kAudioOutputUnitProperty_SetInputCallback, kAudioUnitProperty_StreamFormat,
    AURenderCallbackStruct, AUVoiceIOOtherAudioDuckingConfiguration,
    AUVoiceIOOtherAudioDuckingLevel,
};
use objc2_avf_audio::{
    AVAudioSession, AVAudioSessionMediaServicesWereLostNotification,
    AVAudioSessionMediaServicesWereResetNotification, AVAudioSessionRouteChangeNotification,
    AVAudioSessionRouteChangeReason, AVAudioSessionRouteChangeReasonKey,
};
use objc2_core_audio_types::AudioBufferList;
use objc2_foundation::{NSNotification, NSNotificationCenter, NSNumber};

use super::{Capture, Events, Render, UnitEvent, VoiceUnit};
use crate::failure::Failure;

/// How much what the unit plays is raised, in decibels, before it is handed to it (the operator's to tune after
/// listening on devices). Apple documents that the voice-chat modes play lower than the media level, and the unit plays
/// at the voice-call level whatever the session's mode: the call used to play at the loudspeaker's full media level.
/// +6 dB (twice the amplitude) makes up a good part of that without the limiter that follows it flattening speech:
/// replies are synthesised with peaks near full scale, so only their loudest moments are held down. The unit's echo
/// canceller takes what it plays, after this gain, as its reference, so the echo of the raised level is cancelled too.
const PLAYBACK_GAIN_DB: f32 = 6.0;

/// The rate the unit's clients run at when the session says none (it is not active yet).
const FALLBACK_RATE: u32 = 48_000;

/// How much other apps' audio is ducked while the unit runs: as little as the system allows, and only while someone
/// speaks (advanced ducking). The system's default ducks it heavily for the whole call.
const DUCKING: AUVoiceIOOtherAudioDuckingConfiguration = AUVoiceIOOtherAudioDuckingConfiguration {
    mEnableAdvancedDucking: 1,
    mDuckingLevel: AUVoiceIOOtherAudioDuckingLevel::Min,
};

/// The voice-processing unit of a call, and the watch on its route.
pub(crate) struct Os {
    unit: AudioUnit,
    rate: u32,
    /// Whether it records (bus 1 enabled, with a callback).
    recording: bool,
    /// Whether it plays: started, and started again after a change of what it records.
    playing: bool,
    /// Dropped after the unit: a notification that comes in between finds nothing to tell.
    _route: Route,
}

impl VoiceUnit for Os {
    const PLAYBACK_GAIN_DB: f32 = PLAYBACK_GAIN_DB;

    fn open(events: Events) -> Result<Option<Self>, String> {
        let rate = session_rate();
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
        tracing::info!(rate, "the voice-processing unit was created");
        Ok(Some(Self {
            unit,
            rate,
            recording: false,
            playing: false,
            _route: Route::watch(&events),
        }))
    }

    fn rate(&self) -> u32 {
        self.rate
    }

    fn record(&mut self, capture: Option<Capture>) -> Result<(), String> {
        if capture.is_none() && !self.recording {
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
                render(samples);
                Ok(())
            })
            .map_err(|error| failed("render-callback", &error))?;
        self.start()
    }
}

impl Os {
    /// Enables bus 1, recording into `capture`. The unit is uninitialised.
    fn listen(&mut self, mut capture: Capture) -> Result<(), String> {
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
        self.unit
            .set_input_callback(move |args: Args<data::Raw>| {
                // SAFETY: the buffer list the unit rendered bus 1 into, valid for this call.
                let samples = unsafe { first_buffer(args.data.data) };
                capture(samples);
                Ok(())
            })
            .map_err(|error| failed("input-callback", &error))?;
        self.recording = true;
        Ok(())
    }

    /// Disables bus 1 and drops what recorded. The unit is uninitialised.
    fn deafen(&mut self) -> Result<(), String> {
        set(
            &mut self.unit,
            kAudioOutputUnitProperty_EnableIO,
            Scope::Input,
            Element::Input,
            &0u32,
            "disable-input",
        )?;
        // The unit forgets the callback before it is freed.
        let none = AURenderCallbackStruct {
            inputProc: None,
            inputProcRefCon: std::ptr::null_mut(),
        };
        set(
            &mut self.unit,
            kAudioOutputUnitProperty_SetInputCallback,
            Scope::Global,
            Element::Output,
            &none,
            "input-callback",
        )?;
        drop(self.unit.free_input_callback());
        self.recording = false;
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

    /// Stops and uninitialises the unit.
    fn halt(&mut self) {
        // Either can only fail on a unit already stopped or uninitialised, which is what is wanted.
        let _ = self.unit.stop();
        let _ = self.unit.uninitialize();
        self.playing = false;
    }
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

/// The session's rate, or [`FALLBACK_RATE`] when it says none.
fn session_rate() -> u32 {
    // SAFETY: a read of the shared session's current rate.
    let rate = unsafe { AVAudioSession::sharedInstance().sampleRate() };
    if (8_000.0..=192_000.0).contains(&rate) {
        rate.round() as u32
    } else {
        FALLBACK_RATE
    }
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
    /// Tells `events` what the route's changes, and the media services' loss and reset, mean for the unit.
    fn watch(events: &Events) -> Self {
        let center = NSNotificationCenter::defaultCenter();
        let mut observers = Vec::new();
        let changes = {
            let events = events.clone();
            RcBlock::new(move |notification: NonNull<NSNotification>| {
                // SAFETY: the center hands a notification valid for the block's call.
                let notification = unsafe { notification.as_ref() };
                events(route_event(notification));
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

/// What a route change means for the unit: none fits the category any more (it is opened again once one does), or it
/// goes on.
fn route_event(notification: &NSNotification) -> UnitEvent {
    // SAFETY: Apple's key, linked from AVFAudio.
    let key = unsafe { AVAudioSessionRouteChangeReasonKey };
    let reason = notification
        .userInfo()
        .zip(key)
        .and_then(|(info, key)| info.objectForKey(key))
        .and_then(|value| value.downcast::<NSNumber>().ok())
        .map(|number| AVAudioSessionRouteChangeReason(number.unsignedIntegerValue()));
    match reason {
        Some(AVAudioSessionRouteChangeReason::NoSuitableRouteForCategory) => UnitEvent::Rerouted,
        _ => UnitEvent::Changed,
    }
}
