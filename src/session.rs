//! Serializable, platform-independent presenter session state.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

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
    /// Unique while the program runs, so a drawing of finished strokes can be
    /// reused for as long as the same strokes are on the board.
    #[serde(skip, default = "stroke_id")]
    pub id: u64,
}

/// How pressure (0..=1) scales a stroke's width: 0.25 to 1.75 times, 1 at half
/// pressure, as WPF ink (and so the original's board) draws it.
pub fn pressure_scale(pressure: f32) -> f32 {
    0.25 + 1.5 * pressure.clamp(0.0, 1.0)
}

fn stroke_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// One undoable change to the strokes, keeping only what it took away.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
enum Edit {
    /// A stroke was added at the end.
    Added,
    /// These strokes were erased, with their positions before the erase, in order.
    Erased(Vec<(usize, Stroke)>),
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

    /// Maps source-image pixel coordinates to screen pixels, fitting the rotated image first.
    pub fn image_to_screen(
        &self,
        image_width: f32,
        image_height: f32,
        screen_width: f32,
        screen_height: f32,
        p: Point,
    ) -> Point {
        let (iw, ih) = (image_width.max(1.0), image_height.max(1.0));
        let (rw, rh) = if self.quarter_turns.is_multiple_of(2) {
            (iw, ih)
        } else {
            (ih, iw)
        };
        let scale =
            (screen_width / rw).min(screen_height / rh) * self.zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        let mut x = p.x - iw * 0.5;
        let y = p.y - ih * 0.5;
        if self.mirror {
            x = -x;
        }
        let (x, y) = match self.quarter_turns % 4 {
            1 => (ih * 0.5 - (y + ih * 0.5), x),
            2 => (-x, -y),
            3 => (y, -x),
            _ => (x, y),
        };
        Point {
            x: screen_width * 0.5 + self.pan_x + x * scale,
            y: screen_height * 0.5 + self.pan_y + y * scale,
        }
    }

