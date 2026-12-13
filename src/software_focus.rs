//! 从直播亮度边缘判断是否值得进行一次小范围对比度对焦。
mod learning;
use crate::storage::{FocusCurve, FocusPoint, SoftwareFocusSettings};
use learning::{Trace, fit, increase, stable_pair};
use std::time::{Duration, Instant};

const INTERVAL: Duration = Duration::from_millis(200);
const SETTLE: Duration = Duration::from_millis(320);
const BLUR: f32 = 1.32;
// 每轮限制镜头移动次数，避免长时间打断课堂画面。
const MAX_PROBES: u8 = 6;

#[derive(Clone, Copy, Debug)]
struct Sample {
    sharpness: f32,
    energy: f32,
    severe: bool,
    scene: [u8; 24],
}

impl Sample {
    fn same_scene(self, other: Self) -> bool {
        self.scene_matches(other, u8::MAX, 8)
    }

    // 学习时还要看每一格，避免局部遮挡被全局平均值掩盖。
    fn scene_matches(self, other: Self, local: u8, mean: u32) -> bool {
        let mut total = 0;
        for (a, b) in self.scene.into_iter().zip(other.scene) {
            let diff = a.abs_diff(b);
            if diff > local {
                return false;
            }
            total += u32::from(diff);
        }
        total <= self.scene.len() as u32 * mean
    }
}

