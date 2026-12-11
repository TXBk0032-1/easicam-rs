//! 从直播亮度边缘判断是否值得进行一次小范围对比度对焦。
use std::time::{Duration, Instant};

const INTERVAL: Duration = Duration::from_millis(200);
const SETTLE: Duration = Duration::from_millis(320);
const BLUR: f32 = 1.32;

#[derive(Clone, Copy, Debug)]
struct Sample {
    sharpness: f32,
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
    (edges >= 45).then(|| Sample {
        // 平缓亮度变化的分数接近 1，锐利边缘的细尺度梯度更集中。
        sharpness: (fine as f32 / broad as f32) * (radius as f32 / fine_radius as f32).powi(2),
        scene: scene.map(|sum| (sum / 64) as u8),
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decision {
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
    candidates: [Option<i32>; 2],
    best: (i32, f32),
}

impl Search {
    pub(crate) fn new(origin: i32, min: i32, max: i32, step: i32, now: Instant) -> Option<Self> {
        let candidates = [
            origin.checked_sub(step).filter(|value| *value >= min),
            origin.checked_add(step).filter(|value| *value <= max),
        ];
        (step > 0 && candidates.iter().any(Option::is_some)).then_some(Self {
            origin,
            position: origin,
            next_sample: now + SETTLE,
            settle_frames: 3,
            previous: None,
            matching: 0,
            baseline: None,
            candidates,
            best: (origin, 0.0),
        })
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
            let sharpness = previous.sharpness.min(current.sharpness);
            if sharpness > self.best.1 * 1.15 + 0.015 {
                self.best = (self.position, sharpness);
            }
            return Some(self.next_probe(now));
        }

        let Some(current) = current.filter(|current| current.sharpness < BLUR) else {
            self.previous = None;
            self.matching = 0;
            return None;
        };
        self.matching = if self.previous.is_some_and(|previous| {
            previous.same_scene(current) && (previous.sharpness - current.sharpness).abs() < 0.05
        }) {
            self.matching + 1
        } else {
            1
        };
        self.previous = Some(current);
        if self.matching < 3 {
            return None;
        }
        self.baseline = Some(current);
        self.best = (self.origin, current.sharpness);
        Some(self.next_probe(now))
    }

    fn next_probe(&mut self, now: Instant) -> Decision {
        if let Some(position) = self.candidates.iter_mut().find_map(Option::take) {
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
    fn considers_only_nearby_steps_and_selects_a_visible_improvement() {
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
        assert_eq!(next(&sharp, 7), Some(Decision::Finish(55)));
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
