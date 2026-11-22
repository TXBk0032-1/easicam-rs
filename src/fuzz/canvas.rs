//! Fuzz tests for the ink geometry: smoothing and outlines over random,
//! repeated, huge and broken points.

use super::*;
use crate::test_rng::{Rng, iterations, seeds};

fn coordinate(rng: &mut Rng) -> f32 {
    match rng.below(12) {
        0 => 0.0,
        1 => rng.f32_in(-1e-4, 1e-4),
        2 => rng.f32_in(-1e7, 1e7),
        _ => rng.below(40) as f32 * 0.5 + rng.f32_in(-0.01, 0.01),
    }
}

fn points(rng: &mut Rng) -> Vec<(f32, f32, f32)> {
    let mut out: Vec<(f32, f32, f32)> = vec![];
    for _ in 0..rng.below(30) {
        let p = match (rng.below(6), out.last()) {
            // Repeat, or move back the way it came.
            (0, Some(&q)) => q,
            (1, Some(&(x, y, r))) => (x - 1e-4, y, r),
            _ => (coordinate(rng), coordinate(rng), rng.f32_in(-1.0, 30.0)),
        };
        out.push(p);
    }
    out
}

fn bounds(pts: &[(f32, f32, f32)]) -> (f32, f32, f32, f32, f32) {
    pts.iter().fold(
        (f32::MAX, f32::MAX, f32::MIN, f32::MIN, 0.1f32),
        |(x0, y0, x1, y1, r), &(x, y, w)| (x0.min(x), y0.min(y), x1.max(x), y1.max(y), r.max(w)),
    )
}

/// Smoothing keeps both ends of a stroke, adds a bounded number of points,
/// stays near the samples' hull and gives finite points for finite input.
#[test]
fn smoothing_is_bounded_and_keeps_the_ends() {
    for seed in seeds(iterations(20000)) {
        let mut rng = Rng::new(seed);
        let pts = points(&mut rng);
        let tolerance = *rng.pick(&[0.0, 0.01, 0.25, 1.0, 50.0, -3.0]);
        let out = smooth_with(&pts, tolerance);
        let at = || format!("seed {seed} tol {tolerance}: {pts:?} -> {out:?}");
        assert_eq!(out.is_empty(), pts.is_empty(), "{}", at());
        if let (Some(a), Some(b)) = (pts.first(), pts.last()) {
            assert_eq!(out.first(), Some(a), "{}", at());
            assert_eq!(out.last(), Some(b), "{}", at());
        }
        assert!(out.len() <= 32 * pts.len().max(1), "{}", at());
        assert!(
            out.iter().all(|p| p.0.is_finite() && p.1.is_finite()),
            "{}",
            at()
        );
        if !pts.is_empty() {
            // Catmull-Rom overshoots its hull by at most an eighth of a span
            // or so; allow a quarter of the box.
            let (x0, y0, x1, y1, _) = bounds(&pts);
            let slack = ((x1 - x0).max(y1 - y0)) * 0.25 + 1e-3;
            assert!(
                out.iter().all(|p| p.0 >= x0 - slack
                    && p.0 <= x1 + slack
                    && p.1 >= y0 - slack
                    && p.1 <= y1 + slack),
                "{}",
                at()
            );
        }
    }
}

/// The outline of any stroke is a set of closed contours of finite points
/// around its samples, no further out than its widest radius allows.
#[test]
fn outlines_stay_around_the_stroke() {
    for seed in seeds(iterations(20000)) {
        let mut rng = Rng::new(seed);
        let pts = points(&mut rng);
        let tolerance = *rng.pick(&[0.0, 0.05, 0.3, 4.0]);
        let out = stroke_outline(&pts, tolerance);
        let at = || format!("seed {seed} tol {tolerance}: {pts:?}");
        assert_eq!(out.is_empty(), pts.is_empty(), "{}", at());
        let pieces = pts.len().max(1);
        assert!(out.len() <= pieces, "{}: {} contours", at(), out.len());
        let (x0, y0, x1, y1, r) = bounds(&pts);
        // Bends lengthen the offset by up to 1/0.8.
        let reach = r.max(0.1) * 1.25 + 1e-2 * (x1 - x0).abs().max((y1 - y0).abs()).max(1.0);
        for contour in &out {
            assert!(contour.len() >= 3, "{}: contour of {}", at(), contour.len());
            for &(x, y) in contour {
                assert!(x.is_finite() && y.is_finite(), "{}: {x} {y}", at());
                assert!(
                    x >= x0 - reach && x <= x1 + reach && y >= y0 - reach && y <= y1 + reach,
                    "{}: ({x}, {y}) outside the box widened by {reach}",
                    at()
                );
            }
        }
    }
}

/// NaN and infinite points (a broken transform, a damaged file) neither
/// panic nor hang.
#[test]
fn broken_points_do_not_panic() {
    let odd = [
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::MAX,
        f32::MIN,
        -0.0,
    ];
    for seed in seeds(iterations(5000)) {
        let mut rng = Rng::new(seed);
        let mut pts = points(&mut rng);
        for _ in 0..=rng.below(3) {
            if pts.is_empty() {
                break;
            }
            let i = rng.below(pts.len());
            match rng.below(3) {
                0 => pts[i].0 = *rng.pick(&odd),
                1 => pts[i].1 = *rng.pick(&odd),
                _ => pts[i].2 = *rng.pick(&odd),
            }
        }
        let tolerance = *rng.pick(&[0.25, f32::NAN, f32::INFINITY]);
        let smoothed = smooth_with(&pts, tolerance);
        assert!(smoothed.len() <= 32 * pts.len().max(1), "seed {seed}");
        let _ = stroke_outline(&pts, tolerance);
        let flat: Vec<(f32, f32)> = pts.iter().map(|p| (p.0, p.1)).collect();
        let _ = smooth(&flat, tolerance);
    }
}

/// Compositing over an opaque colour gives an opaque colour between the two.
#[test]
fn over_stays_between_the_colours() {
    for seed in seeds(iterations(20000)) {
        let mut rng = Rng::new(seed);
        let (f, b) = (
            Color(rng.next_u64() as u32),
            Color(rng.next_u64() as u32 | 0xFF00_0000),
        );
        let c = f.over(b);
        assert_eq!(c.a(), 255);
        for (cf, cb, cc) in [
            (f.r(), b.r(), c.r()),
            (f.g(), b.g(), c.g()),
            (f.b(), b.b(), c.b()),
        ] {
            assert!(
                cc >= cf.min(cb) && cc <= cf.max(cb),
                "seed {seed}: {f:?} over {b:?}"
            );
        }
        if f.a() == 255 {
            assert_eq!(c.0, f.0);
        }
        if f.a() == 0 {
            assert_eq!(c.0, b.0);
        }
    }
}