fn sample(data: &[u8], width: usize, height: usize) -> Option<Sample> {
    let radius = (width / 640).max(2);
    if width < 64 || height < 64 || radius >= height / 6 {
        return None;
    }
    let len = width.checked_mul(height)?.checked_mul(4)?;
    if data.len() < len {
        return None;
    }

    let luma = |x, y| {
        let index: usize = (y * width + x) * 4;
        (29 * i32::from(data[index])
            + 150 * i32::from(data[index + 1])
            + 77 * i32::from(data[index + 2]))
            >> 8
    };
    let fine_radius = (radius / 3).max(1);
    let coarse_radius = (radius * 4).min(width.min(height) / 4);
    let mut outlines = 0;
    let mut soft = 0;
    let mut scene = [0u16; 24];
    let (mut fine, mut broad, mut edges) = (0, 0, 0);
    // 取画面中央网格的细边缘与宽边缘。宽边缘用于判断纹理和检测场景变化。
    for gy in 0..32 {
        for gx in 0..48 {
            // 固定的分层错位采样覆盖 24 个区域，避免等间距横线、方格与采样周期重合。
            let k = (gy * 48 + gx) as u32;
            let offset = |salt: u32| (k.wrapping_mul(salt) >> 24) as usize;
            let coordinate = |n: usize, i: usize, j: usize, count: usize| {
                let margin = coarse_radius.max(n / 8);
                margin + (i * 256 + j) * (n - 2 * margin) / (count * 256)
            };
            let x = coordinate(width, gx, offset(0x9e3779b9), 48);
            let y = coordinate(height, gy, offset(0x7f4a7c15), 32);
            let left = luma(x - radius, y);
            let right = luma(x + radius, y);
            let top = luma(x, y - radius);
            let bottom = luma(x, y + radius);
            scene[(gy / 8) * 6 + gx / 8] += ((left + right + top + bottom + luma(x, y)) / 5) as u16;
            let bh = (left - right).abs();
            let bv = (top - bottom).abs();
            // 远距离仍有轮廓时才能把细节缺失作为严重失焦的证据。
            let coarse = (luma(x - coarse_radius, y) - luma(x + coarse_radius, y))
                .abs()
                .max((luma(x, y - coarse_radius) - luma(x, y + coarse_radius)).abs());
            outlines += i32::from(coarse >= 40);
            let wide = bh.max(bv);
            soft += i32::from(coarse >= 12 && wide < 10 && coarse > 2 * wide);
            if wide >= 15 {
                let narrow = if bh >= bv {
                    (luma(x - fine_radius, y) - luma(x + fine_radius, y)).abs()
                } else {
                    (luma(x, y - fine_radius) - luma(x, y + fine_radius)).abs()
                };
                // 极细的横线可能只落在宽采样的一端。检查端点相邻像素，避免把白纸上
                // 的单像素黑线当作宽渐变。低对比度噪声不参与这项补偿。
                let narrow = if narrow < 8 && wide >= 70 {
                    let near = if bh >= bv {
                        (left - luma(x - radius + 1, y))
                            .abs()
                            .max((right - luma(x + radius - 1, y)).abs())
                    } else {
                        (top - luma(x, y - radius + 1))
                            .abs()
                            .max((bottom - luma(x, y + radius - 1)).abs())
                    };
                    if near * 4 >= wide * 3 { near } else { narrow }
                } else {
                    narrow
                };
                fine += narrow.min(wide).pow(2);
                broad += wide.pow(2);
                edges += 1;
            }
        }
    }
    // 仍可分辨远距离轮廓、近距离梯度却消失时，不能当成白纸放行。
    let severe =
        (outlines >= 45 && (edges < 8 || broad < edges * 40 * 40)) || (soft >= 300 && edges < 8);
    (edges >= 45 || severe).then(|| Sample {
        // 平缓亮度变化的分数接近 1，锐利边缘的细尺度梯度更集中。
        sharpness: if edges < 45 {
            0.0
        } else {
            (fine as f32 / broad as f32) * (radius as f32 / fine_radius as f32).powi(2)
        },
        // 同一场景内用细尺度梯度能量比较焦点，避免宽边缘同步变强掩盖改善。
        energy: fine as f32,
        severe,
        scene: scene.map(|sum| (sum / 64) as u8),
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    Auto,
    Probe(i32),
    Finish(i32),
}

/// 一轮搜索的起始画面和迄今最佳的实测位置。它们只在爬山期间存在。
struct Climb {
    start: Sample,
    position: i32,
    peak: Sample,
}

pub(crate) struct Search {
    pub(crate) origin: i32,
    pub(crate) position: i32,
    next_sample: Instant,
    settle_frames: u8,
    previous: Option<Sample>,
    matching: u8,
    climb: Option<Climb>,
    min: i32,
    max: i32,
    direction: i32,
    probes: u8,
    monitor: Option<(Instant, Option<Sample>)>,
    retry_auto: Option<Instant>,
    prior: Option<FocusCurve>,
    learning_epoch: Option<u64>,
    trace: Trace,
    jump: bool,
    last_peak: Option<Sample>,
}

impl Search {
    pub(crate) fn new(origin: i32, min: i32, max: i32, step: i32, now: Instant) -> Option<Self> {
        if step <= 0 || !(min..=max).contains(&origin) {
            return None;
        }
        let direction = if origin.checked_sub(step).is_some_and(|v| v >= min) {
            -step
        } else if origin.checked_add(step).is_some_and(|v| v <= max) {
            step
        } else {
            return None;
        };
        Some(Self {
            origin,
            position: origin,
            next_sample: now + SETTLE,
            settle_frames: 3,
            previous: None,
            matching: 0,
            climb: None,
            min,
            max,
            direction,
            probes: 0,
            monitor: None,
            retry_auto: None,
            prior: None,
            learning_epoch: None,
            trace: Trace::Idle,
            jump: false,
            last_peak: None,
        })
    }

    pub(crate) fn configure(&mut self, settings: &SoftwareFocusSettings, key: &str) {
        self.prior = settings.prior(key, self.origin, self.direction.abs());
        let epoch = settings
            .learning_enabled()
            .then_some(settings.learning_epoch);
        if self.learning_epoch != epoch {
            self.learning_epoch = epoch;
            self.discard_learning();
        }
    }

    pub(crate) fn discard_learning(&mut self) {
        self.trace = Trace::Idle;
    }

    pub(crate) fn take_learned(&mut self) -> Option<(u64, FocusCurve)> {
        Some((self.learning_epoch?, self.trace.take()?))
    }

    /// 冷却后换页或同一页明显变糊都可以重新爬山，严重失焦随时交给自动。
    pub(crate) fn monitor(mut self, value: i32, now: Instant) -> Self {
        let climb = self.climb.take();
        self.last_peak = climb
            .as_ref()
            .filter(|c| c.position == value)
            .map(|c| c.peak);
        if value != self.origin && self.last_peak.is_some() {
            self.trace.returned(value, self.direction.abs(), now);
        } else {
            self.discard_learning();
        }
        self.jump = false;
        self.origin = value;
        self.position = value;
        self.monitor = Some((now + Duration::from_secs(3), climb.map(|c| c.start)));
        self.probes = 0;
        let step = self.direction.abs();
        self.direction = if value.checked_sub(step).is_some_and(|v| v >= self.min) {
            -step
        } else {
            step
        };
        self.previous = None;
        self.matching = 0;
        self.next_sample = now + SETTLE;
        self.settle_frames = 3;
        self
    }

    /// 自动模式不可用时继续观察。只抑制反复切到自动，不影响随后可以搜索的轻度失焦。
    pub(crate) fn auto_unavailable(&mut self, now: Instant) {
        self.retry_auto = Some(now + Duration::from_secs(10));
        self.previous = None;
        self.matching = 0;
        self.discard_learning();
    }

    pub(crate) fn busy(&self) -> bool {
        self.climb.is_some() || self.matching != 0 || self.settle_frames != 0
    }

    /// 快门到达时立即复查当前场景，但不缩短试探过程的电机等待和连续采样间隔。
    pub(crate) fn request_sample(&mut self, now: Instant) {
        if !self.busy() {
            self.next_sample = now;
        }
    }

    pub(crate) fn observe(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        now: Instant,
    ) -> Option<Decision> {
        self.settle_frames = self.settle_frames.saturating_sub(1);
        if self.settle_frames > 0 || now < self.next_sample {
            return None;
        }
        self.next_sample = now + INTERVAL;
        self.consider(sample(bgra, width as usize, height as usize), now)
    }

    fn consider(&mut self, current: Option<Sample>, now: Instant) -> Option<Decision> {
        if let Some(climb) = &mut self.climb {
            let base = climb.start;
            let Some(current) = current.filter(|current| base.same_scene(*current)) else {
                return Some(Decision::Finish(self.origin));
            };
            let previous = self.previous.replace(current)?;
            if !previous.same_scene(current)
                || (previous.sharpness - current.sharpness).abs() >= 0.05
            {
                return Some(Decision::Finish(self.origin));
            }
            self.trace.record(self.position, previous, current);
            let energy = previous.energy.min(current.energy);
            let measured = Sample { energy, ..current };
            let improved = energy > climb.peak.energy * 1.05;
            if improved {
                climb.position = self.position;
                climb.peak = measured;
            }
            let best = climb.position;
            if self.probes == 1
                && let Some(prior) = self.prior
                && let Some(target) = predict(prior, self.origin, self.direction, base, measured)
                && (self.min..=self.max).contains(&target)
            {
                self.direction = if target > self.origin {
                    self.direction.abs()
                } else {
                    -self.direction.abs()
                };
                // 不用预测命中的局部样本反过来证明该预测正确。
                self.discard_learning();
                self.jump = true;
                return Some(self.move_to(target, now));
            }
            if std::mem::take(&mut self.jump) && !improved {
                // 预测未改善，从已验证位置继续。相邻位置刚刚试过则直接回峰，避免原地再试一次。
                if best.checked_add(self.direction) == Some(self.position) {
                    return Some(Decision::Finish(best));
                }
                self.position = best;
                return Some(self.next_probe(now));
            }
            if improved {
                return Some(self.next_probe(now));
            }
            // 第一步没有上升才反向试探。爬过峰值或进入平台后直接回到最佳位置。
            if self.probes == 1 && best == self.origin {
                self.direction = -self.direction;
                self.position = self.origin;
                return Some(self.next_probe(now));
            }
            return Some(Decision::Finish(best));
        }

        self.trace.verify(current, now);
        if let (Some((_, reference)), Some(s)) = (&mut self.monitor, current) {
            reference.get_or_insert(s);
            if s.sharpness >= BLUR
                && !s.severe
                && self
                    .last_peak
                    .is_none_or(|old| !old.same_scene(s) || s.sharpness > old.sharpness)
            {
                self.last_peak = Some(s);
            }
        }
        let Some(current) = current.filter(|s| {
            s.sharpness < BLUR
                && (!s.severe || self.retry_auto.is_none_or(|at| now >= at))
                && (s.severe
                    || self.monitor.is_none_or(|(until, reference)| {
                        now >= until
                            && (reference.is_some_and(|base| !base.same_scene(*s))
                                || self.last_peak.is_some_and(|peak| {
                                    peak.same_scene(*s)
                                        && s.sharpness < peak.sharpness * 0.80
                                        && s.energy < peak.energy * 0.76
                                }))
                    }))
        }) else {
            self.previous = None;
            self.matching = 0;
            return None;
        };
        self.matching = if self.previous.is_some_and(|previous| {
            previous.severe == current.severe
                && previous.same_scene(current)
                && (previous.sharpness - current.sharpness).abs() < 0.05
        }) {
            self.matching + 1
        } else {
            1
        };
        let last = self.previous.replace(current);
        if self.matching < 3 {
            return None;
        }
        if current.severe {
            return Some(Decision::Auto);
        }
        if self.learning_epoch.is_some()
            && let Some(a) = last
        {
            self.trace = Trace::start(self.origin, a, current);
        }
        self.monitor = None;
        self.climb = Some(Climb {
            start: current,
            position: self.origin,
            peak: current,
        });
        Some(self.next_probe(now))
    }

    fn move_to(&mut self, position: i32, now: Instant) -> Decision {
        self.probes += 1;
        self.position = position;
        self.previous = None;
        self.next_sample = now + SETTLE;
        self.settle_frames = 3;
        Decision::Probe(position)
    }

    fn next_probe(&mut self, now: Instant) -> Decision {
        if self.probes < MAX_PROBES
            && let Some(position) = self.position.checked_add(self.direction)
            && (self.min..=self.max).contains(&position)
        {
            self.move_to(position, now)
        } else {
            Decision::Finish(self.climb.as_ref().map_or(self.origin, |c| c.position))
        }
    }
}

// 轻度高斯模糊下，细宽梯度比减去 1 的倒数近似随边缘扩散方差线性变化。
// 比值太接近 1 时，噪声会被倒数放大，放弃估算。
fn spread(s: Sample) -> Option<f32> {
    if s.sharpness >= 1.03 && !s.severe {
        Some(1. / (s.sharpness - 1.))
    } else {
        None
    }
}

/// 设起点距峰值 d 步，模糊量为 base + k*d²，试探一步后为 base + k*(d-1)²。
/// 用差值求有符号距离，用两帧的绝对模糊量和细节能量交叉验证。
fn predict(prior: FocusCurve, origin: i32, delta: i32, a: Sample, b: Sample) -> Option<i32> {
    if !prior.applies_at(origin, delta.checked_abs()?)
        || a.severe
        || b.severe
        || !a.same_scene(b)
        || a.energy <= 0.
        || b.energy <= 0.
    {
        return None;
    }
    let change = (b.energy / a.energy).ln();
    if !(0.08..=1.6).contains(&change.abs()) {
        return None;
    }
    let [base, k] = prior.spread.map(|v| f32::from(v) / 1000.);
    let (u, v) = (spread(a)?, spread(b)?);
    let steps = 0.5 * (1. + (u - v) / k);
    let from_a = ((u - base).max(0.) / k).sqrt();
    let from_b = ((v - base).max(0.) / k).sqrt();
    if !(1.5..=4.4).contains(&steps.abs())
        || change.signum() != steps.signum()
        || (steps.abs() - from_a).abs() > 0.65
        || ((steps - 1.).abs() - from_b).abs() > 0.65
    {
        return None;
    }
    let estimate = (steps + steps.signum() * from_a + 1. + steps.signum() * from_b) / 3.;
    if !(1.5..=4.4).contains(&estimate.abs()) {
        return None;
    }
    origin.checked_add(delta.checked_mul(estimate.round() as i32)?)
}

/// 在用户已调清的中心位置和两个相邻位置，各取两帧稳定图像。只保留响应参数。
pub(crate) struct CalibrationRun {
    point: FocusPoint,
    center: Option<Sample>,
    left: Option<f32>,
    prev: Option<Sample>,
    pub result: Option<FocusPoint>,
    next: Instant,
    end: Instant,
}
impl CalibrationRun {
    pub fn new(cm: u16, value: i32, min: i32, max: i32, step: i32, now: Instant) -> Option<Self> {
        if !(5..=200).contains(&cm)
            || step <= 0
            || value.checked_sub(step)? < min
            || value.checked_add(step)? > max
        {
            return None;
        }
        Some(Self {
            point: FocusPoint {
                cm,
                value,
                step,
                spread: [0; 2],
            },
            center: None,
            left: None,
            prev: None,
            result: None,
            next: now,
            end: now + Duration::from_secs(6),
        })
    }
    pub fn origin(&self) -> i32 {
        self.point.value
    }
    pub fn observe(&mut self, data: &[u8], w: u32, h: u32, now: Instant) -> Option<Decision> {
        if now >= self.end {
            return Some(Decision::Finish(self.origin()));
        }
        if now < self.next {
            return None;
        }
        self.next = now + Duration::from_millis(100);
        self.consider(sample(data, w as _, h as _))
    }
    fn consider(&mut self, s: Option<Sample>) -> Option<Decision> {
        let done = Some(Decision::Finish(self.origin()));
        let Some(s) = s.filter(|s| !s.severe && s.energy > 0.) else {
            return done;
        };
        let a = self.prev.replace(s)?;
        self.prev = None;
        let Some(s) = stable_pair(a, s) else {
            return done;
        };
        let Some(center) = self.center else {
            if s.sharpness < BLUR {
                return done;
            }
            self.center = Some(s);
            return Some(Decision::Probe(self.origin() - self.point.step));
        };
        if !center.same_scene(a) {
            return done;
        }
        let Some(increment) = increase(center, s) else {
            return done;
        };
        let Some(left) = self.left else {
            self.left = Some(increment);
            return Some(Decision::Probe(self.origin() + self.point.step));
        };
        if let Some(spread) = fit(center, left, increment) {
            self.point.spread = spread;
            self.result = Some(self.point);
        }
        done
    }
}

/// 硬件接管后等待稳定清晰的连续图像，只有软件发起的接管才允许回锁。
pub(crate) struct AutoWatch {
    next: Instant,
    end: Option<Instant>,
    last: Option<Sample>,
    count: u8,
}
impl AutoWatch {
    pub fn new(now: Instant) -> Self {
        Self {
            next: now + Duration::from_millis(650),
            end: Some(now + Duration::from_secs(5)),
            last: None,
            count: 0,
        }
    }
    /// 未设置桌面焦点时被动等待硬件合焦。白纸可能一直没有纹理，不限时也不挡快门。
    pub fn initial(now: Instant) -> Self {
        Self {
            end: None,
            ..Self::new(now)
        }
    }
    pub fn blocking(&self) -> bool {
        self.end.is_some()
    }
    pub fn check(&mut self, data: &[u8], w: u32, h: u32, now: Instant) -> Option<bool> {
        if self.end.is_some_and(|end| now >= end) {
            return Some(false);
        }
        if now < self.next {
            return None;
        }
        self.next = now + INTERVAL;
        let cur = sample(data, w as _, h as _).filter(|s| !s.severe && s.sharpness >= BLUR);
        self.count = if self.last.zip(cur).is_some_and(|(a, b)| {
            a.same_scene(b) && (a.sharpness - b.sharpness).abs() < 0.1 * a.sharpness
        }) {
            self.count + 1
        } else {
            0
        };
        self.last = cur;
        (self.count >= 2).then_some(true)
    }
}

/// 镜头指令返回不代表传感器已经曝光出新画面。还要排空旧帧和等待电机停稳。
#[derive(Default)]
pub(crate) struct Lens {
    until: Option<Instant>,
    remaining: u8,
}
impl Lens {
    pub fn moved(&mut self, now: Instant, auto: bool) {
        self.until = Some(
            now + if auto {
                Duration::from_millis(600)
            } else {
                SETTLE
            },
        );
        self.remaining = 3;
    }
    pub fn ready(&mut self, now: Instant) -> bool {
        self.remaining = self.remaining.saturating_sub(1);
        self.remaining == 0 && self.until.is_none_or(|end| now >= end)
    }
}

pub(crate) const SHUTTER_TIMEOUT: Duration = Duration::from_secs(6);

/// 只比较同场景、相邻且已稳定的帧。没有纹理的白纸允许拍摄。
#[derive(Default)]
pub(crate) struct Burst {
    first: Option<([u8; 96], Option<Sample>)>,
    count: u8,
    best: f32,
}
impl Burst {
    pub fn observe(&mut self, data: &[u8], width: u32, height: u32, ready: bool) -> (bool, bool) {
        let (w, h) = (width as usize, height as usize);
        if !ready || w == 0 || h == 0 || w.checked_mul(h) != Some(data.len() / 4) {
            *self = Self::default();
            return (false, false);
        }
        let s = sample(data, w, h);
        if s.is_some_and(|v| v.severe) {
            *self = Self::default();
            return (false, false);
        }
        let scene = std::array::from_fn(|i| {
            let x = (i % 12 * 2 + 1) * w / 24;
            let y = (i / 12 * 2 + 1) * h / 16;
            let k = (y * w + x) * 4;
            ((data[k] as u16 + 2 * data[k + 1] as u16 + data[k + 2] as u16) / 4) as u8
        });
        if !self.first.is_some_and(|(previous, base)| {
            let motion = previous
                .iter()
                .zip(scene)
                .map(|(a, b)| u32::from(a.abs_diff(b)))
                .sum::<u32>();
            motion <= 96 * 12
                && match (base, s) {
                    (Some(a), Some(b)) => {
                        a.same_scene(b)
                            && (a.sharpness - b.sharpness).abs() <= 0.12 * a.sharpness.max(1.0)
                    }
                    (None, None) => true,
                    _ => false,
                }
        }) {
            self.first = Some((scene, s));
            self.count = 0;
            self.best = 0.0;
        }
        let score = s.map_or(0.0, |v| v.energy);
        let replace = self.count == 0 || score > self.best;
        self.best = self.best.max(score);
        self.count += 1;
        (replace, self.count >= 3)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chart(ramp: usize) -> Vec<u8> {
        let mut row = [0; 640 * 4];
        for (x, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            // 同一条纹图在不同焦点下的边缘宽度。
            let bright = (0..ramp)
                .filter(|offset| (x + offset + 63 - ramp / 2) % 31 < 15)
                .count();
            let value = (30 + bright * 190 / ramp) as u8;
            pixel[..3].fill(value);
        }
        row.repeat(360)
    }

    fn feed(search: &mut Search, frame: &[u8], now: Instant) -> Option<Decision> {
        (0..3).find_map(|_| search.observe(frame, 640, 360, now))
    }

    #[test]
    fn sharp_ruled_pages_and_heavy_blur_do_not_alias() {
        let mut data = vec![230; 1920 * 1080 * 4];
        for gap in [44, 80, 90, 120] {
            for offset in 0..16 {
                data.fill(230);
                for y in (offset..1080).step_by(gap) {
                    data[y * 7680..(y + 1) * 7680].fill(40);
                }
                assert!(
                    sample(&data, 1920, 1080).is_none_or(|s| !s.severe && s.sharpness >= BLUR),
                    "gap={gap}, offset={offset}"
                );
                let mut burst = Burst::default();
                assert!(
                    (0..3).any(|_| burst.observe(&data, 1920, 1080, true).1),
                    "gap={gap} offset={offset}"
                );
            }
        }
        let row = (0..1920usize)
            .flat_map(|i| {
                let v = (0..81).filter(|k| (i + 90 + k - 40) % 90 < 45).count();
                [(40 + v * 180 / 81) as u8; 4]
            })
            .collect::<Vec<_>>();
        let page = row.repeat(1080);
        assert!(sample(&page, 1920, 1080).is_some_and(|v| v.severe));
    }

    #[test]
    fn calibration_waits_between_frames_and_times_out_without_writing() {
        let now = Instant::now();
        let mut run = CalibrationRun::new(35, 50, 0, 100, 5, now).unwrap();
        let frame = chart(1);
        assert_eq!(run.observe(&frame, 640, 360, now), None);
        assert_eq!(run.observe(&frame, 640, 360, now), None);
        assert_eq!(
            run.observe(&frame, 640, 360, now + INTERVAL),
            Some(Decision::Probe(45))
        );
        assert_eq!(
            run.observe(&frame, 640, 360, now + Duration::from_secs(6)),
            Some(Decision::Finish(50))
        );
        assert!(run.result.is_none());
    }

    // 生成不同镜头位置对应的模糊条纹，经过真实像素采样后再拟合。
    fn blurred_chart(steps: f64) -> Vec<u8> {
        let sigma = 0.85f64.hypot(steps * 1.25);
        let row = (0usize..1920)
            .flat_map(|i| {
                let (mut l, mut sum) = (0., 0.);
                for k in 0..51 {
                    let weight = (-0.5 * ((k as f64 - 25.) / sigma).powi(2)).exp();
                    l += weight
                        * if (i + 65 + k - 25) % 65 < 32 {
                            30.
                        } else {
                            225.
                        };
                    sum += weight;
                }
                [(l / sum).round() as u8; 4]
            })
            .collect::<Vec<_>>();
        row.repeat(1080)
    }

    fn image(steps: f64) -> Sample {
        sample(&blurred_chart(steps), 1920, 1080).unwrap()
    }

    fn learning_search(settings: &SoftwareFocusSettings, now: Instant) -> Search {
        let mut search = Search::new(65, 0, 100, 5, now).unwrap();
        search.configure(settings, "cam@1920x1080");
        search
    }

    fn climb(settings: &SoftwareFocusSettings, now: Instant) -> Search {
        let mut search = learning_search(settings, now);
        let start = image(3.);
        search.consider(Some(start), now);
        search.consider(Some(start), now);
        assert_eq!(search.consider(Some(start), now), Some(Decision::Probe(60)));
        for (distance, planned) in [
            (2., Decision::Probe(55)),
            (1., Decision::Probe(50)),
            (0., Decision::Probe(45)),
            (1., Decision::Finish(50)),
        ] {
            let s = image(distance);
            assert_eq!(search.consider(Some(s), now), None);
            assert_eq!(search.consider(Some(s), now), Some(planned));
        }
        assert!(search.take_learned().is_none());
        search
    }

    #[test]
    fn failed_return_to_peak_resumes_at_the_origin_without_learning() {
        use crate::storage::FocusChange::*;
        let mut settings = SoftwareFocusSettings::default();
        settings.apply(&Enabled(true));
        settings.apply(&Learning(true));
        let now = Instant::now();
        let search = climb(&settings, now);
        let origin = search.origin;
        let mut search = search.monitor(origin, now);
        let sharp = image(0.);
        for n in 0..3 {
            assert_eq!(
                search.consider(Some(sharp), now + SETTLE + INTERVAL * n),
                None
            );
            assert!(search.take_learned().is_none());
        }
        let mut other_page = image(3.);
        other_page.scene = [30; 24];
        for second in 4..=6 {
            let decision = search.consider(Some(other_page), now + Duration::from_secs(second));
            assert_eq!(decision, (second == 6).then_some(Decision::Probe(60)));
        }
    }

    #[test]
    fn two_verified_climbs_produce_a_shortcut_after_restart() {
        use crate::storage::FocusChange::*;
        let mut settings = SoftwareFocusSettings::default();
        for c in [Enabled(true), Learning(true), Predictive(true)] {
            settings.apply(&c);
        }
        let now = Instant::now();
        let sharp = image(0.);
        for _ in 0..2 {
            let mut search = climb(&settings, now).monitor(50, now);
            assert_eq!(search.consider(Some(sharp), now + SETTLE), None);
            assert_eq!(search.take_learned(), None);
            assert_eq!(search.consider(Some(sharp), now + SETTLE + INTERVAL), None);
            let (epoch, curve) = search.take_learned().unwrap();
            assert_eq!((curve.value, curve.step), (50, 5));
            assert_eq!(search.take_learned(), None);
            assert!(settings.apply(&Observed {
                key: "cam@1920x1080".into(),
                epoch,
                curve
            }));
        }
        let json = serde_json::to_string(&settings).unwrap();
        for field in ["energy", "scene", "sharpness", "learning_epoch", "cm"] {
            assert!(!json.contains(field));
        }
        let restored = serde_json::from_str(&json).unwrap();
        let mut search = learning_search(&restored, now);
        let start = image(3.);
        for _ in 0..3 {
            search.consider(Some(start), now);
        }
        let mut step = |s| {
            assert_eq!(search.consider(Some(s), now), None);
            search.consider(Some(s), now)
        };
        assert_eq!(step(image(2.)), Some(Decision::Probe(50)));
        assert_eq!(step(sharp), Some(Decision::Probe(45)));
        assert_eq!(step(image(1.)), Some(Decision::Finish(50)));
        let mut search = search.monitor(50, now);
        for _ in 0..3 {
            search.consider(Some(sharp), now + SETTLE);
        }
        assert_eq!(
            search.take_learned(),
            None,
            "预测不能为自身再提供一次学习证据"
        );
    }

    #[test]
    fn learning_ignores_old_frames_after_each_move_at_common_frame_rates() {
        use crate::storage::FocusChange::*;
        let frames: Vec<_> = (0..=4).map(|n| blurred_chart(f64::from(n))).collect();
        let key = "cam@1920x1080";
        for fps in [15, 30, 60] {
            for origin in [35, 65] {
                let mut settings = SoftwareFocusSettings::default();
                for change in [Enabled(true), Learning(true), Predictive(true)] {
                    settings.apply(&change);
                }
                for trial in 0..3 {
                    let start = Instant::now();
                    let mut search = Search::new(origin, 0, 100, 5, start).unwrap();
                    search.configure(&settings, key);
                    let (mut prev, mut current, mut moved) = (origin, origin, start);
                    let mut probes = 0;
                    let mut finished = false;
                    let mut observation = None;
                    for frame in 1..=fps * 7 {
                        let time =
                            start + Duration::from_secs_f64(f64::from(frame) / f64::from(fps));
                        // 驱动已经回读新位置，但前 300 毫秒出队的仍然是移动前的帧。
                        let exposure = if time - moved < Duration::from_millis(300) {
                            prev
                        } else {
                            current
                        };
                        let data = &frames[(exposure.abs_diff(50) / 5) as usize];
                        if let Some(decision) = search.observe(data, 1920, 1080, time) {
                            assert!(!finished);
                            prev = current;
                            moved = time;
                            current = match decision {
                                Decision::Probe(value) => {
                                    probes += 1;
                                    value
                                }
                                Decision::Finish(value) => {
                                    finished = true;
                                    search = search.monitor(value, time);
                                    value
                                }
                                Decision::Auto => panic!("轻度失焦不应切到硬件自动"),
                            };
                        }
                        if let Some(result) = search.take_learned() {
                            assert!(finished);
                            assert!(time - moved >= SETTLE + INTERVAL);
                            observation = Some(result);
                            break;
                        }
                    }
                    assert!(finished);
                    assert_eq!(current, 50);
                    if trial < 2 {
                        let (epoch, curve) = observation.expect("完整搜索应产生样本");
                        assert_eq!(curve.value, 50);
                        assert!(settings.apply(&Observed {
                            key: key.into(),
                            epoch,
                            curve
                        }));
                    } else {
                        assert_eq!(probes, 3);
                        assert!(observation.is_none());
                    }
                }
            }
        }
    }

    #[test]
    fn changed_scene_late_frame_and_reset_cancel_pending_confirmation() {
        use crate::storage::FocusChange::*;
        let mut settings = SoftwareFocusSettings::default();
        settings.apply(&Enabled(true));
        settings.apply(&Learning(true));
        let now = Instant::now();
        let peak = image(0.);
        for trial in 0..6 {
            let mut search = climb(&settings, now).monitor(50, now);
            let mut frame = peak;
            let mut t = now + SETTLE;
            match trial {
                0 => frame.scene[0] = frame.scene[0].saturating_add(48),
                1 => frame.energy *= 0.5,
                2 => t += Duration::from_secs(3),
                3 => search.discard_learning(),
                4 => {
                    settings.apply(&ClearLearned("cam@1920x1080".into()));
                    search.configure(&settings, "cam@1920x1080");
                }
                _ => {
                    search.consider(None, t);
                }
            }
            search.consider(Some(frame), t);
            for _ in 0..3 {
                search.consider(Some(peak), t + INTERVAL);
            }
            assert!(search.take_learned().is_none(), "trial={trial}");
        }
    }

    #[test]
    fn fit_two_sides_and_verify_a_predicted_jump() {
        let now = Instant::now();
        let mut run = CalibrationRun::new(35, 50, 0, 100, 5, now).unwrap();
        assert!(CalibrationRun::new(35, 0, 0, 100, 5, now).is_none());
        let (s, flank) = (image(0.), image(1.));
        for (v, expected) in [
            (s, Decision::Probe(45)),
            (flank, Decision::Probe(55)),
            (flank, Decision::Finish(50)),
        ] {
            assert_eq!(run.consider(Some(v)), None);
            assert_eq!(run.consider(Some(v)), Some(expected));
        }
        let model = FocusCurve::from(run.result.unwrap());
        assert!(model.spread[1] > 0);
        let mut search = Search::new(65, 0, 100, 5, now).unwrap();
        search.prior = Some(model);
        let baseline = image(3.);
        let next = image(2.);
        assert_eq!(predict(model, 65, 5, baseline, image(4.)), Some(50));
        assert_eq!(
            predict(
                model,
                65,
                -5,
                baseline,
                Sample {
                    energy: baseline.energy * 0.85,
                    ..next
                }
            ),
            None
        );
        for _ in 0..2 {
            assert_eq!(search.consider(Some(baseline), now), None);
        }
        assert_eq!(
            search.consider(Some(baseline), now),
            Some(Decision::Probe(60))
        );
        assert_eq!(search.consider(Some(next), now), None);
        assert_eq!(search.consider(Some(next), now), Some(Decision::Probe(50)));
        assert_eq!(search.consider(Some(baseline), now), None);
        assert_eq!(
            search.consider(Some(baseline), now),
            Some(Decision::Probe(55))
        );
        assert!(
            predict(
                model,
                65,
                -5,
                baseline,
                Sample {
                    scene: [0; 24],
                    ..next
                }
            )
            .is_none()
        );
        assert!(predict(model, 65, 1, baseline, next).is_none());
    }

    #[test]
    fn failed_prediction_next_to_the_best_does_not_repeat_that_probe() {
        let now = Instant::now();
        let mut search = Search::new(65, 0, 100, 5, now).unwrap();
        let center = image(0.);
        let rise = increase(center, image(1.)).unwrap();
        search.prior = Some(FocusCurve {
            value: 55,
            step: 5,
            spread: fit(center, rise, rise).unwrap(),
        });
        let start = image(2.);
        for _ in 0..2 {
            assert_eq!(search.consider(Some(start), now), None);
        }
        assert_eq!(search.consider(Some(start), now), Some(Decision::Probe(60)));
        let better = image(1.);
        assert_eq!(search.consider(Some(better), now), None);
        assert_eq!(
            search.consider(Some(better), now),
            Some(Decision::Probe(55))
        );
        assert!(search.jump);
        assert_eq!(search.consider(Some(start), now), None);
        assert_eq!(
            search.consider(Some(start), now),
            Some(Decision::Finish(60))
        );
    }

    #[test]
    fn initial_auto_does_not_block_shutter_or_expire_on_blank_paper() {
        let now = Instant::now();
        let mut watch = AutoWatch::initial(now);
        assert!(!watch.blocking());
        assert!(AutoWatch::new(now).blocking());
        let blank = vec![255; 640 * 360 * 4];
        assert_eq!(
            watch.check(&blank, 640, 360, now + Duration::from_secs(60)),
            None
        );
        let chart = chart(1);
        for i in 1..=3 {
            assert_eq!(
                watch.check(&chart, 640, 360, now + Duration::from_secs(60 + i)),
                (i == 3).then_some(true)
            );
        }
    }

    #[test]
    fn auto_watch_requires_stable_texture_and_can_time_out() {
        let now = Instant::now();
        let mut watch = AutoWatch::new(now);
        let s = chart(1);
        for i in 1..=3 {
            assert_eq!(
                watch.check(&s, 640, 360, now + Duration::from_secs(i)),
                (i == 3).then_some(true)
            );
        }
        assert_eq!(
            AutoWatch::new(now).check(&s, 640, 360, now + Duration::from_secs(6)),
            Some(false)
        );
        let mut search = Search::new(55, 0, 100, 5, now).unwrap().monitor(50, now);
        let mut a = sample(&s, 640, 360).unwrap();
        search.consider(Some(a), now);
        a.sharpness = 1.;
        a.energy *= 0.45;
        for i in 4..=6 {
            assert_eq!(
                search.consider(Some(a), now + Duration::from_secs(i)),
                (i == 6).then_some(Decision::Probe(45))
            );
        }
    }

    #[test]
    fn shutter_waits_for_lens_and_restarts_on_motion_or_probe() {
        let now = Instant::now();
        let mut lens = Lens::default();
        lens.moved(now, true);
        assert!(!lens.ready(now + SETTLE));
        assert!(!lens.ready(now + SETTLE));
        assert!(!lens.ready(now + SETTLE));
        assert!(lens.ready(now + Duration::from_millis(600)));
        lens.moved(now, false);
        for ready in [false, false, true] {
            assert_eq!(lens.ready(now + SETTLE), ready);
        }
        let mut burst = Burst::default();
        let sharp = chart(1);
        let white = vec![240; 640 * 360 * 4];
        let mut frame = |p: &[u8], ready| burst.observe(p, 640, 360, ready);
        assert_eq!(frame(&sharp, true), (true, false));
        assert_eq!(frame(&sharp, true), (false, false));
        assert_eq!(frame(&sharp, false), (false, false));
        assert_eq!(frame(&sharp, true), (true, false));
        assert_eq!(frame(&chart(21), true), (false, false));
        assert_eq!(frame(&sharp, true), (true, false));
        assert_eq!(frame(&white, true), (true, false));
        assert_eq!(frame(&white, true), (false, false));
        assert_eq!(frame(&white, true), (false, true));
    }

    #[test]
    fn new_stable_page_can_start_a_second_climb() {
        let now = Instant::now();
        let mut search = Search::new(50, 0, 100, 5, now).unwrap().monitor(45, now);
        assert!(search.busy());
        search.request_sample(now);
        assert!(SHUTTER_TIMEOUT > SETTLE * u32::from(MAX_PROBES));
        let mut mild = sample(&chart(7), 640, 360).unwrap();
        for t in 1..=5 {
            assert_eq!(
                search.consider(Some(mild), now + Duration::from_secs(t)),
                None
            );
        }
        mild.scene = [30; 24];
        for t in 6..=8 {
            assert_eq!(
                search.consider(Some(mild), now + Duration::from_secs(t)),
                (t == 8).then_some(Decision::Probe(40))
            );
        }
    }

    #[test]
    fn flat_and_sharp_frames_leave_the_lens_in_place() {
        let now = Instant::now();
        let mut search = Search::new(50, 0, 100, 5, now).unwrap();
        let flat = vec![180; 640 * 360 * 4];
        let sharp = chart(1);
        assert!(sample(&flat, 640, 360).is_none());
        assert!(sample(&sharp, 640, 360).unwrap().sharpness >= BLUR);
        for second in 1..=8 {
            let frame = if second <= 4 { &flat } else { &sharp };
            assert_eq!(
                feed(&mut search, frame, now + Duration::from_secs(second)),
                None
            );
        }
    }

    #[test]
    fn reverses_then_returns_to_the_peak_after_a_decline() {
        let now = Instant::now();
        let mut search = Search::new(50, 0, 100, 5, now).unwrap();
        let blur = chart(7);
        let sharp = chart(1);
        assert!(sample(&blur, 640, 360).unwrap().sharpness < BLUR);
        let mut next = |frame, second| feed(&mut search, frame, now + Duration::from_secs(second));
        assert_eq!(next(&blur, 1), None);
        assert_eq!(next(&blur, 2), None);
        assert_eq!(next(&blur, 3), Some(Decision::Probe(45)));
        assert_eq!(next(&blur, 4), None);
        assert_eq!(next(&blur, 5), Some(Decision::Probe(55)));
        assert_eq!(next(&sharp, 6), None);
        assert_eq!(next(&sharp, 7), Some(Decision::Probe(60)));
        assert_eq!(next(&blur, 8), None);
        assert_eq!(next(&blur, 9), Some(Decision::Finish(55)));
    }

    #[test]
    fn stable_severe_blur_goes_directly_to_auto() {
        let now = Instant::now();
        let mut search = Search::new(50, 0, 100, 5, now).unwrap();
        let blur = chart(21);
        for second in 1..=3 {
            assert_eq!(
                feed(&mut search, &blur, now + Duration::from_secs(second)),
                (second == 3).then_some(Decision::Auto)
            );
        }
    }

    #[test]
    fn failed_auto_handoff_cools_down_but_does_not_disable_software_focus() {
        let now = Instant::now();
        let severe = sample(&chart(21), 640, 360).unwrap();
        let mild = sample(&chart(7), 640, 360).unwrap();
        let mut search = Search::new(50, 0, 100, 5, now).unwrap();
        for attempt in [now, now + Duration::from_secs(10)] {
            for _ in 0..2 {
                assert_eq!(search.consider(Some(severe), attempt), None);
            }
            assert_eq!(search.consider(Some(severe), attempt), Some(Decision::Auto));
            search.auto_unavailable(attempt);
            for second in 1..10 {
                assert_eq!(
                    search.consider(Some(severe), attempt + Duration::from_secs(second)),
                    None
                );
            }
        }
        let later = now + Duration::from_secs(19);
        assert_eq!(search.consider(Some(mild), later), None);
        assert_eq!(search.consider(Some(mild), later), None);
        assert_eq!(
            search.consider(Some(mild), later),
            Some(Decision::Probe(45))
        );
    }

    #[test]
    fn climbs_multiple_steps_without_passing_the_driver_limit_or_budget() {
        let now = Instant::now();
        for (min, limit) in [(35, 3), (0, MAX_PROBES)] {
            let mut search = Search::new(50, min, 100, 5, now).unwrap();
            let mut current = sample(&chart(7), 640, 360).unwrap();
            for _ in 0..2 {
                assert_eq!(search.consider(Some(current), now), None);
            }
            for i in 1..=limit {
                assert_eq!(
                    search.consider(Some(current), now),
                    Some(Decision::Probe(50 - 5 * i32::from(i)))
                );
                current.energy *= 1.2;
                assert_eq!(search.consider(Some(current), now), None);
            }
            assert_eq!(
                search.consider(Some(current), now),
                Some(Decision::Finish(50 - 5 * i32::from(limit)))
            );
        }
    }

    #[test]
    fn after_lock_only_persistent_severe_blur_triggers_auto() {
        let now = Instant::now();
        let mut search = Search::new(50, 0, 100, 5, now).unwrap().monitor(45, now);
        let mild = chart(7);
        let severe = chart(21);
        for second in 1..=9 {
            let frame = if (3..=6).contains(&second) {
                &mild
            } else {
                &severe
            };
            assert_eq!(
                feed(&mut search, frame, now + Duration::from_secs(second)),
                (second == 9).then_some(Decision::Auto)
            );
        }
    }

    #[test]
    fn losing_the_target_during_a_probe_returns_to_the_saved_value() {
        let now = Instant::now();
        let mut search = Search::new(0, 0, 100, 5, now).unwrap();
        let blur = chart(7);
        let mut next = |frame, second| feed(&mut search, frame, now + Duration::from_secs(second));
        assert_eq!(next(&blur, 1), None);
        assert_eq!(next(&blur, 2), None);
        assert_eq!(next(&blur, 3), Some(Decision::Probe(5)));
        assert_eq!(next(&vec![240; blur.len()], 4), Some(Decision::Finish(0)));
    }
}
