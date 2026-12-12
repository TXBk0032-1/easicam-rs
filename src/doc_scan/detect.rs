//! Finding the sheet (4419 `libda_cropper.dll` `detect`: picture shrunk to
//! 256 x 256, DexiNed edges, fast line detection, four lines combined into the
//! sheet, mapped back to the picture).
//!
//! Here, without a network: the picture shrunk to a long side of 360, blurred,
//! Canny edges, a Hough transform whose every edge pixel only votes for lines
//! along it, then the pair of near-parallel pairs of lines whose crossings make
//! the best supported convex sheet. The corners are then refined on the full
//! picture: each side is fitted again to the strongest brightness step across
//! it, and the sides crossed.

use super::{Pixels, Quad, packed_bgra};
use std::f32::consts::PI;

/// Long side of the picture the edges are found in.
const WORK_SIDE: f32 = 360.0;
/// Hough angle steps over half a turn: one degree each.
const THETA_BINS: usize = 180;
/// An edge pixel votes for lines within this many degrees of along it.
const VOTE_WINDOW: i32 = 10;
/// The strongest lines tried.
const MAX_LINES: usize = 16;
/// Two lines closer than this in angle are a pair of opposite sides.
const PARALLEL: f32 = 20.0 * PI / 180.0;
/// The two pairs of sides cross at no less than this.
const MIN_CROSSING: f32 = 45.0 * PI / 180.0;
/// No corner sharper than 40 degrees or blunter than 140.
const MAX_CORNER_COS: f32 = 0.766;
/// The sheet covers at least this share of the picture.
const MIN_AREA: f32 = 0.05;
/// Each side is at least this share of the picture's short side.
const MIN_SIDE: f32 = 0.08;
/// Of the points along a side, at least this share is on an edge; and on
/// average over the four sides, at least the second.
const MIN_SIDE_SUPPORT: f32 = 0.45;
const MIN_MEAN_SUPPORT: f32 = 0.6;
/// The weakest edge retained by the adaptive Canny threshold.  SC06's white
/// base and paper can differ by only a few brightness levels.
const MIN_EDGE_HIGH: f32 = 10.0;
/// Distance from the picture edge at which a candidate receives full score.
const FULL_FRAME_CLEARANCE: f32 = 0.10;
/// Large candidates touching the frame are usually the presenter base, not
/// the sheet being scanned.
const LARGE_CANDIDATE_AREA: f32 = 0.55;

/// The corners of the sheet in `picture`, clockwise from the top-left, in
/// picture pixels; none when no sheet is in sight as a whole.
pub fn detect(picture: &Pixels) -> Option<Quad> {
    detect_with_angle(picture, PARALLEL)
}

/// 固定机位需要校正的正是透视较强的画面。保留原有候选优先级，
/// 只在常规检测找不到四边形时允许对边夹角达到 30 度。
pub(super) fn detect_reference(picture: &Pixels) -> Option<Quad> {
    detect_with_angle(picture, 30.0_f32.to_radians())
}

fn detect_with_angle(picture: &Pixels, limit: f32) -> Option<Quad> {
    let (w, h) = (picture.width as usize, picture.height as usize);
    if w < 16 || h < 16 {
        return None;
    }
    let full = luma(packed_bgra(picture)?);
    let small = blur(&shrink(&full, w, h));
    // Keep the original threshold for normal scenes.  Only retry with a
    // weaker edge floor when no complete sheet can be assembled.  This keeps
    // sensor noise from becoming lines while allowing the low-contrast white
    // paper/base boundary seen on SC06.
    let (_, quad) = {
        let edges = Edges::find(&small, 25.0);
        let lines = hough(&edges);
        let normal = assemble(&lines, &edges, PARALLEL);
        if normal.is_none()
            || normal
                .as_ref()
                .is_some_and(|(_, quad)| candidate_needs_low_contrast(quad, small.w, small.h))
        {
            let edges = Edges::find(&small, MIN_EDGE_HIGH);
            let lines = hough(&edges);
            match (normal, assemble(&lines, &edges, PARALLEL)) {
                (Some(normal), Some(low)) if normal.0 >= low.0 => normal,
                (_, Some(low)) => low,
                (Some(normal), None) => normal,
                (None, None) if limit > PARALLEL => assemble(&lines, &edges, limit)?,
                (None, None) => return None,
            }
        } else {
            normal?
        }
    };
    let (sx, sy) = (w as f32 / small.w as f32, h as f32 / small.h as f32);
    let quad = Quad(quad.0.map(|(x, y)| (x * sx, y * sy)));
    let quad = refine(&full, w, h, quad, sx.max(sy)).ordered();
    Some(extend_clipped_side(&full, w, h, quad, sx.max(sy)))
}

fn candidate_needs_low_contrast(quad: &Quad, width: usize, height: usize) -> bool {
    let area_share = quad.area() / (width * height) as f32;
    if area_share <= LARGE_CANDIDATE_AREA {
        return false;
    }
    let clearance = quad
        .0
        .iter()
        .map(|&(x, y)| {
            x.min(y)
                .min(width as f32 - x)
                .min(height as f32 - y)
                .max(0.0)
        })
        .fold(f32::INFINITY, f32::min);
    clearance < FULL_FRAME_CLEARANCE * width.min(height) as f32
}

/// Brightness, one byte a pixel.
fn luma(bgra: &[u8]) -> Vec<u8> {
    bgra.as_chunks::<4>()
        .0
        .iter()
        .map(|px| ((29 * px[0] as u32 + 150 * px[1] as u32 + 77 * px[2] as u32 + 128) >> 8) as u8)
        .collect()
}

