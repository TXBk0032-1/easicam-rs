//! Contacts on the pictures from touch, pen and mouse: each one writes,
//! erases, or joins the gesture that pans and zooms its picture.
//!
//! The rules follow the original board (Cvte.Paint's ManipulationGestureSettings
//! and EraserGestureSettings as EasiCamera 2.1.0.4419 sets them up):
//! - pen mode: a finger writes, and fingers that land together pan and zoom;
//! - move mode: one finger pans, more pan and zoom about their centre;
//! - eraser mode: every finger erases, without gestures;
//! - in all three a palm-sized touch erases, with an eraser as much bigger
//!   as the touch is.
//!
//! An eraser is an upright box, and it takes away the ink it covers as it
//! moves, cutting strokes rather than taking them whole.
//!
//! 在笔模式下，分开落下的手指各写一笔。手势启动时，近期落下且还没写出
//! 明显笔画的手指可以加入。同一画面上其他正在书写的手指收笔，抬起前不再续写。
//! 同一画面上电磁笔在写字时，手指视为搁在屏上。
//!
//! 写着字换了工具（比如另一根手指去点橡皮），按旧工具在写、在擦的手指马上
//! 停下：写的那笔就此收笔留下，新工具立刻能擦掉它；手指改为搁着，抬起前不再
//! 起作用。手掌和笔的橡皮头不随工具变，照旧擦。

use crate::canvas::Rect;
use crate::ink_predict::{PredictionSettings, Predictor};
use crate::session::{EraseSweep, INK_TOLERANCE, Point, Session, ViewTransform};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// Fingers that land within this many milliseconds of each other start a
/// gesture rather than strokes.
pub const TOGETHER_MS: f64 = 150.0;
/// ... unless the first has already written this far (DIP).
const WRITTEN_DIP: f32 = 24.0;
/// When a gesture starts, fingers on its picture that landed this soon
/// before and have not written yet join it: the rest of the hands.
const HANDS_MS: f64 = 500.0;
/// How long after landing a touch can still turn out to be a palm
/// (CloseDurationFromInputStarting in the original).
pub const PALM_MS: f64 = 200.0;
/// Touches that landed this soon before a pen on their picture are the hand
/// holding it.
const HAND_BEFORE_PEN: Duration = Duration::from_millis(1000);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Device {
    Mouse,
    Touch,
    Pen,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    Pen,
    Eraser,
    Move,
}

/// One pointer sample, in window pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Sample {
    pub point: Point,
    /// Device time in milliseconds.
    pub time: f64,
    /// 0..=1 where the device reports it.
    pub pressure: Option<f32>,
    /// A touch's width and height where the digitizer reports them.
    pub contact: Option<(f32, f32)>,
    /// A pen's eraser end, or its eraser button held.
    pub eraser: bool,
}

/// A picture on screen.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Region {
    /// Its instance in the session.
    pub id: u64,
    pub rect: Rect,
    /// Width and height of the image it shows.
    pub image: (f32, f32),
}

/// The tool in use; lengths in window pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    pub tool: Tool,
    pub color: u32,
    /// Ink width.
    pub width: f32,
    /// 新笔画的压感强度百分比。
    pub ink_pressure: u8,
    /// Eraser width and height, upright on screen.
    pub eraser: (f32, f32),
    /// Palm erasers are this much bigger again (the original makes them 1.2
    /// times bigger on screens narrower than 2000 pixels).
    pub palm_boost: f32,
    /// Window pixels per DIP.
    pub dip: f32,
    /// The smallest touch, as (shorter side, longer side), taken for a palm;
    /// none turns palms off.
    pub palm: Option<(f32, f32)>,
}

/// What a contact does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Role {
    /// Draws the stroke keyed by its pointer.
    Ink,
    /// Erases with an eraser this wide and high, in window pixels.
    Erase((f32, f32)),
    /// Moves its picture together with the other gesture contacts on it.
    Gesture,
    /// 触点搁在屏上，抬起前不做任何操作。
    Resting,
}

/// 在屏幕坐标中滤波，独立维护每个触点。速度越快，当前采样占比越大。
struct Stabilizer {
    point: Point,
    time: f64,
}
impl Stabilizer {
    fn push(&mut self, s: Sample, dip: f32) -> Point {
        let dt = (s.time - self.time) as f32;
        self.time = s.time;
        let gap = dist(s.point, self.point);
        if (0.25..=48.).contains(&dt) && dip > 0. && gap > 0. {
            let speed = gap / (dip * dt);
            let blend = (dt / (dt + 12.) + speed * 1.35).clamp(0., 1.);
            let retained = (1. - blend).min(1.25 * dip / gap);
            self.point = Point {
                x: s.point.x + (self.point.x - s.point.x) * retained,
                y: s.point.y + (self.point.y - s.point.y) * retained,
            };
        } else {
            self.point = s.point;
        }
        self.point
    }
}

struct Contact {
    steady: Option<Stabilizer>,
    device: Device,
    region: Region,
    role: Role,
    down: Sample,
    last: Sample,
    /// How far it has moved, in window pixels.
    travel: f32,
    /// 单指按住期间离落点最远的距离；参与多指操作后不能再触发长按。
    hold_offset: Option<f32>,
    sweep: Option<EraseSweep>,
    /// 手掌和笔的橡皮头不随工具切换。
    independent_eraser: bool,
    at: Instant,
    tip: Predictor,
    /// 电磁笔最近的滤波值和有效采样时间。缺失样本不参与滤波。
    pressure: Option<(f32, f64)>,
    ink_pressure: u8,
    /// When its last sample came, to predict only while it moves.
    arrived: Instant,
}

/// Every contact on the pictures.
#[derive(Default)]
pub struct Touches {
    pub steady_ink: bool,
    contacts: BTreeMap<u32, Contact>,
    /// Each moving picture's gesture as last applied: the centre of its
    /// contacts and their mean distance from it.
    gestures: BTreeMap<u64, (Point, f32)>,
    /// 上次看到的工具，用来发现工具换了。
    tool: Option<Tool>,
}

fn dist(a: Point, b: Point) -> f32 {
    (a.x - b.x).hypot(a.y - b.y)
}

fn pen_pressure(state: &mut Option<(f32, f64)>, sample: Sample) -> Option<f32> {
    if let Some(raw) = sample.pressure.filter(|p| p.is_finite() && *p > 0.0) {
        let raw = raw.min(1.0);
        let filtered = match *state {
            Some((last, at)) if sample.time > at => {
                // 按采样间隔做单极平滑，避免合并消息时用窗口到达间隔。
                let dt = (sample.time - at) as f32;
                let weight = -(-dt / 6.0).exp_m1();
                last + weight * (raw - last)
            }
            _ => raw,
        };
        *state = Some((filtered, sample.time));
    }
    // 轻触有更多细线空间，保留中压和满压的既有笔宽。
    state.map(|(p, _)| 0.5 * p + 0.5 * p * p * (3.0 - 2.0 * p))
}

fn apply_pressure_strength(pressure: f32, strength: u8) -> f32 {
    if strength >= 100 {
        pressure
    } else {
        // 围绕中压笔宽缩放变化幅度，调低强度时收敛到所选笔宽。
        0.5 + (pressure - 0.5) * (f32::from(strength) / 100.0)
    }
}

impl Region {
    fn projection(self, t: &ViewTransform) -> crate::session::Projection {
        t.projection(self.image.0, self.image.1, self.rect.w, self.rect.h)
    }

    fn local(self, p: Point) -> Point {
        Point {
            x: p.x - self.rect.x,
            y: p.y - self.rect.y,
        }
    }
}

fn to_image(t: &ViewTransform, region: &Region, p: Point) -> (Point, f32) {
    let map = region.projection(t);
    (map.unproject(region.local(p)), map.scale().max(0.001))
}

/// Zoom `t` (showing a picture in `rect`) by `factor` about the window point
/// `from`, and move that point to `to`: what was under the fingers stays
/// under them.
pub fn zoom_about(t: &mut ViewTransform, rect: Rect, from: Point, to: Point, factor: f32) {
    let before = t.zoom;
    t.set_zoom(before * factor);
    let k = t.zoom / before;
    let (ox, oy) = (rect.x + rect.w * 0.5, rect.y + rect.h * 0.5);
    t.pan_x = to.x - ox - (from.x - ox - t.pan_x) * k;
    t.pan_y = to.y - oy - (from.y - oy - t.pan_y) * k;
}

