//! Serializable, platform-independent presenter session state.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

mod strokes;
pub use strokes::Strokes;

pub const MIN_ZOOM: f32 = 0.1;
pub const MAX_ZOOM: f32 = 16.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Source {
    Live,
    Photo(u64),
}

/// Saved as `[x, y]`, which keeps a board of ink a fraction of the size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(from = "SavedPoint", into = "[f32; 2]")]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

/// Older recovery files spelled points out as `{"x": .., "y": ..}`.
#[derive(Deserialize)]
#[serde(untagged)]
enum SavedPoint {
    Pair([f32; 2]),
    Named { x: f32, y: f32 },
}

impl From<SavedPoint> for Point {
    fn from(p: SavedPoint) -> Self {
        match p {
            SavedPoint::Pair([x, y]) | SavedPoint::Named { x, y } => Self { x, y },
        }
    }
}

impl From<Point> for [f32; 2] {
    fn from(p: Point) -> Self {
        [p.x, p.y]
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Stroke {
    pub points: Vec<Point>,
    /// Pen pressure (0..=1) at each point, when the pen reported it; the width
    /// then varies along the stroke (see [`pressure_scale`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pressure: Vec<f32>,
    pub color: u32,
    pub width: f32,
    /// 被擦断的笔画从原落点起已经走过的距离，以图像坐标保存。
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) start_distance: f32,
    /// Unique while the program runs, so a drawing of finished strokes can be
    /// reused for as long as the same strokes are on the board.
    #[serde(skip, default = "stroke_id")]
    pub id: u64,
}

/// 保留原始点集范围和最大压感半径。擦除时的最小半径要按当时的缩放再算。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct StrokeBounds {
    pub min: Point,
    pub max: Point,
    pub radius: f32,
}

impl Stroke {
    fn bounds(&self) -> Option<StrokeBounds> {
        let mut min = *self.points.first()?;
        let mut max = min;
        for &Point { x, y } in &self.points {
            if !(x.is_finite() && y.is_finite()) {
                return None;
            }
            min.x = min.x.min(x);
            min.y = min.y.min(y);
            max.x = max.x.max(x);
            max.y = max.y.max(y);
        }
        Some(StrokeBounds {
            min,
            max,
            radius: self.width.max(0.0) * 0.5 * pressure_scale(1.0),
        })
    }
}

fn is_zero(value: &f32) -> bool {
    *value == 0.0
}

/// How pressure (0..=1) scales a stroke's width: 0.25 to 1.75 times, 1 at half
/// pressure, as WPF ink (and so the original's board) draws it.
pub fn pressure_scale(pressure: f32) -> f32 {
    0.25 + 1.5 * pressure.clamp(0.0, 1.0)
}

/// 绘制墨迹的拟合容差（屏幕像素）。
pub(crate) const INK_TOLERANCE: f32 = 0.25;

pub(crate) fn ink_taper_width(width: f32, tolerance: f32) -> f32 {
    width.max(tolerance)
}

pub(crate) fn ink_taper_factor(distance: f32, taper: f32) -> f32 {
    0.15 + 0.85 * (distance / taper).min(1.0)
}

fn stroke_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct EraseSweep(u64);