/// A brightness picture of floats.
struct Plane {
    w: usize,
    h: usize,
    v: Vec<f32>,
}

/// `full` shrunk to a long side of [`WORK_SIDE`], each pixel the mean of
/// the pixels it covers.
fn shrink(full: &[u8], w: usize, h: usize) -> Plane {
    let s = (WORK_SIDE / w.max(h) as f32).min(1.0);
    let tw = ((w as f32 * s).round() as usize).clamp(8, w);
    let th = ((h as f32 * s).round() as usize).clamp(8, h);
    let bin = |i: usize, to: usize, from: usize| (i as u64 * to as u64 / from as u64) as usize;
    let cols: Vec<usize> = (0..w).map(|x| bin(x, tw, w)).collect();
    let mut sum = vec![0u32; tw * th];
    let mut count = vec![0u32; tw * th];
    for (y, row) in full.chunks_exact(w).enumerate() {
        let base = bin(y, th, h) * tw;
        for (&v, &c) in row.iter().zip(&cols) {
            sum[base + c] += v as u32;
            count[base + c] += 1;
        }
    }
    Plane {
        w: tw,
        h: th,
        v: sum
            .iter()
            .zip(&count)
            .map(|(&s, &n)| s as f32 / n.max(1) as f32)
            .collect(),
    }
}

/// A small Gaussian blur, 1 4 6 4 1 across and down.
fn blur(p: &Plane) -> Plane {
    const K: [f32; 5] = [1.0 / 16.0, 4.0 / 16.0, 6.0 / 16.0, 4.0 / 16.0, 1.0 / 16.0];
    let (w, h) = (p.w, p.h);
    let mut across = vec![0f32; w * h];
    for y in 0..h {
        for x in 0..w {
            across[y * w + x] = K
                .iter()
                .enumerate()
                .map(|(k, f)| f * p.v[y * w + (x + k).saturating_sub(2).min(w - 1)])
                .sum();
        }
    }
    let mut v = vec![0f32; w * h];
    for y in 0..h {
        for x in 0..w {
            v[y * w + x] = K
                .iter()
                .enumerate()
                .map(|(k, f)| f * across[(y + k).saturating_sub(2).min(h - 1) * w + x])
                .sum();
        }
    }
    Plane { w, h, v }
}

/// Canny edges of a plane.
struct Edges {
    w: usize,
    h: usize,
    on: Vec<bool>,
    /// Each edge pixel and the direction its brightness changes in, in
    /// `0..PI`.
    points: Vec<(usize, usize, f32)>,
}

impl Edges {
    fn find(p: &Plane, min_high: f32) -> Self {
        let (w, h) = (p.w, p.h);
        let mut gx = vec![0f32; w * h];
        let mut gy = vec![0f32; w * h];
        let mut mag = vec![0f32; w * h];
        for y in 1..h - 1 {
            for x in 1..w - 1 {
                let a = |dx: usize, dy: usize| p.v[(y + dy - 1) * w + x + dx - 1];
                let sx = a(2, 0) + 2.0 * a(2, 1) + a(2, 2) - a(0, 0) - 2.0 * a(0, 1) - a(0, 2);
                let sy = a(0, 2) + 2.0 * a(1, 2) + a(2, 2) - a(0, 0) - 2.0 * a(1, 0) - a(2, 0);
                let i = y * w + x;
                (gx[i], gy[i], mag[i]) = (sx, sy, sx.hypot(sy));
            }
        }
        // Thin to the ridge of the gradient.
        let mut thin = vec![0f32; w * h];
        for y in 1..h - 1 {
            for x in 1..w - 1 {
                let i = y * w + x;
                let m = mag[i];
                if m <= 0.0 {
                    continue;
                }
                let mut a = gy[i].atan2(gx[i]).to_degrees();
                if a < 0.0 {
                    a += 180.0;
                }
                let (dx, dy): (isize, isize) = if !(22.5..157.5).contains(&a) {
                    (1, 0)
                } else if a < 67.5 {
                    (1, 1)
                } else if a < 112.5 {
                    (0, 1)
                } else {
                    (-1, 1)
                };
                let at = |dx: isize, dy: isize| {
                    mag[(y as isize + dy) as usize * w + (x as isize + dx) as usize]
                };
                if m > at(dx, dy) && m >= at(-dx, -dy) {
                    thin[i] = m;
                }
            }
        }
        let mut ridge: Vec<f32> = thin.iter().copied().filter(|&m| m > 0.0).collect();
        let mut edges = Self {
            w,
            h,
            on: vec![false; w * h],
            points: Vec::new(),
        };
        if ridge.is_empty() {
            return edges;
        }
        let k = (ridge.len() * 85 / 100).min(ridge.len() - 1);
        let (_, &mut high, _) = ridge.select_nth_unstable_by(k, f32::total_cmp);
        let high = high.clamp(min_high, 120.0);
        let low = high * 0.5;
        // Hysteresis: strong edges, and weaker ones joined to them.
        let mut stack: Vec<usize> = (0..w * h).filter(|&i| thin[i] >= high).collect();
        for &i in &stack {
            edges.on[i] = true;
        }
        while let Some(i) = stack.pop() {
            let (x, y) = (i % w, i / w);
            for ny in y.saturating_sub(1)..(y + 2).min(h) {
                for nx in x.saturating_sub(1)..(x + 2).min(w) {
                    let j = ny * w + nx;
                    if !edges.on[j] && thin[j] >= low {
                        edges.on[j] = true;
                        stack.push(j);
                    }
                }
            }
        }
        for i in 0..w * h {
            if edges.on[i] {
                let mut a = gy[i].atan2(gx[i]);
                if a < 0.0 {
                    a += PI;
                }
                edges.points.push((i % w, i / w, a % PI));
            }
        }
        edges
    }

