//! 自动扫描 (4419 `ImageEnhance`): find a sheet of paper in the presenter's
//! picture, straighten it into an upright rectangle and clean it up.
//!
//! 4419 finds the sheet with a DexiNed edge network and line fitting in
//! `libda_cropper.dll`, and warps and enhances it in `libHexinPaper.dll`
//! (docs/reference/4419-behavior.md §9). This is a pure Rust equivalent:
//! [`detect`] finds the corners, [`rectify`] warps the sheet upright and
//! [`enhance`] cleans it up for the chosen [`Kind`]. [`flow`] is the scan's
//! state machine with the original's timings and [`worker`] runs the image
//! work off the window's thread.
//!
//! Everything works on packed BGRA pictures ([`Pixels`]) in the camera's own
//! orientation, as 4419 detects on `CurrentSnap` before rotation or mirroring.

pub mod desk;
mod detect;
mod enhance;
pub mod flow;
mod warp;
pub mod worker;

#[cfg(test)]
mod synth;

pub use crate::storage::Pixels;
pub use detect::detect;
pub use enhance::enhance;
pub use warp::{output_size, rectify};

/// 扫描工作区和输出都限制为 6400 万像素。
const MAX_PIXELS: u64 = 64_000_000;

fn packed_bgra(picture: &Pixels) -> Option<&[u8]> {
    let count = u64::from(picture.width) * u64::from(picture.height);
    if count == 0 || count > MAX_PIXELS {
        return None;
    }
    let bytes = usize::try_from(count * 4).ok()?;
    picture.data.get(..bytes)
}

/// The scan modes of 4419's EnhanceModesDialog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// 彩色模式 (`EnhanceImageType.ColorPhoto`): keeps the colours.
    Color,
    /// 文本模式 (`EnhanceImageType.PrintPaper`): white paper, dark text.
    Text,
}

/// The corners of a sheet in picture pixels, where pixel `(0, 0)` covers
/// `[0, 1) x [0, 1)`: top-left, top-right, bottom-right, bottom-left, the
/// order 4419's key points use.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Quad(pub [(f32, f32); 4]);

impl Quad {
    /// The rectangle 4419 shows before anything is found: the picture inset
    /// by 15 % on every side (`ImageDiscernViewModel.EnterImageEnhance`).
    pub fn inset(width: f32, height: f32) -> Self {
        let (l, t) = (width * 0.15, height * 0.15);
        let (r, b) = (width * 0.85, height * 0.85);
        Self([(l, t), (r, t), (r, b), (l, b)])
    }

    /// The point 4419 tracks to tell whether the sheet has moved: the centre
    /// of `Rect(p[0], p[3])`, the middle of the left side.
    pub fn anchor(&self) -> (f32, f32) {
        let [a, _, _, d] = self.0;
        ((a.0 + d.0) * 0.5, (a.1 + d.1) * 0.5)
    }

    /// Whether the sheet stayed put since `previous`: its anchor moved by no
    /// more than `tolerance` pixels (`EnhanceWorker`, `DetectTolerance`).
    pub fn still_since(&self, previous: &Quad, tolerance: f32) -> bool {
        let (a, b) = (self.anchor(), previous.anchor());
        (a.0 - b.0).hypot(a.1 - b.1) <= tolerance
    }

    /// Area enclosed, by the shoelace formula.
    pub fn area(&self) -> f32 {
        let p = &self.0;
        let twice: f32 = (0..4)
            .map(|i| {
                let (a, b) = (p[i], p[(i + 1) % 4]);
                a.0 * b.1 - b.0 * a.1
            })
            .sum();
        twice.abs() * 0.5
    }

    /// Whether the corners go round a convex shape, every corner turning the
    /// same way by more than a sliver.
    pub fn is_convex(&self) -> bool {
        let p = &self.0;
        let turns: [f32; 4] = std::array::from_fn(|i| {
            let (a, b, c) = (p[(i + 3) % 4], p[i], p[(i + 1) % 4]);
            let (u, v) = ((b.0 - a.0, b.1 - a.1), (c.0 - b.0, c.1 - b.1));
            let cross = u.0 * v.1 - u.1 * v.0;
            let len = u.0.hypot(u.1) * v.0.hypot(v.1);
            if len > 0.0 { cross / len } else { 0.0 }
        });
        turns.iter().all(|&t| t > 0.01) || turns.iter().all(|&t| t < -0.01)
    }

    /// The same corners in the order [`Quad`] promises: clockwise on screen
    /// (y grows downwards), starting with the one nearest the top-left.
    pub fn ordered(mut self) -> Self {
        let cx = self.0.iter().map(|p| p.0).sum::<f32>() / 4.0;
        let cy = self.0.iter().map(|p| p.1).sum::<f32>() / 4.0;
        self.0.sort_by(|a, b| {
            (a.1 - cy)
                .atan2(a.0 - cx)
                .total_cmp(&(b.1 - cy).atan2(b.0 - cx))
        });
        let first = (0..4)
            .min_by(|&i, &j| {
                let (a, b) = (self.0[i], self.0[j]);
                (a.0 + a.1).total_cmp(&(b.0 + b.1))
            })
            .unwrap_or(0);
        self.0.rotate_left(first);
        self
    }
}

