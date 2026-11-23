//! Straightening the sheet: the projective map from an upright rectangle to
//! the sheet's corners, sampled bilinearly (what 4419's Hexin enhancement
//! does before cleaning the sheet up).

use super::{Pixels, Quad};

/// The largest straightened picture made, in pixels.
const MAX_PIXELS: u64 = 64_000_000;

/// A plane projective map, row-major with the last entry 1.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Homography([f64; 9]);

impl Homography {
    /// The map taking each of `from` to the matching point of `to`; none when
    /// three of either lie on one line.
    pub(crate) fn between(from: [(f64, f64); 4], to: [(f64, f64); 4]) -> Option<Self> {
        let mut a = [[0f64; 9]; 8];
        for i in 0..4 {
            let ((x, y), (u, v)) = (from[i], to[i]);
            a[2 * i] = [x, y, 1.0, 0.0, 0.0, 0.0, -u * x, -u * y, u];
            a[2 * i + 1] = [0.0, 0.0, 0.0, x, y, 1.0, -v * x, -v * y, v];
        }
        for col in 0..8 {
            let pivot = (col..8).max_by(|&i, &j| a[i][col].abs().total_cmp(&a[j][col].abs()))?;
            if a[pivot][col].abs() < 1e-9 {
                return None;
            }
            a.swap(col, pivot);
            let p = a[col];
            for (r, row) in a.iter_mut().enumerate() {
                let f = row[col] / p[col];
                if r != col && f != 0.0 {
                    for c in col..9 {
                        row[c] -= f * p[c];
                    }
                }
            }
        }
        let mut m = [1.0; 9];
        for i in 0..8 {
            m[i] = a[i][8] / a[i][i];
        }
        m.iter().all(|v| v.is_finite()).then_some(Self(m))
    }

    /// The map taking the corners of the `w` by `h` rectangle at the origin,
    /// clockwise from the top-left, to the corners of `quad`.
    pub(crate) fn rect_to_quad(w: f64, h: f64, quad: &Quad) -> Option<Self> {
        let rect = [(0.0, 0.0), (w, 0.0), (w, h), (0.0, h)];
        Self::between(rect, quad.0.map(|(x, y)| (x as f64, y as f64)))
    }

    pub(crate) fn apply(&self, x: f64, y: f64) -> (f64, f64) {
        let m = &self.0;
        let w = m[6] * x + m[7] * y + m[8];
        (
            (m[0] * x + m[1] * y + m[2]) / w,
            (m[3] * x + m[4] * y + m[5]) / w,
        )
    }
}

/// The size of the straightened sheet: the longer of each pair of opposite
/// sides.
pub fn output_size(quad: &Quad) -> (u32, u32) {
    let d = |a: (f32, f32), b: (f32, f32)| (a.0 - b.0).hypot(a.1 - b.1);
    let [tl, tr, br, bl] = quad.0;
    let w = d(tl, tr).max(d(bl, br)).round().clamp(1.0, u32::MAX as f32);
    let h = d(tl, bl).max(d(tr, br)).round().clamp(1.0, u32::MAX as f32);
    (w as u32, h as u32)
}

/// The sheet `quad` of `picture` as an upright rectangle of [`output_size`];
/// none when the corners do not make a sheet or the picture is too small.
pub fn rectify(picture: &Pixels, quad: &Quad) -> Option<Pixels> {
    let (sw, sh) = (picture.width as usize, picture.height as usize);
    if sw == 0 || sh == 0 || picture.data.len() < sw * sh * 4 {
        return None;
    }
    let (w, h) = output_size(quad);
    if !quad.is_convex() || w < 2 || h < 2 || w as u64 * h as u64 > MAX_PIXELS {
        return None;
    }
    let map = Homography::rect_to_quad(w as f64, h as f64, quad)?;
    let mut data = vec![0u8; w as usize * h as usize * 4];
    for (v, row) in data.chunks_exact_mut(w as usize * 4).enumerate() {
        for (u, out) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let (x, y) = map.apply(u as f64 + 0.5, v as f64 + 0.5);
            sample(picture, x as f32, y as f32, out);
        }
    }
    Some(Pixels {
        data,
        width: w,
        height: h,
    })
}