    /// Whether an edge is within a pixel of `(x, y)`.
    fn near(&self, x: f32, y: f32) -> bool {
        let (cx, cy) = (x.floor() as isize, y.floor() as isize);
        (cy - 1..=cy + 1).any(|y| {
            (cx - 1..=cx + 1).any(|x| {
                x >= 0
                    && y >= 0
                    && (x as usize) < self.w
                    && (y as usize) < self.h
                    && self.on[y as usize * self.w + x as usize]
            })
        })
    }
}

/// The line of points `p` with `p.x cos(theta) + p.y sin(theta) = rho`.
#[derive(Clone, Copy, Debug)]
struct Line {
    theta: f32,
    rho: f32,
    cos: f32,
    sin: f32,
}

impl Line {
    fn new(theta: f32, rho: f32) -> Self {
        Self {
            theta,
            rho,
            cos: theta.cos(),
            sin: theta.sin(),
        }
    }

    /// Signed distance of `p` from the line.
    fn distance(&self, p: (f32, f32)) -> f32 {
        p.0 * self.cos + p.1 * self.sin - self.rho
    }

    fn meet(&self, o: &Line) -> Option<(f32, f32)> {
        let det = self.cos * o.sin - self.sin * o.cos;
        if det.abs() < 1e-4 {
            return None;
        }
        Some((
            (self.rho * o.sin - self.sin * o.rho) / det,
            (self.cos * o.rho - self.rho * o.cos) / det,
        ))
    }

    /// The angle between the two lines, in `0..=PI / 2`.
    fn angle_to(&self, o: &Line) -> f32 {
        let d = (self.theta - o.theta).abs() % PI;
        d.min(PI - d)
    }

    /// Whether `o` is about the same line.
    fn same_as(&self, o: &Line) -> bool {
        let flipped = (self.theta - o.theta).abs() > PI / 2.0;
        let rho = if flipped { -o.rho } else { o.rho };
        self.angle_to(o) <= 4.0 * PI / 180.0 && (self.rho - rho).abs() <= 6.0
    }
}

/// The strongest straight lines through the edges, strongest first.
fn hough(e: &Edges) -> Vec<Line> {
    let diag = ((e.w * e.w + e.h * e.h) as f32).sqrt().ceil() as i32;
    let nr = (2 * diag + 1) as usize;
    let trig: Vec<(f32, f32)> = (0..THETA_BINS)
        .map(|t| {
            let a = t as f32 * PI / THETA_BINS as f32;
            (a.cos(), a.sin())
        })
        .collect();
    let mut acc = vec![0u32; THETA_BINS * nr];
    for &(x, y, angle) in &e.points {
        let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
        let centre = (angle / PI * THETA_BINS as f32).round() as i32;
        for d in -VOTE_WINDOW..=VOTE_WINDOW {
            let t = (centre + d).rem_euclid(THETA_BINS as i32) as usize;
            let (c, s) = trig[t];
            let r = (px * c + py * s).round() as i32 + diag;
            acc[t * nr + r as usize] += 1;
        }
    }
    let min_votes = ((e.w.min(e.h) as f32 * 0.1) as u32).max(15);
    let mut peaks = Vec::new();
    for t in 0..THETA_BINS {
        for r in 0..nr {
            let v = acc[t * nr + r];
            if v < min_votes {
                continue;
            }
            let mut peak = true;
            'around: for dt in -1i32..=1 {
                for dr in -1i32..=1 {
                    let (tt, rr) = (t as i32 + dt, r as i32 + dr);
                    if (dt, dr) == (0, 0)
                        || tt < 0
                        || rr < 0
                        || tt >= THETA_BINS as i32
                        || rr >= nr as i32
                    {
                        continue;
                    }
                    let o = acc[tt as usize * nr + rr as usize];
                    if o > v || (o == v && (dt, dr) < (0, 0)) {
                        peak = false;
                        break 'around;
                    }
                }
            }
            if peak {
                peaks.push((v, t, r));
            }
        }
    }
    peaks.sort_by_key(|p| std::cmp::Reverse(p.0));
    let mut lines: Vec<Line> = Vec::new();
    for (_, t, r) in peaks {
        let line = Line::new(t as f32 * PI / THETA_BINS as f32, r as f32 - diag as f32);
        if !lines.iter().any(|l| l.same_as(&line)) {
            lines.push(line);
            if lines.len() == MAX_LINES {
                break;
            }
        }
    }
    lines
}

