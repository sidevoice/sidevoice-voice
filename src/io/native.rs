//! The device's own microphone and speaker, natively ([`NativeIo`]): the system's input and output through cpal —
//! the default ones, or those chosen ([`NativeDevices`], switched while the call runs) — with WebRTC's AEC3 between
//! them. cpal and the canceller are native libraries; the browser has its own
//! microphone and speaker in the page.
//!
//! Where the system has a voice-processing unit the call uses (iOS: Apple's Voice Processing I/O), the speaker and the
//! microphone are that one unit instead of two cpal streams: it plays what the playback ring gives and records into the
//! capture ring, and it cancels the echo of what it plays itself, with exactly what it plays as its reference, so the
//! pipeline only filters what it records (`echo`). What it plays is raised by the unit's playback gain first, and
//! limited (`loudness`): the unit plays at the system's voice-call level. Everything else is the same either way.
//!
//! The device callbacks only move samples through lock-free rings: the input's into the capture ring, and the
//! output's from the playback ring, copying what it plays into the reference ring (`output`). One audio thread of
//! the module owns the devices' streams, takes both rings in step through the echo canceller (`pipeline`), sends the
//! clean 16 kHz frames to the call, resamples the chunks it is handed to the speaker's rate and feeds them into the
//! playback ring as room frees up (`playout`), and tells the call when each chunk starts and ends at the speaker. No
//! C++ runs in a device callback.
//!
//! A stream the system takes away is opened again as the route is now, without telling the call (`recovery`):
//! Android's AAudio disconnects the default device's whenever the route or the audio mode changes (the loudspeaker
//! chosen, a headset plugged in, a call mode entered), and iOS invalidates its voice-processing unit when its media
//! services reset (the unit goes on across route changes, unless the hardware's rate changes under it). It is tried again while the route settles; only one
//! that cannot be opened again by then is a lost device. A stream that stops calling back without a word (iOS stops
//! its audio unit while the session is interrupted, and may not start it again) is opened again too, once the system
//! no longer holds the audio ([`NativeDevices::hold`]). A voice-processing unit is opened again as a speaker is, the
//! old one closed first, and the microphone that recorded through it then records through the new one.
#![cfg(native)]

mod devices;
mod loudness;
mod output;
mod pipeline;
mod playout;
mod recovery;
mod shared;
mod tally;

#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, FromSample, SampleFormat, SizedSample, Stream, StreamConfig};
use rtrb::{Consumer, Producer, RingBuffer};

use self::devices::{by_id, Kind};
pub use self::devices::{AudioDevice, AudioDevices, LostDevices, NativeDevices};
use self::output::{Counters, Output, ReferenceSample};
use self::pipeline::Pipeline;
use self::playout::{Command, Playout};
use self::recovery::{Cause, Reopening, Watch};
pub use self::shared::{InputPort, SharedNativeAudio};
use self::tally::Tally;
use crate::echo::Capture;
use crate::failure::Failure;
use crate::io::{AudioIo, IoEvent, IoSink};
use crate::platform::voice_unit::{Events, Recorded, Unit, UnitEvent, VoiceUnit};
use crate::redact;

/// How long a stop fades out, in milliseconds.
const FADE_MS: u32 = 30;
/// How much audio the playback ring holds, in seconds.
const PLAYBACK_SECONDS: u32 = 120;
/// How much unread capture and reference the rings hold, in seconds.
const BACKLOG_SECONDS: u32 = 2;
/// How often the audio thread wakes.
const TICK: Duration = Duration::from_millis(5);

/// The system's microphone and speaker, the default ones or those chosen, with echo cancellation.
#[derive(Default)]
pub struct NativeIo {
    devices: NativeDevices,
    running: Option<Running>,
}

/// An open microphone and speaker.
struct Running {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    speaker: mpsc::Sender<Command>,
    /// Whether the microphone should be open, each time that changes.
    microphone: mpsc::Sender<bool>,
}

/// What the audio thread hands back once the devices are open, or why they are not.
type Opened = Result<(), String>;

impl NativeIo {
    /// The default devices, opened at `start`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The devices `devices` chooses, opened at `start` and switched when it chooses others.
    #[must_use]
    pub fn with_devices(devices: NativeDevices) -> Self {
        Self {
            devices,
            running: None,
        }
    }
}

