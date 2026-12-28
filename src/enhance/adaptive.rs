//! 只调整当前直播流。独立高清拍摄和持久化的拍摄选项仍使用用户选择。
use super::Options;
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_millis(1500);
const RECOVER_WINDOWS: u8 = 10;

#[derive(Default)]
pub(crate) struct Live {
    requested: Options,
    camera_fps: f32,
    level: u8,
    window: Option<Window>,
    slow: u8,
    steady: u8,
    // 刚恢复就又降档时延长下一次观察期，避免画面来回变化。
    backoff: u8,
    trial: bool,
    last_hint: Option<Instant>,
    warned: bool,
}

struct Window {
    start: Instant,
    last: Instant,
    frames: u32,
}

impl Live {
    pub(crate) fn configure(&mut self, options: Options) {
        *self = Self {
            requested: options,
            camera_fps: self.camera_fps,
            last_hint: self.last_hint,
            ..Self::default()
        };
    }

    pub(crate) fn open_stream(&mut self, num: u32, den: u32) {
        self.camera_fps = if den == 0 {
            0.
        } else {
            num as f32 / den as f32
        };
        self.configure(self.requested);
    }

    pub(crate) fn requested(&self) -> Options {
        self.requested
    }

    pub(crate) fn effective(&self) -> Options {
        self.at(self.level)
    }

    fn at(&self, level: u8) -> Options {
        let mut opt = self.requested;
        opt.sharpen &= level < 1;
        opt.shadow &= level < 2;
        opt.contrast &= level < 2;
        opt.paper &= level < 3;
        opt.enabled &= level < 4
            && (opt.sharpen
                || opt.shadow
                || opt.contrast
                || opt.paper
                || opt.balance
                || opt.flicker);
        opt
    }

    /// 只统计实际进入绘制的新直播帧，重绘笔迹和窗口动画不计入帧率。
    /// 返回 true 时应提示降低分辨率。
    pub(crate) fn painted(&mut self, now: Instant, refresh_hz: Option<f32>) -> bool {
        if !self.at(0).enabled || self.camera_fps <= 0. {
            return false;
        }
        let target = self.camera_fps.min(refresh_hz.unwrap_or(self.camera_fps));
        let window = self.window.get_or_insert(Window {
            start: now,
            last: now,
            frames: 0,
        });
        // 冻结、最小化或浏览照片期间没有直播帧，不将这段时间算作掉帧。
        if now.duration_since(window.last) > WINDOW {
            window.start = now;
            window.frames = 0;
            self.slow = 0;
            self.steady = 0;
        }
        window.last = now;
        let elapsed = now.duration_since(window.start);
        if elapsed.is_zero() {
            return false;
        }
        window.frames += 1;
        if elapsed < WINDOW {
            return false;
        }
        let ratio = window.frames as f32 / elapsed.as_secs_f32() / target;
        window.frames = 0;
        window.start = now;
        self.slow = if ratio < 0.90 { self.slow + 1 } else { 0 };
        self.steady = if ratio >= 0.97 {
            self.steady.saturating_add(1)
        } else {
            0
        };
        if self.steady >= 4 {
            // 新档位连续六秒流畅才算试升成功。连续低帧只提醒一次。
            if self.trial {
                self.backoff = 0;
                self.trial = false;
            }
            self.warned = false;
        }
        let current = self.effective();
        if self.slow >= 2 {
            self.slow = 0;
            if !current.enabled {
                if !self.warned
                    && self
                        .last_hint
                        .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(60))
                {
                    self.last_hint = Some(now);
                    self.warned = true;
                    return true;
                }
            } else {
                if self.trial {
                    self.backoff = (self.backoff + 1).min(3);
                    self.trial = false;
                }
                // 跳过用户本来就没有开启的选项。
                while self.effective() == current {
                    self.level += 1;
                }
            }
        } else if self.level != 0 && self.steady >= RECOVER_WINDOWS << self.backoff {
            self.steady = 0;
            self.trial = true;
            while self.level > 0 && self.effective() == current {
                self.level -= 1;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(live: &mut Live, now: &mut Instant, ms: u64, frames: usize) -> usize {
        (0..frames)
            .filter(|_| {
                *now += Duration::from_millis(ms);
                live.painted(*now, Some(60.))
            })
            .count()
    }

    #[test]
    fn degrades_in_stages_and_warns_only_after_switching_off() {
        let mut live = Live::default();
        let opt = Options {
            enabled: true,
            sharpen: true,
            shadow: true,
            ..Options::default()
        };
        live.configure(opt);
        live.open_stream(20, 1);
        let mut now = Instant::now();
        live.painted(now, None);
        for level in 1..=4 {
            assert_eq!(sample(&mut live, &mut now, 100, 30), 0);
            assert_eq!(live.level, level);
        }
        assert!(!live.effective().enabled);
        assert_eq!(sample(&mut live, &mut now, 100, 900), 1);
        assert_eq!(live.requested(), opt);
        assert_eq!(sample(&mut live, &mut now, 50, 300), 0);
        assert!(live.effective().balance && live.effective().enabled);
        assert!(!live.effective().paper);
        sample(&mut live, &mut now, 100, 30);
        sample(&mut live, &mut now, 50, 300);
        assert!(!live.effective().enabled);
        sample(&mut live, &mut now, 50, 300);
        assert!(live.effective().enabled);
        live.open_stream(15, 1);
        assert_eq!(live.effective(), opt);
    }

    #[test]
    fn skips_disabled_features_and_ignores_stalls_or_invalid_rates() {
        let mut live = Live::default();
        let mut now = Instant::now();
        let opt = Options {
            enabled: true,
            paper: false,
            ..Options::default()
        };
        live.configure(opt);
        live.open_stream(30, 0);
        assert_eq!(sample(&mut live, &mut now, 100, 70), 0);
        live.open_stream(120, 1);
        assert_eq!(sample(&mut live, &mut now, 17, 300), 0);
        assert_eq!(live.effective(), opt);
        now += Duration::from_secs(30);
        live.painted(now, None);
        sample(&mut live, &mut now, 100, 15);
        assert_eq!(live.effective(), opt);
        sample(&mut live, &mut now, 100, 15);
        assert!(!live.effective().enabled);
        live.configure(Options::default());
        assert_eq!(sample(&mut live, &mut now, 100, 70), 0);
    }
}
