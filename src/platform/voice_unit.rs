//! The system's voice-processing unit: one audio unit that plays and records at once and takes the echo of what it
//! plays out of what it records, with its own noise suppression and gain control, as the system's own calls do
//! (Apple's Voice Processing I/O on iOS). Where the call uses one, its speaker and its microphone are this unit; where
//! the system has none the call uses, [`VoiceUnit::open`] answers `None` and the devices are opened another way.
//!
//! The unit is created, then told what to record (if anything) and what to play, which starts it. Its callbacks run on
//! the system's real-time audio thread: what they are handed must not lock or allocate.
//!
//! Nothing here mutes, pauses or gates what is recorded while something plays: the unit records the whole time, with
//! the echo taken out, so that the person can be heard over the playback.

#[cfg(test)]
mod tests;

use std::sync::Arc;

/// What the unit plays: called on the audio thread with the buffer to fill, mono samples at [`VoiceUnit::rate`].
pub(crate) type Render = Box<dyn FnMut(&mut [f32]) + Send>;

/// What the unit records: called on the audio thread with each slice recorded, mono samples at [`VoiceUnit::rate`],
/// the echo of what the unit plays already taken out, or with the word that a slice was missed.
pub(crate) type Capture = Box<dyn FnMut(Recorded<'_>) + Send>;

/// One slice of what the unit records.
#[derive(Debug, PartialEq)]
#[cfg_attr(
    not(target_os = "ios"),
    allow(dead_code, reason = "only an OS with a unit records")
)]
pub(crate) enum Recorded<'a> {
    /// Its samples.
    Samples(&'a [f32]),
    /// A slice the unit could not hand over (larger than the buffer kept for it, or refused by the system): a glitch,
    /// and the recording goes on.
    Missed,
}

/// Where the unit says what happened to it, from any thread.
pub(crate) type Events = Arc<dyn Fn(UnitEvent) + Send + Sync>;

/// What happens to an open unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(target_os = "ios"),
    allow(dead_code, reason = "only an OS with a unit raises them")
)]
pub(crate) enum UnitEvent {
    /// The system took the unit's route away or invalidated it (no route fits the category, the media services were
    /// lost or reset), or the hardware now runs at another rate than the unit was made for: it is to be opened again
    /// as the route is now.
    Rerouted,
    /// The route changed under the unit, which goes on (a headset unplugged, at the same rate).
    Changed,
}

/// The rate a unit's clients run at, from the rate the session reports (`session`, in samples per second): that rate,
/// or 48 kHz when the session reports none it could run at (it is not active yet).
#[cfg_attr(
    not(target_os = "ios"),
    allow(dead_code, reason = "only an OS with a unit picks its rate")
)]
pub(crate) fn client_rate(session: f64) -> u32 {
    if (8_000.0..=192_000.0).contains(&session) {
        session.round() as u32
    } else {
        48_000
    }
}

/// What a route change means for a unit made for `built` samples per second, when the session now reports `session`:
/// with no route for the category (`no_route`) it is opened again once there is one; on hardware that now runs at
/// another rate it is opened again at that rate; otherwise it goes on. A session that reports no rate it could run at
/// changes nothing, so that a unit is never opened again for a rate it would be made at anyway.
#[cfg_attr(
    not(target_os = "ios"),
    allow(dead_code, reason = "only an OS with a unit watches its route")
)]
pub(crate) fn after_route_change(no_route: bool, built: u32, session: f64) -> UnitEvent {
    let rate_known = (8_000.0..=192_000.0).contains(&session);
    if no_route || (rate_known && client_rate(session) != built) {
        UnitEvent::Rerouted
    } else {
        UnitEvent::Changed
    }
}

/// The first `frames` samples of a recording buffer, to render a slice into; `None` when the slice does not fit, which
/// is then missed rather than the buffer grown on the audio thread.
#[cfg_attr(
    not(target_os = "ios"),
    allow(dead_code, reason = "only an OS with a unit records")
)]
pub(crate) fn slice(buffer: &mut [f32], frames: u32) -> Option<&mut [f32]> {
    buffer.get_mut(..usize::try_from(frames).ok()?)
}

/// The system's voice-processing unit. An OS without one the call uses implements [`VoiceUnit::open`] as `Ok(None)`.
pub(crate) trait VoiceUnit: Sized {
    /// The gain, in decibels, that what the unit plays is raised by before it is handed to it: the unit plays at the
    /// system's voice-call level, lower than its media level. Zero where there is no unit.
    const PLAYBACK_GAIN_DB: f32;

    /// Creates the unit, playing and recording nothing yet. `None` where the system has no voice-processing unit the
    /// call uses.
    ///
    /// # Errors
    ///
    /// `audio-device-failed` when the system has one and it cannot be created.
    fn open(events: Events) -> Result<Option<Self>, String>;

    /// The rate of what it plays and records, in samples per second.
    fn rate(&self) -> u32;

    /// Records into `capture` from now on, or (`None`) records nothing, while what it plays goes on.
    ///
    /// # Errors
    ///
    /// `audio-device-failed` when the system refuses.
    fn record(&mut self, capture: Option<Capture>) -> Result<(), String>;

    /// Starts playing what `render` gives, and recording if it was asked to.
    ///
    /// # Errors
    ///
    /// `audio-device-failed` when the system refuses.
    fn play(&mut self, render: Render) -> Result<(), String>;
}

#[cfg(target_os = "ios")]
mod ios;
#[cfg(target_os = "ios")]
pub(crate) use ios::Os as Unit;

#[cfg(not(target_os = "ios"))]
mod none;
#[cfg(not(target_os = "ios"))]
pub(crate) use none::Os as Unit;
