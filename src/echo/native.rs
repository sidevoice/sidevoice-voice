//! Sonora's WebRTC audio processing at 16 kHz mono in 10 ms frames. On a microphone as the device gives it
//! ([`Capture::Raw`]): AEC3 with automatic delay estimation, the high-pass filter, moderate noise suppression and
//! adaptive digital gain. On a microphone the system's voice-processing unit already cleaned
//! ([`Capture::VoiceProcessed`]): the high-pass filter only, so that nothing is done twice.
#![cfg(native)]

#[cfg(test)]
mod tests;

use sonora::config::{
    EchoCanceller as Aec, GainController2, HighPassFilter, MaxProcessingRate, NoiseSuppression,
    Pipeline,
};
use sonora::{AudioProcessing, Config, StreamConfig};

use crate::audio::FRAME;
use crate::turns::RATE;

/// What the microphone's audio is when it reaches the call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Capture {
    /// As the device records it: the echo of the playback is in it.
    Raw,
    /// Through the system's voice-processing unit, which played the call's playback itself: the echo is already
    /// cancelled, and the noise suppressed and the level controlled by the unit. AEC3 on top would cancel against a
    /// reference the unit has already used, and a second noise suppressor or gain control would distort what the
    /// first left (the adaptive gain would also raise what is left of the echo); only the high-pass filter, harmless
    /// twice, stays.
    VoiceProcessed,
}

/// The echo canceller of one call, or the high-pass filter alone on a voice-processed capture. Every capture frame must
/// follow the playback frame of the same 10 ms.
#[derive(Debug)]
pub(crate) struct EchoCanceller(AudioProcessing);

impl EchoCanceller {
    /// The processing `capture` needs.
    pub(crate) fn new(capture: Capture) -> Result<Self, String> {
        Ok(match capture {
            Capture::Raw => Self::with(true, true),
            Capture::VoiceProcessed => Self::with(false, false),
        })
    }

    /// The high-pass filter, with AEC3 when `echo` says so and noise suppression and gain when `cleanup` does.
    fn with(echo: bool, cleanup: bool) -> Self {
        let stream = StreamConfig::new(RATE, 1);
        Self(
            AudioProcessing::builder()
                .capture_config(stream)
                .render_config(stream)
                .config(Config {
                    // Match the previous C++ configuration, including defaults that differ in Sonora.
                    pipeline: Pipeline {
                        maximum_internal_processing_rate: MaxProcessingRate::Rate48kHz,
                        multi_channel_render: false,
                        multi_channel_capture: false,
                        ..Default::default()
                    },
                    echo_canceller: echo.then(Aec::default),
                    high_pass_filter: Some(HighPassFilter::default()),
                    noise_suppression: cleanup.then(NoiseSuppression::default),
                    gain_controller2: cleanup.then(|| GainController2 {
                        adaptive_digital: Some(Default::default()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .build(),
        )
    }

    /// Takes 10 ms of what the speaker played.
    pub(crate) fn render(&mut self, frame: &[f32; FRAME]) {
        let mut output = [0.0; FRAME];
        self.0
            .process_render_f32(&[frame], &mut [&mut output])
            .expect("16 kHz mono render format is valid");
    }

    /// Takes 10 ms of what the microphone heard and leaves it without the echo.
    pub(crate) fn capture(&mut self, frame: &mut [f32; FRAME]) {
        let input = *frame;
        self.0
            .process_capture_f32(&[&input], &mut [frame])
            .expect("16 kHz mono capture format is valid");
    }

    /// Starts over, after the microphone or the speaker changed, preserving the cleanup settings.
    pub(crate) fn reinitialize(&mut self) {
        let config = self.0.config().clone();
        let stream = StreamConfig::new(RATE, 1);
        self.0 = AudioProcessing::builder()
            .capture_config(stream)
            .render_config(stream)
            .config(config)
            .build();
    }
}