impl AudioIo for NativeIo {
    fn start(&mut self, sink: IoSink, input: bool) -> Result<(), String> {
        self.stop();
        let stop = Arc::new(AtomicBool::new(false));
        let (opened, open) = mpsc::channel::<Opened>();
        let (speaker, commands) = mpsc::channel::<Command>();
        let (microphone, wanted) = mpsc::channel::<bool>();
        let thread = {
            let (stop, devices) = (Arc::clone(&stop), self.devices.clone());
            let control = Control {
                stop,
                commands,
                wanted,
                opened,
            };
            let span = tracing::Span::current();
            thread::Builder::new()
                .name("sidevoice-voice-audio".into())
                .spawn(move || {
                    let _call = span.enter();
                    run(&sink, &devices, input, &control)
                })
                .map_err(|_| "audio-thread-failed".to_owned())?
        };
        open.recv()
            .unwrap_or_else(|_| Err("audio-thread-failed".into()))?;
        self.running = Some(Running {
            stop,
            thread: Some(thread),
            speaker,
            microphone,
        });
        Ok(())
    }

    fn set_input(&mut self, input: bool) {
        if let Some(running) = &self.running {
            let _ = running.microphone.send(input);
        }
    }

    fn play(&mut self, utterance: &str, chunk: usize, samples: Vec<f32>, sample_rate: u32) {
        let Some(running) = &mut self.running else {
            return;
        };
        let _ = running.speaker.send(Command::Play {
            utterance: utterance.to_owned(),
            chunk,
            samples,
            sample_rate,
        });
    }

    fn stop_playback(&mut self) {
        if let Some(running) = &self.running {
            let _ = running.speaker.send(Command::Stop);
        }
    }

    fn stop(&mut self) {
        if let Some(mut running) = self.running.take() {
            running.stop.store(true, Ordering::Release);
            if let Some(thread) = running.thread.take() {
                let _ = thread.join();
            }
        }
    }
}

