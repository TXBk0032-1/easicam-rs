//! Drawing interface for the UI layer.
//!
//! The toolbar and icons draw through [`Canvas`] only, so they compile and test on
//! any platform; the window implements it once for Direct2D and once for GDI.
//! Coordinates are physical pixels, origin top-left.

/// Axis-aligned rectangle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }

    /// Grow by `d` on every side (shrink if negative).
    pub fn inflate(&self, d: f32) -> Self {
        Self::new(self.x - d, self.y - d, self.w + 2.0 * d, self.h + 2.0 * d)
    }
}

/// Colour as 0xAARRGGBB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Color(pub u32);

impl Color {
    pub fn a(self) -> u8 {
        (self.0 >> 24) as u8
    }
    pub fn r(self) -> u8 {
        (self.0 >> 16) as u8
    }
    pub fn g(self) -> u8 {
        (self.0 >> 8) as u8
    }
    pub fn b(self) -> u8 {
        self.0 as u8
    }

    /// This colour composited over an opaque `back`, for targets without alpha.
    pub fn over(self, back: Color) -> Color {
        let a = self.a() as u32;
        let mix = |f: u8, b: u8| ((f as u32 * a + b as u32 * (255 - a)) / 255) as u32;
        Color(
            0xFF00_0000
                | mix(self.r(), back.r()) << 16
                | mix(self.g(), back.g()) << 8
                | mix(self.b(), back.b()),
        )
    }
}

pub trait Canvas {
    /// Closed vector contours, using even-odd fill so icon cutouts remain clear.
    fn fill_path(&mut self, contours: &[Vec<(f32, f32)>], color: Color);
    fn fill_round_rect(&mut self, r: Rect, radius: f32, color: Color);
    fn stroke_round_rect(&mut self, r: Rect, radius: f32, color: Color, width: f32);
    fn fill_ellipse(&mut self, cx: f32, cy: f32, rx: f32, ry: f32, color: Color);
    fn stroke_ellipse(&mut self, cx: f32, cy: f32, rx: f32, ry: f32, color: Color, width: f32);
    /// Open polyline with round caps and joins.
    fn polyline(&mut self, pts: &[(f32, f32)], color: Color, width: f32);
    /// One line of text centred in `r`. `size` is the font size in pixels.
    fn text(&mut self, s: &str, r: Rect, size: f32, color: Color);
    /// One line of text vertically centred in `r` with the given horizontal alignment.
    fn text_in(&mut self, s: &str, r: Rect, size: f32, color: Color, align: Align) {
        let _ = align;
        self.text(s, r, size, color);
    }
    /// One continuous open stroke with round caps and joins, drawn as a single
    /// shape so a translucent colour does not darken where segments meet.
    fn stroke_path(&mut self, pts: &[(f32, f32)], color: Color, width: f32) {
        self.polyline(pts, color, width);
    }
    /// Draw what follows at `opacity` (0..=1), composited as one layer, until the
    /// matching [`Self::pop_opacity`]. Targets without layers draw it opaque.
    fn push_opacity(&mut self, opacity: f32) {
        let _ = opacity;
    }
    fn pop_opacity(&mut self) {}
}

type Pt = (f32, f32);

/// The uniform Catmull-Rom span from `p1` (t = 0) to `p2` (t = 1).
fn catmull_rom(p0: Pt, p1: Pt, p2: Pt, p3: Pt, t: f32) -> Pt {
    let (t2, t3) = (t * t, t * t * t);
    let f = |a: f32, b: f32, c: f32, d: f32| {
        0.5 * (2.0 * b
            + (c - a) * t
            + (2.0 * a - 5.0 * b + 4.0 * c - d) * t2
            + (3.0 * b - a - 3.0 * c + d) * t3)
    };
    (f(p0.0, p1.0, p2.0, p3.0), f(p0.1, p1.1, p2.1, p3.1))
}