/// The best sheet four of `lines` make.
fn assemble(lines: &[Line], e: &Edges, parallel: f32) -> Option<(f32, Quad)> {
    let (w, h) = (e.w as f32, e.h as f32);
    let centre = (w * 0.5, h * 0.5);
    let mut pairs = Vec::new();
    for i in 0..lines.len() {
        for j in i + 1..lines.len() {
            let (a, b) = (&lines[i], &lines[j]);
            if a.angle_to(b) > parallel {
                continue;
            }
            let mut db = b.distance(centre);
            if (a.theta - b.theta).abs() > PI / 2.0 {
                db = -db;
            }
            if (a.distance(centre) - db).abs() >= MIN_SIDE * w.min(h) {
                pairs.push((i, j));
            }
        }
    }
    let mut best: Option<(f32, Quad)> = None;
    for (n, &(a, b)) in pairs.iter().enumerate() {
        for &(c, d) in &pairs[n + 1..] {
            if a == c || a == d || b == c || b == d {
                continue;
            }
            let l = |i: usize| &lines[i];
            if l(a).angle_to(l(c)) < MIN_CROSSING {
                continue;
            }
            let (Some(p), Some(q), Some(r), Some(s)) = (
                l(a).meet(l(c)),
                l(a).meet(l(d)),
                l(b).meet(l(d)),
                l(b).meet(l(c)),
            ) else {
                continue;
            };
            let corners = [p, q, r, s];
            if let Some(score) = judge(&corners, e)
                && best.as_ref().is_none_or(|(s, _)| score > *s)
            {
                best = Some((score, Quad(corners)));
            }
        }
    }
    best
}

/// How well `c`, in order around, makes a sheet in the picture of `e`: the
/// length of its sides on edges; none when it is no sheet.
fn judge(c: &[(f32, f32); 4], e: &Edges) -> Option<f32> {
    let (w, h) = (e.w as f32, e.h as f32);
    let margin = 0.02 * w.max(h);
    if c.iter()
        .any(|&(x, y)| x < -margin || y < -margin || x > w + margin || y > h + margin)
    {
        return None;
    }
    let mut turn = 0.0f32;
    let mut area = 0.0;
    for i in 0..4 {
        let (p, q, r) = (c[(i + 3) % 4], c[i], c[(i + 1) % 4]);
        let (u, v) = ((p.0 - q.0, p.1 - q.1), (r.0 - q.0, r.1 - q.1));
        let cross = u.0 * v.1 - u.1 * v.0;
        if cross == 0.0 || turn * cross < 0.0 {
            return None;
        }
        turn = cross.signum();
        let (lu, lv) = (u.0.hypot(u.1), v.0.hypot(v.1));
        if lv < MIN_SIDE * w.min(h) || ((u.0 * v.0 + u.1 * v.1) / (lu * lv)).abs() > MAX_CORNER_COS
        {
            return None;
        }
        area += q.0 * r.1 - r.0 * q.1;
    }
    if area.abs() * 0.5 < MIN_AREA * w * h {
        return None;
    }
    let mut score = 0.0;
    let mut mean = 0.0;
    for i in 0..4 {
        let (a, b) = (c[i], c[(i + 1) % 4]);
        let s = support(e, a, b);
        if s < MIN_SIDE_SUPPORT {
            return None;
        }
        mean += s / 4.0;
        // Partial support often means a line borrowed one side of the base
        // and one side of the paper. Squaring the support makes a coherent
        // four-sided boundary win over that mixed candidate.
        score += s * s * (b.0 - a.0).hypot(b.1 - a.1);
    }
    if mean < MIN_MEAN_SUPPORT {
        return None;
    }
    // A camera mount or the white SC06 base can contribute a larger outer
    // rectangle than the paper. Prefer a rectangle with room around all four
    // corners, while still accepting a sheet close to the frame when it is
    // the only supported candidate.
    let area_share = area.abs() * 0.5 / (w * h);
    if area_share <= LARGE_CANDIDATE_AREA {
        return Some(score);
    }
    let clearance = c
        .iter()
        .map(|&(x, y)| x.min(y).min(w - x).min(h - y).max(0.0))
        .fold(f32::INFINITY, f32::min);
    let interior = (clearance / (FULL_FRAME_CLEARANCE * w.min(h))).clamp(0.0, 1.0);
    Some(score * (0.20 + 0.80 * interior))
}

/// The share of points along `a`-`b`, its ends left out, that are on an
/// edge.
fn support(e: &Edges, a: (f32, f32), b: (f32, f32)) -> f32 {
    let n = (b.0 - a.0).hypot(b.1 - a.1).ceil().max(1.0) as usize;
    let (mut hit, mut all) = (0, 0);
    for k in 0..=n {
        let t = k as f32 / n as f32;
        if !(0.04..=0.96).contains(&t) {
            continue;
        }
        all += 1;
        if e.near(a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t) {
            hit += 1;
        }
    }
    hit as f32 / all.max(1) as f32
}

/// A line as a point on it and its direction.
type Ray = ((f32, f32), (f32, f32));

/// `q`, found on a picture `scale` times smaller, with each side fitted
/// again on the full brightness picture and the corners where they cross;
/// `q` itself when that moves a corner further than the search reached.
fn refine(full: &[u8], w: usize, h: usize, q: Quad, scale: f32) -> Quad {
    let reach = (1.5 * scale + 2.0).ceil() as i32;
    let sides: [Ray; 4] = std::array::from_fn(|k| {
        let (a, b) = (q.0[k], q.0[(k + 1) % 4]);
        fit_side(full, w, h, a, b, reach).unwrap_or_else(|| {
            let len = (b.0 - a.0).hypot(b.1 - a.1).max(1e-3);
            (a, ((b.0 - a.0) / len, (b.1 - a.1) / len))
        })
    });
    let mut out = q.0;
    for k in 0..4 {
        let Some(c) = cross(sides[(k + 3) % 4], sides[k]) else {
            return q;
        };
        let old = q.0[k];
        if (c.0 - old.0).hypot(c.1 - old.1) > 2.0 * reach as f32 {
            return q;
        }
        out[k] = c;
    }
    Quad(out)
}