impl Drop for NativeIo {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The audio thread: opens the speaker and, with `input`, the microphone, then moves audio until `stop`. A microphone
/// chosen anew is switched at once; a speaker once nothing is left to play, so that no chunk the call waits on is lost
/// with the old one. Without a microphone the echo canceller still takes the speaker's reference, and hears nothing.
/// What the audio thread is told, and where it says the devices opened.
struct Control {
    stop: Arc<AtomicBool>,
    commands: mpsc::Receiver<Command>,
    /// Whether the microphone should be open.
    wanted: mpsc::Receiver<bool>,
    opened: mpsc::Sender<Opened>,
}

fn run(sink: &IoSink, devices: &NativeDevices, input: bool, control: &Control) {
    let Control {
        stop,
        commands,
        wanted,
        opened,
    } = control;
    let changed = Arc::new(AtomicBool::new(false));
    let host = cpal::default_host();
    // What is chosen from here on is switched to.
    devices.take_switch(Kind::Input);
    devices.take_switch(Kind::Output);
    let choice = devices.chosen();
    // The system's voice-processing unit, where the call uses one: the microphone records through it and the speaker
    // plays through it.
    let voice = match voice_unit(&changed) {
        Ok(voice) => voice,
        Err(code) => {
            let _ = opened.send(Err(code));
            return;
        }
    };
    // A microphone that cannot open is said lost, before the devices are ready: the speaker opens all the same.
    let microphone = input.then(|| {
        Microphone::open(
            &host,
            choice.input.as_deref(),
            sink,
            devices,
            &changed,
            voice.as_ref().map(|(unit, _)| unit),
        )
    });
    let microphone = match microphone {
        Some(Err(code)) => {
            sink.send(IoEvent::InputLost(code));
            None
        }
        Some(Ok(microphone)) => Some(microphone),
        None => None,
    };
    let opening = Speaker::open(
        &host,
        choice.output.as_deref(),
        sink,
        devices,
        &changed,
        voice,
    )
    .and_then(|speaker| {
        let pipeline = pipeline_for(microphone.as_ref(), &speaker)?;
        Ok((microphone, speaker, pipeline))
    });
    let (mut microphone, mut speaker, mut pipeline) = match opening {
        Ok(open) => open,
        Err(code) => {
            let _ = opened.send(Err(code));
            return;
        }
    };
    let _ = opened.send(Ok(()));
    // Both streams play: the call listens from now.
    sink.send(IoEvent::Ready);
    let mut playout = Playout::new(speaker.rate, speaker.gain_db);
    let mut heard = Vec::new();
    let mut speaker_switch = false;
    // The microphone and the speaker being opened again, and why.
    let mut microphone_reopening: Option<Reopening> = None;
    let mut speaker_reopening: Option<Reopening> = None;
    while !stop.load(Ordering::Acquire) {
        for command in commands.try_iter() {
            playout.command(command, &speaker.counters);
        }
        // The microphone opened or closed as asked; one that failed under the call is closed (it said so).
        let lost = microphone
            .as_ref()
            .is_some_and(|open| open.failed.load(Ordering::Acquire));
        let want = wanted.try_iter().last();
        let close = lost || (want == Some(false) && microphone.is_some());
        let open = want == Some(true) && (microphone.is_none() || lost);
        if close || open {
            microphone_reopening = None;
            let next = if open {
                match open_microphone(&host, sink, devices, &changed, &speaker) {
                    Ok(next) => Some(next),
                    Err(code) => {
                        sink.send(IoEvent::InputLost(code));
                        None
                    }
                }
            } else {
                None
            };
            match pipeline_for(next.as_ref(), &speaker) {
                Ok(rebuilt) => (microphone, pipeline) = (next, rebuilt),
                Err(code) => return sink.send(IoEvent::Failed(code)),
            }
        }
        // While the system holds the audio, nothing it stopped or took away is opened again: it is waited for.
        let held = devices.held();
        if held {
            let now = Instant::now();
            for reopening in [&mut microphone_reopening, &mut speaker_reopening] {
                if reopening.as_mut().is_some_and(|due| !due.held(now)) {
                    *reopening = None;
                }
            }
        }
        // A chosen microphone switched, the one the system took away or that stopped calling back, opened again.
        let input_switch = devices.take_switch(Kind::Input);
        if let Some(open) = &mut microphone {
            let now = Instant::now();
            if microphone_reopening.is_none() {
                microphone_reopening = reopening(
                    "microphone",
                    input_switch,
                    open.rerouted.load(Ordering::Acquire),
                    held,
                    &mut open.watch,
                    open.tally.counts().callbacks,
                    now,
                );
            }
            if let Some(reopening) = microphone_reopening
                .as_mut()
                .filter(|due| due.due(now, held))
            {
                match switched(
                    open_microphone(&host, sink, devices, &changed, &speaker),
                    &speaker,
                ) {
                    Ok((next, rebuilt)) => {
                        reopened("microphone", reopening, now);
                        (microphone, pipeline) = (Some(next), rebuilt);
                        microphone_reopening = None;
                    }
                    Err(code) => {
                        if !retried("microphone", reopening, &code, now) {
                            microphone_reopening = None;
                            sink.send(IoEvent::InputLost(code));
                            match pipeline_for(None, &speaker) {
                                Ok(rebuilt) => (microphone, pipeline) = (None, rebuilt),
                                Err(code) => return sink.send(IoEvent::Failed(code)),
                            }
                        }
                    }
                }
            }
        }
        // A speaker chosen anew is switched once nothing is left to play. One that went away, that the system took away
        // or that stopped calling back plays nothing more (what it was left to play is over) and is opened again at
        // once, on what is chosen or the default as it is now.
        speaker_switch |= devices.take_switch(Kind::Output);
        let now = Instant::now();
        if speaker_reopening.is_none() {
            let gone = speaker.gone.load(Ordering::Acquire);
            speaker_reopening = reopening(
                "speaker",
                gone || (speaker_switch && playout.queue.is_idle()),
                speaker.rerouted.load(Ordering::Acquire),
                held,
                &mut speaker.watch,
                speaker.counters.callbacks.load(Ordering::Relaxed),
                now,
            );
        }
        if let Some(reopening) = speaker_reopening.as_mut().filter(|due| due.due(now, held)) {
            // A call has one voice-processing unit at a time: the old one is closed before the new one is made.
            speaker.close_voice();
            let opened = voice_unit(&changed)
                .and_then(|voice| {
                    Speaker::open(
                        &host,
                        devices.chosen().output.as_deref(),
                        sink,
                        devices,
                        &changed,
                        voice,
                    )
                })
                .and_then(|next| Ok((pipeline_for(microphone.as_ref(), &next)?, next)));
            match opened {
                Ok((rebuilt, next)) => {
                    reopened("speaker", reopening, now);
                    speaker_reopening = None;
                    speaker_switch = false;
                    for event in playout.queue.abandon() {
                        sink.send(event);
                    }
                    (speaker, pipeline) = (next, rebuilt);
                    playout = Playout::new(speaker.rate, speaker.gain_db);
                    sink.send(IoEvent::PlaybackEnded);
                    // A microphone that recorded through the old unit records through the new one.
                    if microphone.as_ref().is_some_and(Microphone::through_voice) {
                        microphone_reopening = None;
                        match switched(
                            open_microphone(&host, sink, devices, &changed, &speaker),
                            &speaker,
                        ) {
                            Ok((next, rebuilt)) => (microphone, pipeline) = (Some(next), rebuilt),
                            Err(code) => {
                                sink.send(IoEvent::InputLost(code));
                                match pipeline_for(None, &speaker) {
                                    Ok(rebuilt) => (microphone, pipeline) = (None, rebuilt),
                                    Err(code) => return sink.send(IoEvent::Failed(code)),
                                }
                            }
                        }
                    }
                }
                Err(code) => {
                    if !retried("speaker", reopening, &code, now) {
                        return sink.send(IoEvent::Failed(code));
                    }
                }
            }
        }
        playout.exchange(&mut speaker.playback, &mut speaker.reference);
        match &mut microphone {
            Some(microphone) => {
                drain(&mut microphone.capture, &mut heard, microphone.channels);
                if let Some(counts) = microphone.tally.due(Instant::now()) {
                    tracing::debug!(
                        seconds = tally::FIRST_SECONDS.as_secs(),
                        callbacks = counts.callbacks,
                        samples = counts.samples,
                        glitches = counts.glitches,
                        "the microphone stream delivered its first seconds"
                    );
                }
            }
            None => heard.clear(),
        }
        if changed.swap(false, Ordering::AcqRel) {
            pipeline.reinitialize();
        }
        playout.render(&mut pipeline, sink);
        let frames = pipeline.capture(&heard);
        playout.report(
            &speaker.counters,
            frames.into_iter().map(|frame| frame.to_vec()),
            &mut pipeline,
            sink,
        );
        thread::sleep(TICK);
    }
}

/// The echo canceller for `microphone`'s rate and channels and `speaker`'s rate; without a microphone, for 16 kHz mono
/// capture that never comes.
fn pipeline_for(microphone: Option<&Microphone>, speaker: &Speaker) -> Result<Pipeline, String> {
    let (rate, channels) = microphone.map_or((16_000, 1), |microphone| {
        (microphone.rate, microphone.channels)
    });
    Pipeline::new(rate, channels, speaker.rate, speaker.capture())
}

/// A new microphone, and the echo canceller made again for its rate and the speaker's.
fn switched(
    microphone: Result<Microphone, String>,
    speaker: &Speaker,
) -> Result<(Microphone, Pipeline), String> {
    let microphone = microphone?;
    let pipeline = Pipeline::new(
        microphone.rate,
        microphone.channels,
        speaker.rate,
        speaker.capture(),
    )?;
    Ok((microphone, pipeline))
}

/// The voice-processing unit as the speaker and the microphone share it.
type SharedVoice = Rc<RefCell<Voice>>;

/// The system's voice-processing unit, shared on the audio thread by the speaker that plays through it, which alone
/// keeps it, and the microphone that records through it.
struct Voice {
    unit: Unit,
    /// The microphone that records through it now (0: none), so that an older one that goes away stops nothing.
    recording: u64,
    /// The last microphone that recorded through it.
    issued: u64,
}

/// The system's voice-processing unit, created and playing nothing yet, with the flag it raises when the system takes
/// its route away; `None` where the call uses none. A route that changes under it starts the canceller over
/// (`changed`).
fn voice_unit(changed: &Arc<AtomicBool>) -> Result<Option<(SharedVoice, Arc<AtomicBool>)>, String> {
    let rerouted = Arc::new(AtomicBool::new(false));
    let events: Events = {
        let (changed, rerouted) = (Arc::clone(changed), Arc::clone(&rerouted));
        let call = tracing::Span::current();
        Arc::new(move |event| {
            // The system says it on its own thread: the lines logged belong to the call.
            let _call = call.enter();
            match event {
                UnitEvent::Changed => changed.store(true, Ordering::Release),
                UnitEvent::Rerouted => {
                    if !rerouted.swap(true, Ordering::AcqRel) {
                        tracing::info!(
                            error.type = Failure::AudioStreamTaken.code(),
                            stream = "voice-unit",
                            "the system took an audio stream away; opening it again"
                        );
                    }
                }
            }
        })
    };
    Ok(Unit::open(events)?.map(|unit| {
        let voice = Voice {
            unit,
            recording: 0,
            issued: 0,
        };
        (Rc::new(RefCell::new(voice)), rerouted)
    }))
}

/// The microphone chosen now, recording where `speaker` says: through its voice-processing unit when it plays through
/// one, as a stream of its own otherwise. A speaker whose unit is being opened again has none to record through yet.
fn open_microphone(
    host: &cpal::Host,
    sink: &IoSink,
    devices: &NativeDevices,
    changed: &Arc<AtomicBool>,
    speaker: &Speaker,
) -> Result<Microphone, String> {
    if speaker.voiced && speaker.voice.is_none() {
        return Err("audio-device-unavailable".into());
    }
    Microphone::open(
        host,
        devices.chosen().input.as_deref(),
        sink,
        devices,
        changed,
        speaker.voice.as_ref(),
    )
}

/// Whether the `stream` that runs is to be opened again, and why: chosen anew (`switch`), taken away by the system
/// (`rerouted`), or silent since `watch` last saw its count of callbacks (`callbacks`) change, at `now`. While the
/// system holds the audio (`held`) a silent stream is waited for, not opened again.
fn reopening(
    stream: &str,
    switch: bool,
    rerouted: bool,
    held: bool,
    watch: &mut Watch,
    callbacks: u64,
    now: Instant,
) -> Option<Reopening> {
    let stalled = watch.stalled(callbacks, now) && !held;
    let cause = if switch {
        Cause::Switched
    } else if rerouted {
        Cause::Rerouted
    } else if stalled {
        tracing::warn!(
            error.type = Failure::AudioStreamStalled.code(),
            stream,
            callbacks,
            silent_ms = recovery::STALL.as_millis(),
            "an audio stream stopped calling back; opening it again"
        );
        Cause::Stalled
    } else {
        return None;
    };
    Some(Reopening::new(cause, now))
}

/// Says that `stream` opened again.
fn reopened(stream: &str, reopening: &Reopening, now: Instant) {
    tracing::info!(
        stream,
        cause = reopening.cause.as_str(),
        failures = reopening.failures,
        after_ms = reopening.elapsed_ms(now) as u64,
        "an audio stream was opened again"
    );
}

/// `stream` did not open again, for `code`: whether it is tried again.
fn retried(stream: &str, reopening: &mut Reopening, code: &str, now: Instant) -> bool {
    let again = reopening.failed(now);
    if !again {
        tracing::warn!(
            stream,
            cause = reopening.cause.as_str(),
            failures = reopening.failures,
            after_ms = reopening.elapsed_ms(now) as u64,
            error.type = Failure::AudioStreamReopen.code(),
            app_code = redact::code(code),
            "an audio stream could not be opened again, so it stays closed"
        );
    } else if reopening.failures == 1 {
        tracing::info!(
            stream,
            cause = reopening.cause.as_str(),
            error.type = Failure::AudioStreamReopen.code(),
            app_code = redact::code(code),
            "an audio stream could not be opened again yet; trying again"
        );
    }
    again
}

/// The device of `kind` with `id` (the default one with none). A chosen one that is not there any more is lost, and
/// the default one is opened instead.
fn device(
    host: &cpal::Host,
    kind: Kind,
    id: Option<&str>,
    devices: &NativeDevices,
) -> Result<cpal::Device, String> {
    if let Some(id) = id {
        if let Some(device) = by_id(host, id) {
            return Ok(device);
        }
        devices.lose(kind);
    }
    match kind {
        Kind::Input => host
            .default_input_device()
            .ok_or_else(|| "microphone-unavailable".into()),
        Kind::Output => host
            .default_output_device()
            .ok_or_else(|| "speaker-unavailable".into()),
    }
}

/// An open microphone: its stream (or its recording through the voice-processing unit), what it captures and at which
/// rate.
struct Microphone {
    _stream: Option<Stream>,
    /// Its recording through the speaker's voice-processing unit, where it records through one.
    recording: Option<Recording>,
    capture: Consumer<f32>,
    rate: u32,
    /// Its channels, interleaved in the capture ring.
    channels: usize,
    /// Whether it failed under the call (told as [`IoEvent::InputLost`]), or the chosen one went away (the default
    /// one is switched to).
    failed: Arc<AtomicBool>,
    /// What its stream delivered, said once its first seconds are over.
    tally: Arc<Tally>,
    /// Whether the system took the default device away under it: it is opened again on the default one.
    rerouted: Arc<AtomicBool>,
    /// Whether it still calls back.
    watch: Watch,
}

/// A microphone's recording through the voice-processing unit: the unit records nothing more once it goes, unless a
/// newer microphone records through it by then, or the unit is gone already.
struct Recording {
    voice: Weak<RefCell<Voice>>,
    id: u64,
}

impl Drop for Recording {
    fn drop(&mut self) {
        let Some(voice) = self.voice.upgrade() else {
            return;
        };
        let mut voice = voice.borrow_mut();
        if voice.recording == self.id {
            voice.recording = 0;
            // A refusal is logged where it happens; the unit goes on playing either way.
            let _ = voice.unit.record(None);
        }
    }
}

impl Microphone {
    /// The microphone `id` (the default one with none), recording through `voice` where it is given.
    fn open(
        host: &cpal::Host,
        id: Option<&str>,
        sink: &IoSink,
        devices: &NativeDevices,
        changed: &Arc<AtomicBool>,
        voice: Option<&SharedVoice>,
    ) -> Result<Self, String> {
        if let Some(voice) = voice {
            return Self::through(voice);
        }
        let input = device(host, Kind::Input, id, devices)?;
        let config = input.default_input_config().map_err(|error| code(&error))?;
        let (rate, channels) = (config.sample_rate(), usize::from(config.channels()));
        let (capture_in, capture) = RingBuffer::new((rate * BACKLOG_SECONDS) as usize * channels);
        let failed_flag = Arc::new(AtomicBool::new(false));
        let rerouted = Arc::new(AtomicBool::new(false));
        let tally = Arc::new(Tally::new(Instant::now()));
        let failed = failure(
            sink,
            changed,
            id.map(|_| (Kind::Input, devices)),
            &failed_flag,
            &rerouted,
            Some(&tally),
        );
        tracing::info!(
            rate,
            channels,
            format = %config.sample_format(),
            "the microphone stream was opened"
        );
        let stream = match config.sample_format() {
            SampleFormat::F32 => listen::<f32>(&input, config.config(), capture_in, &tally, failed),
            SampleFormat::I16 => listen::<i16>(&input, config.config(), capture_in, &tally, failed),
            SampleFormat::U16 => listen::<u16>(&input, config.config(), capture_in, &tally, failed),
            SampleFormat::I32 => listen::<i32>(&input, config.config(), capture_in, &tally, failed),
            _ => Err("audio-format-unsupported".into()),
        }?;
        stream.play().map_err(|error| code(&error))?;
        Ok(Self {
            _stream: Some(stream),
            recording: None,
            capture,
            rate,
            channels,
            failed: failed_flag,
            tally,
            rerouted,
            watch: Watch::new(Instant::now()),
        })
    }

