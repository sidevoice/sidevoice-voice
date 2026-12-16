//! AEC3 on recorded speech: LibriSpeech is the reply the speaker plays, and its echo reaches the microphone through a
//! room with reflections at 60, 75 and 95 ms, −6, −14 and −20 dB (the proof in sidevoice-core#89); FLEURS is the
//! person, speaking over it.

use super::{Capture, EchoCanceller};
use crate::audio::FRAME;
use crate::test_support::{clip, FLEURS_ES, QUILTER};

/// The echo of `reply`: its reflections at 16 kHz.
fn room(reply: &[f32]) -> Vec<f32> {
    let mut echo = vec![0.0; reply.len()];
    for (delay_ms, gain_db) in [(60, -6.0), (75, -14.0), (95, -20.0)] {
        let delay = delay_ms * 16;
        let gain = 10f32.powf(gain_db / 20.0);
        for (i, sample) in reply.iter().enumerate() {
            if let Some(slot) = echo.get_mut(i + delay) {
                *slot += sample * gain;
            }
        }
    }
    echo
}

/// What the canceller leaves of `mic` while `reply` plays.
fn cancel(canceller: &mut EchoCanceller, reply: &[f32], mic: &[f32]) -> Vec<f32> {
    let mut out = Vec::with_capacity(mic.len());
    for (render, capture) in reply
        .as_chunks::<FRAME>()
        .0
        .iter()
        .zip(mic.as_chunks::<FRAME>().0)
    {
        canceller.render(render);
        let mut frame = *capture;
        canceller.capture(&mut frame);
        out.extend_from_slice(&frame);
    }
    out
}

fn energy(samples: &[f32]) -> f64 {
    samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum()
}

fn db(ratio: f64) -> f64 {
    10.0 * ratio.log10()
}

/// The reply, twice in a row: the canceller has converged by the second time.
fn reply() -> Vec<f32> {
    let once = clip(QUILTER, 0.7);
    [once.clone(), once].concat()
}

#[test]
fn the_echo_of_the_reply_is_removed() {
    let reply = reply();
    let echo = room(&reply);
    let left = cancel(&mut EchoCanceller::with(true, false), &reply, &echo);
    let tail = left.len() - 4 * 16_000;
    let erle = db(energy(&echo[tail..left.len()]) / energy(&left[tail..]).max(1e-12));
    assert!(erle > 15.0, "{erle:.1} dB of echo removed");
}

#[test]
fn the_person_is_kept_while_the_reply_plays() {
    let reply = reply();
    let echo = room(&reply);
    let person = clip(FLEURS_ES, 0.5);
    let start = reply.len().saturating_sub(person.len()) / FRAME * FRAME;
    let mut mic = echo.clone();
    for (slot, sample) in mic[start..].iter_mut().zip(&person) {
        *slot += sample;
    }
    for cleanup in [false, true] {
        let both = cancel(&mut EchoCanceller::with(true, cleanup), &reply, &mic);
        let alone = cancel(&mut EchoCanceller::with(true, cleanup), &reply, &echo);
        let over = db(energy(&both[start..]) / energy(&alone[start..]).max(1e-12));
        assert!(
            over > 10.0,
            "the person {over:.1} dB above the echo left, cleanup={cleanup}"
        );
    }
}

#[test]
fn the_call_s_processing_leaves_finite_audio() {
    let reply = reply();
    let left = cancel(
        &mut EchoCanceller::new(Capture::Raw).unwrap(),
        &reply,
        &room(&reply),
    );
    assert_eq!(left.len(), reply.len() / FRAME * FRAME);
    assert!(left.iter().all(|s| s.is_finite()));
}

#[test]
fn changing_devices_discards_the_old_echo_and_gain_state() {
    let reply = reply();
    let echo = room(&reply);
    for cleanup in [false, true] {
        let mut canceller = EchoCanceller::with(true, cleanup);
        cancel(&mut canceller, &reply, &echo);
        canceller.reinitialize();
        let reset = cancel(&mut canceller, &reply, &echo);
        let fresh = cancel(&mut EchoCanceller::with(true, cleanup), &reply, &echo);
        assert_eq!(reset, fresh, "reset preserves cleanup={cleanup}");
    }
}

#[test]
fn a_voice_processed_capture_gets_the_high_pass_filter_alone() {
    let canceller = EchoCanceller::new(Capture::VoiceProcessed).unwrap();
    let config = canceller.0.config();
    assert!(config.echo_canceller.is_none());
    assert!(config.noise_suppression.is_none());
    assert!(config.gain_controller2.is_none());
    assert!(config.high_pass_filter.is_some());
    let raw = EchoCanceller::new(Capture::Raw).unwrap();
    let config = raw.0.config();
    assert!(config.echo_canceller.is_some());
    assert!(config.noise_suppression.is_some());
    assert!(config.gain_controller2.is_some());
    assert!(config.high_pass_filter.is_some());
}

#[test]
fn a_voice_processed_capture_is_not_cancelled_again() {
    // What the unit leaves (here, an echo it did not take out) reaches the detector as it is: the same reply heard
    // again is not cancelled a second time, and nothing raises it either.
    let reply = reply();
    let echo = room(&reply);
    let mut canceller = EchoCanceller::new(Capture::VoiceProcessed).unwrap();
    let left = cancel(&mut canceller, &reply, &echo);
    let tail = left.len() - 4 * 16_000;
    let kept = db(energy(&left[tail..]) / energy(&echo[tail..left.len()]).max(1e-12));
    assert!(
        kept.abs() < 1.0,
        "{kept:.1} dB from the voice-processed capture"
    );
}
