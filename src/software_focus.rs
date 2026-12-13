//! 从直播亮度边缘判断是否值得进行一次小范围对比度对焦。
use crate::storage::FocusPoint;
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
        self.scene
            .into_iter()
            .zip(other.scene)
            .map(|(a, b)| u32::from(a.abs_diff(b)))
            .sum::<u32>()
            <= 24 * 8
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

pub(crate) struct Search {
    pub(crate) origin: i32,
    pub(crate) position: i32,
    next_sample: Instant,
    settle_frames: u8,
    previous: Option<Sample>,
    matching: u8,
    baseline: Option<Sample>,
    min: i32,
    max: i32,
    direction: i32,
    probes: u8,
    monitor: Option<(Instant, Option<Sample>)>,
    best: (i32, f32),
    peak: Option<Sample>,
    pub prior: Option<FocusPoint>,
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
            baseline: None,
            min,
            max,
            direction,
            probes: 0,
            monitor: None,
            best: (origin, 0.0),
            peak: None,
            prior: None,
            jump: false,
            last_peak: None,
        })
    }

    /// 冷却后换页或同一页明显变糊都可以重新爬山，严重失焦随时交给自动。
    pub(crate) fn monitor(mut self, value: i32, now: Instant) -> Self {
        self.last_peak = self.peak.take();
        self.jump = false;
        self.origin = value;
        self.position = value;
        self.monitor = Some((now + Duration::from_secs(3), self.baseline));
        self.probes = 0;
        let step = self.direction.abs();
        self.direction = if value.checked_sub(step).is_some_and(|v| v >= self.min) {
            -step
        } else {
            step
        };
        self.previous = None;
        self.baseline = None;
        self.matching = 0;
        self.next_sample = now + SETTLE;
        self.settle_frames = 3;
        self
    }

    pub(crate) fn busy(&self) -> bool {
        self.baseline.is_some() || self.matching != 0 || self.settle_frames != 0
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
        if let Some(base) = self.baseline {
            let Some(current) = current.filter(|current| base.same_scene(*current)) else {
                return Some(Decision::Finish(self.origin));
            };
            let previous = self.previous.replace(current)?;
            if !previous.same_scene(current)
                || (previous.sharpness - current.sharpness).abs() >= 0.05
            {
                return Some(Decision::Finish(self.origin));
            }
            let energy = previous.energy.min(current.energy);
            if self.probes == 1
                && let Some(prior) = self.prior
                && let Some(target) = predict(
                    prior,
                    self.origin,
                    self.direction,
                    base,
                    Sample { energy, ..current },
                )
                && (self.min..=self.max).contains(&target)
            {
                if energy > self.best.1 * 1.05 {
                    self.best = (self.position, energy);
                    self.peak = Some(current);
                }
                self.direction = if target > self.origin {
                    self.direction.abs()
                } else {
                    -self.direction.abs()
                };
                self.jump = true;
                return Some(self.move_to(target, now));
            }
            if std::mem::take(&mut self.jump) && energy <= self.best.1 * 1.05 {
                // 预测未改善，回到已验证位置并沿相邻步长继续，不把预测值当成最终焦点。
                self.position = self.best.0;
                return Some(self.next_probe(now));
            }
            if energy > self.best.1 * 1.05 {
                self.peak = Some(current);
                self.best = (self.position, energy);
                return Some(self.next_probe(now));
            }
            // 第一步没有上升才反向试探。爬过峰值或进入平台后直接回到最佳位置。
            if self.probes == 1 && self.best.0 == self.origin {
                self.direction = -self.direction;
                self.position = self.origin;
                return Some(self.next_probe(now));
            }
            return Some(Decision::Finish(self.best.0));
        }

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
        self.previous = Some(current);
        if self.matching < 3 {
            return None;
        }
        if current.severe {
            return Some(Decision::Auto);
        }
        self.monitor = None;
        self.peak = Some(current);
        self.baseline = Some(current);
        self.best = (self.origin, current.energy);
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
            Decision::Finish(self.best.0)
        }
    }
}

