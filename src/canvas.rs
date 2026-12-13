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
        let mix = |f: u8, b: u8| (f as u32 * a + b as u32 * (255 - a)) / 255;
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
    fn text_in(&mut self, s: &str, r: Rect, size: f32, color: Color, _align: Align) {
        self.text(s, r, size, color);
    }
    /// One continuous open stroke with round caps and joins, drawn as a single
    /// shape so a translucent colour does not darken where segments meet.
    fn stroke_path(&mut self, pts: &[(f32, f32)], color: Color, width: f32) {
        self.polyline(pts, color, width);
    }
    /// Closed contours filled as one shape by the nonzero rule, so where they
    /// overlap is covered once: the outline of ink (see [`stroke_outline`]).
    fn fill_union(&mut self, contours: &[Vec<(f32, f32)>], color: Color) {
        self.fill_path(contours, color);
    }
    /// Draw what follows at `opacity` (0..=1), composited as one layer, until the
    /// matching [`Self::pop_opacity`]. Targets without layers draw it opaque.
    fn push_opacity(&mut self, opacity: f32) {
        let _ = opacity;
    }
    fn pop_opacity(&mut self) {}
}

type Pt = (f32, f32);

/// The uniform Catmull-Rom span from `p1` (t = 0) to `p2` (t = 1), for every
/// value of the points.
fn catmull_rom<const N: usize>(
    p0: [f32; N],
    p1: [f32; N],
    p2: [f32; N],
    p3: [f32; N],
    t: f32,
) -> [f32; N] {
    let (t2, t3) = (t * t, t * t * t);
    std::array::from_fn(|i| {
        let (a, b, c, d) = (p0[i], p1[i], p2[i], p3[i]);
        0.5 * (2.0 * b
            + (c - a) * t
            + (2.0 * a - 5.0 * b + 4.0 * c - d) * t2
            + (3.0 * b - a - 3.0 * c + d) * t3)
    })
}

/// A smooth curve through `pts` (uniform Catmull-Rom) as a polyline that stays
/// within `tolerance` pixels of it. Ink samples arrive at the input rate, so a
/// fast stroke has long straight gaps that this rounds off like InkCanvas does.
/// Bends get as many points as they need and straight runs none, because the
/// renderer pays for every point with a round join; samples closer than the
/// tolerance to the one before are dropped for the same reason.
pub fn smooth(pts: &[Pt], tolerance: f32) -> Vec<Pt> {
    let pts: Vec<[f32; 2]> = pts.iter().map(|&(x, y)| [x, y]).collect();
    smooth_n(&pts, tolerance)
        .into_iter()
        .map(|[x, y]| (x, y))
        .collect()
}

/// [`smooth`] for points that carry a third value, such as the radius of ink
/// whose width changes; the value is interpolated along the curve.
pub fn smooth_with(pts: &[(f32, f32, f32)], tolerance: f32) -> Vec<(f32, f32, f32)> {
    let pts: Vec<[f32; 3]> = pts.iter().map(|&(x, y, v)| [x, y, v]).collect();
    smooth_n(&pts, tolerance)
        .into_iter()
        .map(|[x, y, v]| (x, y, v))
        .collect()
}

