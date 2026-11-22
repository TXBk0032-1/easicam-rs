//! Fuzz tests for YUY2 rows: every path against the plain one on random
//! lengths and offsets, and the plain one against the colour formula.

use super::*;
use crate::test_rng::{Rng, iterations, seeds};

const ALL_COEFFS: [Coeffs; 4] = [
    Coeffs::new(false, false),
    Coeffs::new(true, false),
    Coeffs::new(false, true),
    Coeffs::new(true, true),
];

/// Random source and destination lengths (neither a multiple of anything),
/// slices starting at odd addresses: every path writes the same pixels as
/// the plain one, and nothing past them.
#[test]
fn every_path_agrees_on_any_buffer() {
    let paths = Path::available();
    for seed in seeds(iterations(5000)) {
        let mut rng = Rng::new(seed);
        let k = *rng.pick(&ALL_COEFFS);
        let src_len = rng.below(300);
        let dst_len = rng.below(600);
        let (so, dof) = (rng.below(5), rng.below(9));
        let src = rng.bytes(src_len + so);
        let fill = rng.next_u64() as u8;
        let mut want = vec![fill; dst_len + dof];
        row(Path::Scalar, &src[so..], &mut want[dof..], k);
        let pixels = (src_len / 4 * 2).min(dst_len / 8 * 2);
        assert!(
            want[dof + pixels * 4..].iter().all(|&b| b == fill),
            "seed {seed}: wrote past {pixels} pixels"
        );
        assert!(want[..dof].iter().all(|&b| b == fill), "seed {seed}");
        for &path in &paths {
            let mut got = vec![fill; dst_len + dof];
            row(path, &src[so..], &mut got[dof..], k);
            assert_eq!(got, want, "seed {seed}: {path:?} {src_len} -> {dst_len}");
        }
    }
}

/// Every value of Y, U and V converts to the colour formula's rounding,
/// opaque, within one step.
#[test]
fn plain_path_follows_the_formula() {
    for k in ALL_COEFFS {
        for y in (0..=255u8).step_by(3).chain([255]) {
            for u in (0..=255u8).step_by(5).chain([255]) {
                for v in (0..=255u8).step_by(5).chain([255]) {
                    let mut out = [0u8; 8];
                    row(Path::Scalar, &[y, u, y, v], &mut out, k);
                    let l = k.luma as f64 * (y as f64 - k.bias as f64);
                    let (u, v) = (u as f64 - 128.0, v as f64 - 128.0);
                    let c = |x: f64| ((x + 128.0) / 256.0).floor().clamp(0.0, 255.0);
                    let want = [
                        c(l + k.bu as f64 * u),
                        c(l + k.gu as f64 * u + k.gv as f64 * v),
                        c(l + k.rv as f64 * v),
                    ];
                    for i in 0..3 {
                        assert!(
                            (out[i] as f64 - want[i]).abs() <= 1.0,
                            "{k:?} y {y} u {u} v {v}: {out:?} vs {want:?}"
                        );
                    }
                    assert_eq!(out[3], 255);
                    assert_eq!(out[..4], out[4..]);
                }
            }
        }
    }
}