    /// The microphone of the voice-processing unit `voice`: mono, at its rate, its echo already cancelled. The system
    /// takes the unit's route away from the speaker, which keeps the unit, so this one is never `rerouted` nor
    /// `failed` by itself.
    fn through(voice: &SharedVoice) -> Result<Self, String> {
        let mut shared = voice.borrow_mut();
        let rate = shared.unit.rate();
        let (capture_in, captured) = RingBuffer::new((rate * BACKLOG_SECONDS) as usize);
        let tally = Arc::new(Tally::new(Instant::now()));
        let mut heard = capture::<f32>(capture_in, Arc::clone(&tally));
        let glitches = Arc::clone(&tally);
        // A slice the unit missed is a glitch it goes on from, as a stream's overrun is.
        shared
            .unit
            .record(Some(Box::new(move |recorded| match recorded {
                Recorded::Samples(samples) => heard(samples),
                Recorded::Missed => glitches.glitched(),
            })))?;
        shared.issued += 1;
        shared.recording = shared.issued;
        tracing::info!(
            rate,
            "the microphone records through the voice-processing unit"
        );
        Ok(Self {
            _stream: None,
            recording: Some(Recording {
                voice: Rc::downgrade(voice),
                id: shared.issued,
            }),
            capture: captured,
            rate,
            channels: 1,
            failed: Arc::new(AtomicBool::new(false)),
            tally,
            rerouted: Arc::new(AtomicBool::new(false)),
            watch: Watch::new(Instant::now()),
        })
    }