/// Find the sheet in `picture`, straighten it and clean it up as `kind`
/// asks: what 4419 does with a still snapshot. `None` when there is no sheet.
pub fn scan(picture: &Pixels, kind: Kind) -> Option<(Quad, Pixels)> {
    let quad = detect(picture)?;
    let flat = rectify(picture, &quad)?;
    Some((quad, enhance(&flat, kind)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_packed_sizes_do_not_reach_the_image_algorithms() {
        for (width, height) in [(u32::MAX, u32::MAX), (800, 600)] {
            let pixels = Pixels {
                width,
                height,
                data: vec![0; 4],
            };
            assert!(detect(&pixels).is_none());
            assert!(rectify(&pixels, &Quad::inset(100.0, 100.0)).is_none());
            assert_eq!(enhance(&pixels, Kind::Text), pixels);
        }
    }

    #[test]
    fn the_anchor_is_the_middle_of_the_left_side() {
        let q = Quad([(10.0, 20.0), (90.0, 20.0), (90.0, 120.0), (10.0, 120.0)]);
        assert_eq!(q.anchor(), (10.0, 70.0));
    }

    #[test]
    fn a_sheet_is_still_within_80_pixels_of_where_it_was() {
        let q = Quad([(10.0, 20.0), (90.0, 20.0), (90.0, 120.0), (10.0, 120.0)]);
        let shift = |dx: f32, dy: f32| Quad(q.0.map(|(x, y)| (x + dx, y + dy)));
        assert!(
            shift(48.0, 64.0).still_since(&q, 80.0),
            "exactly 80 px away"
        );
        assert!(!shift(48.0, 64.5).still_since(&q, 80.0));
        // Only the left side counts, as in 4419: the right side moving is still.
        let mut wider = q;
        wider.0[1].0 += 300.0;
        wider.0[2].0 += 300.0;
        assert!(wider.still_since(&q, 80.0));
    }

    #[test]
    fn the_inset_rectangle_leaves_15_percent_on_every_side() {
        let q = Quad::inset(1000.0, 600.0);
        assert_eq!(
            q.0,
            [(150.0, 90.0), (850.0, 90.0), (850.0, 510.0), (150.0, 510.0)]
        );
        assert_eq!(q.area(), 700.0 * 420.0);
    }

    #[test]
    fn corners_are_put_in_clockwise_order_from_the_top_left() {
        let tl = (100.0, 80.0);
        let tr = (400.0, 60.0);
        let br = (420.0, 300.0);
        let bl = (90.0, 310.0);
        for shuffled in [[br, tl, bl, tr], [bl, br, tr, tl], [tr, bl, tl, br]] {
            assert_eq!(Quad(shuffled).ordered().0, [tl, tr, br, bl]);
        }
        // Turned by 30 degrees the top-left corner is still the one nearest
        // the picture's top-left.
        let turned = Quad([
            (300.0, 100.0),
            (500.0, 446.0),
            (240.0, 596.0),
            (40.0, 250.0),
        ]);
        assert_eq!(
            turned.ordered().0,
            [
                (40.0, 250.0),
                (300.0, 100.0),
                (500.0, 446.0),
                (240.0, 596.0)
            ]
        );
    }

    #[test]
    fn only_convex_corners_make_a_sheet() {
        assert!(Quad::inset(100.0, 80.0).is_convex());
        let bow_tie = Quad([(0.0, 0.0), (10.0, 10.0), (10.0, 0.0), (0.0, 10.0)]);
        assert!(!bow_tie.is_convex());
        let dent = Quad([(0.0, 0.0), (10.0, 0.0), (3.0, 3.0), (0.0, 10.0)]);
        assert!(!dent.is_convex());
        let flat = Quad([(0.0, 0.0), (5.0, 5.0), (10.0, 10.0), (0.0, 10.0)]);
        assert!(!flat.is_convex());
    }

    #[test]
    fn a_scan_finds_straightens_and_cleans_the_sheet() {
        let sheet = synth::Sheet {
            corners: [
                (150.0, 90.0),
                (620.0, 120.0),
                (650.0, 520.0),
                (120.0, 500.0),
            ],
            content: synth::Content::Text,
            light: 0.7,
        };
        let picture = synth::picture(800, 600, &sheet, 21);
        let (quad, out) = scan(&picture, Kind::Text).expect("a sheet");
        assert_eq!((out.width, out.height), output_size(&quad));
        assert!(scan(&synth::desk(800, 600, 22), Kind::Color).is_none());
    }
}