/// 纸张延伸到画面外时，表格线有时会和底座的三条边拼成矩形。
/// 只在可疑边两侧颜色相近、相邻两条外边又一直延续到同一画幅边界时扩框。
fn extend_clipped_side(full: &[u8], w: usize, h: usize, quad: Quad, scale: f32) -> Quad {
    type Point = (f32, f32);
    let offset = (scale * 1.5).max(3.0);
    // 跨过表格线比较两侧纸面，计数时保留亮度变化方向，排除杂乱背景。
    let step_support = |a: Point, b: Point| {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let len = dx.hypot(dy);
        let (nx, ny) = (-dy * offset / len, dx * offset / len);
        let mut bright = 0;
        let mut dark = 0;
        for i in 0..32 {
            let t = (i as f32 + 0.5) / 32.0;
            let (x, y) = (a.0 + t * dx, a.1 + t * dy);
            let diff =
                brightness(full, w, h, x + nx, y + ny) - brightness(full, w, h, x - nx, y - ny);
            bright += i32::from(diff >= 4.0);
            dark += i32::from(diff <= -4.0);
        }
        (bright, dark)
    };
    let to_border = |from: Point, through: Point| {
        let (dx, dy) = (through.0 - from.0, through.1 - from.1);
        let tx = if dx == 0.0 {
            f32::INFINITY
        } else {
            ((if dx > 0.0 { w as f32 } else { 0.0 }) - through.0) / dx
        };
        let ty = if dy == 0.0 {
            f32::INFINITY
        } else {
            ((if dy > 0.0 { h as f32 } else { 0.0 }) - through.1) / dy
        };
        let t = tx.min(ty);
        let border = if tx < ty {
            (0, dx > 0.0)
        } else {
            (1, dy > 0.0)
        };
        let end = (through.0 + t * dx, through.1 + t * dy);
        (end, border, t * dx.hypot(dy))
    };
    for i in 0..4 {
        let j = (i + 1) % 4;
        let (a, b) = (quad.0[i], quad.0[j]);
        let (bright, dark) = step_support(a, b);
        if bright + dark > 8 {
            continue;
        }
        let (p, side, distance) = to_border(quad.0[(i + 3) % 4], a);
        let (q, other, other_distance) = to_border(quad.0[(j + 1) % 4], b);
        if side != other || distance.min(other_distance) < 4.0 * offset {
            continue;
        }
        let first = step_support(a, p);
        let second = step_support(q, b);
        if first.0.min(second.0) >= 24 || first.1.min(second.1) >= 24 {
            let mut extended = quad;
            extended.0[i] = p;
            extended.0[j] = q;
            if extended.is_convex() {
                return extended.ordered();
            }
        }
    }
    quad
}

/// Brightness at `(x, y)` of the full picture, interpolated.
fn brightness(full: &[u8], w: usize, h: usize, x: f32, y: f32) -> f32 {
    let fx = (x - 0.5).clamp(0.0, (w - 1) as f32);
    let fy = (y - 0.5).clamp(0.0, (h - 1) as f32);
    let (x0, y0) = (fx as usize, fy as usize);
    let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
    let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
    let p = |x: usize, y: usize| full[y * w + x] as f32;
    let top = p(x0, y0) * (1.0 - tx) + p(x1, y0) * tx;
    let bottom = p(x0, y1) * (1.0 - tx) + p(x1, y1) * tx;
    top * (1.0 - ty) + bottom * ty
}