    /// Whether it records through a voice-processing unit.
    fn through_voice(&self) -> bool {
        self.recording.is_some()
    }
}

/// An open speaker: its stream (or the voice-processing unit it plays through), the rings it plays from and copies what
/// it plays to, its counters and its rate.
struct Speaker {
    _stream: Option<Stream>,
    /// The voice-processing unit it plays through, where it plays through one, until it is closed.
    voice: Option<SharedVoice>,
    /// Whether it played through a voice-processing unit when it opened.
    voiced: bool,
    /// The gain, in decibels, what it plays is raised by before it is queued.
    gain_db: f32,
    playback: Producer<f32>,
    reference: Consumer<ReferenceSample>,
    counters: Arc<Counters>,
    rate: u32,
    /// Whether the chosen device went away under it.
    gone: Arc<AtomicBool>,
    /// Whether the system took the default device away under it: it is opened again on the default one.
    rerouted: Arc<AtomicBool>,
    /// Whether it still calls back.
    watch: Watch,
}

impl Speaker {
    /// The speaker `id` (the default one with none), or the voice-processing unit `voice` where it is given, with the
    /// flag the unit raises when the system takes its route away.
    fn open(
        host: &cpal::Host,
        id: Option<&str>,
        sink: &IoSink,
        devices: &NativeDevices,
        changed: &Arc<AtomicBool>,
        voice: Option<(SharedVoice, Arc<AtomicBool>)>,
    ) -> Result<Self, String> {
        if let Some((voice, rerouted)) = voice {
            return Self::through(voice, rerouted);
        }
        let output = device(host, Kind::Output, id, devices)?;
        let config = output
            .default_output_config()
            .map_err(|error| code(&error))?;
        let rate = config.sample_rate();
        let (reference_in, reference) = RingBuffer::new((rate * BACKLOG_SECONDS) as usize);
        let (playback, playback_out) = RingBuffer::new((rate * PLAYBACK_SECONDS) as usize);
        let player = Output::new(playback_out, reference_in, (rate * FADE_MS / 1000) as usize);
        let counters = Arc::new(Counters::default());
        let gone = Arc::new(AtomicBool::new(false));
        let rerouted = Arc::new(AtomicBool::new(false));
        let failed = failure(
            sink,
            changed,
            id.map(|_| (Kind::Output, devices)),
            &gone,
            &rerouted,
            None,
        );
        let stream_config = config.config();
        let stream = match config.sample_format() {
            SampleFormat::F32 => speak::<f32>(&output, stream_config, player, &counters, failed),
            SampleFormat::I16 => speak::<i16>(&output, stream_config, player, &counters, failed),
            SampleFormat::U16 => speak::<u16>(&output, stream_config, player, &counters, failed),
            SampleFormat::I32 => speak::<i32>(&output, stream_config, player, &counters, failed),
            _ => Err("audio-format-unsupported".into()),
        }?;
        stream.play().map_err(|error| code(&error))?;
        Ok(Self {
            _stream: Some(stream),
            voice: None,
            voiced: false,
            gain_db: 0.0,
            playback,
            reference,
            counters,
            rate,
            gone,
            rerouted,
            watch: Watch::new(Instant::now()),
        })
    }