// 轻度高斯模糊下，细宽梯度比减去 1 的倒数近似随边缘扩散方差线性变化。
// 比值太接近 1 时，噪声会被倒数放大，放弃估算。
fn spread(s: Sample) -> Option<f32> {
    (s.sharpness >= 1.03 && !s.severe).then(|| 1. / (s.sharpness - 1.))
}

/// 设起点距峰值 d 步，模糊量为 base + k*d²，试探一步后为 base + k*(d-1)²。
/// 用差值求有符号距离，用两帧的绝对模糊量和细节能量交叉验证。
fn predict(prior: FocusPoint, origin: i32, delta: i32, a: Sample, b: Sample) -> Option<i32> {
    if delta == 0
        || prior.step != delta.abs()
        || prior.value.abs_diff(origin) > prior.step.unsigned_abs().saturating_mul(6)
        || a.severe
        || b.severe
        || !a.same_scene(b)
        || a.energy <= 0.
        || b.energy <= 0.
        || !(15..=16000).contains(&prior.spread[1])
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
        if !s.same_scene(a)
            || (s.energy / a.energy - 1.).abs() > 0.12
            || (s.sharpness - a.sharpness).abs() > s.sharpness * 0.05
        {
            return done;
        }
        self.prev = None;
        let energy = (s.energy + a.energy) * 0.5;
        let s = Sample {
            sharpness: (s.sharpness + a.sharpness) * 0.5,
            ..s
        };
        let Some(center) = self.center else {
            if s.sharpness < BLUR {
                return done;
            }
            self.center = Some(Sample { energy, ..s });
            return Some(Decision::Probe(self.origin() - self.point.step));
        };
        if !center.same_scene(a) || !center.same_scene(s) {
            return done;
        }
        let loss = (center.energy / energy).ln();
        if !(0.015..=1.25).contains(&loss) {
            return done;
        }
        let (Some(base), Some(side)) = (spread(center), spread(s)) else {
            return done;
        };
        let increase = side - base;
        if !(0.015..=16.).contains(&increase) {
            return done;
        }
        let Some(left) = self.left else {
            self.left = Some(increase);
            return Some(Decision::Probe(self.origin() + self.point.step));
        };
        if left.max(increase) <= left.min(increase) * 2. {
            self.point.spread = [
                (base * 1000.).round() as u16,
                ((left + increase) * 500.).round() as u16,
            ];
            self.result = Some(self.point);
        }
        done
    }
}

/// 硬件接管后等待稳定清晰的连续图像，只有软件发起的接管才允许回锁。
pub(crate) struct AutoWatch {
    next: Instant,
    end: Instant,
    last: Option<Sample>,
    count: u8,
}
impl AutoWatch {
    pub fn new(now: Instant) -> Self {
        Self {
            next: now + Duration::from_millis(650),
            end: now + Duration::from_secs(5),
            last: None,
            count: 0,
        }
    }
    pub fn check(&mut self, data: &[u8], w: u32, h: u32, now: Instant) -> Option<bool> {
        if now >= self.end {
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

    #[test]
    fn fit_two_sides_and_verify_a_predicted_jump() {
        let now = Instant::now();
        let mut run = CalibrationRun::new(35, 50, 0, 100, 5, now).unwrap();
        assert!(CalibrationRun::new(35, 0, 0, 100, 5, now).is_none());
        // 生成不同镜头位置对应的模糊条纹，经过真实像素采样后再拟合。
        let image = |steps: f64| {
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
            sample(&row.repeat(1080), 1920, 1080).unwrap()
        };
        let (s, flank) = (image(0.), image(1.));
        for (v, expected) in [
            (s, Decision::Probe(45)),
            (flank, Decision::Probe(55)),
            (flank, Decision::Finish(50)),
        ] {
            assert_eq!(run.consider(Some(v)), None);
            assert_eq!(run.consider(Some(v)), Some(expected));
        }
        let model = run.result.unwrap();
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
