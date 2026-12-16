use std::sync::Arc;

use super::{after_route_change, client_rate, slice, Unit, UnitEvent, VoiceUnit};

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

#[test]
fn a_unit_runs_at_the_session_s_rate_or_48_khz_without_one() {
    assert_eq!(client_rate(48_000.0), 48_000);
    assert_eq!(client_rate(16_000.0), 16_000);
    assert_eq!(client_rate(44_100.000_4), 44_100);
    assert_eq!(client_rate(0.0), 48_000);
    assert_eq!(client_rate(f64::NAN), 48_000);
}

#[test]
fn a_route_change_opens_the_unit_again_only_without_a_route_or_at_another_rate() {
    // Another output at the same rate (the loudspeaker override, AirPods playing at 48 kHz): it goes on.
    assert_eq!(
        after_route_change(false, 48_000, 48_000.0),
        UnitEvent::Changed
    );
    // A Bluetooth hands-free headset at 16 kHz: made again at that rate, which then matches, so once only.
    assert_eq!(
        after_route_change(false, 48_000, 16_000.0),
        UnitEvent::Rerouted
    );
    assert_eq!(
        after_route_change(false, 16_000, 16_000.0),
        UnitEvent::Changed
    );
    // No route for the category: made again once there is one, whatever the rate.
    assert_eq!(
        after_route_change(true, 48_000, 48_000.0),
        UnitEvent::Rerouted
    );
    // A session that reports no rate does not open it again.
    assert_eq!(after_route_change(false, 44_100, 0.0), UnitEvent::Changed);
}

#[test]
fn a_slice_larger_than_the_buffer_is_missed_never_grown() {
    let mut buffer = vec![0.0; 4_096];
    assert_eq!(slice(&mut buffer, 512).map(|slice| slice.len()), Some(512));
    assert_eq!(
        slice(&mut buffer, 4_096).map(|slice| slice.len()),
        Some(4_096)
    );
    assert!(slice(&mut buffer, 4_097).is_none());
    assert_eq!(buffer.len(), 4_096);
}