    /// The speaker of the voice-processing unit `voice`, mono at its rate and raised by its playback gain; the unit
    /// starts playing (and recording, if a microphone asked it to).
    fn through(voice: SharedVoice, rerouted: Arc<AtomicBool>) -> Result<Self, String> {
        let rate = voice.borrow().unit.rate();
        let (reference_in, reference) = RingBuffer::new((rate * BACKLOG_SECONDS) as usize);
        let (playback, playback_out) = RingBuffer::new((rate * PLAYBACK_SECONDS) as usize);
        let mut player = Output::new(playback_out, reference_in, (rate * FADE_MS / 1000) as usize);
        let counters = Arc::new(Counters::default());
        {
            let counters = Arc::clone(&counters);
            voice
                .borrow_mut()
                .unit
                .play(Box::new(move |data: &mut [f32]| {
                    for sample in data.iter_mut() {
                        *sample = player.next(&counters);
                    }
                    player.publish(&counters);
                }))?;
        }
        tracing::info!(
            rate,
            gain_db = Unit::PLAYBACK_GAIN_DB,
            "the speaker plays through the voice-processing unit"
        );
        Ok(Self {
            _stream: None,
            voice: Some(voice),
            voiced: true,
            gain_db: Unit::PLAYBACK_GAIN_DB,
            playback,
            reference,
            counters,
            rate,
            gone: Arc::new(AtomicBool::new(false)),
            rerouted,
            watch: Watch::new(Instant::now()),
        })
    }