/// The side from about `a` to about `b` fitted to the strongest brightness
/// step across it within `reach` pixels; none when too few points along it
/// show one step of the same sign.
fn fit_side(
    full: &[u8],
    w: usize,
    h: usize,
    a: (f32, f32),
    b: (f32, f32),
    reach: i32,
) -> Option<Ray> {
    const SAMPLES: usize = 48;
    let len = (b.0 - a.0).hypot(b.1 - a.1);
    if len < 4.0 {
        return None;
    }
    let d = ((b.0 - a.0) / len, (b.1 - a.1) / len);
    let n = (-d.1, d.0);
    let at = |x: f32, y: f32| brightness(full, w, h, x, y);
    let mut found: Vec<((f32, f32), f32, f32)> = Vec::with_capacity(SAMPLES);
    let mut profile = Vec::with_capacity(2 * reach as usize + 1);
    for k in 0..SAMPLES {
        let t = 0.08 + 0.84 * k as f32 / (SAMPLES - 1) as f32;
        let p = (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t);
        profile.clear();
        for s in -reach..=reach {
            let q = (p.0 + n.0 * s as f32, p.1 + n.1 * s as f32);
            let step: f32 = [-2.0f32, 0.0, 2.0]
                .iter()
                .map(|&o| {
                    let (x, y) = (q.0 + d.0 * o, q.1 + d.1 * o);
                    at(x + n.0, y + n.1) - at(x - n.0, y - n.1)
                })
                .sum();
            profile.push(step / 3.0);
        }
        let Some((i, &g)) = profile
            .iter()
            .enumerate()
            .max_by(|x, y| x.1.abs().total_cmp(&y.1.abs()))
        else {
            continue;
        };
        if i == 0 || i == profile.len() - 1 || g.abs() < 8.0 {
            continue;
        }
        let (gm, g0, gp) = (profile[i - 1].abs(), g.abs(), profile[i + 1].abs());
        let bend = gm - 2.0 * g0 + gp;
        let off = if bend < 0.0 {
            0.5 * (gm - gp) / bend
        } else {
            0.0
        };
        let s = (i as i32 - reach) as f32 + off;
        found.push(((p.0 + n.0 * s, p.1 + n.1 * s), g, s));
    }
    let rising: f32 = found.iter().map(|f| f.1.max(0.0)).sum();
    let falling: f32 = found.iter().map(|f| (-f.1).max(0.0)).sum();
    let sign = if rising >= falling { 1.0 } else { -1.0 };
    // Nearby white surfaces can produce two parallel brightness steps. Keep
    // one coherent offset from the Hough side so different samples cannot
    // mix the paper edge with the base edge into a false diagonal.
    let mut offsets: Vec<f32> = found
        .iter()
        .filter(|f| f.1 * sign > 0.0)
        .map(|f| f.2)
        .collect();
    if offsets.len() < 12 {
        return None;
    }
    offsets.sort_by(f32::total_cmp);
    let target = offsets[offsets.len() / 2];
    let band = (reach as f32 * 0.45).max(2.0);
    let mut points: Vec<(f32, f32)> = found
        .iter()
        .filter(|f| f.1 * sign > 0.0 && (f.2 - target).abs() <= band)
        .map(|f| f.0)
        .collect();
    if points.len() < 12 {
        points = found
            .iter()
            .filter(|f| f.1 * sign > 0.0)
            .map(|f| f.0)
            .collect();
    }
    let first = fit(&points)?;
    // Once more without the points far off the first fit.
    let off =
        |p: &(f32, f32)| ((p.0 - first.0.0) * -first.1.1 + (p.1 - first.0.1) * first.1.0).abs();
    let mut residuals: Vec<f32> = points.iter().map(off).collect();
    residuals.sort_by(f32::total_cmp);
    let cut = (2.5 * residuals[residuals.len() / 2]).max(1.5);
    points.retain(|p| off(p) <= cut);
    let line = fit(&points)?;
    // Keep the direction of the side, for crossing in order.
    Some(if line.1.0 * d.0 + line.1.1 * d.1 < 0.0 {
        (line.0, (-line.1.0, -line.1.1))
    } else {
        line
    })
}

/// The straight line nearest `points` (least squares across it); none for
/// fewer than twelve.
fn fit(points: &[(f32, f32)]) -> Option<Ray> {
    if points.len() < 12 {
        return None;
    }
    let n = points.len() as f32;
    let mx = points.iter().map(|p| p.0).sum::<f32>() / n;
    let my = points.iter().map(|p| p.1).sum::<f32>() / n;
    let (mut sxx, mut sxy, mut syy) = (0.0, 0.0, 0.0);
    for p in points {
        let (dx, dy) = (p.0 - mx, p.1 - my);
        sxx += dx * dx;
        sxy += dx * dy;
        syy += dy * dy;
    }
    let angle = 0.5 * (2.0 * sxy).atan2(sxx - syy);
    Some(((mx, my), (angle.cos(), angle.sin())))
}

/// Where two lines cross.
fn cross(a: Ray, b: Ray) -> Option<(f32, f32)> {
    let ((p, d), (q, e)) = (a, b);
    let det = d.0 * e.1 - d.1 * e.0;
    if det.abs() < 1e-6 {
        return None;
    }
    let t = ((q.0 - p.0) * e.1 - (q.1 - p.1) * e.0) / det;
    Some((p.0 + d.0 * t, p.1 + d.1 * t))
}

#[cfg(test)]
mod tests {
    use super::super::synth::{self, Content, Sheet};
    use super::*;

    /// The furthest any found corner is from the true one.
    fn error(found: &Quad, truth: &[(f32, f32); 4]) -> f32 {
        found
            .0
            .iter()
            .zip(truth)
            .map(|(a, b)| (a.0 - b.0).hypot(a.1 - b.1))
            .fold(0.0, f32::max)
    }

    fn sheet(corners: [(f32, f32); 4], light: f32) -> Sheet {
        Sheet {
            corners,
            content: Content::Text,
            light,
        }
    }

