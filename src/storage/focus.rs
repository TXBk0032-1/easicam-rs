//! 焦点数据与合并规则。手动测得的物距和软件搜索的曲线分别保存。
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusPoint {
    pub cm: u16,
    pub value: i32,
    pub step: i32,
    /// 清晰位置的模糊量与相邻一步的增量，单位为千分之一。
    #[serde(default)]
    pub spread: [u16; 2],
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SoftwareFocusSettings {
    pub enabled: bool,
    pub positions: BTreeMap<String, i32>,
    pub predictive: bool,
    pub points: BTreeMap<String, Vec<FocusPoint>>,
    pub learning: bool,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    learned: BTreeMap<String, Vec<Learned>>,
    /// 只在本进程区分开关与清除前后的采集结果。
    #[serde(skip)]
    pub(crate) learning_epoch: u64,
}

impl SoftwareFocusSettings {
    /// 近轴近似下用物距的倒数做局部插值，不外推到标定区间以外。
    pub fn position_for_distance(&self, key: &str, cm: u16, step: i32) -> Option<i32> {
        let points = self.points.get(key)?;
        let valid = || {
            points
                .iter()
                .filter(|p| p.step == step && step > 0 && (5..=200).contains(&p.cm))
        };
        let a = valid().filter(|p| p.cm <= cm).max_by_key(|p| p.cm)?;
        let b = valid().filter(|p| p.cm >= cm).min_by_key(|p| p.cm)?;
        if a.cm == b.cm {
            return Some(a.value);
        }
        let inverse = |d: u16| 1.0 / f64::from(d);
        let t = (inverse(cm) - inverse(a.cm)) / (inverse(b.cm) - inverse(a.cm));
        Some((f64::from(a.value) * (1. - t) + f64::from(b.value) * t).round() as i32)
    }

    pub fn saved_position(&self, path: &str) -> Option<i32> {
        self.positions
            .get(&crate::layout::device_instance(path))
            .copied()
    }
}

/// 只保留镜头坐标和曲线参数。自动搜索没有物距，不能用于厘米插值。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FocusCurve {
    pub value: i32,
    pub step: i32,
    pub spread: [u16; 2],
}

