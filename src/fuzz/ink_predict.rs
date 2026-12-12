//! Fuzz tests for pen tip prediction: random, jittery, out-of-order and
//! broken sample streams.

use super::*;
use crate::test_rng::{Rng, iterations, seeds};

/// Whatever the samples, a guess is finite, within `max_px` of the last
/// sample, never made before the filter is stable, and never panics.
#[test]
fn guesses_stay_near_the_last_sample() {
    for seed in seeds(iterations(20000)) {
        let mut rng = Rng::new(seed);
        let mut p = Predictor::default();
        let mut t = rng.f32_in(-1e6, 1e6) as f64;
        let (mut x, mut y) = (rng.f32_in(-2000.0, 4000.0), rng.f32_in(-2000.0, 4000.0));
        let max = *rng.pick(&[0.0, 5.0, 40.0, 1e6]);
        let ahead = *rng.pick(&[0.0, 8.0, 16.7, 50.0, 1000.0]);
        let slowest = *rng.pick(&[0.0, 0.05, 10.0]);
        for step in 0..60 {
            t += match rng.below(10) {
                0 => 0.0,
                1 => -rng.f32_in(0.0, 30.0) as f64,
                2 => rng.f32_in(20.0, 1e4) as f64,
                3 => 1e-9,
                _ => rng.f32_in(1.0, 12.0) as f64,
            };
            match rng.below(6) {
                0 => {}
                1 => {
                    x += rng.f32_in(-500.0, 500.0);
                    y += rng.f32_in(-500.0, 500.0);
                }
                _ => {
                    x += rng.f32_in(-8.0, 8.0);
                    y += rng.f32_in(-8.0, 8.0);
                }
            }
            if rng.chance(0.02) {
                p.reset();
            }
            p.push(t, x, y);
            if let Some((gx, gy)) = p.tip(PredictionSettings::default(), 1.0) {
                let (_, lx, ly) = p.last.unwrap();
                assert!(
                    (gx - lx).hypot(gy - ly) <= 18.001,
                    "seed {seed} step {step}"
                );
            }
            if let Some((gx, gy)) = p.predict(ahead, max, slowest) {
                let (_, lx, ly) = p.last.unwrap();
                assert!(gx.is_finite() && gy.is_finite(), "seed {seed} step {step}");
                let off = (gx - lx).hypot(gy - ly);
                assert!(
                    off <= max * 1.0001 + 1e-3,
                    "seed {seed} step {step}: {off} past the limit {max}"
                );
                assert!(p.samples >= STABLE, "seed {seed} step {step}");
                assert!(off >= SHORTEST * 0.999, "seed {seed} step {step}: {off}");
            }
            assert!(p.recent.len() <= 61, "seed {seed}: {} kept", p.recent.len());
        }
    }
}

/// NaN, infinite and huge samples and times are taken without a panic and
/// give no guess that is not a number.
#[test]
fn broken_samples_give_no_broken_guess() {
    let odd = [
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::MAX,
        -f32::MAX,
    ];
    let odd_t = [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, f64::MAX, 1e300];
    for seed in seeds(iterations(5000)) {
        let mut rng = Rng::new(seed);
        let mut p = Predictor::default();
        let mut t = 0.0;
        for _ in 0..40 {
            t += rng.f32_in(1.0, 10.0) as f64;
            let tt = if rng.chance(0.1) {
                *rng.pick(&odd_t)
            } else {
                t
            };
            let x = if rng.chance(0.1) {
                *rng.pick(&odd)
            } else {
                rng.f32_in(0.0, 100.0)
            };
            let y = if rng.chance(0.1) {
                *rng.pick(&odd)
            } else {
                rng.f32_in(0.0, 100.0)
            };
            p.push(tt, x, y);
            if let Some((gx, gy)) = p.tip(PredictionSettings::default(), 1.0) {
                assert!(gx.is_finite() && gy.is_finite(), "seed {seed}");
            }
            if let Some((gx, gy)) = p.predict(16.0, 40.0, 0.0) {
                assert!(!gx.is_nan() && !gy.is_nan(), "seed {seed}");
            }
        }
    }
}