/// The colour at `(x, y)` of `picture`, whose pixel `(0, 0)` covers
/// `[0, 1) x [0, 1)`, interpolated between the nearest four pixels; the edge
/// pixels continue outside.
fn sample(picture: &Pixels, x: f32, y: f32, out: &mut [u8]) {
    let (w, h) = (picture.width as usize, picture.height as usize);
    let fx = (x - 0.5).clamp(0.0, (w - 1) as f32);
    let fy = (y - 0.5).clamp(0.0, (h - 1) as f32);
    let (x0, y0) = (fx as usize, fy as usize);
    let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
    let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
    let p = |x: usize, y: usize, c: usize| picture.data[(y * w + x) * 4 + c] as f32;
    for (c, o) in out.iter_mut().enumerate().take(3) {
        let top = p(x0, y0, c) * (1.0 - tx) + p(x1, y0, c) * tx;
        let bottom = p(x0, y1, c) * (1.0 - tx) + p(x1, y1, c) * tx;
        *o = (top * (1.0 - ty) + bottom * ty).round() as u8;
    }
    out[3] = 255;
}

#[cfg(test)]
mod tests {
    use super::super::synth::{self, Content, Sheet};
    use super::*;

    #[test]
    fn the_map_takes_each_corner_where_it_belongs() {
        let quad = Quad([(100.0, 80.0), (400.0, 60.0), (420.0, 300.0), (90.0, 310.0)]);
        let map = Homography::rect_to_quad(300.0, 200.0, &quad).unwrap();
        for ((x, y), (u, v)) in [(0.0, 0.0), (300.0, 0.0), (300.0, 200.0), (0.0, 200.0)]
            .into_iter()
            .zip(quad.0)
        {
            let (a, b) = map.apply(x, y);
            assert!((a - u as f64).abs() < 1e-6 && (b - v as f64).abs() < 1e-6);
        }
        let line = [(0.0, 0.0), (1.0, 1.0), (2.0, 2.0), (0.0, 1.0)];
        assert!(Homography::between(line, line).is_none(), "three in a row");
    }

    #[test]
    fn the_output_takes_the_longer_of_opposite_sides() {
        let quad = Quad([(0.0, 0.0), (300.0, 0.0), (280.0, 410.0), (20.0, 400.0)]);
        let (w, h) = output_size(&quad);
        assert_eq!(w, 300);
        assert_eq!(h, ((280.0f32 - 300.0).hypot(410.0)).round() as u32);
    }

    #[test]
    fn an_upright_sheet_is_cut_out_as_it_is() {
        let picture = synth::picture(200, 150, &Sheet::upright(20.0, 30.0, 140.0, 100.0), 1);
        let quad = Quad([(20.0, 30.0), (160.0, 30.0), (160.0, 130.0), (20.0, 130.0)]);
        let flat = rectify(&picture, &quad).unwrap();
        assert_eq!((flat.width, flat.height), (140, 100));
        for (y, x) in [(0, 0), (50, 70), (99, 139), (10, 120)] {
            let a = &flat.data[(y * 140 + x) * 4..][..3];
            let b = &picture.data[((y + 30) * 200 + x + 20) * 4..][..3];
            assert_eq!(a, b, "at {x}, {y}");
        }
    }

    #[test]
    fn a_tilted_sheet_comes_out_upright() {
        // Four coloured quarters: each must land in its own quarter.
        let sheet = Sheet {
            corners: [(130.0, 70.0), (520.0, 110.0), (560.0, 420.0), (90.0, 400.0)],
            content: Content::Quarters,
            light: 1.0,
        };
        let picture = synth::picture(640, 480, &sheet, 2);
        let flat = rectify(&picture, &Quad(sheet.corners)).unwrap();
        let (w, h) = (flat.width as usize, flat.height as usize);
        for (qx, qy, colour) in [
            (0, 0, Content::QUARTERS[0]),
            (1, 0, Content::QUARTERS[1]),
            (1, 1, Content::QUARTERS[2]),
            (0, 1, Content::QUARTERS[3]),
        ] {
            for (fx, fy) in [(0.3, 0.3), (0.5, 0.7), (0.7, 0.4)] {
                let x = ((qx as f32 * 0.5 + fx * 0.5) * w as f32) as usize;
                let y = ((qy as f32 * 0.5 + fy * 0.5) * h as f32) as usize;
                let px = &flat.data[(y * w + x) * 4..][..3];
                for c in 0..3 {
                    assert!(
                        (px[c] as i32 - colour[c] as i32).abs() <= 24,
                        "quarter {qx},{qy} at {x},{y}: {px:?} not {colour:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn nothing_comes_from_a_degenerate_sheet() {
        let picture = synth::picture(64, 64, &Sheet::upright(8.0, 8.0, 40.0, 40.0), 3);
        let flat = Quad([(10.0, 10.0), (10.0, 10.0), (10.0, 10.0), (10.0, 10.0)]);
        assert!(rectify(&picture, &flat).is_none());
        let line = Quad([(0.0, 0.0), (20.0, 20.0), (40.0, 40.0), (0.0, 40.0)]);
        assert!(rectify(&picture, &line).is_none());
    }
}