/// A smooth curve through `pts` (uniform Catmull-Rom) as a polyline that stays
/// within `tolerance` pixels of it. Ink samples arrive at the input rate, so a
/// fast stroke has long straight gaps that this rounds off like InkCanvas does.
/// Bends get as many points as they need and straight runs none, because the
/// renderer pays for every point with a round join; samples closer than the
/// tolerance to the one before are dropped for the same reason.
pub fn smooth(pts: &[Pt], tolerance: f32) -> Vec<Pt> {
    let tol = tolerance.max(0.01);
    let mut kept: Vec<Pt> = Vec::with_capacity(pts.len());
    for &p in pts {
        if kept
            .last()
            .is_none_or(|q| (p.0 - q.0).powi(2) + (p.1 - q.1).powi(2) >= tol * tol)
        {
            kept.push(p);
        }
    }
    // The stroke still ends at its last sample.
    if let (Some(&end), Some(&last)) = (pts.last(), kept.last())
        && last != end
    {
        if kept.len() > 1 {
            *kept.last_mut().expect("not empty") = end;
        } else {
            kept.push(end);
        }
    }
    if kept.len() < 3 {
        return kept;
    }
    let n = kept.len();
    // Past either end the curve continues straight on.
    let at = |i: isize| -> Pt {
        if i < 0 {
            (2.0 * kept[0].0 - kept[1].0, 2.0 * kept[0].1 - kept[1].1)
        } else if i as usize >= n {
            let (a, b) = (kept[n - 1], kept[n - 2]);
            (2.0 * a.0 - b.0, 2.0 * a.1 - b.1)
        } else {
            kept[i as usize]
        }
    };
    let bend = |a: Pt, b: Pt, c: Pt| (a.0 - 2.0 * b.0 + c.0).powi(2) + (a.1 - 2.0 * b.1 + c.1).powi(2);
    let mut out = Vec::with_capacity(n * 2);
    out.push(kept[0]);
    for i in 0..n - 1 {
        let (p0, p1, p2, p3) = (
            at(i as isize - 1),
            kept[i],
            kept[i + 1],
            at(i as isize + 2),
        );
        // The span as a cubic Bezier; by Wang's formula this many chords stay
        // within the tolerance of it.
        let b1 = (p1.0 + (p2.0 - p0.0) / 6.0, p1.1 + (p2.1 - p0.1) / 6.0);
        let b2 = (p2.0 - (p3.0 - p1.0) / 6.0, p2.1 - (p3.1 - p1.1) / 6.0);
        let m = bend(p1, b1, b2).max(bend(b1, b2, p2)).sqrt();
        let chords = ((0.75 * m / tol).sqrt().ceil() as usize).clamp(1, 32);
        for k in 1..chords {
            out.push(catmull_rom(p0, p1, p2, p3, k as f32 / chords as f32));
        }
        out.push(p2);
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

/// Canvas that records calls, for tests.
#[cfg(test)]
#[derive(Default)]
pub struct Recorder {
    pub ops: Vec<String>,
    /// Every point drawn, to check that shapes stay inside their box.
    pub points: Vec<(f32, f32)>,
}

#[cfg(test)]
impl Canvas for Recorder {
    fn fill_path(&mut self, contours: &[Vec<(f32, f32)>], color: Color) {
        self.ops
            .push(format!("fill_path {} {:08x}", contours.len(), color.0));
        self.points.extend(contours.iter().flatten().copied());
    }
    fn fill_round_rect(&mut self, r: Rect, _radius: f32, color: Color) {
        self.ops.push(format!("fill_rr {:?} {:08x}", r, color.0));
        self.points.extend([(r.x, r.y), (r.right(), r.bottom())]);
    }
    fn stroke_round_rect(&mut self, r: Rect, _radius: f32, color: Color, _w: f32) {
        self.ops.push(format!("stroke_rr {:?} {:08x}", r, color.0));
        self.points.extend([(r.x, r.y), (r.right(), r.bottom())]);
    }
    fn fill_ellipse(&mut self, cx: f32, cy: f32, rx: f32, ry: f32, _c: Color) {
        self.ops.push("fill_ellipse".into());
        self.points.extend([(cx - rx, cy - ry), (cx + rx, cy + ry)]);
    }
    fn stroke_ellipse(&mut self, cx: f32, cy: f32, rx: f32, ry: f32, _c: Color, _w: f32) {
        self.ops.push("stroke_ellipse".into());
        self.points.extend([(cx - rx, cy - ry), (cx + rx, cy + ry)]);
    }
    fn polyline(&mut self, pts: &[(f32, f32)], _c: Color, _w: f32) {
        self.ops.push(format!("polyline {}", pts.len()));
        self.points.extend_from_slice(pts);
    }
    fn text(&mut self, s: &str, r: Rect, _size: f32, color: Color) {
        self.ops.push(format!("text {s} {:08x}", color.0));
        self.points.extend([(r.x, r.y), (r.right(), r.bottom())]);
    }
    fn push_opacity(&mut self, opacity: f32) {
        self.ops.push(format!("push_opacity {opacity:.2}"));
    }
    fn pop_opacity(&mut self) {
        self.ops.push("pop_opacity".into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn over_blends_alpha() {
        assert_eq!(Color(0xFF123456).over(Color(0xFF000000)), Color(0xFF123456));
        assert_eq!(Color(0x00123456).over(Color(0xFFFFFFFF)), Color(0xFFFFFFFF));
        assert_eq!(Color(0x80FFFFFF).over(Color(0xFF000000)), Color(0xFF808080));
    }

    fn segment_distance(p: Pt, a: Pt, b: Pt) -> f32 {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let len = dx * dx + dy * dy;
        let t = if len == 0.0 {
            0.0
        } else {
            (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len).clamp(0.0, 1.0)
        };
        (p.0 - a.0 - t * dx).hypot(p.1 - a.1 - t * dy)
    }

    #[test]
    fn smooth_passes_through_samples_within_tolerance() {
        let pts = [(0.0, 0.0), (100.0, 0.0), (100.0, 100.0), (0.0, 100.0)];
        let out = smooth(&pts, 0.25);
        // Every sample is still on the curve, in order.
        let mut from = 0;
        for p in pts {
            from += out[from..]
                .iter()
                .position(|q| *q == p)
                .expect("sample kept");
        }
        // The polyline keeps to the curve it stands for, whose corners round off.
        let ext = |a: Pt, b: Pt| (2.0 * a.0 - b.0, 2.0 * a.1 - b.1);
        for i in 0..pts.len() - 1 {
            let p0 = if i == 0 { ext(pts[0], pts[1]) } else { pts[i - 1] };
            let p3 = if i + 2 < pts.len() { pts[i + 2] } else { ext(pts[3], pts[2]) };
            for k in 0..=200 {
                let c = catmull_rom(p0, pts[i], pts[i + 1], p3, k as f32 / 200.0);
                let off = out
                    .windows(2)
                    .map(|w| segment_distance(c, w[0], w[1]))
                    .fold(f32::MAX, f32::min);
                assert!(off <= 0.26, "{off} at span {i}");
            }
        }
        assert!(out.iter().any(|p| p.0 > 100.5), "the corner bulges out");
        assert!(out.len() < 80, "{}", out.len());
        // Too few points to curve: unchanged.
        assert_eq!(smooth(&pts[..2], 0.25), pts[..2].to_vec());
    }

    #[test]
    fn smooth_leaves_straight_runs_alone_and_merges_close_samples() {
        let line: Vec<Pt> = (0..20).map(|k| (k as f32 * 6.0, k as f32 * 3.0)).collect();
        let out = smooth(&line, 0.25);
        assert_eq!(out.len(), line.len());
        for (a, b) in out.iter().zip(&line) {
            assert!((a.0 - b.0).abs() < 1e-3 && (a.1 - b.1).abs() < 1e-3);
        }
        // Repeats and jitter below the tolerance go; the last sample stays.
        let dense = [
            (0.0, 0.0),
            (0.0, 0.0),
            (0.1, 0.0),
            (5.0, 0.0),
            (5.1, 0.05),
            (10.0, 0.0),
            (10.1, 0.0),
        ];
        assert_eq!(
            smooth(&dense, 0.25),
            [(0.0, 0.0), (5.0, 0.0), (10.1, 0.0)]
        );
        assert_eq!(smooth(&dense[..3], 0.25), [(0.0, 0.0), (0.1, 0.0)]);
    }

    #[test]
    fn rect_contains_is_half_open() {
        let r = Rect::new(10.0, 10.0, 5.0, 5.0);
        assert!(r.contains(10.0, 14.9));
        assert!(!r.contains(15.0, 12.0));
    }
}