    fn white_base_picture(w: u32, h: u32, corners: [(f32, f32); 4]) -> Pixels {
        let mut data = vec![0; w as usize * h as usize * 4];
        let map = super::super::warp::Homography::between(
            corners.map(|(x, y)| (x as f64, y as f64)),
            [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)],
        )
        .unwrap();
        for y in 0..h {
            for x in 0..w {
                let (u, v) = map.apply(x as f64 + 0.5, y as f64 + 0.5);
                let base = if (0.0..1.0).contains(&u) && (0.0..1.0).contains(&v) {
                    240
                } else {
                    234
                };
                let noise = ((x.wrapping_mul(17) + y.wrapping_mul(31)) % 5) as i32 - 2;
                let value = (base + noise).clamp(0, 255) as u8;
                let i = ((y * w + x) * 4) as usize;
                data[i..i + 4].copy_from_slice(&[value, value, value, 255]);
            }
        }
        Pixels {
            data,
            width: w,
            height: h,
        }
    }

    fn nested_white_base_picture(
        w: u32,
        h: u32,
        base: [(f32, f32); 4],
        paper: [(f32, f32); 4],
    ) -> Pixels {
        let mut data = vec![0; w as usize * h as usize * 4];
        let unit = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
        let base_map =
            super::super::warp::Homography::between(base.map(|(x, y)| (x as f64, y as f64)), unit)
                .unwrap();
        let paper_map =
            super::super::warp::Homography::between(paper.map(|(x, y)| (x as f64, y as f64)), unit)
                .unwrap();
        for y in 0..h {
            for x in 0..w {
                let point = (x as f64 + 0.5, y as f64 + 0.5);
                let in_base = base_map.apply(point.0, point.1);
                let in_paper = paper_map.apply(point.0, point.1);
                let base_inside =
                    (0.0..1.0).contains(&in_base.0) && (0.0..1.0).contains(&in_base.1);
                let paper_inside =
                    (0.0..1.0).contains(&in_paper.0) && (0.0..1.0).contains(&in_paper.1);
                let base_value = if paper_inside {
                    242
                } else if base_inside {
                    236
                } else {
                    80
                };
                let noise = ((x.wrapping_mul(17) + y.wrapping_mul(31)) % 5) as i32 - 2;
                let value = (base_value + noise).clamp(0, 255) as u8;
                let i = ((y * w + x) * 4) as usize;
                data[i..i + 4].copy_from_slice(&[value, value, value, 255]);
            }
        }
        Pixels {
            data,
            width: w,
            height: h,
        }
    }

    #[test]
    fn an_upright_sheet_is_found_to_the_pixel() {
        let s = Sheet::upright(180.0, 110.0, 560.0, 480.0);
        let found = detect(&synth::picture(960, 720, &s, 1)).expect("a sheet");
        assert!(error(&found, &s.corners) < 1.5, "{found:?}");
    }

    #[test]
    fn a_sheet_seen_at_a_slant_is_found() {
        for (seed, corners) in [
            [
                (210.0, 90.0),
                (760.0, 140.0),
                (720.0, 640.0),
                (160.0, 600.0),
            ],
            [
                (300.0, 60.0),
                (690.0, 120.0),
                (780.0, 690.0),
                (230.0, 650.0),
            ],
            // Turned by 30 degrees.
            [
                (420.0, 60.0),
                (760.0, 256.0),
                (560.0, 603.0),
                (220.0, 407.0),
            ],
            // Narrow and to one side.
            [(40.0, 120.0), (330.0, 100.0), (350.0, 620.0), (60.0, 650.0)],
        ]
        .into_iter()
        .enumerate()
        {
            let s = sheet(corners, 0.75);
            let found = detect(&synth::picture(960, 720, &s, seed as u64 + 10))
                .unwrap_or_else(|| panic!("case {seed}: no sheet"));
            assert!(error(&found, &corners) < 2.0, "case {seed}: {found:?}");
        }
    }

    #[test]
    fn random_sheets_are_found() {
        for seed in crate::test_rng::seeds(crate::test_rng::iterations(12)) {
            let mut rng = crate::test_rng::Rng::new(seed);
            let (w, h) = (640.0, 480.0);
            let (cx, cy) = (rng.f32_in(270.0, 370.0), rng.f32_in(200.0, 280.0));
            let (hw, hh) = (rng.f32_in(110.0, 190.0), rng.f32_in(100.0, 150.0));
            let turn = rng.f32_in(-0.6, 0.6);
            let (c, s) = (turn.cos(), turn.sin());
            let corners = [(-hw, -hh), (hw, -hh), (hw, hh), (-hw, hh)].map(|(x, y)| {
                let (x, y) = (
                    x + rng.f32_in(-0.1, 0.1) * hw,
                    y + rng.f32_in(-0.1, 0.1) * hh,
                );
                (cx + x * c - y * s, cy + x * s + y * c)
            });
            if corners
                .iter()
                .any(|&(x, y)| x < 8.0 || y < 8.0 || x > w - 8.0 || y > h - 8.0)
            {
                continue;
            }
            let content = *rng.pick(&[Content::Text, Content::Quarters]);
            let s = Sheet {
                corners,
                content,
                light: rng.f32_in(0.5, 1.0),
            };
            let found = detect(&synth::picture(640, 480, &s, seed))
                .unwrap_or_else(|| panic!("seed {seed}: no sheet in {corners:?}"));
            let truth = Quad(corners).ordered().0;
            assert!(
                error(&found, &truth) < 2.5,
                "seed {seed}: {found:?} not {truth:?}"
            );
        }
    }

    #[test]
    fn a_large_picture_is_found_through_its_shrunk_copy() {
        let corners = [
            (330.0, 170.0),
            (1000.0, 200.0),
            (980.0, 800.0),
            (300.0, 760.0),
        ];
        let found = detect(&synth::picture(1280, 960, &sheet(corners, 0.6), 4)).expect("a sheet");
        assert!(error(&found, &corners) < 2.0, "{found:?}");
    }

    #[test]
    fn a_colour_picture_is_found_too() {
        let s = Sheet {
            corners: [
                (150.0, 100.0),
                (640.0, 130.0),
                (610.0, 500.0),
                (170.0, 470.0),
            ],
            content: Content::Quarters,
            light: 0.8,
        };
        let found = detect(&synth::picture(800, 600, &s, 5)).expect("a sheet");
        assert!(error(&found, &s.corners) < 2.0, "{found:?}");
    }

    #[test]
    fn a_white_sheet_on_a_white_base_prefers_the_inner_boundary() {
        let corners = [
            (130.0, 90.0),
            (600.0, 105.0),
            (585.0, 450.0),
            (120.0, 430.0),
        ];
        let found = detect(&white_base_picture(720, 540, corners)).expect("a sheet");
        assert!(error(&found, &corners) < 4.0, "{found:?}");
    }

    #[test]
    fn a_white_paper_is_not_replaced_by_the_outer_white_base() {
        let base = [(15.0, 15.0), (705.0, 18.0), (700.0, 525.0), (18.0, 520.0)];
        let paper = [
            (130.0, 90.0),
            (600.0, 105.0),
            (585.0, 450.0),
            (120.0, 430.0),
        ];
        let found = detect(&nested_white_base_picture(720, 540, base, paper)).expect("a sheet");
        assert!(error(&found, &paper) < 5.0, "{found:?}");
    }

    #[test]
    fn a_table_rule_cannot_crop_a_title_off_a_clipped_sheet() {
        let (w, h) = (720, 540);
        let mut data = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let mut gray = if x < 610 && (60..490).contains(&y) {
                    218
                } else {
                    65
                };
                if x < 550 && (72..478).contains(&y) {
                    gray = 207;
                }
                for left in [96, 360] {
                    if (left..=left + 135).contains(&x)
                        && (133..=427).contains(&y)
                        && ((x - left) % 27 <= 1 || (y - 133) % 98 <= 1)
                    {
                        gray = 43;
                    }
                }
                if (32..38).contains(&x) && (222..284).contains(&y) {
                    gray = 42;
                }
                data.extend_from_slice(&[gray, gray, gray, 255]);
            }
        }
        let found = detect(&Pixels {
            width: w as u32,
            height: h as u32,
            data,
        })
        .expect("找到可见纸面");
        assert!(found.0[0].0 <= 32.0 && found.0[3].0 <= 32.0, "{found:?}");
        assert!(found.0[1].0 >= 495.0 && found.0[2].0 >= 495.0, "{found:?}");
        assert!(found.0[0].1 < 133.0 && found.0[2].1 > 427.0, "{found:?}");
    }

    #[test]
    fn a_single_continued_edge_does_not_expand_the_crop() {
        // 左上边界延伸到画外，左下角外侧却没有相应的亮度阶跃。
        let (w, h) = (160, 100);
        let mut full = vec![32; w * h];
        for y in 20..h {
            for x in 0..140 {
                if y < 80 || x < 36 {
                    full[y * w + x] = 220;
                }
            }
        }
        let quad = Quad([(40.0, 20.0), (140.0, 20.0), (140.0, 80.0), (40.0, 80.0)]);
        assert_eq!(extend_clipped_side(&full, w, h, quad, 1.0), quad);
    }

    #[test]
    fn an_empty_desk_has_no_sheet() {
        for seed in 0..3 {
            assert_eq!(detect(&synth::desk(640, 480, seed)), None);
        }
    }

    #[test]
    fn a_sheet_partly_out_of_sight_is_not_taken() {
        let corners = [
            (400.0, 100.0),
            (1100.0, 120.0),
            (1080.0, 600.0),
            (380.0, 580.0),
        ];
        assert_eq!(
            detect(&synth::picture(800, 600, &sheet(corners, 1.0), 6)),
            None
        );
    }

    #[test]
    fn a_sheet_too_small_is_not_taken() {
        let s = Sheet::upright(300.0, 200.0, 90.0, 70.0);
        assert_eq!(detect(&synth::picture(800, 600, &s, 7)), None);
    }

    #[test]
    fn tiny_or_short_pictures_have_no_sheet() {
        let tiny = synth::desk(8, 8, 0);
        assert_eq!(detect(&tiny), None);
        let mut short = synth::desk(64, 64, 0);
        short.data.truncate(100);
        assert_eq!(detect(&short), None);
    }

    #[test]
    fn lines_cross_where_they_should() {
        let a = Line::new(0.0, 10.0); // x = 10
        let b = Line::new(PI / 2.0, 20.0); // y = 20
        let (x, y) = a.meet(&b).unwrap();
        assert!((x - 10.0).abs() < 1e-4 && (y - 20.0).abs() < 1e-4);
        assert!(a.meet(&Line::new(0.0, 30.0)).is_none());
        // The same line seen from the other side.
        assert!(Line::new(0.01, 50.0).same_as(&Line::new(PI - 0.01, -50.0)));
    }

    /// How long the work takes on the presenter's largest picture:
    /// cargo test --release --lib detect_cost -- --ignored --nocapture
    #[test]
    #[ignore]
    fn detect_cost() {
        let corners = [
            (800.0, 400.0),
            (2500.0, 450.0),
            (2450.0, 2000.0),
            (760.0, 1950.0),
        ];
        let picture = synth::picture(3264, 2448, &sheet(corners, 0.7), 1);
        let started = std::time::Instant::now();
        let found = detect(&picture).expect("a sheet");
        let detected = started.elapsed();
        let flat = crate::doc_scan::rectify(&picture, &found).unwrap();
        let rectified = started.elapsed();
        let _ = crate::doc_scan::enhance(&flat, crate::doc_scan::Kind::Text);
        println!(
            "detect {detected:?}, rectify {:?}, enhance {:?}",
            rectified - detected,
            started.elapsed() - rectified
        );
    }

    /// A real photo of a sheet: `EASICAM_DOC_SCAN_FIXTURE=<jpg or png> cargo
    /// test --release --lib doc_scan_fixture -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn doc_scan_fixture() {
        let path = std::env::var("EASICAM_DOC_SCAN_FIXTURE").expect("EASICAM_DOC_SCAN_FIXTURE");
        let picture = crate::storage::Store::load_pixels(std::path::Path::new(&path)).unwrap();
        let started = std::time::Instant::now();
        let found = detect(&picture);
        println!(
            "{}x{}: {found:?} in {:?}",
            picture.width,
            picture.height,
            started.elapsed()
        );
    }
}
