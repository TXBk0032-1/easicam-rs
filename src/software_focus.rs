//! 从直播亮度边缘判断是否值得进行一次小范围对比度对焦。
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
    let mut scene = [0u16; 24];
    let (mut fine, mut broad, mut edges) = (0, 0, 0);
    // 取画面中央网格的细边缘与宽边缘。宽边缘用于判断纹理和检测场景变化。
    for gy in 0..32 {
        for gx in 0..48 {
            let x = width / 4 + gx * width / 96;
            let y = height / 4 + gy * height / 64;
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
            if wide >= 15 {
                let narrow = if bh >= bv {
                    (luma(x - fine_radius, y) - luma(x + fine_radius, y)).abs()
                } else {
                    (luma(x, y - fine_radius) - luma(x, y + fine_radius)).abs()
                };
                fine += narrow.min(wide).pow(2);
                broad += wide.pow(2);
                edges += 1;
            }
        }
    }
    let severe = outlines >= 45 && (edges < 45 || broad < edges * 40 * 40);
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
        })
    }

    /// 在同一页上不反复试探。冷却后换页可以重新爬山，严重失焦随时交给自动。
    pub(crate) fn monitor(mut self, value: i32, now: Instant) -> Self {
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
            if energy > self.best.1 * 1.05 {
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
        }
        let Some(current) = current.filter(|s| {
            s.sharpness < BLUR
                && (s.severe
                    || self.monitor.is_none_or(|(until, reference)| {
                        now >= until && reference.is_some_and(|base| !base.same_scene(*s))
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
        self.baseline = Some(current);
        self.best = (self.origin, current.energy);
        Some(self.next_probe(now))
    }

    fn next_probe(&mut self, now: Instant) -> Decision {
        if self.probes < MAX_PROBES
            && let Some(position) = self.position.checked_add(self.direction)
            && (self.min..=self.max).contains(&position)
        {
            self.probes += 1;
            self.position = position;
            self.previous = None;
            self.next_sample = now + SETTLE;
            self.settle_frames = 3;
            Decision::Probe(position)
        } else {
            Decision::Finish(self.best.0)
        }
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