impl EraseSweep {
    pub(crate) fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// One undoable change to the strokes, keeping only what it took away.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
enum Edit {
    /// A stroke was added at the end.
    Added,
    /// These strokes were erased, with their positions before the erase, in
    /// order. Files from before erasing cut strokes keep these.
    Erased(Vec<(usize, Stroke)>),
    /// The eraser cut these strokes, with their positions before, in order;
    /// what was left of them is at `added` after, in order.
    Cut {
        removed: Vec<(usize, Stroke)>,
        added: Vec<usize>,
        #[serde(skip)]
        sweep: Option<EraseSweep>,
    },
    /// Every stroke was cleared.
    Cleared(Vec<Stroke>),
}

/// Undo steps kept for each picture.
const UNDO_LIMIT: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Area {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Area {
    pub const FULL: Self = Self {
        x: 0.0,
        y: 0.0,
        w: 1.0,
        h: 1.0,
    };
    pub const LEFT: Self = Self {
        x: 0.0,
        y: 0.0,
        w: 0.5,
        h: 1.0,
    };
    pub const RIGHT: Self = Self {
        x: 0.5,
        y: 0.0,
        w: 0.5,
        h: 1.0,
    };
    pub const TOP_LEFT: Self = Self {
        x: 0.0,
        y: 0.0,
        w: 0.5,
        h: 0.5,
    };
    pub const TOP_RIGHT: Self = Self {
        x: 0.5,
        y: 0.0,
        w: 0.5,
        h: 0.5,
    };
    pub const BOTTOM_LEFT: Self = Self {
        x: 0.0,
        y: 0.5,
        w: 0.5,
        h: 0.5,
    };
    pub const BOTTOM_RIGHT: Self = Self {
        x: 0.5,
        y: 0.5,
        w: 0.5,
        h: 0.5,
    };

    fn valid(self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.w.is_finite()
            && self.h.is_finite()
            && self.x >= 0.0
            && self.y >= 0.0
            && self.w > 0.0
            && self.h > 0.0
            && self.x + self.w <= 1.00001
            && self.y + self.h <= 1.00001
    }

    fn overlaps(self, other: Self) -> bool {
        self.x < other.x + other.w - 1e-5
            && other.x < self.x + self.w - 1e-5
            && self.y < other.y + other.h - 1e-5
            && other.y < self.y + self.h - 1e-5
    }

    fn is_full(self) -> bool {
        (self.x).abs() < 1e-5
            && (self.y).abs() < 1e-5
            && (self.w - 1.0).abs() < 1e-5
            && (self.h - 1.0).abs() < 1e-5
    }
    fn is_half(self) -> bool {
        (self.w - 0.5).abs() < 1e-5
            && (self.h - 1.0).abs() < 1e-5
            && (self.x < 1e-5 || (self.x - 0.5).abs() < 1e-5)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ViewTransform {
    pub zoom: f32,
    pub pan_x: f32,
    pub pan_y: f32,
    pub quarter_turns: u8,
    pub mirror: bool,
}

impl Default for ViewTransform {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            quarter_turns: 0,
            mirror: false,
        }
    }
}

impl ViewTransform {
    pub fn set_zoom(&mut self, zoom: f32) {
        self.zoom = if zoom.is_finite() {
            zoom.clamp(MIN_ZOOM, MAX_ZOOM)
        } else {
            1.0
        };
    }

    /// 同一画面所有笔迹和触点共用正逆变换。旋转只会交换坐标轴或改变方向。
    pub(crate) fn projection(
        &self,
        image_width: f32,
        image_height: f32,
        screen_width: f32,
        screen_height: f32,
    ) -> Projection {
        let (w, h) = (image_width.max(1.), image_height.max(1.));
        let (swap, mut sx, sy) = match self.quarter_turns % 4 {
            1 => (true, 1., -1.),
            2 => (false, -1., -1.),
            3 => (true, -1., 1.),
            _ => (false, 1., 1.),
        };
        if self.mirror {
            sx = -sx;
        }
        let (rw, rh) = if swap { (h, w) } else { (w, h) };
        let scale =
            (screen_width / rw).min(screen_height / rh) * self.zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        Projection {
            image_center: Point {
                x: w * 0.5,
                y: h * 0.5,
            },
            screen_center: Point {
                x: screen_width * 0.5 + self.pan_x,
                y: screen_height * 0.5 + self.pan_y,
            },
            x_scale: sx * scale,
            y_scale: sy * scale,
            swap,
        }
    }

    /// 将原图坐标换算到以视口左上角为原点的屏幕坐标。
    pub fn image_to_screen(
        &self,
        image_width: f32,
        image_height: f32,
        screen_width: f32,
        screen_height: f32,
        p: Point,
    ) -> Point {
        self.projection(image_width, image_height, screen_width, screen_height)
            .project(p)
    }

    /// 相同尺寸和视图下 [`Self::image_to_screen`] 的逆变换。
    pub fn screen_to_image(
        &self,
        image_width: f32,
        image_height: f32,
        screen_width: f32,
        screen_height: f32,
        p: Point,
    ) -> Point {
        self.projection(image_width, image_height, screen_width, screen_height)
            .unproject(p)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Projection {
    image_center: Point,
    screen_center: Point,
    x_scale: f32,
    y_scale: f32,
    swap: bool,
}

impl Projection {
    pub(crate) fn scale(&self) -> f32 {
        self.x_scale.abs()
    }

    pub(crate) fn axes(&self, x: f32, y: f32) -> (f32, f32) {
        if self.swap { (y, x) } else { (x, y) }
    }

    /// 对方向向量只旋转、镜像和缩放，避免从两个大坐标相减求比例时丢失精度。
    pub(crate) fn vector(&self, dx: f32, dy: f32) -> Point {
        let (x, y) = self.axes(dx * self.x_scale, dy * self.y_scale);
        Point { x, y }
    }

    pub(crate) fn project(&self, p: Point) -> Point {
        let delta = self.vector(p.x - self.image_center.x, p.y - self.image_center.y);
        Point {
            x: self.screen_center.x + delta.x,
            y: self.screen_center.y + delta.y,
        }
    }

    pub(crate) fn unproject(&self, p: Point) -> Point {
        let (x, y) = self.axes(p.x - self.screen_center.x, p.y - self.screen_center.y);
        Point {
            x: self.image_center.x + x / self.x_scale,
            y: self.image_center.y + y / self.y_scale,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Instance {
    pub id: u64,
    pub source: Source,
    pub transform: ViewTransform,
    pub strokes: Strokes,
    /// Older files kept a full copy of the strokes per step; those are dropped.
    #[serde(default, rename = "edits")]
    history: Vec<Edit>,
    /// Strokes being drawn, with the pointer drawing each, oldest first.
    #[serde(skip)]
    pending: Vec<(u32, Stroke)>,
}

impl PartialEq for Instance {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.source == other.source
            && self.transform == other.transform
            && self.strokes == other.strokes
            && self.history == other.history
            && self.pending == other.pending
    }
}

impl Instance {
    fn new(id: u64, source: Source) -> Self {
        Self {
            id,
            source,
            transform: ViewTransform::default(),
            strokes: Strokes::default(),
            history: vec![],
            pending: vec![],
        }
    }
    #[cfg(any(windows, test))]
    pub(crate) fn ink_prefix(&self, n: usize) -> Option<(u64, u64)> {
        let last = self.strokes.get(n.checked_sub(1)?)?;
        Some((self.strokes.epoch, last.id))
    }
    fn record(&mut self, edit: Edit) {
        if self.history.len() >= UNDO_LIMIT {
            self.history.remove(0);
        }
        self.history.push(edit);
    }
    /// Start the stroke drawn by `pointer`; several pointers can draw at once.
    pub fn pen_begin(
        &mut self,
        pointer: u32,
        point: Point,
        color: u32,
        width: f32,
        pressure: Option<f32>,
    ) {
        self.cancel_stroke(pointer);
        let stroke = Stroke {
            points: vec![point],
            pressure: pressure.into_iter().collect(),
            color,
            width: width.max(0.1),
            start_distance: 0.0,
            id: stroke_id(),
        };
        self.pending.push((pointer, stroke));
    }
    /// 缺失的压感沿用上一点。首个有效压感也用于其之前的起笔点。
    pub fn pen_append(&mut self, pointer: u32, point: Point, pressure: Option<f32>) {
        if let Some((_, s)) = self.pending.iter_mut().find(|(p, _)| *p == pointer) {
            s.points.push(point);
            if let Some(&last) = s.pressure.last() {
                s.pressure.push(pressure.unwrap_or(last));
            } else if let Some(pressure) = pressure {
                s.pressure.resize(s.points.len(), pressure);
            }
        }
    }
    pub(crate) fn finish_at(&mut self, pointer: u32, point: Point) {
        if let Some((_, s)) = self.pending.iter_mut().find(|(id, _)| *id == pointer)
            && let Some(last) = s.points.last_mut()
        {
            *last = point;
        }
    }
    pub fn pen_end(&mut self, pointer: u32) {
        if let Some(at) = self.pending.iter().position(|(p, _)| *p == pointer) {
            let (_, s) = self.pending.remove(at);
            self.record(Edit::Added);
            self.strokes.push_finished(s);
        }
    }
    pub fn cancel_stroke(&mut self, pointer: u32) {
        self.pending.retain(|(p, _)| *p != pointer);
    }
    pub fn cancel_strokes(&mut self) {
        self.pending.clear();
    }
    pub fn clear(&mut self) {
        self.cancel_strokes();
        if !self.strokes.is_empty() {
            let all = std::mem::take(&mut self.strokes).items;
            self.record(Edit::Cleared(all));
        }
    }
    pub fn undo(&mut self) -> bool {
        let Some(edit) = self.history.pop() else {
            return false;
        };
        // 撤销之后继续擦时另起一步，不能回头合并更早的编辑。
        if let Some(Edit::Cut { sweep, .. }) = self.history.last_mut() {
            *sweep = None;
        }
        match edit {
            Edit::Added => self.strokes.pop_finished(),
            Edit::Erased(erased) => self.strokes.restore(erased, vec![]),
            Edit::Cleared(mut all) => {
                all.append(&mut self.strokes.items);
                self.strokes = all.into();
            }
            Edit::Cut { removed, added, .. } => self.strokes.restore(removed, added),
        }
        true
    }
    pub fn can_undo(&self) -> bool {
        !self.history.is_empty()
    }

    /// Erases what an upright box covers moving straight from `from` to `to`,
    /// `half` its width and height, in image units: the strokes it touches are
    /// cut, and what lies outside it is kept, as the original's point eraser
    /// does. With `more` this is part of the cut just before it, when nothing
    /// came between: one sweep of the eraser is one step to undo. Returns how
    /// many strokes it cut.
    pub fn erase(&mut self, from: Point, to: Point, half: (f32, f32), more: bool) -> usize {
        self.erase_box(from, to, half, None, more, INK_TOLERANCE)
    }

    /// 同一触点连续命中的编辑可以合并，交错的编辑各自撤销。
    pub(crate) fn erase_sweep(
        &mut self,
        from: Point,
        to: Point,
        half: (f32, f32),
        sweep: EraseSweep,
        tolerance: f32,
    ) {
        self.erase_box(from, to, half, Some(sweep), true, tolerance);
    }

    fn erase_box(
        &mut self,
        from: Point,
        to: Point,
        half: (f32, f32),
        sweep: Option<EraseSweep>,
        more: bool,
        tolerance: f32,
    ) -> usize {
        let ground = Swept::new(from, to, half);
        self.strokes.ensure_bounds();
        let cuts: Vec<_> = self
            .strokes
            .candidates(&ground, tolerance)
            .filter_map(|at| cut(&self.strokes[at], &ground, tolerance).map(|pieces| (at, pieces)))
            .collect();
        if cuts.is_empty() {
            return 0;
        }
        let n = cuts.len();
        // Strokes the cut before took out, by where they were, and where what
        // it left of them is now.
        let last = self.history.pop_if(|e| {
            more && matches!(e, Edit::Cut { sweep: previous, .. } if *previous == sweep)
        });
        let (mut removed, mut before) = match last {
            Some(Edit::Cut { removed, added, .. }) => (removed, added),
            _ => (vec![], vec![]),
        };
        // 损坏的恢复记录中，首个乱序或越界位置之后的片段无法与现有笔画对应。
        if let Some(at) = before.windows(2).position(|pair| pair[0] >= pair[1]) {
            before.truncate(at + 1);
        }
        before.truncate(before.partition_point(|at| *at < self.strokes.len()));
        // 沿着先前的片段和原笔画位置各走一遍。再次切到同一步产生的片段时，
        // 只替换片段位置，不重复保存已经被切过的原笔画。
        let mut taken = Vec::new();
        let mut added = Vec::with_capacity(before.len() + n);
        let mut previous = 0;
        let mut missing = 0;
        let mut inserted = 0;
        let changes = self.strokes.replace_cuts(cuts);
        for (index, (at, stroke, count)) in changes.into_iter().enumerate() {
            while previous < before.len() && before[previous] < at {
                added.push(before[previous] - index + inserted);
                previous += 1;
            }
            if before.get(previous) == Some(&at) {
                previous += 1;
            } else {
                let mut original = at - previous + missing;
                while missing < removed.len() && removed[missing].0 <= original {
                    missing += 1;
                    original += 1;
                }
                taken.push((original, stroke));
            }
            let pos = at - index + inserted;
            added.extend(pos..pos + count);
            inserted += count;
        }
        added.extend(before[previous..].iter().map(|at| at - n + inserted));
        if !taken.is_empty() {
            removed.extend(taken);
            removed.sort_by_key(|(at, _)| *at);
        }
        self.record(Edit::Cut {
            removed,
            added,
            sweep,
        });
        n
    }

    /// The strokes being drawn with their pointers, oldest first; they come
    /// last in [`Self::visible_strokes`].
    pub fn pending(&self) -> impl Iterator<Item = (u32, &Stroke)> {
        self.pending.iter().map(|(p, s)| (*p, s))
    }
    pub fn visible_strokes(&self) -> impl Iterator<Item = &Stroke> {
        self.strokes
            .iter()
            .chain(self.pending.iter().map(|(_, s)| s))
    }
}

/// The ground an upright box covers moving in a straight line: the box at both
/// ends and all between, as the half-planes `n . p <= d` (unit normals) of its
/// edges, which run along the axes and along the way it moves.
struct Swept {
    planes: [(f64, f64, f64); 6],
    count: usize,
    bounds: Option<[f64; 4]>,
}

impl Swept {
    fn new(from: Point, to: Point, (hx, hy): (f32, f32)) -> Self {
        let (hx, hy) = (hx.max(0.0) as f64, hy.max(0.0) as f64);
        let (fx, fy, tx, ty) = (from.x as f64, from.y as f64, to.x as f64, to.y as f64);
        let mut planes = [(0.0, 0.0, 0.0); 6];
        planes[..4].copy_from_slice(&[
            (1.0, 0.0, fx.max(tx) + hx),
            (-1.0, 0.0, hx - fx.min(tx)),
            (0.0, 1.0, fy.max(ty) + hy),
            (0.0, -1.0, hy - fy.min(ty)),
        ]);
        let (dx, dy) = (tx - fx, ty - fy);
        let len = dx.hypot(dy);
        let count = if len > 1e-9 {
            let (nx, ny) = (-dy / len, dx / len);
            let reach = hx * nx.abs() + hy * ny.abs();
            let d = nx * fx + ny * fy;
            planes[4] = (nx, ny, d + reach);
            planes[5] = (-nx, -ny, reach - d);
            6
        } else {
            4
        };
        let bounds = (fx.is_finite()
            && fy.is_finite()
            && tx.is_finite()
            && ty.is_finite()
            && hx.is_finite()
            && hy.is_finite())
        .then_some([
            fx.min(tx) - hx,
            fy.min(ty) - hy,
            fx.max(tx) + hx,
            fy.max(ty) + hy,
        ]);
        Self {
            planes,
            count,
            bounds,
        }
    }

    fn may_intersect(&self, stroke: Option<StrokeBounds>, tolerance: f32) -> bool {
        let (Some(stroke), Some([left, top, right, bottom])) = (stroke, self.bounds) else {
            // 几何数据无效或为空时，交给精确算法处理。
            return true;
        };
        let margin = f64::from(stroke.radius.max(tolerance * (0.1 / INK_TOLERANCE)));
        f64::from(stroke.max.x) + margin >= left
            && f64::from(stroke.min.x) - margin <= right
            && f64::from(stroke.max.y) + margin >= top
            && f64::from(stroke.min.y) - margin <= bottom
    }

    /// The part of the segment from `a` to `b` that comes within `ra` (at `a`)
    /// to `rb` (at `b`, straight between) of the ground, as how far along it
    /// starts and ends; corners count a little more than that.
    fn clip(&self, a: Point, b: Point, ra: f32, rb: f32) -> Option<(f32, f32)> {
        let (ax, ay, ra) = (a.x as f64, a.y as f64, ra as f64);
        let (dx, dy, dr) = (b.x as f64 - ax, b.y as f64 - ay, rb as f64 - ra);
        let (mut t0, mut t1) = (0.0f64, 1.0f64);
        for &(nx, ny, d) in &self.planes[..self.count] {
            // Inside this edge while along + t * slope <= 0.
            let along = nx * ax + ny * ay - d - ra;
            let slope = nx * dx + ny * dy - dr;
            if slope == 0.0 {
                if along > 0.0 {
                    return None;
                }
            } else if slope > 0.0 {
                t1 = t1.min(-along / slope);
            } else {
                t0 = t0.max(-along / slope);
            }
            if t0 > t1 {
                return None;
            }
        }
        Some((t0 as f32, t1 as f32))
    }
}

/// Pieces of a cut stroke shorter than this (image units) go with the rest.
const SHORTEST_PIECE: f32 = 0.5;
/// The eraser touching ink for less than this (image units) misses it: a
/// piece it left, whose end lies on its edge, stays as it is while it rests
/// there, and rounding leaves no slivers.
const GRAZE: f32 = 0.01;

/// 计算擦除后的笔画片段。未碰到墨迹时返回 `None`。
fn cut(stroke: &Stroke, ground: &Swept, tolerance: f32) -> Option<Vec<Stroke>> {
    let points = &stroke.points;
    let pressure = |k: usize| stroke.pressure.get(k).or(stroke.pressure.last()).copied();
    let radius = |p: Option<f32>| stroke.width.max(0.0) * 0.5 * p.map_or(1.0, pressure_scale);
    let min_radius = tolerance * (0.1 / INK_TOLERANCE);
    match points.len() {
        0 => return None,
        1 => {
            let r = radius(pressure(0)).max(min_radius);
            return ground.clip(points[0], points[0], r, r).map(|_| vec![]);
        }
        _ => {}
    }
    // 只保存待保留点的范围和两个插值端点。没有实际命中时不分配临时点集。
    let finish = |pieces: &mut Vec<Stroke>,
                  range: std::ops::Range<usize>,
                  head: Option<(Point, Option<f32>)>,
                  tail: Option<(Point, Option<f32>)>,
                  start_distance| {
        let count = range.len() + usize::from(head.is_some()) + usize::from(tail.is_some());
        if count < 2 {
            return;
        }
        let mut kept = Vec::with_capacity(count);
        kept.extend(head.map(|p| p.0));
        kept.extend_from_slice(&points[range.clone()]);
        kept.extend(tail.map(|p| p.0));
        let length: f32 = kept.windows(2).map(|w| distance(w[0], w[1])).sum();
        if length >= SHORTEST_PIECE {
            let mut values = Vec::new();
            if !stroke.pressure.is_empty() {
                values.reserve(count);
                values.extend(head.and_then(|p| p.1));
                values.extend(range.filter_map(pressure));
                values.extend(tail.and_then(|p| p.1));
            }
            pieces.push(Stroke {
                points: kept,
                pressure: values,
                color: stroke.color,
                width: stroke.width,
                start_distance,
                id: stroke_id(),
            });
        }
    };
    let mut pieces = Vec::new();
    let mut first = 0;
    let mut head = None;
    let mut traveled = stroke.start_distance;
    let mut piece_start = traveled;
    let taper = ink_taper_width(stroke.width, tolerance);
    let tapers = traveled < taper
        && points[1..]
            .iter()
            .any(|&p| distance(points[0], p) > tolerance);
    // 损坏的恢复文件可能含有极端坐标，片段的起笔距离仍需可序列化。
    let advance = |distance: f32, segment: f32| (distance + segment).min(f32::MAX);
    // 长斜线常与橡皮的外框重叠，但实际相交的线段很少。
    // 对两个端点都在同一条边外的线段，只累加行程，不做逐边裁剪和压感插值。
    let max_radius = f64::from(radius(Some(1.0)).max(min_radius));
    let [left, top, right, bottom] = ground
        .bounds
        .map(|[l, t, r, b]| {
            [
                (l - max_radius) as f32,
                (t - max_radius) as f32,
                (r + max_radius) as f32,
                (b + max_radius) as f32,
            ]
        })
        .unwrap_or([
            f32::NEG_INFINITY,
            f32::NEG_INFINITY,
            f32::INFINITY,
            f32::INFINITY,
        ]);
    for k in 0..points.len() - 1 {
        let (a, b) = (points[k], points[k + 1]);
        let len = distance(a, b);
        let next = advance(traveled, len);
        if traveled >= taper
            && (a.x < left && b.x < left
                || a.x > right && b.x > right
                || a.y < top && b.y < top
                || a.y > bottom && b.y > bottom)
        {
            traveled = next;
            continue;
        }
        let (pa, pb) = (pressure(k), pressure(k + 1));
        let at = |t: f32| {
            let p = Point {
                x: a.x + (b.x - a.x) * t,
                y: a.y + (b.y - a.y) * t,
            };
            (p, pa.zip(pb).map(|(pa, pb)| pa + (pb - pa) * t))
        };
        let mut ra = radius(pa);
        let mut rb = radius(pb);
        let hit = if tapers && traveled < taper {
            ra *= ink_taper_factor(traveled, taper);
            if next > taper {
                // 首段可能跨过渐粗范围，和绘制一样在到达正常线宽处断成两段。
                let t = (taper - traveled) / len;
                let (middle, p) = at(t);
                let rm = radius(p).max(min_radius);
                let left = ground
                    .clip(a, middle, ra.max(min_radius), rm)
                    .map(|(t0, t1)| (t0 * t, t1 * t));
                let right = ground
                    .clip(middle, b, rm, rb.max(min_radius))
                    .map(|(t0, t1)| (t + t0 * (1.0 - t), t + t1 * (1.0 - t)));
                match (left, right) {
                    (Some((t0, _)), Some((_, t1))) => Some((t0, t1)),
                    (left, right) => left.or(right),
                }
            } else {
                rb *= ink_taper_factor(next, taper);
                ground.clip(a, b, ra.max(min_radius), rb.max(min_radius))
            }
        } else {
            ground.clip(a, b, ra.max(min_radius), rb.max(min_radius))
        };
        let hit = hit.and_then(|(t0, t1)| {
            if len <= GRAZE {
                return Some((0.0, 1.0));
            }
            let t0 = if t0 * len < GRAZE { 0.0 } else { t0 };
            let t1 = if (1.0 - t1) * len < GRAZE { 1.0 } else { t1 };
            ((t1 - t0) * len >= GRAZE).then_some((t0, t1))
        });
        if let Some((t0, t1)) = hit {
            let tail = (t0 > 0.0).then(|| at(t0));
            finish(&mut pieces, first..k + 1, head, tail, piece_start);
            first = k + 1;
            head = (t1 < 1.0).then(|| at(t1));
            piece_start = if head.is_some() {
                advance(traveled, len * t1)
            } else {
                next
            };
        }
        traveled = next;
    }
    if first == 0 {
        return None;
    }
    finish(&mut pieces, first..points.len(), head, None, piece_start);
    Some(pieces)
}
fn distance(a: Point, b: Point) -> f32 {
    ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Cell {
    pub instance: Instance,
    pub area: Area,
}
impl Cell {
    pub fn id(&self) -> u64 {
        self.instance.id
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(from = "LoadedSession")]
pub struct Session {
    next_id: u64,
    current_source: Source,
    live: Instance,
    photos: BTreeMap<u64, Instance>,
    pub comparison_active: bool,
    cells: Vec<Cell>,
    active_cell: Option<u64>,
    fullscreen: Option<(u64, Vec<(u64, Area)>)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionError {
    Full,
    DuplicateLive,
    MissingCell,
    InvalidArea,
    CannotReflow,
}

impl Default for Session {
    fn default() -> Self {
        Self::new()
    }
}
impl Session {
    pub fn new() -> Self {
        Self {
            next_id: 2,
            current_source: Source::Live,
            live: Instance::new(1, Source::Live),
            photos: BTreeMap::new(),
            comparison_active: false,
            cells: vec![],
            active_cell: None,
            fullscreen: None,
        }
    }
    fn id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        id
    }
    fn ensure_photo(&mut self, id: u64) {
        if !self.photos.contains_key(&id) {
            let n = self.id();
            self.photos.insert(id, Instance::new(n, Source::Photo(id)));
        }
    }
    fn single_mut(&mut self) -> &mut Instance {
        match self.current_source {
            Source::Live => &mut self.live,
            Source::Photo(id) => self
                .photos
                .get_mut(&id)
                .expect("photo instance initialized"),
        }
    }
    fn single(&self) -> &Instance {
        match self.current_source {
            Source::Live => &self.live,
            Source::Photo(id) => self.photos.get(&id).expect("photo instance initialized"),
        }
    }
    pub fn set_source(&mut self, source: Source) {
        if let Source::Photo(id) = source {
            self.ensure_photo(id);
        }
        self.current_source = source;
        self.comparison_active = false;
    }
    pub fn current(&self) -> &Instance {
        if self.comparison_active {
            self.active_cell
                .and_then(|id| self.cells.iter().find(|c| c.id() == id))
                .map(|c| &c.instance)
                .unwrap_or_else(|| self.single())
        } else {
            self.single()
        }
    }
    /// The picture with instance `id`: the live view, a photo or a cell.
    pub fn instance(&self, id: u64) -> Option<&Instance> {
        if self.live.id == id {
            return Some(&self.live);
        }
        if let Some(c) = self.cells.iter().find(|c| c.id() == id) {
            return Some(&c.instance);
        }
        self.photos.values().find(|i| i.id == id)
    }
    pub fn instance_mut(&mut self, id: u64) -> Option<&mut Instance> {
        if self.live.id == id {
            return Some(&mut self.live);
        }
        if let Some(c) = self.cells.iter_mut().find(|c| c.id() == id) {
            return Some(&mut c.instance);
        }
        self.photos.values_mut().find(|i| i.id == id)
    }
    pub fn current_mut(&mut self) -> &mut Instance {
        if self.comparison_active
            && let Some(i) = self
                .active_cell
                .and_then(|id| self.cells.iter().position(|c| c.id() == id))
        {
            return &mut self.cells[i].instance;
        }
        self.single_mut()
    }
    pub fn add_comparison(&mut self, source: Source) -> Result<u64, SessionError> {
        if self.cells.len() >= 4 {
            return Err(SessionError::Full);
        }
        if source == Source::Live && self.cells.iter().any(|c| c.instance.source == Source::Live) {
            return Err(SessionError::DuplicateLive);
        }
        self.exit_fullscreen();
        if let Source::Photo(id) = source {
            self.ensure_photo(id);
        }
        let id = self.id();
        let area = if self.cells.is_empty() {
            Area::LEFT
        } else if self.cells.len() == 1 {
            self.cells[0].area = Area::LEFT;
            Area::RIGHT
        } else if self.cells.len() == 2 {
            self.cells[0].area = Area::TOP_LEFT;
            self.cells[1].area = Area::TOP_RIGHT;
            Area::BOTTOM_LEFT
        } else {
            let quarters = [
                Area::TOP_LEFT,
                Area::TOP_RIGHT,
                Area::BOTTOM_LEFT,
                Area::BOTTOM_RIGHT,
            ];
            if let Some(free) = quarters
                .iter()
                .find(|area| self.cells.iter().all(|c| !area.overlaps(c.area)))
            {
                *free
            } else {
                // A half-screen cell must shrink before four cells can fit.
                for (cell, area) in self.cells.iter_mut().zip(quarters) {
                    cell.area = area;
                }
                Area::BOTTOM_RIGHT
            }
        };
        self.cells.push(Cell {
            instance: Instance::new(id, source),
            area,
        });
        self.active_cell = Some(id);
        self.comparison_active = true;
        Ok(id)
    }
    pub fn enter_compare(&mut self) {
        if self.cells.is_empty() {
            let source = self.current_source;
            let _ = self.add_comparison(source);
        }
        self.comparison_active = !self.cells.is_empty();
    }
    pub fn exit_compare(&mut self) {
        self.comparison_active = false;
    }
    pub fn select_cell(&mut self, id: u64) -> bool {
        if self.cells.iter().any(|c| c.id() == id) {
            self.active_cell = Some(id);
            true
        } else {
            false
        }
    }
    pub fn cells(&self) -> &[Cell] {
        &self.cells
    }
    pub fn active_cell_id(&self) -> Option<u64> {
        self.active_cell
    }

    pub fn fullscreen_cell_id(&self) -> Option<u64> {
        self.fullscreen.as_ref().map(|(id, _)| *id)
    }

    /// 仅处理真正打开过的页面，避免删除长文档时遍历全部页码。
    #[cfg(any(windows, test))]
    pub(crate) fn forget_pages(&mut self, first: u64, pages: u32) {
        let end = first.saturating_add(u64::from(pages.saturating_sub(1)));
        let ids: Vec<_> = self.photos.range(first..=end).map(|(&id, _)| id).collect();
        for id in ids {
            self.forget_photo(id);
        }
    }

    pub fn forget_photo(&mut self, id: u64) {
        if self.current_source == Source::Photo(id) {
            self.current_source = Source::Live;
        }
        self.photos.remove(&id);
        if self.fullscreen.as_ref().is_some_and(|(cell, _)| {
            !self
                .cells
                .iter()
                .any(|item| item.id() == *cell && item.instance.source != Source::Photo(id))
        }) {
            self.fullscreen = None;
        }
        self.cells
            .retain(|cell| cell.instance.source != Source::Photo(id));
        if self
            .active_cell
            .is_some_and(|active| !self.cells.iter().any(|cell| cell.id() == active))
        {
            self.active_cell = self.cells.first().map(Cell::id);
        }
        if self.cells.is_empty() {
            self.comparison_active = false;
            self.fullscreen = None;
        }
        if let Some((_, areas)) = &mut self.fullscreen {
            areas.retain(|(cell, _)| self.cells.iter().any(|item| item.id() == *cell));
        }
    }
    pub fn remove_cell(&mut self, id: u64) -> bool {
        let Some(i) = self.cells.iter().position(|c| c.id() == id) else {
            return false;
        };
        self.cells.remove(i);
        if self.active_cell == Some(id) {
            self.active_cell = self.cells.first().map(Cell::id)
        }
        if self.cells.is_empty() {
            self.comparison_active = false
        }
        if let Some((full, areas)) = &mut self.fullscreen {
            if *full == id {
                self.fullscreen = None
            } else {
                areas.retain(|(cell_id, _)| *cell_id != id);
            }
        }
        true
    }
    pub fn enter_fullscreen(&mut self, id: u64) -> Result<(), SessionError> {
        if self.fullscreen.is_some() {
            return Err(SessionError::InvalidArea);
        }
        let Some(i) = self.cells.iter().position(|c| c.id() == id) else {
            return Err(SessionError::MissingCell);
        };
        let areas = self.cells.iter().map(|c| (c.id(), c.area)).collect();
        self.cells[i].area = Area::FULL;
        self.fullscreen = Some((id, areas));
        self.active_cell = Some(id);
        self.comparison_active = true;
        Ok(())
    }
    pub fn exit_fullscreen(&mut self) -> bool {
        let Some((id, areas)) = self.fullscreen.take() else {
            return false;
        };
        for c in &mut self.cells {
            if let Some((_, area)) = areas.iter().find(|(cell_id, _)| *cell_id == c.id()) {
                c.area = *area;
            }
        }
        self.active_cell = Some(id);
        true
    }
    /// Applies a normalized drop target. Invalid or unplaceable targets leave all cells unchanged.
    pub fn apply_drop(&mut self, id: u64, target: Area) -> Result<(), SessionError> {
        if self.fullscreen.is_some() {
            return Err(SessionError::InvalidArea);
        }
        if !target.valid() {
            return Err(SessionError::InvalidArea);
        }
        let Some(src) = self.cells.iter().position(|c| c.id() == id) else {
            return Err(SessionError::MissingCell);
        };
        if target.is_full() {
            return self.enter_fullscreen(id);
        }
        // 半屏只能和另外两格共存，四格时连占用一格的落点也不能交换。
        if target.is_half() && self.cells.len() > 3 {
            return Err(SessionError::CannotReflow);
        }
        let overlaps: Vec<usize> = self
            .cells
            .iter()
            .enumerate()
            .filter(|(i, c)| *i != src && target.overlaps(c.area))
            .map(|(i, _)| i)
            .collect();
        if overlaps.len() == 1 {
            let old = self.cells[src].area;
            let other_old = self.cells[overlaps[0]].area;
            self.cells[src].area = other_old;
            self.cells[overlaps[0]].area = old;
            if self.cells.iter().enumerate().any(|(i, a)| {
                self.cells
                    .iter()
                    .enumerate()
                    .any(|(j, b)| i < j && a.area.overlaps(b.area))
            }) {
                self.cells[src].area = old;
                self.cells[overlaps[0]].area = other_old;
                return Err(SessionError::CannotReflow);
            }
            return Ok(());
        }
        if target.is_half() && overlaps.len() > 1 {
            let other = if target.x < 0.25 {
                Area::RIGHT
            } else {
                Area::LEFT
            };
            let qs = if other.x < 0.25 {
                [Area::TOP_LEFT, Area::BOTTOM_LEFT]
            } else {
                [Area::TOP_RIGHT, Area::BOTTOM_RIGHT]
            };
            let mut rest: Vec<usize> = (0..self.cells.len()).filter(|i| *i != src).collect();
            rest.sort_by(|a, b| {
                self.cells[*a]
                    .area
                    .y
                    .total_cmp(&self.cells[*b].area.y)
                    .then(self.cells[*a].area.x.total_cmp(&self.cells[*b].area.x))
            });
            if rest.len() > 2 {
                return Err(SessionError::CannotReflow);
            }
            self.cells[src].area = target;
            for (n, i) in rest.into_iter().enumerate() {
                self.cells[i].area = qs[n]
            }
            if self.cells.iter().enumerate().any(|(i, a)| {
                self.cells
                    .iter()
                    .enumerate()
                    .any(|(j, b)| i < j && a.area.overlaps(b.area))
            }) {
                return Err(SessionError::CannotReflow);
            }
            return Ok(());
        }
        self.cells[src].area = target;
        Ok(())
    }
}

/// A session as a recovery file holds it, before [`Session::repair`].
#[derive(Deserialize)]
struct LoadedSession {
    next_id: u64,
    current_source: Source,
    live: Instance,
    photos: BTreeMap<u64, Instance>,
    comparison_active: bool,
    cells: Vec<Cell>,
    active_cell: Option<u64>,
    fullscreen: Option<(u64, Vec<(u64, Area)>)>,
}

impl From<LoadedSession> for Session {
    fn from(l: LoadedSession) -> Self {
        let mut s = Self {
            next_id: l.next_id,
            current_source: l.current_source,
            live: l.live,
            photos: l.photos,
            comparison_active: l.comparison_active,
            cells: l.cells,
            active_cell: l.active_cell,
            fullscreen: l.fullscreen,
        };
        s.repair();
        s
    }
}

/// Where `n` cells go, as [`Session::add_comparison`] lays them out.
fn default_areas(n: usize) -> &'static [Area] {
    match n {
        0 => &[],
        1 => &[Area::LEFT],
        2 => &[Area::LEFT, Area::RIGHT],
        3 => &[Area::TOP_LEFT, Area::TOP_RIGHT, Area::BOTTOM_LEFT],
        _ => &[
            Area::TOP_LEFT,
            Area::TOP_RIGHT,
            Area::BOTTOM_LEFT,
            Area::BOTTOM_RIGHT,
        ],
    }
}

/// Whether `areas` lie on the board without overlapping.
fn sound_layout(areas: &[Area]) -> bool {
    areas.iter().all(|a| a.valid())
        && areas
            .iter()
            .enumerate()
            .all(|(i, a)| areas[i + 1..].iter().all(|b| !a.overlaps(*b)))
}

impl Stroke {
    /// 修复旧文件里的无效坐标、线宽和压感。
    fn repair(&mut self) {
        self.points.retain(|p| p.x.is_finite() && p.y.is_finite());
        if !(self.width.is_finite() && self.width > 0.0) {
            self.width = 2.0;
        }
        if !(self.start_distance.is_finite() && self.start_distance >= 0.0) {
            self.start_distance = 0.0;
        }
        for p in &mut self.pressure {
            *p = if p.is_finite() {
                p.clamp(0.0, 1.0)
            } else {
                0.5
            };
        }
    }
}

impl Instance {
    /// Values a damaged file may hold that ink and the view cannot use.
    fn repair(&mut self) {
        let t = &mut self.transform;
        t.set_zoom(t.zoom);
        for pan in [&mut t.pan_x, &mut t.pan_y] {
            if !pan.is_finite() {
                *pan = 0.0;
            }
        }
        t.quarter_turns %= 4;
        self.strokes.iter_mut().for_each(Stroke::repair);
        self.strokes.ensure_bounds();
        for edit in &mut self.history {
            match edit {
                Edit::Added => {}
                Edit::Erased(v) | Edit::Cut { removed: v, .. } => {
                    v.iter_mut().for_each(|(_, s)| s.repair());
                }
                Edit::Cleared(v) => v.iter_mut().for_each(Stroke::repair),
            }
        }
        let extra = self.history.len().saturating_sub(UNDO_LIMIT);
        self.history.drain(..extra);
    }
}

impl Session {
    /// Make a session read from a file keep the rules the commands keep: a
    /// damaged file may hold values the program never writes, and the window
    /// must neither panic on them nor put ink on the wrong picture.
    fn repair(&mut self) {
        for (key, i) in &mut self.photos {
            i.source = Source::Photo(*key);
        }
        // At most four cells, one of them live.
        let mut live = false;
        self.cells.retain(|c| {
            let is_live = c.instance.source == Source::Live;
            let keep = !(is_live && live);
            live |= is_live;
            keep
        });
        self.cells.truncate(4);

        // Every picture an id of its own, all below the next one.
        let mut ids: Vec<u64> = [self.live.id]
            .into_iter()
            .chain(self.photos.values().map(|i| i.id))
            .chain(self.cells.iter().map(Cell::id))
            .collect();
        let n = ids.len();
        ids.sort_unstable();
        ids.dedup();
        let top = ids.last().copied().unwrap_or(0);
        // Far from the end, so new ids never run out and repeat.
        if ids.len() != n || top >= u64::MAX / 2 || self.next_id >= u64::MAX / 2 {
            // Renumber; what referred to a cell follows its first copy.
            let mut next = 1;
            let mut fresh = || {
                next += 1;
                next - 1
            };
            self.live.id = fresh();
            for i in self.photos.values_mut() {
                i.id = fresh();
            }
            let mut renamed = BTreeMap::new();
            for c in &mut self.cells {
                let new = fresh();
                renamed.entry(c.instance.id).or_insert(new);
                c.instance.id = new;
            }
            let rename = |id: u64| renamed.get(&id).copied();
            self.active_cell = self.active_cell.and_then(rename);
            self.fullscreen = self.fullscreen.take().and_then(|(id, areas)| {
                let areas = areas
                    .into_iter()
                    .filter_map(|(cell, area)| Some((rename(cell)?, area)))
                    .collect();
                Some((rename(id)?, areas))
            });
            self.next_id = next;
        } else {
            self.next_id = self.next_id.max(top + 1);
        }
        // The shown photo, and the photo of every cell, has its instance.
        let sources: Vec<Source> = [self.current_source]
            .into_iter()
            .chain(self.cells.iter().map(|c| c.instance.source))
            .collect();
        for source in sources {
            if let Source::Photo(id) = source {
                self.ensure_photo(id);
            }
        }

        // The layout: cells on the board without overlapping, or one of them
        // full screen with the places of all of them kept.
        let cell_ids: Vec<u64> = self.cells.iter().map(Cell::id).collect();
        if let Some((full, areas)) = &mut self.fullscreen {
            let saved: Vec<Area> = cell_ids
                .iter()
                .filter_map(|id| areas.iter().find(|(c, _)| c == id).map(|(_, a)| *a))
                .collect();
            if !cell_ids.contains(full) {
                self.fullscreen = None;
            } else if saved.len() == cell_ids.len() && sound_layout(&saved) {
                *areas = cell_ids.iter().copied().zip(saved).collect();
            } else {
                *areas = cell_ids
                    .iter()
                    .copied()
                    .zip(default_areas(cell_ids.len()).iter().copied())
                    .collect();
            }
        }
        match self.fullscreen.as_ref().map(|(full, _)| *full) {
            Some(full) => {
                // The others keep their places while one fills the board.
                let saved = self
                    .fullscreen
                    .as_ref()
                    .map(|(_, a)| a.clone())
                    .unwrap_or_default();
                for (c, (_, area)) in self.cells.iter_mut().zip(saved) {
                    c.area = if c.id() == full { Area::FULL } else { area };
                }
            }
            None => {
                let areas: Vec<Area> = self.cells.iter().map(|c| c.area).collect();
                if !sound_layout(&areas) {
                    for (c, area) in self.cells.iter_mut().zip(default_areas(areas.len())) {
                        c.area = *area;
                    }
                }
            }
        }
        if self.active_cell.is_none_or(|id| !cell_ids.contains(&id)) {
            self.active_cell = self.fullscreen_cell_id().or(cell_ids.first().copied());
        }
        if self.cells.is_empty() {
            self.comparison_active = false;
        }
        self.live.repair();
        self.photos.values_mut().for_each(Instance::repair);
        for c in &mut self.cells {
            c.instance.repair();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn stroke(i: &mut Instance, x: f32) {
        i.pen_begin(0, Point { x, y: 0.0 }, 0xff00ff00, 2.0, None);
        i.pen_append(
            0,
            Point {
                x: x + 10.0,
                y: 0.0,
            },
            None,
        );
        i.pen_end(0);
    }

    #[test]
    fn ink_prefix_survives_appends_but_not_undo_or_eraser_edits() {
        let mut i = Instance::new(1, Source::Live);
        stroke(&mut i, 0.0);
        let first = i.ink_prefix(1);
        stroke(&mut i, 30.0);
        assert_eq!(i.ink_prefix(1), first);
        assert_eq!(erase_at(&mut i, 5.0, 0.0, 1.0, false), 1);
        assert_ne!(i.ink_prefix(1), first);
        assert!(i.undo());
        let restored = i.ink_prefix(1);
        assert_ne!(restored, first);
        assert!(i.undo());
        assert_ne!(i.ink_prefix(1), restored);
        i.clear();
        assert_eq!(i.ink_prefix(1), None);
    }

    #[test]
    fn erase_damage_uses_full_strokes_and_requires_uninterrupted_history() {
        let mut i = Instance::new(1, Source::Live);
        for x in [0.0, 50.0, 100.0] {
            stroke(&mut i, x);
        }
        let first = i.ink_prefix(i.strokes.len()).unwrap();
        assert_eq!(erase_at(&mut i, 5.0, 0.0, 1.0, false), 1);
        let second = i.ink_prefix(i.strokes.len()).unwrap();
        assert_eq!(erase_at(&mut i, 55.0, 0.0, 1.0, false), 1);
        let both = i.strokes.erased_since(first).unwrap();
        assert_eq!((both.min.x, both.max.x), (0.0, 60.0));
        let last = i.strokes.erased_since(second).unwrap();
        assert_eq!((last.min.x, last.max.x), (50.0, 60.0));

        // 缓存不写入恢复文件，也不能跨过外部编辑、撤销、加笔或清屏。
        let saved = serde_json::to_string(&i).unwrap();
        assert!(!saved.contains("damage") && !saved.contains("bounds"));
        let restored: Instance = serde_json::from_str(&saved).unwrap();
        assert!(restored.strokes.erased_since(first).is_none());
        let mut external = i.clone();
        external.strokes[0].points[0].y = 5.0;
        assert!(external.strokes.erased_since(first).is_none());
        let mut appended = i.clone();
        stroke(&mut appended, 500.0);
        assert!(appended.strokes.erased_since(first).is_none());
        let mut cleared = i.clone();
        cleared.clear();
        assert!(cleared.strokes.erased_since(first).is_none());
        assert!(i.undo());
        assert!(i.strokes.erased_since(first).is_none());
    }

    #[test]
    fn long_gaps_between_ink_frames_fall_back_to_full_redraw() {
        let mut i = Instance::new(1, Source::Live);
        for k in 0..100 {
            stroke(&mut i, k as f32 * 20.0);
        }
        let first = i.ink_prefix(i.strokes.len()).unwrap();
        for k in 0..80 {
            let previous = i.ink_prefix(i.strokes.len()).unwrap();
            assert_eq!(erase_at(&mut i, k as f32 * 20.0 + 5.0, 0.0, 1.0, true), 1);
            assert!(i.strokes.erased_since(previous).is_some());
        }
        assert!(i.strokes.erased_since(first).is_none());
    }

    #[test]
    fn pdf_pages_keep_separate_ink_and_forget_only_the_deleted_document() {
        let mut s = Session::new();
        s.set_source(Source::Photo(40));
        stroke(s.current_mut(), 10.);
        s.set_source(Source::Photo(41));
        assert!(s.current().strokes.is_empty());
        s.current_mut().transform.quarter_turns = 1;
        s.set_source(Source::Photo(40));
        assert_eq!(s.current().strokes.len(), 1);
        assert_eq!(s.current().transform.quarter_turns, 0);
        s.add_comparison(Source::Photo(40)).unwrap();
        s.add_comparison(Source::Photo(41)).unwrap();
        s.add_comparison(Source::Photo(42)).unwrap();
        s.forget_pages(40, 2);
        assert_eq!(s.cells().len(), 1);
        assert_eq!(s.current().source, Source::Photo(42));
        s.exit_compare();
        assert_eq!(s.current().source, Source::Live);
        s.set_source(Source::Photo(40));
        assert!(s.current().strokes.is_empty());
    }

    #[test]
    fn instances_keep_independent_ink_and_history() {
        let mut s = Session::new();
        s.set_source(Source::Photo(7));
        stroke(s.current_mut(), 0.0);
        let single = s.current().strokes.len();
        let a = s.add_comparison(Source::Photo(7)).unwrap();
        stroke(s.current_mut(), 20.0);
        let b = s.add_comparison(Source::Photo(7)).unwrap();
        stroke(s.current_mut(), 40.0);
        assert_eq!(s.cells()[0].instance.strokes.len(), 1);
        assert_eq!(s.cells()[1].instance.strokes.len(), 1);
        s.select_cell(a);
        assert!(s.current_mut().undo());
        assert!(s.current().strokes.is_empty());
        s.exit_compare();
        assert_eq!(s.current().strokes.len(), single);
        assert_ne!(a, b);
    }
    #[test]
    fn swap_fullscreen_and_invalid_reflow_preserve_layout() {
        let mut s = Session::new();
        let a = s.add_comparison(Source::Photo(1)).unwrap();
        let b = s.add_comparison(Source::Photo(2)).unwrap();
        let original: Vec<_> = s.cells().iter().map(|c| c.area).collect();
        s.apply_drop(a, Area::RIGHT).unwrap();
        assert_eq!(s.cells()[0].area, Area::RIGHT);
        assert_eq!(s.cells()[1].area, Area::LEFT);
        s.enter_fullscreen(b).unwrap();
        assert_eq!(s.cells()[1].area, Area::FULL);
        s.exit_fullscreen();
        assert_eq!(s.cells()[0].area, Area::RIGHT);
        assert_eq!(s.cells()[1].area, Area::LEFT);
        let before: Vec<_> = s.cells().iter().map(|c| c.area).collect();
        assert_eq!(
            s.apply_drop(999, Area::LEFT),
            Err(SessionError::MissingCell)
        );
        assert_eq!(
            s.apply_drop(
                a,
                Area {
                    x: 0.0,
                    y: 0.0,
                    w: 2.0,
                    h: 1.0
                }
            ),
            Err(SessionError::InvalidArea)
        );
        assert_eq!(s.cells().iter().map(|c| c.area).collect::<Vec<_>>(), before);
        let _ = original;
    }
    #[test]
    fn projection_fits_rotated_axes_and_mirrors_before_turning() {
        for (turns, x_axis, y_axis) in [
            (0, (1., 0.), (0., 1.)),
            (1, (0., 1.), (-1., 0.)),
            (2, (-1., 0.), (0., -1.)),
            (3, (0., -1.), (1., 0.)),
        ] {
            for mirror in [false, true] {
                for (zoom, expected) in [(0., MIN_ZOOM), (1., 1.), (32., MAX_ZOOM)] {
                    let t = ViewTransform {
                        zoom,
                        pan_x: 8.,
                        pan_y: -4.,
                        quarter_turns: turns,
                        mirror,
                    };
                    let map = t.projection(800., 400., 1600., 400.);
                    let scale = expected * if turns % 2 == 0 { 1. } else { 0.5 };
                    let sign = if mirror { -1. } else { 1. };
                    assert_eq!(map.scale(), scale);
                    assert_eq!(map.project(at(400., 200.)), at(808., 196.));
                    assert_eq!(
                        map.vector(1., 0.),
                        at(sign * x_axis.0 * scale, sign * x_axis.1 * scale)
                    );
                    assert_eq!(map.vector(0., 1.), at(y_axis.0 * scale, y_axis.1 * scale));
                }
            }
        }
    }

    #[test]
    fn transform_round_trips_all_orientations() {
        for turns in 0..4 {
            for mirror in [false, true] {
                let t = ViewTransform {
                    zoom: 2.7,
                    pan_x: 31.0,
                    pan_y: -17.0,
                    quarter_turns: turns,
                    mirror,
                };
                let p = Point { x: 123.4, y: 87.6 };
                let q = t.image_to_screen(640.0, 480.0, 1920.0, 1080.0, p);
                let r = t.screen_to_image(640.0, 480.0, 1920.0, 1080.0, q);
                assert!((r.x - p.x).abs() < 0.001 && (r.y - p.y).abs() < 0.001)
            }
        }
    }
    fn at(x: f32, y: f32) -> Point {
        Point { x, y }
    }

    /// Erase with the box resting at (`x`, `y`).
    fn erase_at(i: &mut Instance, x: f32, y: f32, half: f32, more: bool) -> usize {
        i.erase(at(x, y), at(x, y), (half, half), more)
    }

    /// Where each stroke starts and ends along x.
    fn spans(i: &Instance) -> Vec<(f32, f32)> {
        let x = |p: &Point| (p.x * 1000.0).round() / 1000.0;
        i.strokes
            .iter()
            .map(|s| (x(&s.points[0]), x(s.points.last().unwrap())))
            .collect()
    }

    #[test]
    fn indexed_sweeps_match_linear_after_splices_restore_and_mutation() {
        let mut s = Session::new();
        let i = s.current_mut();
        for n in 0..600 {
            let p = Point {
                x: (n % 30) as f32 * 28.,
                y: (n / 30) as f32 * 32.,
            };
            i.pen_begin(0, p, 0, 4., Some(0.9));
            i.pen_append(
                0,
                Point {
                    x: p.x + 24.,
                    y: p.y + 24.,
                },
                Some(0.2),
            );
            i.pen_end(0);
        }
        for step in 0..130 {
            let p = Point {
                x: ((step * 47) % 800) as f32,
                y: ((step * 89) % 640) as f32,
            };
            let q = Point {
                x: p.x + 20.,
                y: p.y + 28.,
            };
            let half = (2. + (step % 17) as f32, 3.);
            let ground = Swept::new(p, q, half);
            i.strokes.ensure_bounds();
            let linear: Vec<_> = i
                .strokes
                .bounds
                .iter()
                .enumerate()
                .filter_map(|(k, b)| ground.may_intersect(*b, 1.).then_some(k))
                .collect();
            assert_eq!(
                i.strokes.candidates(&ground, 1.).collect::<Vec<_>>(),
                linear
            );
            i.erase(p, q, half, false);
            if step % 7 == 0 {
                i.undo();
            }
            if step % 11 == 0 {
                i.strokes[0].points[0].x = p.x;
            }
        }
    }

    #[test]
    fn eraser_prefilter_skips_distant_strokes_and_keeps_pressure_edges() {
        let mut i = Instance::new(1, Source::Live);
        for k in 0..128 {
            let x = 1_000.0 + k as f32 * 20.0;
            i.pen_begin(0, at(x, 1_000.0), 0xff00ff00, 2.0, None);
            for n in 1..64 {
                i.pen_append(0, at(x + n as f32, 1_000.0), None);
            }
            i.pen_end(0);
        }
        i.pen_begin(0, at(0.0, 0.0), 0xffff0000, 12.0, Some(1.0));
        i.pen_append(0, at(100.0, 0.0), Some(1.0));
        i.pen_end(0);

        let original = i.strokes.clone();
        let ground = Swept::new(at(50.0, 8.0), at(50.0, 8.0), (0.1, 0.1));
        let candidates = i
            .strokes
            .bounds
            .iter()
            .enumerate()
            .filter(|(_, b)| ground.may_intersect(**b, INK_TOLERANCE))
            .count();
        assert_eq!(candidates, 1);
        let exact_hits = i
            .strokes
            .iter()
            .filter(|stroke| cut(stroke, &ground, INK_TOLERANCE).is_some())
            .count();
        assert_eq!(exact_hits, candidates);
        let total_segments: usize = i.strokes.iter().map(|stroke| stroke.points.len() - 1).sum();
        let candidate_segments: usize = i
            .strokes
            .bounds
            .iter()
            .enumerate()
            .filter(|(_, b)| ground.may_intersect(**b, INK_TOLERANCE))
            .map(|(at, _)| i.strokes[at].points.len() - 1)
            .sum();
        assert_eq!(total_segments - candidate_segments, 128 * 63);

        assert_eq!(erase_at(&mut i, 50.0, 8.0, 0.1, false), 1);
        assert!(i.strokes.len() > original.len());
        assert!(i.undo());
        assert_eq!(i.strokes, original);
    }

    #[test]
    fn eraser_prefilter_covers_width_pressure_taper_and_tolerance_extremes() {
        let widths = [0.1, 2.0, 64.0];
        let pressures = [None, Some(0.0), Some(1.0)];
        let tolerances = [0.01, INK_TOLERANCE, 4.0];
        let sweeps = [
            Swept::new(at(0.0, 0.0), at(0.0, 0.0), (0.0, 0.0)),
            Swept::new(at(5.0, -2.0), at(5.0, 2.0), (0.1, 0.1)),
            Swept::new(at(0.0, 4.0), at(10.0, 4.0), (0.0, 0.0)),
            Swept::new(at(0.0, 30.0), at(10.0, 30.0), (1.0, 1.0)),
        ];
        for width in widths {
            for pressure in pressures {
                let mut i = Instance::new(1, Source::Live);
                i.pen_begin(0, at(0.0, 0.0), 0xff00ff00, width, pressure);
                i.pen_append(0, at(10.0, 0.0), pressure.map(|p| 1.0 - p));
                i.pen_end(0);
                for tolerance in tolerances {
                    for (ground_index, ground) in sweeps.iter().enumerate() {
                        if cut(&i.strokes[0], ground, tolerance).is_some() {
                            assert!(
                                ground.may_intersect(i.strokes.bounds[0], tolerance),
                                "width={width}, pressure={pressure:?}, tolerance={tolerance}, ground_index={ground_index}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn eraser_prefilter_remains_conservative_after_public_point_mutation() {
        let mut i = Instance::new(1, Source::Live);
        i.pen_begin(0, at(1_000.0, 1_000.0), 0xff00ff00, 2.0, None);
        i.pen_end(0);

        let ground = Swept::new(at(0.0, 0.0), at(0.0, 0.0), (0.1, 0.1));
        assert!(!ground.may_intersect(i.strokes.bounds[0], INK_TOLERANCE));
        // 直接改公开坐标后，粗筛仍需基于当前点集计算。
        i.strokes[0].points[0] = at(0.0, 0.0);
        assert!(i.strokes.bounds.is_empty());

        assert_eq!(erase_at(&mut i, 0.0, 0.0, 0.1, false), 1);
        assert!(i.strokes.is_empty());
    }

    #[test]
    fn deserialized_strokes_use_current_points_for_eraser_bounds() {
        let saved = r#"{"id":1,"source":"Live","transform":{"zoom":1.0,"pan_x":0.0,
            "pan_y":0.0,"quarter_turns":0,"mirror":false},"strokes":[{"points":[[0.0,0.0]],
            "color":4278190080,"width":12.0,"pressure":[1.0]}],"history":[]}"#;
        let mut i: Instance = serde_json::from_str(saved).unwrap();
        let original = i.strokes.clone();
        assert_eq!(erase_at(&mut i, 0.0, 8.8, 0.1, false), 1);
        assert!(i.strokes.is_empty());
        assert!(i.undo());
        assert_eq!(i.strokes, original);
    }

    #[test]
    fn clear_and_erase_are_undoable() {
        let mut i = Instance::new(1, Source::Live);
        stroke(&mut i, 0.0);
        assert_eq!(erase_at(&mut i, 5.0, 0.0, 10.0, false), 1);
        assert!(i.strokes.is_empty());
        assert!(i.undo());
        assert_eq!(i.strokes.len(), 1);
        i.clear();
        assert!(i.undo());
        assert_eq!(i.strokes.len(), 1);
    }

    #[test]
    fn invalid_piece_positions_in_recovery_do_not_break_a_continued_cut() {
        let mut i = Instance::new(1, Source::Live);
        for x in [0.0, 20.0, 40.0] {
            i.pen_begin(0, at(x, 0.0), 0xff00ff00, 2.0, None);
            i.pen_end(0);
        }
        i.record(Edit::Cut {
            removed: vec![],
            added: vec![1, 0, usize::MAX],
            sweep: None,
        });
        assert_eq!(erase_at(&mut i, 0.0, 0.0, 1.0, true), 1);
        assert!(i.undo());
        assert_eq!(spans(&i), [(0.0, 0.0), (40.0, 40.0)]);
    }

    #[test]
    fn undo_puts_erased_strokes_back_in_order() {
        let mut i = Instance::new(1, Source::Live);
        // Strokes along y = 0 from x = 0, 100, .. 400, each 10 long.
        for k in 0..5 {
            stroke(&mut i, k as f32 * 100.0);
        }
        let all = i.strokes.clone();
        assert_eq!(erase_at(&mut i, 205.0, 0.0, 20.0, false), 1);
        // One wide sweep takes 1, 3 and 4 but not 0.
        assert_eq!(erase_at(&mut i, 305.0, 0.0, 205.0, false), 3);
        assert_eq!(i.strokes, all[..1]);
        assert!(i.undo());
        assert_eq!(i.strokes, [&all[..2], &all[3..]].concat());
        assert!(i.undo());
        assert_eq!(i.strokes, all);
        // Missing the ink records nothing to undo.
        assert_eq!(erase_at(&mut i, 5.0, 50.0, 1.0, false), 0);
        i.clear();
        stroke(&mut i, 900.0);
        assert!(i.undo() && i.strokes.is_empty());
        assert!(i.undo());
        assert_eq!(i.strokes, all);
        for _ in 0..5 {
            assert!(i.undo());
        }
        assert!(i.strokes.is_empty() && !i.can_undo());
    }

    /// A stroke 2 wide along y = 0 from x = 0 to 100, a point every 10.
    fn line(i: &mut Instance, pressure: Option<f32>) {
        i.pen_begin(0, at(0.0, 0.0), 0xff00ff00, 2.0, pressure);
        for k in 1..=10 {
            i.pen_append(0, at(k as f32 * 10.0, 0.0), pressure);
        }
        i.pen_end(0);
    }

    #[test]
    fn the_eraser_cuts_away_only_the_ink_it_covers() {
        // Resting on the middle, the box 10 wide takes the line within 5 of
        // it and the ink's 1 on each side: 44 to 56.
        let mut i = Instance::new(1, Source::Live);
        line(&mut i, None);
        let whole = i.strokes[0].clone();
        assert_eq!(erase_at(&mut i, 50.0, 0.0, 5.0, false), 1);
        assert_eq!(spans(&i), [(0.0, 44.0), (56.0, 100.0)]);
        let (a, b) = (&i.strokes[0], &i.strokes[1]);
        assert_eq!(a.points.len(), 6);
        assert_eq!(b.points[1], at(60.0, 0.0));
        assert_eq!((a.start_distance, b.start_distance), (0.0, 56.0));
        assert!(a.pressure.is_empty() && b.pressure.is_empty());
        assert!((a.color, a.width) == (whole.color, whole.width) && a.id != b.id);
        // Undo puts the very stroke back.
        assert!(i.undo());
        assert_eq!(i.strokes, [whole]);

        // Moving down across it, a box 4 wide takes 17 to 23.
        assert_eq!(
            i.erase(at(20.0, -30.0), at(20.0, 30.0), (2.0, 2.0), false),
            1
        );
        assert_eq!(spans(&i), [(0.0, 17.0), (23.0, 100.0)]);
        // Diagonally, the band it sweeps crosses the line 4 + 1.41 either side
        // of 50, the box's corners leading.
        let _ = i.undo();
        assert_eq!(
            i.erase(at(30.0, -20.0), at(70.0, 20.0), (2.0, 2.0), false),
            1
        );
        let r = 4.0 + 2f32.sqrt();
        let got = spans(&i);
        assert!((got[0].1 - (50.0 - r)).abs() < 1e-3 && (got[1].0 - (50.0 + r)).abs() < 1e-3);
        // Along the line it takes everything it passes over, here the start.
        let _ = i.undo();
        assert_eq!(i.erase(at(-20.0, 0.0), at(30.0, 0.0), (3.0, 3.0), false), 1);
        assert_eq!(spans(&i), [(34.0, 100.0)]);

        // Ink under the pen's weight is wider, so more of it goes; the pieces
        // keep their pressure, the cut where it was.
        let mut i = Instance::new(1, Source::Live);
        line(&mut i, Some(1.0));
        assert_eq!(erase_at(&mut i, 50.0, 0.0, 5.0, false), 1);
        assert_eq!(spans(&i), [(0.0, 43.25), (56.75, 100.0)]);
        assert!(i.strokes.iter().all(|s| s.pressure.len() == s.points.len()));
        assert!(i.strokes[0].pressure.iter().all(|p| *p == 1.0));

        // Thick ink is erased where the eraser covers its edge.
        let mut i = Instance::new(1, Source::Live);
        i.pen_begin(0, at(0.0, 0.0), 1, 20.0, None);
        i.pen_append(0, at(100.0, 0.0), None);
        i.pen_end(0);
        assert_eq!(erase_at(&mut i, 50.0, 12.0, 4.0, false), 1);
        assert_eq!(i.strokes.len(), 2);
        assert_eq!(erase_at(&mut i, 50.0, 30.0, 4.0, false), 0);
    }

    #[test]
    fn cut_strokes_stay_in_their_place_and_dots_go_whole() {
        let mut i = Instance::new(1, Source::Live);
        stroke(&mut i, 0.0);
        line(&mut i, None);
        i.pen_begin(0, at(200.0, 0.0), 1, 2.0, None);
        i.pen_end(0);
        stroke(&mut i, 300.0);
        let all = i.strokes.clone();
        // The line is under the rest at both ends: its pieces are too.
        assert_eq!(erase_at(&mut i, 60.0, 0.0, 5.0, false), 1);
        assert_eq!(
            spans(&i),
            [
                (0.0, 10.0),
                (0.0, 54.0),
                (66.0, 100.0),
                (200.0, 200.0),
                (300.0, 310.0)
            ]
        );
        // The dot goes whole once the eraser covers its ink.
        assert_eq!(erase_at(&mut i, 204.0, 0.0, 2.0, false), 0);
        assert_eq!(erase_at(&mut i, 202.5, 0.0, 2.0, false), 1);
        assert_eq!(i.strokes.len(), 4);
        // Erasing a piece's end leaves the others where they are.
        assert_eq!(erase_at(&mut i, 2.0, 0.0, 3.0, false), 2);
        assert_eq!(
            spans(&i),
            [(6.0, 10.0), (6.0, 54.0), (66.0, 100.0), (300.0, 310.0)]
        );
        // The eraser resting where it was cuts nothing more.
        assert_eq!(erase_at(&mut i, 2.0, 0.0, 3.0, true), 0);
        while i.strokes != all {
            assert!(i.undo());
        }
        assert_eq!(i.strokes, all);
    }

    #[test]
    fn pointers_draw_their_own_strokes_at_once() {
        let mut i = Instance::new(1, Source::Live);
        let at = |x: f32| Point { x, y: 0.0 };
        i.pen_begin(7, at(0.0), 1, 2.0, None);
        i.pen_begin(9, at(100.0), 2, 2.0, Some(0.2));
        i.pen_append(9, at(110.0), None);
        i.pen_append(7, at(10.0), Some(0.9));
        i.pen_append(9, at(120.0), Some(0.6));
        assert_eq!(i.pending().map(|(p, _)| p).collect::<Vec<_>>(), [7, 9]);
        // The one that ends first is committed first, without the other.
        i.pen_end(9);
        assert_eq!(i.strokes.len(), 1);
        assert_eq!(i.strokes[0].points, [at(100.0), at(110.0), at(120.0)]);
        assert_eq!(i.strokes[0].pressure, [0.2, 0.2, 0.6]);
        assert_eq!(i.visible_strokes().count(), 2);
        // 首个有效样本把这支笔的起笔点补齐。
        i.pen_end(7);
        assert_eq!(i.strokes[1].pressure, [0.9, 0.9]);
        assert!(i.undo() && i.strokes.len() == 1 && i.strokes[0].color == 2);
        // Ending or cancelling a pointer that draws nothing does nothing.
        i.pen_begin(3, at(5.0), 1, 2.0, None);
        i.cancel_stroke(3);
        i.pen_end(3);
        assert_eq!(i.strokes.len(), 1);
        i.pen_begin(4, at(5.0), 1, 2.0, None);
        i.pen_begin(5, at(6.0), 1, 2.0, None);
        i.cancel_strokes();
        assert_eq!(i.pending().count(), 0);
        assert_eq!(pressure_scale(0.5), 1.0);
        assert_eq!((pressure_scale(0.0), pressure_scale(2.0)), (0.25, 1.75));
    }

    #[test]
    fn pictures_are_found_by_instance() {
        let mut s = Session::new();
        let live = s.current().id;
        s.set_source(Source::Photo(4));
        let photo = s.current().id;
        let cell = s.add_comparison(Source::Photo(4)).unwrap();
        for id in [live, photo, cell] {
            assert_eq!(s.instance(id).map(|i| i.id), Some(id));
            stroke(s.instance_mut(id).unwrap(), 0.0);
        }
        assert!(s.instance(999).is_none() && s.instance_mut(999).is_none());
        assert_eq!(s.instance(photo).unwrap().strokes.len(), 1);
    }

    #[test]
    fn one_sweep_of_the_eraser_is_one_undo_step() {
        let mut i = Instance::new(1, Source::Live);
        for k in 0..6 {
            stroke(&mut i, k as f32 * 100.0);
        }
        let all = i.strokes.clone();
        // A sweep cuts 3 in two, then moves left over one of its pieces, all
        // of 2 and the end of 1, then takes 4 and 5 together, then misses.
        assert_eq!(erase_at(&mut i, 305.0, 0.0, 1.0, false), 1);
        assert_eq!(i.strokes.len(), 7);
        assert_eq!(i.erase(at(305.0, 0.0), at(105.0, 0.0), (1.0, 1.0), true), 3);
        assert_eq!(erase_at(&mut i, 450.0, 0.0, 60.0, true), 2);
        assert_eq!(erase_at(&mut i, 5.0, 90.0, 1.0, true), 0);
        assert_eq!(spans(&i), [(0.0, 10.0), (100.0, 103.0), (307.0, 310.0)]);
        assert!(i.undo());
        assert_eq!(i.strokes, all);
        assert!(i.undo() && i.strokes.len() == 5);
        // After another kind of step it starts a new one.
        let mut i = Instance::new(1, Source::Live);
        stroke(&mut i, 0.0);
        stroke(&mut i, 100.0);
        assert_eq!(erase_at(&mut i, 5.0, 0.0, 10.0, true), 1);
        stroke(&mut i, 200.0);
        assert_eq!(erase_at(&mut i, 105.0, 0.0, 10.0, true), 1);
        assert!(i.undo());
        assert_eq!(i.strokes.len(), 2);
        assert!(i.undo() && i.undo());
        assert_eq!(i.strokes.len(), 2);
    }

    #[test]
    fn erasing_respects_the_width_of_the_tapered_start() {
        let mut i = Instance::new(1, Source::Live);
        i.pen_begin(0, at(0.0, 0.0), 0xff00ff00, 20.0, None);
        i.pen_append(0, at(100.0, 0.0), None);
        i.pen_end(0);
        assert_eq!(erase_at(&mut i, 0.0, 7.0, 1.0, false), 0);
        assert_eq!(erase_at(&mut i, 0.0, 1.5, 1.0, false), 1);
        assert!(i.strokes[0].start_distance > 0.0);
        assert_eq!(erase_at(&mut i, 40.0, 7.0, 1.0, false), 1);
    }

    #[test]
    fn undo_keeps_the_latest_steps_only() {
        let mut i = Instance::new(1, Source::Live);
        for k in 0..UNDO_LIMIT + 6 {
            stroke(&mut i, k as f32 * 20.0);
        }
        let mut undone = 0;
        while i.undo() {
            undone += 1;
        }
        assert_eq!(undone, UNDO_LIMIT);
        assert_eq!(i.strokes.len(), 6);
    }

    #[test]
    fn saved_ink_is_compact_and_reloads() {
        let mut s = Session::new();
        stroke(s.current_mut(), 1.5);
        stroke(s.current_mut(), 30.0);
        let first = s.current().strokes[0].points.clone();
        // The second goes whole and the first is cut in two.
        assert_eq!(erase_at(s.current_mut(), 35.0, 0.0, 10.0, false), 1);
        assert_eq!(erase_at(s.current_mut(), 6.0, 0.0, 1.0, false), 1);
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains("[1.5,0.0]"), "{json}");
        let mut back: Session = serde_json::from_str(&json).unwrap();
        let (a, b) = (s.current(), back.current());
        assert_eq!(a.strokes.len(), 2);
        assert_eq!(b.strokes[1].points, a.strokes[1].points);
        // Reloaded strokes are new to this run, so cached drawings are not reused.
        assert_ne!(b.strokes[0].id, a.strokes[0].id);
        assert!(back.current_mut().undo());
        assert_eq!(back.current().strokes.len(), 1);
        assert_eq!(back.current().strokes[0].points, first);
        assert!(back.current_mut().undo());
        assert_eq!(back.current().strokes.len(), 2);
        // Files from before kept points as objects and whole copies per step.
        let old = r#"{"id":1,"source":"Live","transform":{"zoom":1.0,"pan_x":0.0,"pan_y":0.0,
            "quarter_turns":0,"mirror":false},"strokes":[{"points":[{"x":1.0,"y":2.0}],
            "color":4278190080,"width":2.0}],"history":[[]]}"#;
        let old: Instance = serde_json::from_str(old).unwrap();
        assert_eq!(old.strokes[0].points, [Point { x: 1.0, y: 2.0 }]);
        assert!(!old.can_undo());
    }

    /// A full board: 40 strokes of 400 samples, as the recovery file saves it.
    fn busy_board() -> Instance {
        let mut i = Instance::new(1, Source::Live);
        for k in 0..40 {
            let y0 = 40.0 + k as f32 * 25.0;
            i.pen_begin(0, Point { x: 50.123, y: y0 }, 0xFFFF1000, 3.0, None);
            for n in 1..400 {
                let x = 50.123 + n as f32 * 4.517;
                let y = y0 + (x / 40.0).sin() * 12.0;
                i.pen_append(0, Point { x, y }, None);
            }
            i.pen_end(0);
        }
        i
    }

    /// cargo test --release --lib snapshot_size -- --ignored --nocapture
    #[test]
    #[ignore]
    fn snapshot_size() {
        let i = busy_board();
        let bytes = serde_json::to_vec(&i).unwrap().len();
        let start = std::time::Instant::now();
        for _ in 0..20 {
            std::hint::black_box(i.clone());
        }
        let clone = start.elapsed().as_secs_f64() * 1000.0 / 20.0;
        assert!(bytes < 1_000_000, "{bytes}");
        println!(
            "busy board: {:.2} MB JSON, clone {clone:.3} ms",
            bytes as f64 / 1e6
        );
    }

    #[test]
    fn adding_after_half_screen_reflow_and_fullscreen_keeps_cells_disjoint() {
        let mut s = Session::new();
        let a = s.add_comparison(Source::Photo(1)).unwrap();
        let b = s.add_comparison(Source::Photo(2)).unwrap();
        s.add_comparison(Source::Photo(3)).unwrap();
        s.apply_drop(b, Area::LEFT).unwrap();
        assert_eq!(s.cells()[1].area, Area::LEFT);
        // Dropping into part of an occupied half swaps the complete areas.
        s.apply_drop(a, Area::TOP_LEFT).unwrap();
        assert_eq!(s.cells()[0].area, Area::LEFT);
        assert_eq!(s.cells()[1].area, Area::TOP_RIGHT);
        stroke(&mut s.cells[0].instance, 12.0);
        s.enter_fullscreen(a).unwrap();
        let before = s.clone();
        assert_eq!(s.apply_drop(a, Area::RIGHT), Err(SessionError::InvalidArea));
        assert_eq!(s, before);
        s.add_comparison(Source::Photo(4)).unwrap();
        assert_eq!(s.fullscreen_cell_id(), None);
        assert_eq!(s.cells().len(), 4);
        for (index, cell) in s.cells().iter().enumerate() {
            assert!(
                s.cells()[index + 1..]
                    .iter()
                    .all(|other| !cell.area.overlaps(other.area))
            );
        }
        assert_eq!(s.cells()[0].instance.strokes.len(), 1);
        let before = s.clone();
        assert_eq!(s.apply_drop(a, Area::LEFT), Err(SessionError::CannotReflow));
        assert_eq!(s, before);
        assert_eq!(s.add_comparison(Source::Live), Err(SessionError::Full));
    }
}

#[cfg(test)]
#[path = "fuzz/session.rs"]
mod fuzz;
