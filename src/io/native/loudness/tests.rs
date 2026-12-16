use super::{Loudness, CEILING};

const RATE: u32 = 48_000;

/// `seconds` of a sine at `hz` with peaks of `amplitude`.
fn sine(amplitude: f32, hz: f32, seconds: f32) -> Vec<f32> {
    let count = (RATE as f32 * seconds) as usize;
    (0..count)
        .map(|i| amplitude * (std::f32::consts::TAU * hz * i as f32 / RATE as f32).sin())
        .collect()
}

fn peak(samples: &[f32]) -> f32 {
    samples
        .iter()
        .fold(0.0, |most, sample| most.max(sample.abs()))
}

#[test]
fn no_gain_leaves_the_samples_alone() {
    assert!(Loudness::new(0.0, RATE).is_none());
}

#[test]
fn quiet_speech_is_raised_by_the_whole_gain() {
    let mut loudness = Loudness::new(6.0, RATE).unwrap();
    let quiet = sine(0.1, 220.0, 0.5);
    let mut raised = quiet.clone();
    loudness.apply(&mut raised);
    let factor = 10f32.powf(6.0 / 20.0);
    for (before, after) in quiet.iter().zip(&raised) {
        assert!((after - before * factor).abs() < 1e-6);
    }
}

#[test]
fn nothing_goes_past_the_ceiling_however_loud() {
    for gain_db in [6.0, 12.0] {
        let mut loudness = Loudness::new(gain_db, RATE).unwrap();
        let mut loud = sine(1.0, 220.0, 0.5);
        loud.extend(sine(0.3, 3_000.0, 0.5));
        loud.extend([1.0, -1.0, 1.0, -1.0]);
        loudness.apply(&mut loud);
        assert!(
            peak(&loud) <= CEILING + 1e-6,
            "{gain_db} dB: {}",
            peak(&loud)
        );
        assert!(loud.iter().all(|sample| sample.is_finite()));
    }
}

#[test]
fn the_gain_comes_back_after_a_peak_and_a_reset_forgets_it() {
    let mut loudness = Loudness::new(6.0, RATE).unwrap();
    let mut burst = sine(1.0, 220.0, 0.1);
    loudness.apply(&mut burst);
    // Right after the burst quiet speech is still held down; half a second later it has its whole gain again.
    let factor = 10f32.powf(6.0 / 20.0);
    let mut right_after = sine(0.1, 220.0, 0.05);
    loudness.apply(&mut right_after);
    assert!(peak(&right_after) < 0.1 * factor * 0.9);
    let mut silence = vec![0.0; RATE as usize / 2];
    loudness.apply(&mut silence);
    let mut later = sine(0.1, 220.0, 0.05);
    loudness.apply(&mut later);
    assert!((peak(&later) - 0.1 * factor).abs() < 0.01);

    loudness.apply(&mut sine(1.0, 220.0, 0.1));
    loudness.reset();
    let mut after_reset = sine(0.1, 220.0, 0.05);
    loudness.apply(&mut after_reset);
    assert!((peak(&after_reset) - 0.1 * factor).abs() < 0.01);
}
