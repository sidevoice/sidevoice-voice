//! A playback gain that never clips (`Loudness`): every sample is raised by a fixed gain, then limited. A peak the gain
//! would push past [`CEILING`] is brought down to it at once, and the gain comes back up smoothly after it, so what the
//! speaker is handed never goes past full scale and quiet speech is raised by the whole gain.
//!
//! It runs on the audio thread, on the samples queued for the speaker, before they reach the output's callback.

#[cfg(test)]
mod tests;

/// The most a limited sample reaches: −1 dBFS, a margin under full scale for the converters after it.
pub(super) const CEILING: f32 = 0.891;
/// How long the gain takes to come back up after a peak (the time constant of its release).
const RELEASE_MS: f32 = 80.0;

/// A fixed gain followed by a peak limiter, over one stream of samples at one rate.
pub(super) struct Loudness {
    /// The fixed gain, as a factor.
    gain: f32,
    /// How far the limiter's own gain moves back up towards 1 each sample.
    release: f32,
    /// The limiter's own gain now, at most 1.
    limit: f32,
}

impl Loudness {
    /// A gain of `gain_db` decibels for a stream at `rate`; `None` when the gain is 0 dB, and samples pass as they are.
    pub(super) fn new(gain_db: f32, rate: u32) -> Option<Self> {
        if gain_db == 0.0 {
            return None;
        }
        let release_samples = (rate as f32 * RELEASE_MS / 1000.0).max(1.0);
        Some(Self {
            gain: 10f32.powf(gain_db / 20.0),
            release: 1.0 - (-1.0 / release_samples).exp(),
            limit: 1.0,
        })
    }

    /// Raises and limits `samples` in place, going on from where the previous ones left the limiter.
    pub(super) fn apply(&mut self, samples: &mut [f32]) {
        for sample in samples {
            let raised = *sample * self.gain;
            let peak = raised.abs();
            let wanted = if peak > CEILING { CEILING / peak } else { 1.0 };
            self.limit = if wanted < self.limit {
                wanted
            } else {
                self.limit + (wanted - self.limit) * self.release
            };
            *sample = raised * self.limit;
        }
    }

    /// Forgets the peaks before: what comes after a stop does not follow what was cut.
    pub(super) fn reset(&mut self) {
        self.limit = 1.0;
    }
}
