//! 高清抓拍与直播的坐标系分开管理。只有设备报告独立静态引脚时才会用到这里。
use crate::camera::{Format, Presenter, Subtype};
use crate::doc_scan::desk::{Corners, DeskMap};
use crate::storage::Pixels;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub(crate) const TIMEOUT: Duration = Duration::from_secs(5);

/// 4419 ResolutionAdapter.GetCaptureCamResolution。不能拿 SC07F 的预览输出尺寸代替。
pub(crate) fn choose(p: &Presenter, formats: &[Format]) -> Option<usize> {
    if !p.still_trigger {
        return None;
    }
    let expected = match p.name {
        "SC07E" => Some((4224, 3120)),
        "SC07F" => Some((4208, 3120)),
        _ => None,
    };
    formats
        .iter()
        .enumerate()
        .filter(|(_, f)| f.is_usable() && u64::from(f.width) * u64::from(f.height) <= 1 << 24)
        .max_by_key(|(_, f)| {
            (
                Some((f.width, f.height)) == expected,
                u64::from(f.width) * u64::from(f.height),
                f.subtype == Subtype::Mjpeg,
            )
        })
        .map(|(i, _)| i)
}

/// 引脚不携带请求编号。超时、触发错误或中止后须等重新打开设备，防止迟到的照片串到下一次。
#[derive(Default)]
pub(crate) enum Gate {
    #[default]
    Idle,
    Queued(Instant),
    Armed {
        start: Instant,
        confirmed: bool,
        sample: Option<Vec<u8>>,
    },
    Disabled,
}