/// The eraser for a touch of `contact` size if it is a palm: the eraser made
/// as much bigger as the touch is, by the original's rule (its
/// EraserGestureSettings with the smallest palm 48 by 52 DIP), and at least
/// one and a half times as big.
fn palm(settings: &Settings, contact: Option<(f32, f32)>) -> Option<(f32, f32)> {
    let (short, long) = settings.palm?;
    let (w, h) = contact?;
    if w.min(h) <= short || w.max(h) <= long {
        return None;
    }
    let (w, h) = (w / settings.dip, h / settings.dip);
    let k = ((w / 48.0).max(h / 52.0 / 1.78) * settings.palm_boost).max(1.5);
    Some((settings.eraser.0 * k, settings.eraser.1 * k))
}

impl Touches {
    pub fn is_empty(&self) -> bool {
        self.contacts.is_empty()
    }
    pub fn contains(&self, id: u32) -> bool {
        self.contacts.contains_key(&id)
    }
    pub fn role(&self, id: u32) -> Option<Role> {
        self.contacts.get(&id).map(|c| c.role)
    }
    /// The pictures a gesture is moving.
    pub fn moving(&self) -> impl Iterator<Item = u64> + '_ {
        self.gestures.keys().copied()
    }
    /// Where each eraser is, and how wide and high, to show it.
    pub fn erasers(&self) -> Vec<(Point, (f32, f32))> {
        self.contacts
            .values()
            .filter_map(|c| match c.role {
                Role::Erase(size) => Some((c.last.point, size)),
                _ => None,
            })
            .collect()
    }
    fn single_contact(&self) -> Option<(u32, &Contact)> {
        let (&id, c) = self.contacts.first_key_value()?;
        (self.contacts.len() == 1).then_some((id, c))
    }

    /// The only contact, when there is just one: its pointer, its picture,
    /// where and when it landed, and where it is.
    pub fn only(&self) -> Option<(u32, u64, Point, Instant, Point)> {
        self.single_contact()
            .map(|(id, c)| (id, c.region.id, c.down.point, c.at, c.last.point))
    }

    /// 持续单指按住、且触点一直在容差内时，返回可拖动的画面和触点。
    #[cfg(any(windows, test))]
    pub(crate) fn held_gesture(&self, hold: Duration, tolerance: f32) -> Option<(u32, u64, Point)> {
        let (id, c) = self.single_contact()?;
        (c.role == Role::Gesture
            && c.at.elapsed() >= hold
            && c.hold_offset.is_some_and(|offset| offset < tolerance))
        .then_some((id, c.region.id, c.last.point))
    }

    /// 工具换了就让按旧工具在写、在擦的触点停下（见模块说明）；没换什么也不做。
    pub fn retool(&mut self, session: &mut Session, settings: &Settings) {
        let was = self.tool.replace(settings.tool);
        if was.is_none_or(|t| t == settings.tool) {
            return;
        }
        self.still_contacts(session, |c| match c.role {
            Role::Ink => true,
            Role::Erase(_) => !c.independent_eraser,
            Role::Gesture => settings.tool == Tool::Eraser,
            Role::Resting => false,
        });
    }

    /// 清掉目标画面的已完成笔画和正写的笔画，原触点抬起前不再写。
    pub fn clear_ink(&mut self, session: &mut Session, picture: u64) {
        if let Some(i) = session.instance_mut(picture) {
            i.clear();
        }
        self.still_contacts(session, |c| c.region.id == picture && c.role == Role::Ink);
    }

    /// 布局或画面尺寸变了，按旧坐标开始的触点在这里收笔或停止。
    pub fn settle_changed_regions(&mut self, session: &mut Session, regions: &[Region]) -> bool {
        self.still_contacts(session, |c| !regions.contains(&c.region))
    }

    fn still_contacts(&mut self, session: &mut Session, stop: impl Fn(&Contact) -> bool) -> bool {
        let mut changed = false;
        let mut moving = Vec::new();
        for (id, c) in &mut self.contacts {
            if c.role == Role::Resting || !stop(c) {
                continue;
            }
            changed = true;
            match std::mem::replace(&mut c.role, Role::Resting) {
                Role::Ink => {
                    if let Some(i) = session.instance_mut(c.region.id) {
                        i.pen_end(*id);
                    }
                }
                Role::Gesture => moving.push(c.region.id),
                _ => {}
            }
        }
        for picture in moving {
            self.rebase(picture);
        }
        changed
    }

    /// 开始处理触点；返回是否因手势接管而保存了正在书写的笔画。
    pub fn down(
        &mut self,
        session: &mut Session,
        settings: &Settings,
        region: Region,
        id: u32,
        device: Device,
        s: Sample,
    ) -> bool {
        self.retool(session, settings);
        // A pointer id comes back only after its contact ended.
        self.forget(session, id);
        let picture = region.id;
        let on_picture = |c: &&Contact| c.region.id == picture;
        let pen_writing = self
            .contacts
            .values()
            .filter(on_picture)
            .any(|c| c.device == Device::Pen && c.role == Role::Ink);
        let mut role = match (settings.tool, device) {
            (Tool::Move, _) => Role::Gesture,
            (Tool::Eraser, _) => Role::Erase(settings.eraser),
            (Tool::Pen, Device::Pen) if s.eraser => Role::Erase(settings.eraser),
            (Tool::Pen, Device::Touch) if pen_writing => Role::Resting,
            (Tool::Pen, Device::Touch) if self.gestures.contains_key(&picture) => Role::Gesture,
            // A palm erases (below) and starts no gesture, so the fingers
            // writing beside it go on writing.
            (Tool::Pen, Device::Touch) if palm(settings, s.contact).is_some() => Role::Ink,
            (Tool::Pen, Device::Touch) => {
                // 一根手指与尚未写字的触点同时落下时，近期落下且尚未写字的手指
                // 一起组成手势，撤掉它们留下的墨迹。
                let unwritten = |c: &Contact, within: f64| {
                    c.region.id == picture
                        && c.device == Device::Touch
                        && c.role == Role::Ink
                        && (s.time - c.down.time).abs() <= within
                        && c.travel < WRITTEN_DIP * settings.dip
                };
                if self.contacts.values().any(|c| unwritten(c, TOGETHER_MS)) {
                    for (k, c) in &mut self.contacts {
                        if unwritten(c, HANDS_MS) {
                            if let Some(i) = session.instance_mut(picture) {
                                i.cancel_stroke(*k);
                            }
                            c.role = Role::Gesture;
                        }
                    }
                    Role::Gesture
                } else {
                    Role::Ink
                }
            }
            (Tool::Pen, _) => Role::Ink,
        };
        let mut independent_eraser = device == Device::Pen && s.eraser;
        if device == Device::Touch
            && role != Role::Resting
            && let Some(r) = palm(settings, s.contact)
        {
            role = Role::Erase(r);
            independent_eraser = true;
        }
        if device == Device::Pen && role == Role::Ink {
            // The hand holding the pen often touches first: what it was doing
            // stops, and what it drew goes.
            let mut moving = false;
            for (k, c) in &mut self.contacts {
                if c.region.id != picture
                    || c.device != Device::Touch
                    || c.at.elapsed() > HAND_BEFORE_PEN
                {
                    continue;
                }
                match std::mem::replace(&mut c.role, Role::Resting) {
                    Role::Ink => {
                        if let Some(i) = session.instance_mut(picture) {
                            i.cancel_stroke(*k);
                        }
                    }
                    Role::Gesture => moving = true,
                    _ => {}
                }
            }
            if moving {
                self.rebase(picture);
            }
        }
        let hold_offset = (role == Role::Gesture && self.contacts.is_empty()).then_some(0.0);
        if let Some(c) = self.contacts.values_mut().next() {
            c.hold_offset = None;
        }
        let now = Instant::now();
        self.contacts.insert(
            id,
            Contact {
                device,
                region,
                role,
                down: s,
                last: s,
                travel: 0.0,
                hold_offset,
                sweep: matches!(role, Role::Erase(_)).then(EraseSweep::new),
                independent_eraser,
                at: now,
                tip: Predictor::default(),
                steady: self.steady_ink.then_some(Stabilizer {
                    point: s.point,
                    time: s.time,
                }),
                pressure: None,
                ink_pressure: settings.ink_pressure,
                arrived: now,
            },
        );
        if role == Role::Gesture {
            // 参与手势的触点已改为 Gesture。其他正在写字的手指在原坐标下收笔。
            let ended = self.still_contacts(session, |c| {
                c.region.id == picture && c.device == Device::Touch && c.role == Role::Ink
            });
            // Joining a gesture moves nothing until the contacts move.
            self.rebase(picture);
            ended
        } else {
            self.act(session, settings, id, None);
            false
        }
    }

    pub fn moved(&mut self, session: &mut Session, settings: &Settings, id: u32, s: Sample) {
        self.retool(session, settings);
        let Some(c) = self.contacts.get_mut(&id) else {
            return;
        };
        let from = c.last.point;
        c.travel += dist(from, s.point);
        if let Some(offset) = &mut c.hold_offset {
            *offset = offset.max(dist(c.down.point, s.point));
        }
        c.last = s;
        let picture = c.region.id;
        // 触点刚落下就铺开，说明是手掌。
        if c.device == Device::Touch
            && matches!(c.role, Role::Ink | Role::Gesture)
            && s.time - c.down.time <= PALM_MS
            && let Some(r) = palm(settings, s.contact)
        {
            let was = std::mem::replace(&mut c.role, Role::Erase(r));
            c.sweep = Some(EraseSweep::new());
            c.independent_eraser = true;
            match was {
                Role::Ink => {
                    if let Some(i) = session.instance_mut(picture) {
                        i.cancel_stroke(id);
                    }
                }
                Role::Gesture => self.rebase(picture),
                _ => {}
            }
        }
        self.act(session, settings, id, Some(from));
    }

    /// 处理最新采样。没有上一个位置表示刚落下。
    fn act(&mut self, session: &mut Session, settings: &Settings, id: u32, from: Option<Point>) {
        let Some(c) = self.contacts.get_mut(&id) else {
            return;
        };
        let picture = c.region.id;
        let Some(i) = session.instance_mut(picture) else {
            return;
        };
        let s = c.last;
        match c.role {
            Role::Ink => {
                let point = c
                    .steady
                    .as_mut()
                    .map_or(s.point, |f| f.push(s, settings.dip));
                let (q, scale) = to_image(&i.transform, &c.region, point);
                let pressure = if c.device == Device::Pen && c.ink_pressure > 0 {
                    pen_pressure(&mut c.pressure, s)
                        .map(|p| apply_pressure_strength(p, c.ink_pressure))
                } else {
                    None
                };
                if from.is_some() {
                    i.pen_append(id, q, pressure);
                } else {
                    i.pen_begin(id, q, settings.color, settings.width / scale, pressure);
                    c.tip.reset();
                }
                c.tip.push(s.time, point.x, point.y);
                c.arrived = Instant::now();
            }
            Role::Erase((w, h)) => {
                // 同次擦除的两端和擦除框使用同一个变换，快速移动时也覆盖整条轨迹。
                let map = c.region.projection(&i.transform);
                let scale = map.scale().max(0.001);
                let a = map.unproject(c.region.local(from.unwrap_or(s.point)));
                let b = map.unproject(c.region.local(s.point));
                let (w, h) = map.axes(w, h);
                if let Some(sweep) = c.sweep {
                    i.erase_sweep(
                        a,
                        b,
                        (w * 0.5 / scale, h * 0.5 / scale),
                        sweep,
                        INK_TOLERANCE / scale,
                    );
                }
            }
            Role::Gesture => {
                let rect = c.region.rect;
                self.apply(session, picture, rect);
            }
            Role::Resting => {}
        }
    }

    /// 合入抬手位置。设备在抬笔时报告的零压感沿用最后一个有效值。
    #[cfg(any(windows, test))]
    pub(crate) fn finish(
        &mut self,
        session: &mut Session,
        settings: &Settings,
        id: u32,
        sample: Sample,
    ) {
        self.retool(session, settings);
        if let Some(c) = self.contacts.get_mut(&id)
            && c.role != Role::Resting
            && dist(c.last.point, sample.point) > INK_TOLERANCE
        {
            let from = std::mem::replace(&mut c.last, sample).point;
            self.act(session, settings, id, Some(from));
        }
        self.up(session, id, false);
    }

    /// End contact `id`: its stroke is kept, or dropped when `canceled`.
    pub fn up(&mut self, session: &mut Session, id: u32, canceled: bool) {
        let Some(c) = self.contacts.remove(&id) else {
            return;
        };
        if c.role == Role::Ink
            && let Some(i) = session.instance_mut(c.region.id)
        {
            if canceled {
                i.cancel_stroke(id);
            } else {
                if c.steady.is_some_and(|f| f.point != c.last.point) {
                    let (point, _) = to_image(&i.transform, &c.region, c.last.point);
                    i.finish_at(id, point);
                }
                i.pen_end(id);
            }
        }
        if c.role == Role::Gesture {
            self.rebase(c.region.id);
        }
    }

    /// End contact `id` without keeping what it was drawing.
    pub fn forget(&mut self, session: &mut Session, id: u32) {
        self.up(session, id, true);
    }

    /// End every contact without keeping what they were drawing.
    pub fn cancel(&mut self, session: &mut Session) {
        let ids: Vec<u32> = self.contacts.keys().copied().collect();
        for id in ids {
            self.forget(session, id);
        }
    }

    /// Where each pen tip writing will be `ahead_ms` from its last sample, by
    /// at most `max` pixels; none for a tip that has not moved for `stale`, nor
    /// for one slower than `slowest` pixels a millisecond.
    pub fn tips(
        &self,
        ahead_ms: f64,
        stale: Duration,
        max: f32,
        slowest: f64,
    ) -> Vec<(u32, Point)> {
        self.collect_tips(stale, |p| p.predict(ahead_ms, max, slowest))
    }

    /// 仅为绘制当前帧生成延伸段，不向笔画、历史或撤销栈写入预测点。
    pub fn predicted_tips(
        &self,
        settings: PredictionSettings,
        dip: f32,
        stale: Duration,
    ) -> Vec<(u32, Point)> {
        self.collect_tips(stale, |p| p.tip(settings, dip))
    }

    fn collect_tips(
        &self,
        stale: Duration,
        predict: impl Fn(&Predictor) -> Option<(f32, f32)>,
    ) -> Vec<(u32, Point)> {
        self.contacts
            .iter()
            .filter(|(_, c)| c.role == Role::Ink && c.arrived.elapsed() <= stale)
            .filter_map(|(id, c)| {
                let (x, y) = predict(&c.tip)?;
                Some((*id, Point { x, y }))
            })
            .collect()
    }

    /// Centre, mean distance from it, and number of the gesture contacts on
    /// `picture`.
    fn spread(&self, picture: u64) -> Option<(Point, f32, usize)> {
        let points: Vec<Point> = self
            .contacts
            .values()
            .filter(|c| c.region.id == picture && c.role == Role::Gesture)
            .map(|c| c.last.point)
            .collect();
        let n = points.len();
        if n == 0 {
            return None;
        }
        let centre = Point {
            x: points.iter().map(|p| p.x).sum::<f32>() / n as f32,
            y: points.iter().map(|p| p.y).sum::<f32>() / n as f32,
        };
        let spread = points.iter().map(|p| dist(*p, centre)).sum::<f32>() / n as f32;
        Some((centre, spread, n))
    }

    /// Start measuring the gesture on `picture` afresh, as its contacts change.
    fn rebase(&mut self, picture: u64) {
        match self.spread(picture) {
            Some((centre, spread, _)) => {
                self.gestures.insert(picture, (centre, spread));
            }
            None => {
                self.gestures.remove(&picture);
            }
        }
    }

    fn apply(&mut self, session: &mut Session, picture: u64, rect: Rect) {
        let (Some(&(was, was_spread)), Some((centre, spread, n))) =
            (self.gestures.get(&picture), self.spread(picture))
        else {
            return;
        };
        if let Some(i) = session.instance_mut(picture) {
            let factor = if n >= 2 && was_spread > 1.0 {
                spread / was_spread
            } else {
                1.0
            };
            zoom_about(&mut i.transform, rect, was, centre, factor);
        }
        self.gestures.insert(picture, (centre, spread));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PEN: Settings = Settings {
        tool: Tool::Pen,
        color: 0xFFFF0000,
        width: 4.0,
        ink_pressure: 100,
        eraser: (40.0, 60.0),
        palm_boost: 1.0,
        dip: 1.0,
        palm: Some((50.0, 70.0)),
    };

    /// A 1000x500 picture filling a 1000x500 window: window and image pixels
    /// are the same while the view is untouched.
    fn board() -> (Session, Region) {
        let s = Session::new();
        let id = s.current().id;
        let region = Region {
            id,
            rect: Rect::new(0.0, 0.0, 1000.0, 500.0),
            image: (1000.0, 500.0),
        };
        (s, region)
    }

    fn at(x: f32, y: f32, time: f64) -> Sample {
        Sample {
            point: Point { x, y },
            time,
            ..Default::default()
        }
    }

    fn image_under(s: &Session, r: &Region, p: Point) -> Point {
        to_image(&s.current().transform, r, p).0
    }

    #[test]
    fn smoothing_reduces_jitter_and_preserves_real_endpoints() {
        let (mut s, r) = board();
        let mut t = Touches {
            steady_ink: true,
            ..Default::default()
        };
        t.down(&mut s, &PEN, r, 1, Device::Pen, at(10., 100., 0.));
        for n in 1..20 {
            t.moved(
                &mut s,
                &PEN,
                1,
                at(
                    10. + n as f32,
                    100. + if n % 2 == 0 { 0.6 } else { -0.6 },
                    n as f64 * 10.,
                ),
            );
        }
        t.up(&mut s, 1, false);
        let pts = &s.current().strokes[0].points;
        assert_eq!(pts[0], Point { x: 10., y: 100. });
        assert_eq!(pts[19], image_under(&s, &r, Point { x: 29., y: 99.4 }));
        assert!(pts[1..19].iter().all(|p| (p.y - 100.).abs() < 0.48));
        let mut filter = Stabilizer {
            point: pts[19],
            time: 190.,
        };
        let fast = at(250., 65., 194.);
        assert_eq!(filter.push(fast, 1.), fast.point);
    }

    #[test]
    fn lifting_includes_a_new_end_without_a_zero_pressure_tail() {
        let (mut s, r) = board();
        let mut t = Touches::default();
        let mut down = at(100.0, 100.0, 0.0);
        down.pressure = Some(0.7);
        let mut up = at(125.0, 100.0, 10.0);
        up.pressure = Some(0.0);
        t.down(&mut s, &PEN, r, 1, Device::Pen, down);
        t.finish(&mut s, &PEN, 1, up);
        assert_eq!(s.current().strokes[0].points, [down.point, up.point]);
        let pressure = s.current().strokes[0].pressure[0];
        assert!(pressure > 0.7);
        assert_eq!(pressure, s.current().strokes[0].pressure[1]);

        t.down(&mut s, &PEN, r, 2, Device::Pen, down);
        t.finish(&mut s, &PEN, 2, down);
        assert_eq!(s.current().strokes[1].points, [down.point]);
        assert_eq!(s.current().strokes[1].pressure, [pressure]);
    }

    #[test]
    fn pressure_ignores_dropouts_and_catches_up_without_delaying_points() {
        let (mut s, r) = board();
        let mut t = Touches::default();
        let sample = |time: f64, pressure| Sample {
            pressure,
            ..at(100.0 + time as f32, 100.0, time)
        };
        t.down(&mut s, &PEN, r, 1, Device::Pen, sample(0.0, Some(0.0)));
        t.moved(&mut s, &PEN, 1, sample(8.0, Some(0.25)));
        t.moved(&mut s, &PEN, 1, sample(16.0, Some(0.0)));
        t.moved(&mut s, &PEN, 1, sample(24.0, None));
        t.moved(&mut s, &PEN, 1, sample(32.0, Some(0.75)));
        t.moved(&mut s, &PEN, 1, sample(36.0, Some(0.5)));
        t.finish(&mut s, &PEN, 1, sample(44.0, Some(0.0)));
        let stroke = &s.current().strokes[0];
        let p = &stroke.pressure;
        assert_eq!(stroke.points.len(), 7);
        assert_eq!(&p[..4], &[p[0]; 4]);
        assert!(p[0] < 0.25 && p[4] > 0.70 && p[5] < p[4] && p[5] > 0.5);
        assert_eq!(p[5], p[6]);

        t.down(&mut s, &PEN, r, 2, Device::Pen, sample(50.0, Some(0.0)));
        t.finish(&mut s, &PEN, 2, sample(60.0, None));
        assert!(s.current().strokes[1].pressure.is_empty());
    }

    #[test]
    fn pressure_strength_preserves_mid_width_and_is_fixed_for_a_stroke() {
        assert_eq!(apply_pressure_strength(0.5, 50), 0.5);
        assert_eq!(apply_pressure_strength(0.0, 50), 0.25);
        assert_eq!(apply_pressure_strength(1.0, 50), 0.75);
        let (mut s, r) = board();
        let mut t = Touches::default();
        let constant = Settings {
            ink_pressure: 0,
            ..PEN
        };
        let down = Sample {
            pressure: Some(1.0),
            ..at(100.0, 100.0, 0.0)
        };
        let up = Sample {
            point: Point { x: 125.0, y: 100.0 },
            time: 20.0,
            ..down
        };
        t.down(&mut s, &PEN, r, 1, Device::Pen, down);
        t.finish(&mut s, &constant, 1, up);
        assert_eq!(s.current().strokes[0].pressure, [1.0, 1.0]);

        t.down(&mut s, &constant, r, 2, Device::Pen, down);
        t.finish(&mut s, &PEN, 2, up);
        assert!(s.current().strokes[1].pressure.is_empty());
    }

    #[test]
    fn clear_and_layout_change_stop_the_original_touch() {
        let (mut s, r) = board();
        let mut t = Touches::default();
        let down = at(100.0, 100.0, 0.0);
        let up = at(125.0, 100.0, 10.0);
        t.down(&mut s, &PEN, r, 1, Device::Pen, down);
        t.clear_ink(&mut s, r.id);
        t.moved(&mut s, &PEN, 1, up);
        t.finish(&mut s, &PEN, 1, up);
        assert_eq!(s.current().visible_strokes().count(), 0);
        assert!(!s.current_mut().undo());

        t.down(&mut s, &PEN, r, 2, Device::Pen, down);
        assert!(t.settle_changed_regions(
            &mut s,
            &[Region {
                rect: Rect::new(500.0, 0.0, 500.0, 500.0),
                ..r
            }],
        ));
        t.finish(&mut s, &PEN, 2, up);
        assert_eq!(s.current().strokes[0].points, [down.point]);
    }

    #[test]
    fn pinch_uses_the_new_picture_bounds_while_an_old_finger_rests() {
        let (mut s, original) = board();
        let mut t = Touches::default();
        let settings = Settings {
            tool: Tool::Move,
            ..PEN
        };
        let region = Region {
            rect: Rect::new(500.0, 0.0, 500.0, 500.0),
            ..original
        };
        let middle = at(750.0, 200.0, 0.0).point;
        t.down(
            &mut s,
            &settings,
            original,
            1,
            Device::Touch,
            at(600.0, 250.0, 0.0),
        );
        assert!(t.settle_changed_regions(&mut s, &[region]));
        assert_eq!(t.role(1), Some(Role::Resting));

        let under = image_under(&s, &region, middle);
        t.down(
            &mut s,
            &settings,
            region,
            2,
            Device::Touch,
            at(650.0, 200.0, 10.0),
        );
        t.down(
            &mut s,
            &settings,
            region,
            3,
            Device::Touch,
            at(850.0, 200.0, 10.0),
        );
        t.moved(&mut s, &settings, 2, at(600.0, 200.0, 20.0));
        t.moved(&mut s, &settings, 3, at(900.0, 200.0, 20.0));

        assert!((s.current().transform.zoom - 1.5).abs() < 1e-3);
        assert!(dist(image_under(&s, &region, middle), under) < 1e-2);
    }

    #[test]
    fn compare_drag_requires_a_continuous_stationary_single_contact() {
        let (mut s, r) = board();
        let mut t = Touches::default();
        let settings = Settings {
            tool: Tool::Move,
            ..PEN
        };
        let hold = Duration::from_millis(550);
        let down = at(100.0, 100.0, 0.0);
        let small_move = at(103.0, 102.0, 10.0);
        t.down(&mut s, &settings, r, 1, Device::Touch, down);
        t.contacts.get_mut(&1).unwrap().at = Instant::now() - hold;
        t.moved(&mut s, &settings, 1, small_move);
        assert_eq!(
            t.held_gesture(hold, 12.0),
            Some((1, r.id, small_move.point))
        );

        t.moved(&mut s, &settings, 1, at(145.0, 100.0, 20.0));
        t.moved(&mut s, &settings, 1, at(100.0, 100.0, 30.0));
        assert_eq!(t.held_gesture(hold, 12.0), None);
        t.up(&mut s, 1, false);

        t.down(&mut s, &settings, r, 1, Device::Touch, down);
        t.contacts.get_mut(&1).unwrap().at = Instant::now() - hold;
        t.down(
            &mut s,
            &settings,
            r,
            2,
            Device::Touch,
            at(300.0, 100.0, 10.0),
        );
        assert_eq!(t.held_gesture(hold, 12.0), None);
        t.up(&mut s, 2, false);
        assert_eq!(t.held_gesture(hold, 12.0), None);
        t.up(&mut s, 1, false);

        let palm = Sample {
            contact: Some((80.0, 100.0)),
            ..down
        };
        t.down(&mut s, &settings, r, 1, Device::Touch, palm);
        t.contacts.get_mut(&1).unwrap().at = Instant::now() - hold;
        assert_eq!(t.held_gesture(hold, 12.0), None);
        t.up(&mut s, 1, false);

        t.down(&mut s, &settings, r, 1, Device::Touch, down);
        t.contacts.get_mut(&1).unwrap().at = Instant::now() - hold;
        assert!(t.settle_changed_regions(&mut s, &[]));
        assert_eq!(t.held_gesture(hold, 12.0), None);
    }

    #[test]
    fn choosing_eraser_stops_a_moving_contact() {
        let (mut s, r) = board();
        let mut t = Touches::default();
        let moving = Settings {
            tool: Tool::Move,
            ..PEN
        };
        let eraser = Settings {
            tool: Tool::Eraser,
            ..PEN
        };
        t.down(&mut s, &moving, r, 1, Device::Touch, at(100.0, 100.0, 0.0));
        t.finish(&mut s, &moving, 1, at(130.0, 100.0, 10.0));
        assert_eq!(s.current().transform.pan_x, 30.0);
        t.down(&mut s, &moving, r, 1, Device::Touch, at(130.0, 100.0, 10.0));
        let before = s.current().transform;
        t.retool(&mut s, &eraser);
        t.moved(&mut s, &eraser, 1, at(200.0, 100.0, 20.0));
        assert_eq!(s.current().transform, before);
        assert_eq!(t.role(1), Some(Role::Resting));
        assert_eq!(t.moving().count(), 0);
    }

    #[test]
    fn a_returning_eraser_keeps_its_undo_separate_from_another_contact() {
        let (mut s, r) = board();
        let mut t = Touches::default();
        for y in [100.0, 200.0, 300.0] {
            t.down(&mut s, &PEN, r, 0, Device::Mouse, at(100.0, y, 0.0));
            t.finish(&mut s, &PEN, 0, at(900.0, y, 10.0));
        }
        let original = s.current().strokes.clone();
        let eraser = Settings {
            tool: Tool::Eraser,
            ..PEN
        };
        t.down(&mut s, &eraser, r, 1, Device::Touch, at(500.0, 100.0, 20.0));
        let first = s.current().strokes.clone();
        t.down(&mut s, &eraser, r, 2, Device::Touch, at(800.0, 300.0, 30.0));
        let second = s.current().strokes.clone();
        t.finish(&mut s, &eraser, 1, at(500.0, 200.0, 40.0));
        for expected in [&second, &first, &original] {
            assert!(s.current_mut().undo());
            assert_eq!(&s.current().strokes, expected);
        }
    }

    #[test]
    fn a_finger_writes_and_fingers_landing_together_zoom_about_their_centre() {
        let (mut s, r) = board();
        let mut t = Touches::default();
        t.down(&mut s, &PEN, r, 1, Device::Touch, at(400.0, 250.0, 0.0));
        assert_eq!(t.role(1), Some(Role::Ink));
        assert_eq!(s.current().pending().count(), 1);
        t.down(&mut s, &PEN, r, 2, Device::Touch, at(600.0, 250.0, 60.0));
        assert_eq!(
            (t.role(1), t.role(2)),
            (Some(Role::Gesture), Some(Role::Gesture))
        );
        assert_eq!(
            s.current().pending().count(),
            0,
            "the first finger's dot is dropped"
        );
        // Spread to twice the distance while sliding right by 50.
        let under = image_under(&s, &r, Point { x: 500.0, y: 250.0 });
        t.moved(&mut s, &PEN, 1, at(350.0, 250.0, 80.0));
        t.moved(&mut s, &PEN, 2, at(750.0, 250.0, 80.0));
        let v = s.current().transform;
        assert!((v.zoom - 2.0).abs() < 1e-3, "{v:?}");
        let now = image_under(&s, &r, Point { x: 550.0, y: 250.0 });
        assert!(dist(now, under) < 1e-2, "{now:?} vs {under:?}");
        // Lifting one finger and moving the other does not jump, nor write.
        t.up(&mut s, 2, false);
        t.moved(&mut s, &PEN, 1, at(360.0, 250.0, 100.0));
        assert!((s.current().transform.zoom - 2.0).abs() < 1e-3);
        t.up(&mut s, 1, false);
        assert!(s.current().strokes.is_empty());
        assert!(t.is_empty());
    }

    #[test]
    fn fingers_landing_apart_each_write_their_own_stroke() {
        let (mut s, r) = board();
        let mut t = Touches::default();
        t.down(&mut s, &PEN, r, 1, Device::Touch, at(100.0, 100.0, 0.0));
        t.moved(&mut s, &PEN, 1, at(110.0, 104.0, 20.0));
        // Landing together, but the first has written far already.
        for k in 1..10 {
            t.moved(
                &mut s,
                &PEN,
                1,
                at(110.0 + 10.0 * k as f32, 104.0, 20.0 + k as f64),
            );
        }
        t.down(&mut s, &PEN, r, 2, Device::Touch, at(700.0, 300.0, 40.0));
        // And one landing well after.
        t.down(&mut s, &PEN, r, 3, Device::Touch, at(500.0, 400.0, 900.0));
        for id in 1..=3 {
            assert_eq!(t.role(id), Some(Role::Ink));
        }
        t.moved(&mut s, &PEN, 2, at(720.0, 300.0, 950.0));
        t.moved(&mut s, &PEN, 3, at(520.0, 400.0, 950.0));
        assert_eq!(s.current().pending().count(), 3);
        // Only the first has samples enough to predict where it goes.
        let tips = t.tips(12.0, Duration::from_secs(1), 12.0, 0.0);
        assert_eq!(tips.iter().map(|(id, _)| *id).collect::<Vec<_>>(), [1]);
        t.up(&mut s, 2, false);
        t.up(&mut s, 1, false);
        t.up(&mut s, 3, true);
        let strokes = &s.current().strokes;
        assert_eq!(strokes.len(), 2, "the cancelled one is dropped");
        assert_eq!(strokes[0].points[0], Point { x: 700.0, y: 300.0 });
        assert_eq!(strokes[1].points.len(), 11);
    }

    #[test]
    fn adaptive_tips_are_transient_and_per_contact() {
        let (mut s, r) = board();
        let mut t = Touches::default();
        for id in [1, 2] {
            let y = id as f32 * 100.0;
            t.down(&mut s, &PEN, r, id, Device::Touch, at(100.0, y, 0.0));
            for k in 1..=10 {
                t.moved(
                    &mut s,
                    &PEN,
                    id,
                    at(100.0 + k as f32 * 16.0, y, k as f64 * 8.0),
                );
            }
        }
        let settings = PredictionSettings::default();
        let tips = t.predicted_tips(settings, 1.0, Duration::from_secs(1));
        assert_eq!(tips.len(), 2);
        for (id, point) in tips {
            assert!(point.x > 260.0 && point.x <= 278.0);
            assert_eq!(point.y, id as f32 * 100.0);
        }
        assert!(t.predicted_tips(settings, 1.0, Duration::ZERO).is_empty());
        for id in [1, 2] {
            t.up(&mut s, id, false);
        }
        assert!(
            t.predicted_tips(settings, 1.0, Duration::from_secs(1))
                .is_empty()
        );
        assert_eq!(s.current().strokes.len(), 2);
        for stroke in &s.current().strokes {
            assert_eq!(stroke.points.last().unwrap().x, 260.0);
        }
    }

    #[test]
    fn a_late_palm_cancels_only_its_own_stroke() {
        let (mut s, r) = board();
        let mut t = Touches::default();
        t.down(&mut s, &PEN, r, 1, Device::Touch, at(100.0, 100.0, 0.0));
        t.moved(&mut s, &PEN, 1, at(150.0, 100.0, 20.0));
        t.down(&mut s, &PEN, r, 2, Device::Touch, at(700.0, 300.0, 900.0));
        assert_eq!(s.current().pending().count(), 2);

        let mut palm = at(700.0, 300.0, 950.0);
        palm.contact = Some((80.0, 100.0));
        t.moved(&mut s, &PEN, 2, palm);
        assert!(matches!(t.role(2), Some(Role::Erase(_))));
        assert_eq!(t.role(1), Some(Role::Ink));
        assert_eq!(s.current().pending().count(), 1);
    }

    /// 一根手指写着，另一根去点橡皮：写的那笔收笔留下，马上能擦；写字的手指
    /// 不再写，也不擦，抬起后照常。
    #[test]
    fn switching_tools_mid_stroke_ends_the_stroke_and_stills_the_finger() {
        let (mut s, r) = board();
        let mut t = Touches::default();
        t.down(&mut s, &PEN, r, 1, Device::Touch, at(100.0, 100.0, 0.0));
        t.moved(&mut s, &PEN, 1, at(900.0, 100.0, 10.0));
        assert_eq!(s.current().pending().count(), 1);
        let eraser = Settings {
            tool: Tool::Eraser,
            ..PEN
        };
        t.retool(&mut s, &eraser);
        assert_eq!(t.role(1), Some(Role::Resting));
        assert_eq!(s.current().pending().count(), 0);
        assert_eq!(s.current().strokes.len(), 1, "the stroke is kept");
        // 搁着的手指再动也不写、不擦。
        t.moved(&mut s, &eraser, 1, at(900.0, 300.0, 20.0));
        assert_eq!(s.current().strokes.len(), 1);
        assert!(t.erasers().is_empty());
        // 另一根手指把刚写的那笔擦断。
        t.down(&mut s, &eraser, r, 2, Device::Touch, at(500.0, 50.0, 30.0));
        t.moved(&mut s, &eraser, 2, at(500.0, 150.0, 40.0));
        assert_eq!(s.current().strokes.len(), 2);
        t.up(&mut s, 2, false);
        t.up(&mut s, 1, false);
        assert_eq!(s.current().strokes.len(), 2);
        // 换回笔：擦着的手指同样停下，手掌照旧擦。
        t.down(&mut s, &eraser, r, 3, Device::Touch, at(300.0, 400.0, 50.0));
        let mut palm = at(700.0, 400.0, 50.0);
        palm.contact = Some((80.0, 100.0));
        t.down(&mut s, &eraser, r, 4, Device::Touch, palm);
        t.moved(&mut s, &PEN, 3, at(310.0, 400.0, 60.0));
        assert_eq!(t.role(3), Some(Role::Resting));
        assert!(matches!(t.role(4), Some(Role::Erase(_))));
        assert_eq!(s.current().pending().count(), 0);
    }

    #[test]
    fn move_mode_pans_with_one_finger_and_zooms_with_more() {
        let (mut s, r) = board();
        let mut t = Touches::default();
        let settings = Settings {
            tool: Tool::Move,
            ..PEN
        };
        t.down(
            &mut s,
            &settings,
            r,
            1,
            Device::Touch,
            at(100.0, 100.0, 0.0),
        );
        t.moved(&mut s, &settings, 1, at(130.0, 90.0, 10.0));
        let v = s.current().transform;
        assert_eq!((v.pan_x, v.pan_y, v.zoom), (30.0, -10.0, 1.0));
        // Three fingers pinching in to half their spread.
        t.down(
            &mut s,
            &settings,
            r,
            2,
            Device::Touch,
            at(330.0, 90.0, 500.0),
        );
        t.down(
            &mut s,
            &settings,
            r,
            3,
            Device::Touch,
            at(230.0, 290.0, 500.0),
        );
        t.moved(&mut s, &settings, 2, at(280.0, 90.0, 510.0));
        t.moved(&mut s, &settings, 3, at(230.0, 190.0, 510.0));
        t.moved(&mut s, &settings, 1, at(180.0, 90.0, 510.0));
        let v = s.current().transform;
        assert!((v.zoom - 0.5).abs() < 0.05, "{v:?}");
        // Zoom stops at the limit and moving back in starts from there.
        for k in 0..8 {
            let x = 230.0 - 2.0 * k as f32;
            t.moved(&mut s, &settings, 2, at(x, 90.0, 600.0 + k as f64));
        }
        assert!(s.current().transform.zoom >= crate::session::MIN_ZOOM);
        assert!(s.current().strokes.is_empty());
    }

    /// cargo test --release --lib eraser_cost -- --ignored --nocapture
    #[test]
    #[ignore]
    fn eraser_cost() {
        let mut board = Session::new();
        let region = Region {
            id: board.current().id,
            rect: Rect::new(0.0, 0.0, 1920.0, 1080.0),
            image: (1920.0, 1080.0),
        };
        // 20 万点，一半有压感，分布在 10 列 200 行。
        for k in 0..2000 {
            let i = board.current_mut();
            for j in 0..100 {
                let f = j as f32 / 99.0;
                let point = Point {
                    x: 50.0 + (k % 10) as f32 * 180.0 + 99.0 * f,
                    y: 90.0
                        + (k / 10) as f32 * 780.0 / 200.0
                        + 4.0 * (f * 9.9 + k as f32 * 0.01).sin(),
                };
                let pressure = (k % 2 == 0).then_some(1.0 - f);
                if j == 0 {
                    i.pen_begin(1, point, 0x80332211, 4.0, pressure);
                } else {
                    i.pen_append(1, point, pressure);
                }
            }
            i.pen_end(1);
        }
        for (mode, step) in [("空白", 1), ("板书", 1), ("快速", 9), ("手掌", 3)] {
            let mut batches = vec![];
            let settings = Settings {
                tool: if mode == "手掌" {
                    Tool::Pen
                } else {
                    Tool::Eraser
                },
                eraser: (96.0, 144.0),
                palm: Some((32.0, 45.0)),
                palm_boost: 1.2,
                ..PEN
            };
            for _ in 0..3 {
                let mut s = board.clone();
                let mut t = Touches::default();
                let mut down = at(20.0, if mode == "空白" { 1010.0 } else { 510.0 }, 0.0);
                if mode == "手掌" {
                    down.contact = Some((60.0, 90.0));
                }
                t.down(&mut s, &settings, region, 1, Device::Touch, down);
                for batch in 0..1824 / (8 * step) {
                    let start = Instant::now();
                    for k in 1..=8 {
                        let n = batch * 8 + k;
                        let x = 20.0 + (n * step) as f32;
                        let y = if mode == "空白" {
                            1010.0
                        } else {
                            510.0 + 21.0 * (x * 0.01).sin()
                        };
                        t.moved(&mut s, &settings, 1, at(x, y, n as f64 * 4.0));
                    }
                    batches.push(start.elapsed());
                }
                t.up(&mut s, 1, false);
                if mode != "空白" {
                    assert_ne!(s.current().strokes, board.current().strokes);
                    assert!(s.current_mut().undo());
                }
                assert_eq!(s.current().strokes, board.current().strokes);
            }
            batches.sort_unstable();
            println!(
                "{mode}，每 8 个采样的中位耗时 {:?}，P95 {:?}",
                batches[batches.len() / 2],
                batches[batches.len() * 95 / 100]
            );
        }
    }

    #[test]
    fn every_finger_erases_in_the_eraser_mode_and_one_sweep_is_one_step() {
        let (mut s, r) = board();
        let mut t = Touches::default();
        for (k, y) in [100.0, 200.0, 300.0].into_iter().enumerate() {
            t.down(&mut s, &PEN, r, k as u32, Device::Mouse, at(100.0, y, 0.0));
            t.moved(&mut s, &PEN, k as u32, at(900.0, y, 10.0));
            t.up(&mut s, k as u32, false);
        }
        assert_eq!(s.current().strokes.len(), 3);
        let eraser = Settings {
            tool: Tool::Eraser,
            ..PEN
        };
        // One finger rests on the third line and another sweeps fast down
        // through the other two: each takes out what its eraser, 40 wide,
        // covered, and the ink 2 either side.
        t.down(&mut s, &eraser, r, 5, Device::Touch, at(500.0, 50.0, 0.0));
        t.down(&mut s, &eraser, r, 6, Device::Touch, at(800.0, 300.0, 5.0));
        t.moved(&mut s, &eraser, 5, at(500.0, 250.0, 10.0));
        assert_eq!(
            t.erasers(),
            [
                (Point { x: 500.0, y: 250.0 }, (40.0, 60.0)),
                (Point { x: 800.0, y: 300.0 }, (40.0, 60.0))
            ]
        );
        let ends = |s: &Session| -> Vec<(f32, f32)> {
            let x = |p: &Point| p.x.round();
            s.current()
                .strokes
                .iter()
                .map(|k| (x(&k.points[0]), x(k.points.last().unwrap())))
                .collect()
        };
        assert_eq!(
            ends(&s),
            [
                (100.0, 478.0),
                (522.0, 900.0),
                (100.0, 478.0),
                (522.0, 900.0),
                (100.0, 778.0),
                (822.0, 900.0)
            ]
        );
        // Going on through the third line is the same sweep.
        t.moved(&mut s, &eraser, 5, at(500.0, 400.0, 20.0));
        assert_eq!(s.current().strokes.len(), 7);
        t.up(&mut s, 5, false);
        t.up(&mut s, 6, false);
        assert!(t.erasers().is_empty());
        assert!(s.current_mut().undo());
        assert_eq!(
            ends(&s),
            [
                (100.0, 900.0),
                (100.0, 900.0),
                (100.0, 778.0),
                (822.0, 900.0)
            ],
            "the sweep comes back at once"
        );
    }

    #[test]
    fn a_palm_erases_in_every_mode() {
        let (mut s, r) = board();
        let mut t = Touches::default();
        t.down(&mut s, &PEN, r, 1, Device::Pen, at(100.0, 100.0, 0.0));
        t.moved(&mut s, &PEN, 1, at(900.0, 100.0, 10.0));
        t.up(&mut s, 1, false);
        // A touch that lands small and spreads out within 200 ms.
        let mut palm = at(500.0, 60.0, 1000.0);
        palm.contact = Some((20.0, 20.0));
        t.down(&mut s, &PEN, r, 2, Device::Touch, palm);
        assert_eq!(t.role(2), Some(Role::Ink));
        palm.contact = Some((60.0, 90.0));
        palm.point.y = 90.0;
        palm.time = 1100.0;
        t.moved(&mut s, &PEN, 2, palm);
        assert_eq!(t.role(2), Some(Role::Erase((60.0, 90.0))));
        assert_eq!(s.current().pending().count(), 0);
        assert_eq!(s.current().strokes.len(), 2, "cut where it went");
        // Bigger the bigger the touch, at least half again the eraser, a
        // little bigger on small screens, counting in DIP.
        assert_eq!(
            super::palm(&PEN, Some((120.0, 150.0))),
            Some((100.0, 150.0))
        );
        let small = Settings {
            palm_boost: 1.2,
            dip: 2.0,
            ..PEN
        };
        let (w, h) = super::palm(&small, Some((240.0, 300.0))).unwrap();
        assert!(
            (w - 120.0).abs() < 1e-3 && (h - 180.0).abs() < 1e-3,
            "{w} {h}"
        );
        // Too late to become one: it keeps writing.
        let mut late = at(300.0, 300.0, 2000.0);
        t.down(&mut s, &PEN, r, 3, Device::Touch, late);
        late.contact = Some((60.0, 90.0));
        late.time = 2300.0;
        t.moved(&mut s, &PEN, 3, late);
        assert_eq!(t.role(3), Some(Role::Ink));
        // Without a palm size the digitizer cannot tell, and nothing erases.
        let off = Settings { palm: None, ..PEN };
        t.down(&mut s, &off, r, 4, Device::Touch, palm);
        assert_eq!(t.role(4), Some(Role::Ink));
    }

    #[test]
    fn a_pens_eraser_end_erases_and_a_resting_hand_does_nothing() {
        let (mut s, r) = board();
        let mut t = Touches::default();
        let mut pen = at(100.0, 100.0, 0.0);
        pen.pressure = Some(0.3);
        t.down(&mut s, &PEN, r, 1, Device::Pen, pen);
        // The hand comes down while the pen writes, as large as a palm or
        // growing to it, and erases nothing.
        t.down(&mut s, &PEN, r, 2, Device::Touch, at(300.0, 300.0, 10.0));
        let mut hand = at(350.0, 300.0, 20.0);
        hand.contact = Some((60.0, 90.0));
        t.moved(&mut s, &PEN, 2, hand);
        assert_eq!(t.role(2), Some(Role::Resting));
        hand.point.y = 100.0;
        t.down(&mut s, &PEN, r, 4, Device::Touch, hand);
        t.moved(&mut s, &PEN, 4, hand);
        assert_eq!(t.role(4), Some(Role::Resting));
        t.up(&mut s, 4, false);
        pen.point.x = 400.0;
        pen.pressure = Some(0.8);
        t.moved(&mut s, &PEN, 1, pen);
        t.up(&mut s, 1, false);
        t.up(&mut s, 2, false);
        let strokes = &s.current().strokes;
        assert_eq!(strokes.len(), 1);
        assert!(strokes[0].pressure[0] < 0.3 && strokes[0].pressure[1] > 0.8);
        let mut flipped = at(250.0, 100.0, 50.0);
        flipped.eraser = true;
        t.down(&mut s, &PEN, r, 3, Device::Pen, flipped);
        assert_eq!(t.role(3), Some(Role::Erase((40.0, 60.0))));
        assert_eq!(s.current().strokes.len(), 2);
    }

    #[test]
    fn the_hand_that_touches_just_before_the_pen_rests() {
        let (mut s, r) = board();
        let mut t = Touches::default();
        // Someone has been writing with a finger for a while; then a hand
        // touches the board, twice, and its pen lands.
        t.down(&mut s, &PEN, r, 1, Device::Touch, at(100.0, 400.0, 0.0));
        t.moved(&mut s, &PEN, 1, at(150.0, 400.0, 10.0));
        t.contacts.get_mut(&1).unwrap().at -= Duration::from_secs(2);
        t.down(&mut s, &PEN, r, 2, Device::Touch, at(500.0, 200.0, 1500.0));
        t.moved(&mut s, &PEN, 2, at(505.0, 210.0, 1510.0));
        t.down(&mut s, &PEN, r, 3, Device::Touch, at(540.0, 230.0, 1700.0));
        assert_eq!(s.current().pending().count(), 3);
        let mut pen = at(450.0, 150.0, 1800.0);
        pen.pressure = Some(0.5);
        t.down(&mut s, &PEN, r, 4, Device::Pen, pen);
        assert_eq!(
            (t.role(2), t.role(3)),
            (Some(Role::Resting), Some(Role::Resting))
        );
        assert_eq!(
            t.role(1),
            Some(Role::Ink),
            "the finger writing before goes on"
        );
        pen.point.x = 480.0;
        t.moved(&mut s, &PEN, 4, pen);
        t.moved(&mut s, &PEN, 2, at(520.0, 220.0, 1820.0));
        for id in [4, 3, 2, 1] {
            t.up(&mut s, id, false);
        }
        let strokes = &s.current().strokes;
        assert_eq!(strokes.len(), 2, "the pen's and the finger's");
        assert!(
            strokes
                .iter()
                .all(|k| k.points[0].y != 200.0 && k.points[0].y != 230.0)
        );
        assert_eq!(s.current().transform, ViewTransform::default());
    }

    /// Mean distance of `points` from their centre.
    fn spread_of(points: &[(f32, f32)]) -> f32 {
        let n = points.len() as f32;
        let (cx, cy) = points
            .iter()
            .fold((0.0, 0.0), |(x, y), p| (x + p.0 / n, y + p.1 / n));
        points
            .iter()
            .map(|p| (p.0 - cx).hypot(p.1 - cy))
            .sum::<f32>()
            / n
    }

    #[test]
    fn two_hands_zoom_with_all_their_fingers() {
        let (mut s, r) = board();
        let mut t = Touches::default();
        // Three fingers of the left hand, then three of the right, 40 ms
        // apart: the first two start the gesture and the rest join it.
        let ys = [200.0, 250.0, 300.0];
        for (k, y) in ys.into_iter().enumerate() {
            let k32 = k as u32;
            t.down(
                &mut s,
                &PEN,
                r,
                k32,
                Device::Touch,
                at(300.0, y, 40.0 * k as f64),
            );
        }
        for (k, y) in ys.into_iter().enumerate() {
            let k32 = 3 + k as u32;
            t.down(
                &mut s,
                &PEN,
                r,
                k32,
                Device::Touch,
                at(700.0, y, 120.0 + 40.0 * k as f64),
            );
        }
        for id in 0..6 {
            assert_eq!(t.role(id), Some(Role::Gesture), "finger {id}");
        }
        assert_eq!(s.current().pending().count(), 0);
        // Both hands spread out, one finger after another as their messages
        // come; the picture zooms by how far apart they are in all.
        let hands = |left: f32, right: f32| -> Vec<(f32, f32)> {
            ys.iter()
                .map(|y| (left, *y))
                .chain(ys.iter().map(|y| (right, *y)))
                .collect()
        };
        let (before, after) = (hands(300.0, 700.0), hands(150.0, 850.0));
        let under = image_under(&s, &r, Point { x: 500.0, y: 250.0 });
        for (id, (x, y)) in after.iter().enumerate() {
            t.moved(&mut s, &PEN, id as u32, at(*x, *y, 300.0));
        }
        let zoom = s.current().transform.zoom;
        let expected = spread_of(&after) / spread_of(&before);
        assert!((zoom - expected).abs() < 1e-3, "{zoom} vs {expected}");
        let now = image_under(&s, &r, Point { x: 500.0, y: 250.0 });
        assert!(
            dist(now, under) < 1e-2,
            "the centre stays put: {now:?} vs {under:?}"
        );
        // Fingers lifting one by one move nothing, nor write.
        for id in [5, 0, 3, 1] {
            t.up(&mut s, id, false);
        }
        // The two left slide down together: a pan, no zoom.
        t.moved(&mut s, &PEN, 2, at(150.0, 310.0, 400.0));
        t.moved(&mut s, &PEN, 4, at(850.0, 260.0, 400.0));
        assert!((s.current().transform.zoom - expected).abs() < 1e-3);
        t.up(&mut s, 2, false);
        t.up(&mut s, 4, false);
        assert!(s.current().strokes.is_empty());
    }

    #[test]
    fn a_gesture_ends_the_older_stroke_and_only_moves_with_its_own_fingers() {
        let (mut s, r) = board();
        let mut t = Touches::default();
        // Someone is writing.
        let start = at(100.0, 450.0, 400.0);
        let end = at(200.0, 450.0, 440.0);
        t.down(&mut s, &PEN, r, 9, Device::Touch, start);
        t.moved(&mut s, &PEN, 9, end);
        // One finger comes down 300 ms before the rest and stays put.
        t.down(&mut s, &PEN, r, 1, Device::Touch, at(300.0, 250.0, 500.0));
        t.moved(&mut s, &PEN, 1, at(302.0, 251.0, 600.0));
        t.down(&mut s, &PEN, r, 2, Device::Touch, at(320.0, 300.0, 800.0));
        assert_eq!(t.role(2), Some(Role::Ink), "nothing landed with it");
        assert!(t.down(&mut s, &PEN, r, 3, Device::Touch, at(700.0, 250.0, 840.0)));
        for id in 1..=3 {
            assert_eq!(t.role(id), Some(Role::Gesture), "finger {id}");
        }
        assert_eq!(t.role(9), Some(Role::Resting));
        assert_eq!(s.current().pending().count(), 0);
        let points = [start.point, end.point];
        assert_eq!(s.current().strokes[0].points, points);
        assert_eq!(s.current().transform, ViewTransform::default());

        t.moved(&mut s, &PEN, 3, at(740.0, 280.0, 860.0));
        let moved = s.current().transform;
        assert_ne!(moved, ViewTransform::default());
        t.moved(&mut s, &PEN, 9, at(250.0, 450.0, 870.0));
        assert_eq!(s.current().transform, moved);
        for id in 1..=3 {
            t.up(&mut s, id, false);
        }
        t.moved(&mut s, &PEN, 9, at(300.0, 450.0, 900.0));
        t.finish(&mut s, &PEN, 9, at(350.0, 450.0, 910.0));
        assert_eq!(s.current().pending().count(), 0);
        assert_eq!(s.current().strokes.len(), 1);
        assert_eq!(s.current().strokes[0].points, points);
        t.down(&mut s, &PEN, r, 9, Device::Touch, at(350.0, 450.0, 920.0));
        assert_eq!(t.role(9), Some(Role::Ink));
    }

    #[test]
    fn a_finger_held_well_before_a_gesture_stays_out_of_it() {
        // A finger resting since long before stays out of it.
        let (mut s, r) = board();
        let mut t = Touches::default();
        t.down(&mut s, &PEN, r, 1, Device::Touch, at(300.0, 250.0, 0.0));
        t.down(&mut s, &PEN, r, 2, Device::Touch, at(320.0, 300.0, 900.0));
        t.down(&mut s, &PEN, r, 3, Device::Touch, at(700.0, 250.0, 950.0));
        assert_eq!(t.role(1), Some(Role::Resting));
        assert_eq!(
            (t.role(2), t.role(3)),
            (Some(Role::Gesture), Some(Role::Gesture))
        );
    }

    #[test]
    fn far_pan_does_not_change_pen_or_eraser_scale() {
        let (_, region) = board();
        for turns in 0..4 {
            let t = ViewTransform {
                pan_x: 33554432.,
                pan_y: -33554432.,
                quarter_turns: turns,
                mirror: true,
                ..Default::default()
            };
            let (_, scale) = to_image(&t, &region, Point::default());
            assert_eq!(scale, if turns % 2 == 0 { 1. } else { 0.5 });
        }
    }

    #[test]
    fn zooming_keeps_the_point_under_the_fingers_in_every_orientation() {
        let rect = Rect::new(40.0, 30.0, 800.0, 600.0);
        for turns in 0..4 {
            for mirror in [false, true] {
                let mut v = ViewTransform {
                    zoom: 1.3,
                    pan_x: 25.0,
                    pan_y: -40.0,
                    quarter_turns: turns,
                    mirror,
                };
                let region = Region {
                    id: 1,
                    rect,
                    image: (640.0, 480.0),
                };
                let (from, to) = (Point { x: 300.0, y: 200.0 }, Point { x: 330.0, y: 260.0 });
                let before = to_image(&v, &region, from).0;
                zoom_about(&mut v, rect, from, to, 1.7);
                let after = to_image(&v, &region, to).0;
                assert!(
                    dist(before, after) < 1e-2,
                    "{turns} {mirror}: {before:?} {after:?}"
                );
            }
        }
    }
}

#[cfg(test)]
#[path = "fuzz/touch.rs"]
mod fuzz;
