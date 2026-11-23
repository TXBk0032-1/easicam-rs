//! Made-up presenter pictures for the tests: a sheet of paper lying on a
//! desk, seen at a slant, with uneven light and sensor noise. No camera and
//! no file is involved.

use super::Pixels;
use super::warp::Homography;
use crate::test_rng::Rng;

/// What is printed on the sheet.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Content {
    /// Rows of dark words on white.
    Text,
    /// Four coloured quarters, clockwise from the top-left, inside a white
    /// margin of a tenth.
    Quarters,
}

impl Content {
    /// The colours of [`Content::Quarters`], as BGR.
    pub(super) const QUARTERS: [[u8; 3]; 4] =
        [[40, 40, 210], [60, 190, 60], [210, 90, 40], [40, 200, 220]];
    /// The paper and the ink of [`Content::Text`], as BGR.
    pub(super) const PAPER: [u8; 3] = [236, 238, 240];
    pub(super) const INK: [u8; 3] = [45, 40, 40];

    /// The colour at `(u, v)` of the sheet, both in `0..1`.
    fn at(self, u: f32, v: f32) -> [u8; 3] {
        match self {
            Content::Text => {
                if Self::is_ink(u, v) {
                    Self::INK
                } else {
                    Self::PAPER
                }
            }
            Content::Quarters => {
                if !(0.1..0.9).contains(&u) || !(0.1..0.9).contains(&v) {
                    return Self::PAPER;
                }
                let i = match (u >= 0.5, v >= 0.5) {
                    (false, false) => 0,
                    (true, false) => 1,
                    (true, true) => 2,
                    (false, true) => 3,
                };
                Self::QUARTERS[i]
            }
        }
    }

    /// Whether `(u, v)` is on a word: rows 6 % apart, words 4 % of the width
    /// with a gap after every fourth, inside 10 % margins.
    pub(super) fn is_ink(u: f32, v: f32) -> bool {
        if !(0.1..0.9).contains(&u) || !(0.12..0.88).contains(&v) {
            return false;
        }
        let row = (v - 0.12) / 0.06;
        let word = (u - 0.1) / 0.04;
        row.fract() < 0.35 && (word as u32) % 4 != 3
    }
}

/// A sheet lying in the picture.
#[derive(Clone, Copy, Debug)]
pub(super) struct Sheet {
    /// Top-left, top-right, bottom-right, bottom-left, in picture pixels.
    pub corners: [(f32, f32); 4],
    pub content: Content,
    /// How bright the light is on the picture's left edge, the right edge
    /// being 1: a lamp to one side.
    pub light: f32,
}

impl Sheet {
    pub(super) fn upright(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self {
            corners: [(x, y), (x + w, y), (x + w, y + h), (x, y + h)],
            content: Content::Text,
            light: 1.0,
        }
    }
}

/// An empty desk: dark, faintly mottled, noisy.
pub(super) fn desk(w: u32, h: u32, seed: u64) -> Pixels {
    render(w, h, None, seed)
}

/// `sheet` on a desk.
pub(super) fn picture(w: u32, h: u32, sheet: &Sheet, seed: u64) -> Pixels {
    render(w, h, Some(sheet), seed)
}

fn render(w: u32, h: u32, sheet: Option<&Sheet>, seed: u64) -> Pixels {
    let mut rng = Rng::new(seed);
    let unit = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
    let to_sheet = sheet.and_then(|s| {
        Homography::between(s.corners.map(|(x, y)| (x as f64, y as f64)), unit).map(|map| (map, s))
    });
    let mut data = vec![0u8; w as usize * h as usize * 4];
    for y in 0..h as usize {
        for x in 0..w as usize {
            // Four samples a pixel, so that the sheet's edges are smooth.
            let mut sum = [0.0f32; 3];
            for (dx, dy) in [(0.25, 0.25), (0.75, 0.25), (0.25, 0.75), (0.75, 0.75)] {
                let (px, py) = (x as f32 + dx, y as f32 + dy);
                let colour = match &to_sheet {
                    Some((map, s)) => {
                        let (u, v) = map.apply(px as f64, py as f64);
                        if (0.0..1.0).contains(&u) && (0.0..1.0).contains(&v) {
                            let lit = s.light + (1.0 - s.light) * px / w as f32;
                            s.content.at(u as f32, v as f32).map(|c| c as f32 * lit)
                        } else {
                            desk_at(px, py)
                        }
                    }
                    None => desk_at(px, py),
                };
                for c in 0..3 {
                    sum[c] += colour[c] * 0.25;
                }
            }
            let i = (y * w as usize + x) * 4;
            for c in 0..3 {
                let noise = rng.f32_in(-6.0, 6.0);
                data[i + c] = (sum[c] + noise).round().clamp(0.0, 255.0) as u8;
            }
            data[i + 3] = 255;
        }
    }
    Pixels {
        data,
        width: w,
        height: h,
    }
}

fn desk_at(x: f32, y: f32) -> [f32; 3] {
    let shade = 70.0 + 14.0 * (x * 0.011).sin() * (y * 0.017).cos();
    [shade * 0.9, shade, shade * 1.1]
}