impl From<FocusPoint> for FocusCurve {
    fn from(p: FocusPoint) -> Self {
        Self {
            value: p.value,
            step: p.step,
            spread: p.spread,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Learned {
    curve: FocusCurve,
    count: u8,
}

#[cfg(any(windows, test))]
#[derive(Clone, Debug)]
pub(crate) enum FocusChange {
    Enabled(bool),
    Predictive(bool),
    Learning(bool),
    Desktop(String, i32),
    Distance(String, Option<FocusPoint>),
    ClearLearned(String),
    Observed {
        key: String,
        epoch: u64,
        curve: FocusCurve,
    },
}

#[cfg(any(windows, test))]
impl FocusCurve {
    pub(crate) fn applies_at(self, origin: i32, step: i32) -> bool {
        let distance = self.value.abs_diff(origin);
        self.valid()
            && self.step == step
            && distance.is_multiple_of(step as u32)
            && distance / (step as u32) <= 6
    }

    fn valid(self) -> bool {
        self.step > 0
            && (1..=3125).contains(&self.spread[0])
            && (15..=16000).contains(&self.spread[1])
    }
}

#[cfg(any(windows, test))]
impl Learned {
    // 同一步长、同一位置的两轮独立搜索结果相符，才可参与估焦。
    const TRUST: u8 = 2;
    const WEIGHT: u8 = 8;
    fn usable(&self) -> bool {
        (Self::TRUST..=Self::WEIGHT).contains(&self.count) && self.curve.valid()
    }
    fn merge(self, new: FocusCurve) -> Option<Self> {
        let compatible = self.curve.valid()
            && (1..=Self::WEIGHT).contains(&self.count)
            && self
                .curve
                .spread
                .into_iter()
                .zip(new.spread)
                .all(|(a, b)| u32::from(a.abs_diff(b)) * 3 <= u32::from(a.max(b)));
        if !compatible {
            // 单次异常不替换已经验证的曲线，也不让最早的一个错误样本阻止后续学习。
            return (!self.usable()).then_some(Self {
                curve: new,
                count: 1,
            });
        }
        let count = (self.count + 1).min(Self::WEIGHT);
        let n = u32::from(count);
        let spread = std::array::from_fn(|i| {
            let total = u32::from(self.curve.spread[i]) * (n - 1) + u32::from(new.spread[i]);
            ((total + n / 2) / n) as u16
        });
        let updated = Self {
            count,
            curve: FocusCurve { spread, ..new },
        };
        (updated != self).then_some(updated)
    }
}

#[cfg(any(windows, test))]
impl SoftwareFocusSettings {
    pub(crate) fn learning_enabled(&self) -> bool {
        self.enabled && self.learning
    }

    pub(crate) fn progress(&self, key: &str) -> (usize, usize) {
        let entries = self.learned.get(key).map_or(&[][..], Vec::as_slice);
        (entries.iter().filter(|p| p.usable()).count(), entries.len())
    }

    pub(crate) fn prior(&self, key: &str, origin: i32, step: i32) -> Option<FocusCurve> {
        if !self.enabled || !self.predictive || step <= 0 {
            return None;
        }
        // 同一距离优先人工标定。先筛掉不匹配的步长和旧版无曲线的记录，再选最近点。
        let manual = self
            .points
            .get(key)
            .into_iter()
            .flatten()
            .copied()
            .map(FocusCurve::from);
        let learned = self
            .learned
            .get(key)
            .filter(|_| self.learning)
            .into_iter()
            .flatten()
            .filter(|p| p.usable())
            .map(|p| p.curve);
        manual
            .chain(learned)
            .filter(|p| p.applies_at(origin, step))
            .min_by_key(|p| p.value.abs_diff(origin))
    }

    /// 返回是否需要落盘。清除前的采集和重复的稳定结果都不会再写设置。
    pub(crate) fn apply(&mut self, change: &FocusChange) -> bool {
        match change {
            FocusChange::Enabled(on) => {
                if self.enabled != *on {
                    self.learning_epoch = self.learning_epoch.wrapping_add(1);
                }
                self.enabled = *on;
            }
            FocusChange::Predictive(on) => self.predictive = *on,
            FocusChange::Learning(on) => {
                if self.learning != *on {
                    self.learning_epoch = self.learning_epoch.wrapping_add(1);
                }
                self.learning = *on;
            }
            FocusChange::Desktop(device, value) => {
                self.positions.insert(device.clone(), *value);
            }
            FocusChange::Distance(key, point) => {
                if let Some(p) = point {
                    let group = self.points.entry(key.clone()).or_default();
                    group.retain(|x| x.cm != p.cm);
                    group.push(*p);
                    group.sort_by_key(|x| x.cm);
                } else {
                    self.points.remove(key);
                }
            }
            FocusChange::ClearLearned(key) => {
                self.learning_epoch = self.learning_epoch.wrapping_add(1);
                self.learned.remove(key);
            }
            FocusChange::Observed { key, epoch, curve } => {
                if !self.learning_enabled() || self.learning_epoch != *epoch || !curve.valid() {
                    return false;
                }
                let group = self.learned.entry(key.clone()).or_default();
                let next = if let Some(i) = group
                    .iter()
                    .position(|l| l.curve.value == curve.value && l.curve.step == curve.step)
                {
                    let Some(next) = group[i].merge(*curve) else {
                        return false;
                    };
                    group.remove(i);
                    next
                } else {
                    Learned {
                        curve: *curve,
                        count: 1,
                    }
                };
                // 保留最近更新的 16 个位置，优先淘汰还没复现的旧样本。
                if group.len() >= 16 {
                    let index = group.iter().position(|l| !l.usable()).unwrap_or(0);
                    group.remove(index);
                }
                group.push(next);
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use FocusChange::*;
    fn profile() -> SoftwareFocusSettings {
        let mut s = SoftwareFocusSettings::default();
        for change in [Enabled(true), Learning(true), Predictive(true)] {
            s.apply(&change);
        }
        s
    }
    fn observation(
        s: &SoftwareFocusSettings,
        key: &str,
        value: i32,
        spread: [u16; 2],
    ) -> FocusChange {
        Observed {
            key: key.into(),
            epoch: s.learning_epoch,
            curve: FocusCurve {
                value,
                step: 5,
                spread,
            },
        }
    }
    #[test]
    fn learned_prior_is_local_requires_repeat_and_rejects_outliers() {
        let mut s = profile();
        let key = "cam@1920x1080";
        assert!(s.apply(&observation(&s, key, 50, [500, 200])));
        assert_eq!(s.progress(key), (0, 1));
        assert_eq!(s.prior(key, 60, 5), None);
        // 首次偶然偏差可由后续一致的观测纠正。
        for y in [900, 1000] {
            assert!(s.apply(&observation(&s, key, 50, [1000, y])));
        }
        assert_eq!(s.progress(key), (1, 1));
        assert!(!s.apply(&observation(&s, key, 50, [1000, 5000])));
        assert_eq!(s.prior(key, 60, 5).unwrap().spread, [1000, 950]);
        assert_eq!(s.position_for_distance(key, 50, 5), None);
        for (k, x, step) in [
            ("cam@640x480", 60, 5),
            ("cam2@1920x1080", 60, 5),
            (key, 60, 1),
            (key, 62, 5),
            (key, 85, 5),
            (key, 60, 0),
        ] {
            assert!(s.prior(k, x, step).is_none());
        }
        s.apply(&Learning(false));
        assert!(s.prior(key, 60, 5).is_none());
        s.apply(&Learning(true));
        assert!(s.prior(key, 60, 5).is_some());
        s.apply(&Predictive(false));
        assert!(s.prior(key, 60, 5).is_none());
    }
    #[test]
    fn manual_calibration_wins_ties_and_is_unchanged_by_learning_reset() {
        let mut s = profile();
        let p = FocusPoint {
            cm: 25,
            value: 50,
            step: 5,
            spread: [1110, 1333],
        };
        s.apply(&Desktop("cam".into(), 40));
        s.apply(&Distance("cam@a".into(), Some(p)));
        let stale = observation(&s, "cam@a", 50, [900, 800]);
        for _ in 0..2 {
            s.apply(&stale);
            s.apply(&observation(&s, "cam@b", 50, [820, 400]));
        }
        assert_eq!(s.prior("cam@a", 60, 5), Some(p.into()));
        s.apply(&ClearLearned("cam@a".into()));
        assert!(!s.apply(&stale));
        assert_eq!(s.progress("cam@a"), (0, 0));
        assert_eq!(s.progress("cam@b"), (1, 1));
        assert_eq!(s.prior("cam@a", 60, 5), Some(p.into()));
        assert_eq!(s.saved_position("cam"), Some(40));
        assert_eq!(s.position_for_distance("cam@a", 25, 5), Some(50));
        let late = observation(&s, "cam@a", 50, [900, 800]);
        s.apply(&Enabled(false));
        s.apply(&Enabled(true));
        assert!(!s.apply(&late));
        assert!(s.apply(&Distance("cam@a".into(), None)));
        assert!(s.prior("cam@a", 60, 5).is_none());
    }
    #[test]
    fn bounded_profile_stops_duplicate_writes_and_ignores_bad_data() {
        let mut s = profile();
        for bad in [[0, 50], [65535, 5], [2000, 0], [1, 16001]] {
            assert!(!s.apply(&observation(&s, "cam", 0, bad)));
        }
        let v = observation(&s, "cam", 0, [800, 1000]);
        for _ in 0..8 {
            assert!(s.apply(&v));
        }
        assert!(!s.apply(&v));
        for i in 1..=200 {
            s.apply(&observation(&s, "cam", i * 5, [700, 800]));
        }
        assert_eq!(s.progress("cam"), (1, 16));
        assert_eq!(s.prior("cam", 0, 5).unwrap().value, 0);
    }
    #[test]
    fn old_points_still_recall_distances_but_missing_curve_does_not_hide_valid_prior() {
        let mut s: SoftwareFocusSettings = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "predictive": true,
            "points": {"cam": [
                {"cm": 40, "value": 60, "step": 5},
                {"cm": 30, "value": 55, "step": 5, "spread": [1200, 800]}
            ]}
        }))
        .unwrap();
        assert!(!s.learning_enabled());
        assert_eq!(s.position_for_distance("cam", 40, 5), Some(60));
        assert_eq!(s.prior("cam", 60, 5).unwrap().value, 55);
        assert!(!s.apply(&observation(&s, "cam", 60, [900, 800])));
    }
}
