use std::sync::Arc;

use super::{Unit, VoiceUnit};

#[test]
fn the_playback_gain_is_one_the_limiter_can_hold() {
    // A raise past 12 dB would have the limiter flatten most of the speech; a cut is not what the gain is for.
    assert!((0.0..=12.0).contains(&Unit::PLAYBACK_GAIN_DB));
}

#[test]
fn a_unit_opens_at_a_rate_the_call_can_resample_or_is_not_there() {
    match Unit::open(Arc::new(|_| {})) {
        Ok(Some(unit)) => assert!((8_000..=192_000).contains(&unit.rate())),
        Ok(None) => assert_eq!(Unit::PLAYBACK_GAIN_DB, 0.0),
        Err(code) => assert_eq!(code, "audio-device-failed"),
    }
}
