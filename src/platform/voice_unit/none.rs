//! Every OS but iOS: no voice-processing unit. The call opens the devices through cpal and cancels the echo itself
//! (WebRTC's AEC3), as it always has. macOS has Apple's unit too; the call does not use it there (operator decision,
//! 2026-12-16: the echo that AEC3 cannot take out is the phone's, whose loudspeaker sits next to its microphone).

use super::{Capture, Events, Render, VoiceUnit};

/// No unit: there is never one of these.
pub(crate) enum Os {}

impl VoiceUnit for Os {
    const PLAYBACK_GAIN_DB: f32 = 0.0;

    fn open(_events: Events) -> Result<Option<Self>, String> {
        Ok(None)
    }

    fn rate(&self) -> u32 {
        match *self {}
    }

    fn record(&mut self, _capture: Option<Capture>) -> Result<(), String> {
        match *self {}
    }

    fn play(&mut self, _render: Render) -> Result<(), String> {
        match *self {}
    }
}