    /// Inverse of [`image_to_screen`] for the same dimensions and transform.
    pub fn screen_to_image(
        &self,
        image_width: f32,
        image_height: f32,
        screen_width: f32,
        screen_height: f32,
        p: Point,
    ) -> Point {
        let (iw, ih) = (image_width.max(1.0), image_height.max(1.0));
        let (rw, rh) = if self.quarter_turns.is_multiple_of(2) {
            (iw, ih)
        } else {
            (ih, iw)
        };
        let scale =
            (screen_width / rw).min(screen_height / rh) * self.zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        let x = (p.x - screen_width * 0.5 - self.pan_x) / scale;
        let y = (p.y - screen_height * 0.5 - self.pan_y) / scale;
        let (mut ix, iy) = match self.quarter_turns % 4 {
            1 => (y, -x),
            2 => (-x, -y),
            3 => (-y, x),
            _ => (x, y),
        };
        if self.mirror {
            ix = -ix;
        }
        Point {
            x: ix + iw * 0.5,
            y: iy + ih * 0.5,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Instance {
    pub id: u64,
    pub source: Source,
    pub transform: ViewTransform,
    pub strokes: Vec<Stroke>,
    /// Older files kept a full copy of the strokes per step; those are dropped.
    #[serde(default, rename = "edits")]
    history: Vec<Edit>,
    /// Strokes being drawn, with the pointer drawing each, oldest first.
    #[serde(skip)]
    pending: Vec<(u32, Stroke)>,
}

impl Instance {
    fn new(id: u64, source: Source) -> Self {
        Self {
            id,
            source,
            transform: ViewTransform::default(),
            strokes: vec![],
            history: vec![],
            pending: vec![],
        }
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
        self.pending.push((
            pointer,
            Stroke {
                points: vec![point],
                pressure: pressure.into_iter().collect(),
                color,
                width: width.max(0.1),
                id: stroke_id(),
            },
        ));
    }
    /// A pressure-less sample of a stroke with pressure keeps the last one.
    pub fn pen_append(&mut self, pointer: u32, point: Point, pressure: Option<f32>) {
        if let Some((_, s)) = self.pending.iter_mut().find(|(p, _)| *p == pointer) {
            s.points.push(point);
            if let Some(&last) = s.pressure.last() {
                s.pressure.push(pressure.unwrap_or(last));
            }
        }
    }
    pub fn pen_end(&mut self, pointer: u32) {
        if let Some(at) = self.pending.iter().position(|(p, _)| *p == pointer) {
            let (_, s) = self.pending.remove(at);
            self.record(Edit::Added);
            self.strokes.push(s);
        }
    }
    pub fn cancel_stroke(&mut self, pointer: u32) {
        self.pending.retain(|(p, _)| *p != pointer);
    }
    pub fn cancel_strokes(&mut self) {
        self.pending.clear();
    }
    pub fn clear(&mut self) {
        if !self.strokes.is_empty() {
            let all = std::mem::take(&mut self.strokes);
            self.record(Edit::Cleared(all));
        }
    }
    pub fn undo(&mut self) -> bool {
        let Some(edit) = self.history.pop() else {
            return false;
        };
        match edit {
            Edit::Added => {
                self.strokes.pop();
            }
            // Ascending positions put every stroke back where it was.
            Edit::Erased(erased) => {
                for (at, s) in erased {
                    let at = at.min(self.strokes.len());
                    self.strokes.insert(at, s);
                }
            }
            Edit::Cleared(mut all) => {
                all.append(&mut self.strokes);
                self.strokes = all;
            }
        }
        true
    }
    pub fn can_undo(&self) -> bool {
        !self.history.is_empty()
    }

    /// Removes every completed stroke whose segment comes within `radius` image units.
    pub fn erase_at(&mut self, point: Point, radius: f32) -> usize {
        let radius = radius.max(0.0);
        if !self.strokes.iter().any(|s| stroke_hit(s, point, radius)) {
            return 0;
        }
        let mut erased = Vec::new();
        let mut kept = Vec::with_capacity(self.strokes.len());
        for (at, s) in std::mem::take(&mut self.strokes).into_iter().enumerate() {
            if stroke_hit(&s, point, radius) {
                erased.push((at, s));
            } else {
                kept.push(s);
            }
        }
        self.strokes = kept;
        let n = erased.len();
        self.record(Edit::Erased(erased));
        n
    }

    /// [`Self::erase_at`] as part of the erase just before it, when nothing
    /// came between: one sweep of the eraser is one step to undo.
    pub fn erase_more(&mut self, point: Point, radius: f32) -> usize {
        let Some(Edit::Erased(_)) = self.history.last() else {
            return self.erase_at(point, radius);
        };
        let n = self.erase_at(point, radius);
        if n > 0
            && let Some(Edit::Erased(later)) = self.history.pop()
            && let Some(Edit::Erased(first)) = self.history.last_mut()
        {
            // `later` counts positions without the strokes `first` took out.
            let taken: Vec<usize> = first.iter().map(|(at, _)| *at).collect();
            for (mut at, s) in later {
                for &t in &taken {
                    if t <= at {
                        at += 1;
                    } else {
                        break;
                    }
                }
                let i = first.partition_point(|(t, _)| *t < at);
                first.insert(i, (at, s));
            }
        }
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

fn stroke_hit(stroke: &Stroke, p: Point, radius: f32) -> bool {
    let limit = radius + stroke.width.max(0.0) * 0.5;
    if stroke.points.len() == 1 {
        return distance(stroke.points[0], p) <= limit;
    }
    stroke.points.windows(2).any(|pair| {
        let (a, b) = (pair[0], pair[1]);
        let (dx, dy) = (b.x - a.x, b.y - a.y);
        let denom = dx * dx + dy * dy;
        let t = if denom == 0.0 {
            0.0
        } else {
            (((p.x - a.x) * dx + (p.y - a.y) * dy) / denom).clamp(0.0, 1.0)
        };
        distance(
            Point {
                x: a.x + t * dx,
                y: a.y + t * dy,
            },
            p,
        ) <= limit
    })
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
        if self.comparison_active {
            if let Some(i) = self
                .active_cell
                .and_then(|id| self.cells.iter().position(|c| c.id() == id))
            {
                return &mut self.cells[i].instance;
            }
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
            if self.cells.len() > 3 {
                return Err(SessionError::CannotReflow);
            }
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
    #[test]
    fn clear_and_erase_are_undoable() {
        let mut i = Instance::new(1, Source::Live);
        stroke(&mut i, 0.0);
        assert_eq!(i.erase_at(Point { x: 5.0, y: 0.0 }, 1.0), 1);
        assert!(i.strokes.is_empty());
        assert!(i.undo());
        assert_eq!(i.strokes.len(), 1);
        i.clear();
        assert!(i.undo());
        assert_eq!(i.strokes.len(), 1);
    }

    #[test]
    fn undo_puts_erased_strokes_back_in_order() {
        let mut i = Instance::new(1, Source::Live);
        // Strokes along y = 0 from x = 0, 100, .. 400, each 10 long.
        for k in 0..5 {
            stroke(&mut i, k as f32 * 100.0);
        }
        let all = i.strokes.clone();
        assert_eq!(i.erase_at(Point { x: 205.0, y: 0.0 }, 1.0), 1);
        // One wide sweep takes 1, 3 and 4 but not 0.
        assert_eq!(i.erase_at(Point { x: 305.0, y: 0.0 }, 200.0), 3);
        assert_eq!(i.strokes, all[..1]);
        assert!(i.undo());
        assert_eq!(i.strokes, [&all[..2], &all[3..]].concat());
        assert!(i.undo());
        assert_eq!(i.strokes, all);
        // Missing the ink records nothing to undo.
        assert_eq!(i.erase_at(Point { x: 5.0, y: 50.0 }, 1.0), 0);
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
        // A stroke started without pressure stays without it.
        i.pen_end(7);
        assert!(i.strokes[1].pressure.is_empty());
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
        // A sweep takes 3, then 1, then 4 and 5 together, then misses.
        assert_eq!(i.erase_at(Point { x: 305.0, y: 0.0 }, 1.0), 1);
        assert_eq!(i.erase_more(Point { x: 105.0, y: 0.0 }, 1.0), 1);
        assert_eq!(i.erase_more(Point { x: 450.0, y: 0.0 }, 60.0), 2);
        assert_eq!(i.erase_more(Point { x: 5.0, y: 90.0 }, 1.0), 0);
        assert_eq!(i.strokes, [all[0].clone(), all[2].clone()]);
        assert!(i.undo());
        assert_eq!(i.strokes, all);
        assert!(i.undo() && i.strokes.len() == 5);
        // After another kind of step it starts a new one.
        let mut i = Instance::new(1, Source::Live);
        stroke(&mut i, 0.0);
        stroke(&mut i, 100.0);
        assert_eq!(i.erase_more(Point { x: 5.0, y: 0.0 }, 1.0), 1);
        stroke(&mut i, 200.0);
        assert_eq!(i.erase_more(Point { x: 105.0, y: 0.0 }, 1.0), 1);
        assert!(i.undo());
        assert_eq!(i.strokes.len(), 2);
        assert!(i.undo() && i.undo());
        assert_eq!(i.strokes.len(), 2);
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
        s.current_mut().erase_at(Point { x: 35.0, y: 0.0 }, 1.0);
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains("[1.5,0.0]"), "{json}");
        let mut back: Session = serde_json::from_str(&json).unwrap();
        let (a, b) = (s.current(), back.current());
        assert_eq!(a.strokes.len(), 1);
        assert_eq!(b.strokes[0].points, a.strokes[0].points);
        // Reloaded strokes are new to this run, so cached drawings are not reused.
        assert_ne!(b.strokes[0].id, a.strokes[0].id);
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
        println!("busy board: {:.2} MB JSON, clone {clone:.3} ms", bytes as f64 / 1e6);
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
        assert_eq!(s.add_comparison(Source::Live), Err(SessionError::Full));
    }
}
