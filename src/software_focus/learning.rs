//! 被动收集一轮对比度爬山的实测值。学习不发镜头指令，也不阻塞快门。
use super::{BLUR, Duration, FocusCurve, Instant, MAX_PROBES, Sample, spread};

/// 两次曝光之间允许的变化。用于同一镜头位置的采样和回位复核。
pub(super) fn stable_pair(a: Sample, b: Sample) -> Option<Sample> {
    if a.severe
        || b.severe
        || a.energy <= 0.
        || b.energy <= 0.
        || !a.same_scene(b)
        || (b.energy / a.energy - 1.).abs() > 0.12
        || (b.sharpness - a.sharpness).abs() > b.sharpness * 0.05
    {
        return None;
    }
    Some(Sample {
        energy: (a.energy + b.energy) * 0.5,
        sharpness: (a.sharpness + b.sharpness) * 0.5,
        ..b
    })
}

/// 手动标定和自动学习共用同一组物理量与阈值。
pub(super) fn increase(center: Sample, side: Sample) -> Option<f32> {
    let loss = (center.energy / side.energy).ln();
    let rise = spread(side)? - spread(center)?;
    (center.sharpness >= BLUR
        && center.same_scene(side)
        && (0.015..=1.25).contains(&loss)
        && (0.015..=16.).contains(&rise))
    .then_some(rise)
}

pub(super) fn fit(center: Sample, left: f32, right: f32) -> Option<[u16; 2]> {
    if left.max(right) > left.min(right) * 2. {
        return None;
    }
    Some([
        (spread(center)? * 1000.).round() as u16,
        ((left + right) * 500.).round() as u16,
    ])
}

#[derive(Default)]
pub(super) enum Trace {
    #[default]
    Idle,
    Sampling(Vec<(i32, Sample)>),
    Returning {
        curve: FocusCurve,
        peak: Sample,
        deadline: Instant,
        first: Option<Sample>,
    },
    Verified(FocusCurve),
}

fn steady_scene(a: Sample, b: Sample) -> bool {
    a.scene_matches(b, 16, 5)
}

impl Trace {
    pub fn start(position: i32, previous: Sample, current: Sample) -> Self {
        let mut trace = Self::Sampling(Vec::with_capacity(usize::from(MAX_PROBES) + 1));
        trace.record(position, previous, current);
        trace
    }
    pub fn record(&mut self, position: i32, a: Sample, b: Sample) {
        let Self::Sampling(samples) = self else {
            return;
        };
        if let Some(s) = stable_pair(a, b)
            && steady_scene(a, b)
            && samples
                .first()
                .is_none_or(|(_, base)| steady_scene(*base, a) && steady_scene(*base, b))
        {
            samples.push((position, s));
        } else {
            *self = Self::Idle;
        }
    }

    /// 只有镜头写入和驱动回读均成功时才会进入回位验证。
    pub fn returned(&mut self, value: i32, step: i32, now: Instant) {
        let Self::Sampling(samples) = std::mem::take(self) else {
            return;
        };
        let find = |p| samples.iter().find(|(pos, _)| *pos == p).map(|(_, s)| *s);
        let Some(peak) = find(value) else {
            return;
        };
        let flank = |dir| find(value.checked_add(dir)?).and_then(|s| increase(peak, s));
        let (Some(left), Some(right)) = (flank(-step), flank(step)) else {
            return;
        };
        if let Some(spread) = fit(peak, left, right) {
            *self = Self::Returning {
                curve: FocusCurve {
                    value,
                    step,
                    spread,
                },
                peak,
                deadline: now + Duration::from_secs(2),
                first: None,
            };
        }
    }
    pub fn verify(&mut self, s: Option<Sample>, now: Instant) {
        let Self::Returning {
            curve,
            peak,
            deadline,
            first,
        } = self
        else {
            return;
        };
        let Some(s) = s.filter(|s| {
            now <= *deadline
                && s.sharpness >= BLUR
                && steady_scene(*peak, *s)
                && stable_pair(*peak, *s).is_some()
        }) else {
            *self = Self::Idle;
            return;
        };
        if let Some(a) = first.replace(s) {
            *self = if stable_pair(a, s).is_some() {
                Self::Verified(*curve)
            } else {
                Self::Idle
            };
        }
    }
    pub fn take(&mut self) -> Option<FocusCurve> {
        if let Self::Verified(curve) = *self {
            *self = Self::Idle;
            Some(curve)
        } else {
            None
        }
    }
}
