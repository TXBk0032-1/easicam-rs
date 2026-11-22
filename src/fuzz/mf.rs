//! Fuzz tests for the frame copy: random layouts the decoder could report
//! (offsets, pitches either way, sizes) against a plain bounds check.

use super::*;
use crate::test_rng::{Rng, iterations, seeds};

/// Whether every row of the frame lies inside `src` and the picture fits
/// `out`, worked out row by row in 128-bit arithmetic.
fn fits(src: usize, row0: usize, stride: i32, w: usize, h: usize, out: usize) -> bool {
    if w == 0 || !w.is_multiple_of(2) || h == 0 || (stride.unsigned_abs() as usize) < 2 * w {
        return false;
    }
    if (w as u128) * 4 * (h as u128) > out as u128 {
        return false;
    }
    let (row0, pitch) = (row0 as i128, stride as i128);
    // Only the first and last rows matter, rows move in one direction.
    [0, h as i128 - 1].iter().all(|&y| {
        let start = row0 + y * pitch;
        start >= 0 && start + 2 * w as i128 <= src as i128
    })
}

/// `convert_yuy2` copies exactly when every row is inside the buffer and
/// the picture fits, writes nothing when it refuses, and copies each row
/// from where the layout says.
#[test]
fn random_layouts_copy_only_when_every_row_fits() {
    for seed in seeds(iterations(20000)) {
        let mut rng = Rng::new(seed);
        let any_w = rng.below(40);
        let w = *rng.pick(&[0, 1, 2, 3, 4, 6, 10, 64, any_w]);
        let any_h = rng.below(20);
        let h = *rng.pick(&[0, 1, 2, 3, 7, any_h, usize::MAX]);
        let row = 2 * w;
        let stride_abs = row + *rng.pick(&[0, 0, 1, 2, 3, 16]);
        let stride = match rng.below(8) {
            0 => -(stride_abs as i32),
            1 => (row as i32) - 2,
            2 => *rng.pick(&[i32::MIN, i32::MAX, 0, -1]),
            _ => stride_abs as i32,
        };
        let need = stride_abs * h.min(64).saturating_sub(1) + row;
        let src_len = match rng.below(4) {
            0 => need.saturating_sub(rng.below(3)),
            1 => need + rng.below(32),
            2 => rng.below(need.max(1) * 2),
            _ => need,
        };
        let row0 = match rng.below(6) {
            0 => rng.below(src_len + 4),
            1 => usize::MAX - rng.below(3),
            2 if stride < 0 => src_len.saturating_sub(row + rng.below(3)),
            _ if stride < 0 => stride_abs * h.min(64).saturating_sub(1),
            _ => 0,
        };
        let out_len = match rng.below(4) {
            0 => (4 * w * h.min(64)).saturating_sub(rng.below(2)),
            1 => rng.below(4 * w * h.min(64) + 8),
            _ => 4 * w * h.min(64),
        };
        let src = rng.bytes(src_len);
        let mut out = vec![0xA5; out_len];
        let color = YuvColor {
            bt709: rng.chance(0.5),
            full_range: rng.chance(0.5),
        };
        let ok = convert_yuy2(&src, row0, stride, w, h, color, &mut out);
        let at =
            format!("seed {seed}: src {src_len} row0 {row0} stride {stride} {w}x{h} out {out_len}");
        assert_eq!(ok, fits(src_len, row0, stride, w, h, out_len), "{at}");
        if !ok {
            assert!(
                out.iter().all(|&b| b == 0xA5),
                "{at}: wrote before refusing"
            );
            continue;
        }
        let k = crate::yuy2::Coeffs::new(color.bt709, color.full_range);
        for y in 0..h {
            let start = (row0 as i64 + y as i64 * stride as i64) as usize;
            let mut want = vec![0u8; 4 * w];
            crate::yuy2::row(
                crate::yuy2::Path::Scalar,
                &src[start..start + row],
                &mut want,
                k,
            );
            assert_eq!(&out[y * 4 * w..(y + 1) * 4 * w], &want[..], "{at}: row {y}");
        }
        assert!(out[4 * w * h..].iter().all(|&b| b == 0xA5), "{at}");
    }
}