/// [`smooth`] over points whose first two values are the position.
fn smooth_n<const N: usize>(pts: &[[f32; N]], tolerance: f32) -> Vec<[f32; N]> {
    let tol = tolerance.max(0.01);
    let mut kept: Vec<[f32; N]> = Vec::with_capacity(pts.len());
    for p in pts {
        if kept.last().is_none_or(|q| smooth_gap(p, q) >= tol * tol) {
            kept.push(*p);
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
    let mut out = Vec::with_capacity(n * 2);
    out.push(kept[0]);
    for i in 0..n - 1 {
        smooth_span(&kept, i, tol, &mut out);
    }
    out
}

fn smooth_gap<const N: usize>(a: &[f32; N], b: &[f32; N]) -> f32 {
    (a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)
}

fn smooth_span<const N: usize>(kept: &[[f32; N]], i: usize, tol: f32, out: &mut Vec<[f32; N]>) {
    let n = kept.len();
    // Past either end the curve continues straight on.
    let ahead =
        |a: [f32; N], b: [f32; N]| -> [f32; N] { std::array::from_fn(|i| 2.0 * a[i] - b[i]) };
    let at = |i: isize| -> [f32; N] {
        if i < 0 {
            ahead(kept[0], kept[1])
        } else if i as usize >= n {
            ahead(kept[n - 1], kept[n - 2])
        } else {
            kept[i as usize]
        }
    };
    let bend = |a: [f32; N], b: [f32; N], c: [f32; N]| {
        (a[0] - 2.0 * b[0] + c[0]).powi(2) + (a[1] - 2.0 * b[1] + c[1]).powi(2)
    };
    let (p0, p1, p2, p3) = (at(i as isize - 1), kept[i], kept[i + 1], at(i as isize + 2));
    // 按 Wang 公式为该三次曲线选择满足误差限制的线段数量。
    let b1: [f32; N] = std::array::from_fn(|k| p1[k] + (p2[k] - p0[k]) / 6.0);
    let b2: [f32; N] = std::array::from_fn(|k| p2[k] - (p3[k] - p1[k]) / 6.0);
    let m = bend(p1, b1, b2).max(bend(b1, b2, p2)).sqrt();
    let chords = ((0.75 * m / tol).sqrt().ceil() as usize).clamp(1, 32);
    for k in 1..chords {
        out.push(catmull_rom(p0, p1, p2, p3, k as f32 / chords as f32));
    }
    out.push(p2);
}

/// 活跃笔画的中心线。末个采样可能替换去重后的末点，只有四个控制点
/// 都已稳定的曲线段才归入前缀。预测点始终留在调用方的临时轮廓里。
#[cfg(any(windows, test))]
pub(crate) struct LiveSmoothing {
    tol: f32,
    kept: Vec<[f32; 3]>,
    prefix: Vec<[f32; 3]>,
    spans: usize,
    end: Option<[f32; 3]>,
    tail: Vec<[f32; 3]>,
}

#[cfg(any(windows, test))]
impl LiveSmoothing {
    pub(crate) fn new(tolerance: f32) -> Self {
        Self {
            tol: tolerance.max(0.01),
            kept: Vec::new(),
            prefix: Vec::new(),
            spans: 0,
            end: None,
            tail: Vec::new(),
        }
    }

    pub(crate) fn extend(&mut self, points: impl IntoIterator<Item = (f32, f32, f32)>) {
        for (x, y, radius) in points {
            let p = [x, y, radius];
            self.end = Some(p);
            if self
                .kept
                .last()
                .is_none_or(|q| smooth_gap(&p, q) >= self.tol * self.tol)
            {
                self.kept.push(p);
            }
        }
        if self.prefix.is_empty()
            && let Some(&first) = self.kept.first()
        {
            self.prefix.push(first);
        }
        while self.spans < self.kept.len().saturating_sub(3) {
            smooth_span(&self.kept, self.spans, self.tol, &mut self.prefix);
            self.spans += 1;
        }
    }

    pub(crate) fn stable(&self) -> &[[f32; 3]] {
        &self.prefix
    }

    pub(crate) fn write_from(&mut self, start: usize, out: &mut Vec<(f32, f32, f32)>) {
        out.clear();
        let Some(end) = self.end else {
            return;
        };
        let last = *self.kept.last().expect("有末点就有保留点");
        if self.kept.len() == 1 && end != last {
            out.extend([(last[0], last[1], last[2]), (end[0], end[1], end[2])]);
            return;
        }
        // 暂时应用收笔规则。下一批采样仍使用原来的去重位置。
        *self.kept.last_mut().unwrap() = end;
        self.tail.clear();
        if self.kept.len() == 2 {
            self.tail.push(end);
        } else {
            for i in self.spans..self.kept.len() - 1 {
                smooth_span(&self.kept, i, self.tol, &mut self.tail);
            }
        }
        *self.kept.last_mut().unwrap() = last;
        out.extend(
            self.prefix[start..]
                .iter()
                .chain(&self.tail)
                .map(|&[x, y, r]| (x, y, r)),
        );
    }
}

/// Turns sharper than this (the cosine of 50 degrees) split an outline, so
/// each piece's sides stay apart; round ends fill the corner.
const SHARP_TURN: f32 = 0.643;

/// The outline of ink whose width changes along it, from points with their
/// radius: one closed contour per stretch between sharp turns, each with round
/// ends, all turning the same way so that [`Canvas::fill_union`] fills their
/// union. Arcs keep within `tolerance` pixels of round.
pub fn stroke_outline(pts: &[(f32, f32, f32)], tolerance: f32) -> Vec<Vec<Pt>> {
    stroke_outline_chunk(pts, tolerance, None, None)
}

/// 带相邻采样的局部轮廓。平缓接缝共用同一截面，急弯保留原先的圆端帽。
pub(crate) fn stroke_outline_chunk(
    pts: &[(f32, f32, f32)],
    tolerance: f32,
    before: Option<Pt>,
    after: Option<Pt>,
) -> Vec<Vec<Pt>> {
    let tol = tolerance.max(0.01);
    let mut p: Vec<(f32, f32, f32)> = Vec::with_capacity(pts.len());
    for &(x, y, r) in pts {
        let r = r.max(0.1);
        match p.last_mut() {
            // A repeated point has no direction; keep the wider of the two.
            Some(last) if (x - last.0).hypot(y - last.1) < 1e-3 => last.2 = last.2.max(r),
            _ => p.push((x, y, r)),
        }
    }
    if p.len() < 2 {
        return p
            .first()
            .map(|&(x, y, r)| {
                let mut c = Vec::new();
                arc(&mut c, (x, y), r, (0.0, 1.0), (-1.0, 0.0), tol);
                arc(&mut c, (x, y), r, (0.0, -1.0), (1.0, 0.0), tol);
                c.pop();
                vec![c]
            })
            .unwrap_or_default();
    }
    let dir: Vec<Pt> = p
        .windows(2)
        .map(|w| {
            let (dx, dy) = (w[1].0 - w[0].0, w[1].1 - w[0].1);
            let len = dx.hypot(dy);
            (dx / len, dy / len)
        })
        .collect();
    let mut out = Vec::new();
    let mut start = 0;
    for i in 1..p.len() {
        let last = i == p.len() - 1;
        if last || dir[i - 1].0 * dir[i].0 + dir[i - 1].1 * dir[i].1 < SHARP_TURN {
            let before = before
                .filter(|_| start == 0)
                .and_then(|q| direction(q, (p[0].0, p[0].1)));
            let after = after
                .filter(|_| last)
                .and_then(|q| direction((p[i].0, p[i].1), q));
            out.push(outline_piece(
                &p[start..=i],
                &dir[start..i],
                tol,
                before,
                after,
            ));
            start = i;
        }
    }
    out
}

fn direction(a: Pt, b: Pt) -> Option<Pt> {
    let (x, y) = (b.0 - a.0, b.1 - a.1);
    let len = x.hypot(y);
    if len >= 1e-3 {
        Some((x / len, y / len))
    } else {
        None
    }
}

/// One stretch of [`stroke_outline`]: `dir` holds its segments' directions.
fn outline_piece(
    p: &[(f32, f32, f32)],
    dir: &[Pt],
    tol: f32,
    before: Option<Pt>,
    after: Option<Pt>,
) -> Vec<Pt> {
    let n = p.len();
    let (first, end) = (dir[0], dir[n - 2]);
    let same_piece = |a: Pt, b: Pt| a.0 * b.0 + a.1 * b.1 >= SHARP_TURN;
    let before = before.filter(|&a| same_piece(a, first));
    let after = after.filter(|&b| same_piece(end, b));
    // The offset direction at each point, lengthened at bends (all gentler
    // than SHARP_TURN) so both sides keep the width.
    let normal = |i: usize| -> Pt {
        let a = if i == 0 {
            before.unwrap_or(first)
        } else {
            dir[i - 1]
        };
        let b = if i == n - 1 {
            after.unwrap_or(end)
        } else {
            dir[i]
        };
        let (d, k) = if (i == 0 && before.is_none()) || (i == n - 1 && after.is_none()) {
            (b, 1.0)
        } else {
            let (sx, sy) = (a.0 + b.0, a.1 + b.1);
            let len = sx.hypot(sy);
            let m = (sx / len, sy / len);
            (m, 1.0 / (m.0 * b.0 + m.1 * b.1).max(0.8))
        };
        (-d.1 * k, d.0 * k)
    };
    let side = |i: usize, sign: f32| {
        let (nx, ny) = normal(i);
        let (x, y, r) = p[i];
        (x + sign * nx * r, y + sign * ny * r)
    };
    let mut c = Vec::with_capacity(2 * n + 16);
    // Round start from the right side behind the first point to the left.
    if before.is_some() {
        c.extend([side(0, -1.0), side(0, 1.0)]);
    } else {
        arc(
            &mut c,
            (p[0].0, p[0].1),
            p[0].2,
            (first.1, -first.0),
            (-first.0, -first.1),
            tol,
        );
    }
    c.extend((1..n - 1).map(|i| side(i, 1.0)));
    // Round end from the left side ahead of the last point to the right.
    if after.is_some() {
        c.extend([side(n - 1, 1.0), side(n - 1, -1.0)]);
    } else {
        arc(
            &mut c,
            (p[n - 1].0, p[n - 1].1),
            p[n - 1].2,
            (-end.1, end.0),
            end,
            tol,
        );
    }
    c.extend((1..n - 1).rev().map(|i| side(i, -1.0)));
    c
}

/// Half a circle around `c` from `c + r * from` through `c + r * mid`, both
/// unit vectors at right angles, to the opposite side.
fn arc(out: &mut Vec<Pt>, c: Pt, r: f32, from: Pt, mid: Pt, tol: f32) {
    let step = 2.0 * (1.0 - (tol / r).min(1.0)).acos();
    let steps = ((std::f32::consts::PI / step.max(1e-3)).ceil() as usize).clamp(2, 32);
    for k in 0..=steps {
        let t = std::f32::consts::PI * k as f32 / steps as f32;
        let (cos, sin) = (t.cos(), t.sin());
        out.push((
            c.0 + r * (from.0 * cos + mid.0 * sin),
            c.1 + r * (from.1 * cos + mid.1 * sin),
        ));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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
    fn fill_union(&mut self, contours: &[Vec<(f32, f32)>], color: Color) {
        self.ops
            .push(format!("fill_union {} {:08x}", contours.len(), color.0));
        self.points.extend(contours.iter().flatten().copied());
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
    fn live_smoothing_matches_full_strokes_after_each_batch() {
        let points: Vec<_> = (0..240)
            .map(|i| {
                let x = (i / 4) as f32 * 3.0 + (i % 4) as f32 * 0.05;
                (x, (x / 13.0).sin() * 20.0, 0.5 + (i % 9) as f32 * 0.25)
            })
            .collect();
        for tolerance in [0.1, 0.5, 100.0] {
            for batch_size in [1, 7, 24] {
                let mut curve = LiveSmoothing::new(tolerance);
                let mut actual = Vec::new();
                let mut size = 0;
                curve.write_from(0, &mut actual);
                assert!(actual.is_empty());
                for batch in points.chunks(batch_size) {
                    size += batch.len();
                    curve.extend(batch.iter().copied());
                    curve.write_from(0, &mut actual);
                    assert_eq!(actual, smooth_with(&points[..size], tolerance));
                    let split = curve.stable().len() / 2;
                    let expected = actual[split..].to_vec();
                    curve.write_from(split, &mut actual);
                    assert_eq!(actual, expected);
                }
            }
        }
    }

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
            let p0 = if i == 0 {
                ext(pts[0], pts[1])
            } else {
                pts[i - 1]
            };
            let p3 = if i + 2 < pts.len() {
                pts[i + 2]
            } else {
                ext(pts[3], pts[2])
            };
            let a = |p: Pt| [p.0, p.1];
            for k in 0..=200 {
                let [x, y] = catmull_rom(a(p0), a(pts[i]), a(pts[i + 1]), a(p3), k as f32 / 200.0);
                let c = (x, y);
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
        assert_eq!(smooth(&dense, 0.25), [(0.0, 0.0), (5.0, 0.0), (10.1, 0.0)]);
        assert_eq!(smooth(&dense[..3], 0.25), [(0.0, 0.0), (0.1, 0.0)]);
    }

    /// Winding number of `contours` around `p`.
    fn winding(contours: &[Vec<Pt>], p: Pt) -> i32 {
        let mut w = 0;
        for c in contours {
            for i in 0..c.len() {
                let (a, b) = (c[i], c[(i + 1) % c.len()]);
                let cross = (b.0 - a.0) * (p.1 - a.1) - (p.0 - a.0) * (b.1 - a.1);
                if a.1 <= p.1 && b.1 > p.1 && cross > 0.0 {
                    w += 1;
                } else if a.1 > p.1 && b.1 <= p.1 && cross < 0.0 {
                    w -= 1;
                }
            }
        }
        w
    }

    /// Distance from `p` to the stroke the outline stands for: within the
    /// radius of some point between two samples.
    fn inside_stroke(pts: &[(f32, f32, f32)], p: Pt) -> f32 {
        pts.windows(2)
            .map(|w| {
                let (a, b) = (w[0], w[1]);
                let (dx, dy) = (b.0 - a.0, b.1 - a.1);
                let len = dx * dx + dy * dy;
                let t = if len == 0.0 {
                    0.0
                } else {
                    (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len).clamp(0.0, 1.0)
                };
                let r = a.2 + (b.2 - a.2) * t;
                (p.0 - a.0 - t * dx).hypot(p.1 - a.1 - t * dy) - r
            })
            .fold(f32::MAX, f32::min)
    }

    #[test]
    fn outline_covers_the_stroke_and_nothing_else() {
        // A pressure stroke that thickens, turns gently, then doubles back.
        let pts = [
            (10.0, 50.0, 2.0),
            (40.0, 52.0, 4.0),
            (70.0, 60.0, 6.0),
            (95.0, 75.0, 7.0),
            (60.0, 80.0, 5.0),
            (30.0, 85.0, 3.0),
        ];
        let outline = stroke_outline(&pts, 0.1);
        assert_eq!(outline.len(), 2, "split at the sharp turn");
        let mut turn = 0;
        for y in 0..60 {
            for x in 0..60 {
                let p = (x as f32 * 2.0, 30.0 + y as f32 * 1.2);
                let off = inside_stroke(&pts, p);
                let w = winding(&outline, p);
                // Clearly inside is covered, clearly outside is not.
                if off < -0.6 {
                    assert!(w != 0, "hole at {p:?}");
                } else if off > 0.6 {
                    assert!(w == 0, "spill at {p:?}");
                }
                // Every piece turns the same way, so overlaps never cancel.
                if w != 0 {
                    turn = if turn == 0 { w.signum() } else { turn };
                    assert_eq!(w.signum(), turn, "{w} at {p:?}");
                }
            }
        }
        // A lone point is a disc; nothing gives nothing.
        let dot = stroke_outline(&[(5.0, 5.0, 3.0), (5.0, 5.0, 2.0)], 0.1);
        assert_eq!(dot.len(), 1);
        assert!(winding(&dot, (5.0, 7.5)) != 0 && winding(&dot, (5.0, 8.5)) == 0);
        assert!(stroke_outline(&[], 0.1).is_empty());
    }

    #[test]
    fn chunked_outline_preserves_winding_at_smooth_joins_and_sharp_turns() {
        let points = [
            (10.0, 40.0, 2.0),
            (29.0, 36.0, 4.0),
            (50.0, 38.0, 6.0),
            (64.0, 53.0, 8.0),
            (42.0, 45.0, 6.0),
            (24.0, 36.0, 5.0),
        ];
        let whole = stroke_outline(&points, 0.25);
        let xy = |i: usize| (points[i].0, points[i].1);
        for cut in 1..points.len() - 1 {
            let mut chunked = stroke_outline_chunk(&points[..=cut], 0.25, None, Some(xy(cut + 1)));
            chunked.extend(stroke_outline_chunk(
                &points[cut..],
                0.25,
                Some(xy(cut - 1)),
                None,
            ));
            for y in 28..62 {
                for x in 6..74 {
                    let sample = (x as f32 + 0.17, y as f32 + 0.39);
                    assert_eq!(
                        winding(&whole, sample),
                        winding(&chunked, sample),
                        "{cut}: {sample:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn smoothing_carries_the_third_value_along() {
        let pts = [(0.0, 0.0, 1.0), (50.0, 0.0, 3.0), (50.0, 50.0, 5.0)];
        let out = smooth_with(&pts, 0.25);
        assert_eq!(out.first(), Some(&pts[0]));
        assert_eq!(out.last(), Some(&pts[2]));
        assert!(out.contains(&pts[1]));
        // In between, the value moves between its neighbours' values.
        assert!(out.iter().all(|p| (0.5..=5.5).contains(&p.2)));
        assert!(out.len() > pts.len());
    }

    #[test]
    fn rect_contains_is_half_open() {
        let r = Rect::new(10.0, 10.0, 5.0, 5.0);
        assert!(r.contains(10.0, 14.9));
        assert!(!r.contains(15.0, 12.0));
    }
}

#[cfg(test)]
#[path = "fuzz/canvas.rs"]
mod fuzz;
