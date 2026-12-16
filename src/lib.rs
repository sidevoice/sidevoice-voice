//! The voice call on the device: the microphone heard as turns of speech, transcribed, and told to the app as words;
//! what the app asks it to say spoken, played, cut when the person speaks over it, and told back as heard, heard up to
//! a point, or not played. Each half is optional ([`VoiceSetup`]): a call can only listen, only speak, or both, and
//! loads and opens only what its halves use. The models it runs are the app's, through the module's own interfaces
//! (`models`: [`InputModels`], [`OutputModels`], [`Vad`], [`Transcriber`], [`Speaker`], [`EndOfTurnModel`]); nothing
//! here names or links one. It knows nothing of what the app does with the words or where what it says comes from.
//!
//! Inside: `setup` ([`VoiceSetup`], the halves), `config` ([`VoiceConfig`], [`InputConfig`], [`OutputConfig`]), `event` (what a call tells its host), `say` (something said and its handle),
//! `turns` (segmentation: detector windows into turns), `recognition` (the queue, the acceptance filter and the merge
//! window), `speech` (a text in sentence chunks), `playback` (the queue, barge-in and the heard position), `take` (what
//! the microphone gave over one stretch of listening, and where the turns fell in it) and `call`
//! (the state machine that runs the three regions), and `platform` (what the operating system decides: the audio
//! session, and the voice-processing unit the call plays and records through where there is one).

#[cfg(native)]
mod audio;
mod call;
mod config;
mod echo;
mod event;
mod failure;
mod io;
mod level;
mod maybe_send;
mod models;
#[cfg(native)]
mod platform;
mod playback;
mod recognition;
mod redact;
mod residency;
mod runtime;
mod say;
mod setup;
mod speech;
mod take;
mod turns;
mod voice_call;
#[cfg(web)]
mod web;

#[cfg(test)]
mod test_support;

/// The attribute that makes the model interfaces implementable: `#[async_trait]` natively, `#[async_trait(?Send)]`
/// in the wasm32 build.
#[doc(no_inline)]
pub use async_trait::async_trait;
pub use config::{
    BargeInMinSpeech, EndOfTurn, InputConfig, ListeningBar, OutputConfig, Patience, VoiceConfig,
};
pub use event::{
    CallState, Listening, Microphone, PlaybackState, TurnEvent, TurnTimings, VoiceError, VoiceEvent,
};
#[cfg(native)]
pub use io::{
    AudioDevice, AudioDevices, InputPort, LostDevices, NativeDevices, NativeIo, SharedNativeAudio,
};
pub use io::{AudioIo, IoEvent, IoSink};
pub use maybe_send::{MaybeSend, MaybeSync};
pub use models::{
    EndOfTurnModel, InputModels, OutputModels, SharedModelLoader, SharedModels, Speaker,
    Transcriber, Vad, VadFactory, VadFrame,
};
#[cfg(native)]
pub use platform::audio_session::{AudioSession, Session, SessionConfig, SessionMode};
pub use say::{SayCancel, SayEvent, SayOptions, SayOutcome, Saying, StopReason};
pub use setup::{VoiceInput, VoiceOutput, VoiceSetup};
pub use take::{Take, TakePause, TakeTurn};
pub use voice_call::{Events, StartOptions, VoiceCall};