    /// What its microphone's audio is: cleaned by the voice-processing unit it plays through, or as the device gives it.
    fn capture(&self) -> Capture {
        if self.voiced {
            Capture::VoiceProcessed
        } else {
            Capture::Raw
        }
    }

    /// Closes the voice-processing unit it plays through, if any: it plays nothing more, and its microphone records
    /// nothing more.
    fn close_voice(&mut self) {
        self.voice = None;
    }
}

/// The microphone's stream, its callback `capture`.
fn listen<T>(
    device: &cpal::Device,
    config: StreamConfig,
    ring: Producer<f32>,
    tally: &Arc<Tally>,
    failed: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<Stream, String>
where
    T: SizedSample + 'static,
    f32: FromSample<T>,
{
    let mut capture = capture::<T>(ring, Arc::clone(tally));
    device
        .build_input_stream::<T, _, _>(config, move |data: &[T], _| capture(data), failed, None)
        .map_err(|error| code(&error))
}

/// What the microphone's callback does with what it is handed: every sample into the capture ring, each callback
/// counted in `tally`.
fn capture<T>(mut ring: Producer<f32>, tally: Arc<Tally>) -> impl FnMut(&[T]) + Send + 'static
where
    T: SizedSample + 'static,
    f32: FromSample<T>,
{
    move |data: &[T]| {
        tally.heard(data.len());
        for &sample in data {
            let _ = ring.push(sample.to_sample::<f32>());
        }
    }
}

/// The speaker's stream: every frame from the player, the same sample on every channel.
fn speak<T>(
    device: &cpal::Device,
    config: StreamConfig,
    mut player: Output,
    counters: &Arc<Counters>,
    failed: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = usize::from(config.channels).max(1);
    let counters = Arc::clone(counters);
    device
        .build_output_stream::<T, _, _>(
            config,
            move |data: &mut [T], _| {
                for frame in data.chunks_exact_mut(channels) {
                    let sample = T::from_sample(player.next(&counters));
                    frame.fill(sample);
                }
                player.publish(&counters);
            },
            failed,
            None,
        )
        .map_err(|error| code(&error))
}

/// What a stream does with its errors: a glitch it goes on from (`goes_on`) is counted in a microphone's `tally` and
/// is no failure; a device that changed under it starts the canceller over; a stream the system took away or
/// invalidated (`reopens`) is marked `rerouted`, to be opened again as the route is now, and is no failure either; a chosen
/// device (`chosen`: its kind, and the choice) that went away is lost and marked `gone`, and the default one takes
/// over; any other failure is told once, and the call stops. `tally` is the microphone's, for its stream; the
/// speaker's has none.
fn failure(
    sink: &IoSink,
    changed: &Arc<AtomicBool>,
    chosen: Option<(Kind, &NativeDevices)>,
    gone: &Arc<AtomicBool>,
    rerouted: &Arc<AtomicBool>,
    tally: Option<&Arc<Tally>>,
) -> impl FnMut(cpal::Error) + Send + 'static {
    let (sink, changed, gone, rerouted) = (
        sink.clone(),
        Arc::clone(changed),
        Arc::clone(gone),
        Arc::clone(rerouted),
    );
    let chosen = chosen.map(|(kind, devices)| (kind, devices.clone()));
    let tally = tally.map(Arc::clone);
    let input = tally.is_some();
    let mut told = false;
    let call = tracing::Span::current();
    move |error| {
        // cpal runs this on its own thread: the lines it logs belong to the call.
        let _call = call.enter();
        if goes_on(error.kind()) {
            if let Some(tally) = &tally {
                tally.glitched();
            }
            return;
        }
        if error.kind() == ErrorKind::DeviceChanged {
            changed.store(true, Ordering::Release);
            return;
        }
        let stream = if input { "microphone" } else { "speaker" };
        if reopens(error.kind(), chosen.is_some()) {
            if !rerouted.swap(true, Ordering::AcqRel) {
                tracing::info!(
                    error.type = Failure::AudioStreamTaken.code(),
                    stream,
                    kind = ?error.kind(),
                    "the system took an audio stream away; opening it again"
                );
            }
            return;
        }
        if told {
            return;
        }
        told = true;
        tracing::warn!(
            error.type = Failure::AudioStreamError.code(),
            stream,
            kind = ?error.kind(),
            "an audio stream failed"
        );
        let lost = error.kind() == ErrorKind::DeviceNotAvailable
            && chosen
                .as_ref()
                .is_some_and(|(kind, devices)| devices.lose(*kind));
        // A chosen device that went away gives way to the default one (the speaker once it is marked `gone`, the
        // microphone through the switch its loss made). A microphone that fails otherwise is closed and said lost; a
        // speaker that fails ends the call.
        if lost {
            if !input {
                gone.store(true, Ordering::Release);
            }
        } else if input {
            gone.store(true, Ordering::Release);
            sink.send(IoEvent::InputLost(code(&error)));
        } else {
            sink.send(IoEvent::Failed(code(&error)));
        }
    }
}

/// Whether a stream error of `kind` is the system taking the stream away, to be opened again as the route is now rather
/// than lost: a stream it invalidated (iOS: the route changed its category, an override or its configuration, as a car
/// kit or a headset taking over does; the media services reset; Windows: the resources invalidated), or the default
/// device taken away (Android's AAudio, on any route or audio mode change; iOS: no route for the category, the media
/// services lost). A chosen device not available is lost instead (the default one takes over).
fn reopens(kind: ErrorKind, chosen: bool) -> bool {
    kind == ErrorKind::StreamInvalidated || (kind == ErrorKind::DeviceNotAvailable && !chosen)
}

/// Whether a stream error of `kind` leaves the stream running: a buffer overrun or underrun (a glitch, which a
/// network-carried device such as a Remote Desktop microphone reports often), or real-time priority refused.
fn goes_on(kind: ErrorKind) -> bool {
    matches!(kind, ErrorKind::Xrun | ErrorKind::RealtimeDenied)
}

/// Moves what `ring` holds in whole frames of `channels` interleaved samples into `out`, after clearing it. A frame
/// the callback has only begun to write stays in the ring for the next time.
fn drain<T: Clone>(ring: &mut Consumer<T>, out: &mut Vec<T>, channels: usize) {
    out.clear();
    let slots = ring.slots();
    if let Ok(chunk) = ring.read_chunk(slots - slots % channels.max(1)) {
        let (first, second) = chunk.as_slices();
        out.extend_from_slice(first);
        out.extend_from_slice(second);
        chunk.commit_all();
    }
}

/// The stable code of a device failure.
fn code(error: &cpal::Error) -> String {
    match error.kind() {
        ErrorKind::PermissionDenied => "microphone-denied",
        ErrorKind::DeviceNotAvailable => "audio-device-unavailable",
        _ => "audio-device-failed",
    }
    .into()
}