impl Gate {
    pub fn arm(&mut self, now: Instant) -> bool {
        if !matches!(self, Self::Idle) {
            return false;
        }
        *self = Self::Queued(now);
        true
    }
    pub fn begin(&mut self, now: Instant) -> bool {
        let Self::Queued(start) = self else {
            return false;
        };
        if now.duration_since(*start) >= TIMEOUT {
            *self = Self::Disabled;
            return false;
        }
        *self = Self::Armed {
            start: *start,
            confirmed: false,
            sample: None,
        };
        true
    }
    pub fn complete(&mut self, ok: bool) {
        if let Self::Armed { confirmed, .. } = self {
            if ok {
                *confirmed = true;
            } else {
                *self = Self::Disabled;
            }
        }
    }
    pub fn receive(&mut self, now: Instant, bytes: &[u8]) {
        if let Self::Armed { start, sample, .. } = self
            && sample.is_none()
        {
            if now.duration_since(*start) < TIMEOUT && !bytes.is_empty() {
                *sample = Some(bytes.to_vec());
            } else {
                *self = Self::Disabled;
            }
        }
    }
    pub fn poll(&mut self, now: Instant) -> Option<Vec<u8>> {
        match self {
            Self::Queued(start) | Self::Armed { start, .. }
                if now.duration_since(*start) >= TIMEOUT =>
            {
                *self = Self::Disabled
            }
            Self::Armed {
                confirmed: true,
                sample,
                ..
            } if sample.is_some() => {
                let bytes = sample.take();
                *self = Self::Idle;
                return bytes;
            }
            _ => (),
        }
        None
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Calibration {
    pub preview: Corners,
    pub photo: Option<((u32, u32), Corners)>,
}

fn prefix(key: &str) -> String {
    format!("{key}/still/")
}

pub(crate) fn save(maps: &mut BTreeMap<String, Corners>, key: &str, pair: Option<Calibration>) {
    let prefix = prefix(key);
    maps.retain(|k, _| !k.starts_with(&prefix));
    if let Some(pair) = pair {
        maps.insert(key.to_owned(), pair.preview);
        if let Some(((w, h), corners)) = pair.photo {
            maps.insert(format!("{prefix}{w}x{h}"), corners);
        }
    } else {
        maps.remove(key);
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Correction {
    Raw,
    Apply(Corners),
    PreviewOnly,
}

pub(crate) fn correction(
    maps: &BTreeMap<String, Corners>,
    key: Option<&str>,
    (w, h): (u32, u32),
) -> Correction {
    let Some(key) = key.filter(|k| maps.contains_key(*k)) else {
        return Correction::Raw;
    };
    maps.get(&format!("{}{w}x{h}", prefix(key)))
        .copied()
        .map_or(Correction::PreviewOnly, Correction::Apply)
}

#[derive(Default)]
pub(crate) struct MapCache(Option<(u32, u32, Corners, DeskMap)>);
impl MapCache {
    pub(crate) fn correct(&mut self, mut photo: Pixels, mode: Correction) -> Option<Pixels> {
        match mode {
            Correction::Raw => (),
            Correction::PreviewOnly => return None,
            Correction::Apply(corners) => {
                if u64::from(photo.width) * u64::from(photo.height) != (photo.data.len() / 4) as u64
                    || !photo.data.len().is_multiple_of(4)
                {
                    return None;
                }
                if self
                    .0
                    .as_ref()
                    .is_none_or(|(w, h, q, _)| (*w, *h, *q) != (photo.width, photo.height, corners))
                {
                    self.0 = None;
                    let map = DeskMap::build(photo.width, photo.height, corners)?;
                    self.0 = Some((photo.width, photo.height, corners, map));
                }
                let map = &mut self.0.as_mut()?.3;
                map.apply(&mut photo.data);
                map.clear_source();
            }
        }
        Some(photo)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::presenter;
    #[test]
    fn only_still_models_and_real_sizes() {
        let list =
            [(3648, 2448), (4208, 3120), (4224, 3120), (8192, 8192)].map(|(width, height)| {
                Format {
                    width,
                    height,
                    subtype: Subtype::Mjpeg,
                    fps_num: 0,
                    fps_den: 0,
                }
            });
        for (pid, expected) in [
            ("0f51", None),
            ("0f8d", None),
            ("0f6f", None),
            ("0f56", Some(2)),
            ("0f59", Some(1)),
            ("0f63", Some(1)),
            ("0f18", Some(2)),
            ("0f64", Some(2)),
        ] {
            let model = presenter(&format!("vid_1ff7&pid_{pid}")).unwrap();
            assert_eq!(choose(model, &list), expected);
            assert_eq!(choose(model, &[]), None);
        }
    }
    #[test]
    fn stalled_or_failed_driver_cannot_publish_early_callbacks() {
        for failed in [true, false] {
            let mut gate = Gate::default();
            let t = Instant::now();
            assert!(gate.arm(t) && gate.begin(t));
            gate.receive(t, &[1]);
            if failed {
                gate.complete(false);
            }
            assert_eq!(gate.poll(t + TIMEOUT), None);
            gate.complete(true);
            assert!(!gate.arm(t + TIMEOUT));
            assert!(gate.poll(t + TIMEOUT).is_none());
        }
    }
    #[test]
    fn one_frame_per_trigger_and_no_late_delivery() {
        let mut gate = Gate::default();
        let t = Instant::now();
        gate.receive(t, &[1]);
        assert!(gate.arm(t));
        assert!(!gate.arm(t));
        gate.receive(t, &[0]);
        assert!(gate.begin(t));
        gate.receive(t, &[2]);
        gate.receive(t, &[3]);
        assert_eq!(gate.poll(t), None);
        gate.complete(true);
        assert_eq!(gate.poll(t), Some(vec![2]));
        assert_eq!(gate.poll(t), None);
        assert!(gate.arm(t));
        assert_eq!(gate.poll(t + TIMEOUT), None);
        gate.receive(t + TIMEOUT, &[4]);
        assert!(!gate.arm(t + TIMEOUT));
        assert!(gate.poll(t + TIMEOUT).is_none());
    }
    #[test]
    fn photo_maps_never_follow_the_preview_or_a_different_still_size() {
        let mut maps = BTreeMap::new();
        let key = "sc07f@2400x2096";
        let preview = [(10., 11.); 4];
        let q = [(35., 20.), (317., 20.), (355., 250.), (18., 250.)];
        let pair = Calibration {
            preview,
            photo: Some(((400, 300), q)),
        };
        save(&mut maps, key, Some(pair));
        assert_eq!(maps[key], preview);
        assert_eq!(
            correction(&maps, Some(key), (4224, 3120)),
            Correction::PreviewOnly
        );
        assert_eq!(
            correction(&maps, Some("other"), (400, 300)),
            Correction::Raw
        );
        let mode = correction(&maps, Some(key), (400, 300));
        assert_eq!(mode, Correction::Apply(q));
        let photo = Pixels {
            width: 400,
            height: 300,
            data: vec![205; 400 * 300 * 4],
        };
        let mut cache = MapCache::default();
        let repeated = cache.correct(photo.clone(), mode).unwrap();
        assert!(
            cache
                .correct(photo.clone(), Correction::Apply(preview))
                .is_none()
        );
        let photo = cache.correct(photo, mode).unwrap();
        assert_eq!(photo, repeated);
        assert_eq!(&photo.data[..4], &[51, 51, 51, 255]);
        save(
            &mut maps,
            key,
            Some(Calibration {
                preview,
                photo: None,
            }),
        );
        assert_eq!(
            correction(&maps, Some(key), (400, 300)),
            Correction::PreviewOnly
        );
        save(&mut maps, key, None);
        assert!(maps.is_empty());
    }
}
