//! The scan's state machine, after 4419's `ImageEnhanceService`,
//! `ImageEnhanceProcessor` and `EnhanceWorker` (docs/reference/4419-behavior.md
//! §9): look for the sheet every 200 ms; once it stood still between two looks
//! (its left side's middle moved by no more than 80 px), straighten and clean
//! it up; show the result for 2.5 s, count down 5 s and scan again, until the
//! teacher leaves. Ten seconds after the sheet was first seen without a result,
//! the scan gives up until 重新扫描.
//!
//! Pure: the window asks [`Flow::poll`] what to do now, runs the image work
//! elsewhere and reports back with [`Flow::detected`] and [`Flow::enhanced`].

use super::{Kind, Quad};
use std::time::{Duration, Instant};

/// Between the end of one look and the next (`DetectInterval`).
pub const DETECT_INTERVAL: Duration = Duration::from_millis(200);
/// How far the sheet may move between two looks and still count as still
/// (`DetectTolerance`), in picture pixels.
pub const DETECT_TOLERANCE: f32 = 80.0;
/// From the first sighting to giving up (`EnhanceWorker` timer).
pub const TIMEOUT: Duration = Duration::from_secs(10);
/// How long a result shows before the next scan is announced.
pub const FINISH_HOLD: Duration = Duration::from_millis(2500);
/// The countdown before the next scan.
pub const RESCAN_COUNTDOWN: Duration = Duration::from_secs(5);

/// 4419's `ImageDiscernStatus` while scanning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// 文档平放在此区域: nothing seen yet.
    PrepareSearch,
    /// 正在搜索文档: a sheet is seen and moving.
    Search,
    /// 正在扫描，请勿移动: the still sheet is being cleaned up.
    Enhance,
    /// 扫描结果正在保存。
    Saving,
    /// 扫描完成！
    FinishEnhance,
    /// 扫描结果保存失败，等待重新扫描。
    SaveError,
    /// 保持文档完整的在区域内: a still sheet went out of sight.
    FirstError,
    /// 纸张检测有误: gave up after ten seconds.
    SecondError,
    /// 准备进入下次扫描, counting down.
    Rescan,
}

/// What the window should do next.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    /// Look for the sheet in the newest camera picture, and report with
    /// [`Flow::detected`].
    Detect,
    /// Straighten and clean up this sheet of the picture just looked at,
    /// and report with [`Flow::enhanced`].
    Enhance(Quad),
}

/// One round of looking, from a start to a result or giving up.
#[derive(Debug)]
struct Round {
    /// When to look next.
    next: Instant,
    /// A look or a clean-up is out.
    busy: bool,
    /// When to give up; set at the first sighting.
    deadline: Option<Instant>,
    previous: Option<Quad>,
    /// The sheet stood still and has not been lost since.
    still: bool,
}

#[derive(Debug)]
pub struct Flow {
    kind: Kind,
    status: Status,
    since: Instant,
    points: Quad,
    round: Option<Round>,
    /// When the last result came.
    finished: Option<Instant>,
    /// When the countdown to the next scan started.
    rescan: Option<Instant>,
}

impl Flow {
    /// Enter the scan (`EnterImageEnhance`) for a camera picture of `size`:
    /// the key points start as the picture inset by 15 %.
    pub fn new(kind: Kind, size: (f32, f32), now: Instant) -> Self {
        let mut flow = Self {
            kind,
            status: Status::PrepareSearch,
            since: now,
            points: Quad::inset(size.0, size.1),
            round: None,
            finished: None,
            rescan: None,
        };
        flow.start(now);
        flow
    }

    /// Start a new round (`ImageEnhanceService.Start`): at entry, after the
    /// countdown, and from 重新扫描.
    pub fn start(&mut self, now: Instant) {
        self.status = Status::PrepareSearch;
        self.since = now;
        self.finished = None;
        self.rescan = None;
        self.round = Some(Round {
            next: now + DETECT_INTERVAL,
            busy: false,
            deadline: None,
            previous: None,
            still: false,
        });
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    pub fn status(&self) -> Status {
        self.status
    }

    /// When the status last changed, for its animation.
    pub fn since(&self) -> Instant {
        self.since
    }

    /// The sheet last seen, in camera picture pixels (`KeyPoints`).
    pub fn points(&self) -> Quad {
        self.points
    }

    /// The whole seconds the countdown to the next scan still shows, 5 to 1.
    pub fn countdown(&self, now: Instant) -> Option<u8> {
        let left = (self.rescan? + RESCAN_COUNTDOWN).saturating_duration_since(now);
        Some((left.as_secs_f32().ceil() as u8).clamp(1, 5))
    }

    /// The earliest time [`Self::poll`] has something to do, for a timer.
    pub fn next_due(&self) -> Option<Instant> {
        let round = self.round.as_ref().and_then(|r| {
            [(!r.busy).then_some(r.next), r.deadline]
                .into_iter()
                .flatten()
                .min()
        });
        [
            round,
            self.finished.map(|t| t + FINISH_HOLD),
            self.rescan.map(|t| t + RESCAN_COUNTDOWN),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn expire(&mut self, now: Instant) {
        if self
            .round
            .as_ref()
            .and_then(|r| r.deadline)
            .is_some_and(|t| now >= t)
        {
            self.report(Status::SecondError, now);
            self.round = None;
        }
    }

    /// 即使摄像头没送来新帧，超时和倒数也要继续计时。
    pub fn advance(&mut self, now: Instant) {
        self.expire(now);
        if self.finished.is_some_and(|t| now >= t + FINISH_HOLD) {
            self.finished = None;
            self.rescan = Some(now);
            self.status = Status::Rescan;
            self.since = now;
        }
        if self.rescan.is_some_and(|t| now >= t + RESCAN_COUNTDOWN) {
            self.start(now);
        }
    }

    /// Move the clocks on to `now`; what to do, if anything.
    pub fn poll(&mut self, now: Instant) -> Option<Step> {
        self.advance(now);
        let round = self.round.as_mut()?;
        if round.busy || now < round.next {
            return None;
        }
        round.busy = true;
        Some(Step::Detect)
    }

    /// The look [`Step::Detect`] asked for found `found`.
    pub fn detected(&mut self, found: Option<Quad>, now: Instant) -> Option<Step> {
        self.expire(now);
        let round = self.round.as_mut().filter(|r| r.busy)?;
        match found {
            Some(quad) => {
                let still = round
                    .previous
                    .is_some_and(|p| quad.still_since(&p, DETECT_TOLERANCE));
                round.previous = Some(quad);
                self.points = quad;
                if still {
                    round.still = true;
                } else {
                    round.deadline.get_or_insert(now + TIMEOUT);
                    self.report(Status::Search, now);
                }
            }
            None => {
                let was_still = std::mem::take(&mut round.still);
                if was_still {
                    self.report(Status::FirstError, now);
                }
            }
        }
        let round = self.round.as_mut()?;
        match (round.still, round.previous) {
            (true, Some(quad)) => {
                self.report(Status::Enhance, now);
                Some(Step::Enhance(quad))
            }
            _ => {
                round.busy = false;
                round.next = now + DETECT_INTERVAL;
                None
            }
        }
    }

    /// 接收图像增强结果，返回是否应当保存。图像写入相册后才完成本轮。
    pub fn enhanced(&mut self, ok: bool, now: Instant) -> bool {
        self.expire(now);
        let Some(round) = self.round.as_mut().filter(|r| r.busy) else {
            return false;
        };
        if !ok {
            round.busy = false;
            round.next = now + DETECT_INTERVAL;
            return false;
        }
        self.report(Status::Saving, now);
        self.round = None;
        true
    }

    pub fn saved(&mut self, ok: bool, now: Instant) {
        if self.status != Status::Saving {
            return;
        }
        self.status = if ok {
            self.finished = Some(now);
            Status::FinishEnhance
        } else {
            Status::SaveError
        };
        self.since = now;
    }

    /// A status from the round: taken only while it runs, when new, and never
    /// over 纸张检测有误.
    fn report(&mut self, status: Status, now: Instant) {
        if self.round.is_some() && self.status != status && self.status != Status::SecondError {
            self.status = status;
            self.since = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: (f32, f32) = (1920.0, 1080.0);

    fn sheet(dx: f32) -> Quad {
        Quad([
            (400.0 + dx, 200.0),
            (1400.0 + dx, 220.0),
            (1380.0 + dx, 900.0),
            (420.0 + dx, 880.0),
        ])
    }

    fn ms(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    #[test]
    fn it_starts_waiting_for_a_sheet_with_the_inset_rectangle() {
        let t0 = Instant::now();
        let mut f = Flow::new(Kind::Text, SIZE, t0);
        assert_eq!(f.status(), Status::PrepareSearch);
        assert_eq!(f.points(), Quad::inset(SIZE.0, SIZE.1));
        assert_eq!(f.poll(ms(t0, 199)), None, "first look after 200 ms");
        assert_eq!(f.next_due(), Some(ms(t0, 200)));
        assert_eq!(f.poll(ms(t0, 200)), Some(Step::Detect));
        assert_eq!(f.poll(ms(t0, 500)), None, "one look at a time");
    }

    #[test]
    fn nothing_seen_keeps_looking_every_200_ms_forever() {
        let t0 = Instant::now();
        let mut f = Flow::new(Kind::Text, SIZE, t0);
        let mut t = ms(t0, 200);
        for _ in 0..100 {
            assert_eq!(f.poll(t), Some(Step::Detect));
            assert_eq!(f.detected(None, t + Duration::from_millis(30)), None);
            t += Duration::from_millis(230);
        }
        assert_eq!(
            f.status(),
            Status::PrepareSearch,
            "no timeout before a sighting"
        );
    }

    #[test]
    fn a_sheet_that_stands_still_is_scanned() {
        let t0 = Instant::now();
        let mut f = Flow::new(Kind::Color, SIZE, t0);
        f.poll(ms(t0, 200));
        assert_eq!(f.detected(Some(sheet(0.0)), ms(t0, 220)), None);
        assert_eq!(f.status(), Status::Search);
        assert_eq!(f.points(), sheet(0.0));
        assert_eq!(f.poll(ms(t0, 419)), None);
        assert_eq!(f.poll(ms(t0, 420)), Some(Step::Detect));
        // Moved by 79 px: still.
        let step = f.detected(Some(sheet(79.0)), ms(t0, 440));
        assert_eq!(step, Some(Step::Enhance(sheet(79.0))));
        assert_eq!(f.status(), Status::Enhance);
        assert!(f.enhanced(true, ms(t0, 900)));
        assert_eq!(f.status(), Status::Saving);
        assert_eq!(f.poll(ms(t0, 11_000)), None);
        assert_eq!(f.status(), Status::Saving);
        f.saved(true, ms(t0, 11_000));
        assert_eq!(f.status(), Status::FinishEnhance);
        assert_eq!(
            f.poll(ms(t0, 13_499)),
            None,
            "no looking while the result shows"
        );
        f.poll(ms(t0, 13_500));
        assert_eq!(f.status(), Status::Rescan);
        assert_eq!(f.countdown(ms(t0, 13_500)), Some(5));
        assert_eq!(f.countdown(ms(t0, 14_501)), Some(4));
        assert_eq!(f.countdown(ms(t0, 18_499)), Some(1));
        f.poll(ms(t0, 18_500));
        assert_eq!(f.status(), Status::PrepareSearch, "the next scan");
        assert_eq!(f.countdown(ms(t0, 18_500)), None);
        assert_eq!(f.poll(ms(t0, 18_700)), Some(Step::Detect));
    }

    #[test]
    fn a_scan_that_could_not_be_saved_waits_for_a_manual_rescan() {
        let t0 = Instant::now();
        let mut f = Flow::new(Kind::Text, SIZE, t0);
        f.poll(ms(t0, 200));
        f.detected(Some(sheet(0.0)), ms(t0, 200));
        f.poll(ms(t0, 400));
        f.detected(Some(sheet(0.0)), ms(t0, 400));
        assert!(f.enhanced(true, ms(t0, 600)));
        f.saved(false, ms(t0, 800));
        assert_eq!(f.status(), Status::SaveError);
        assert_eq!(f.poll(ms(t0, 15_000)), None);
        assert_eq!(f.countdown(ms(t0, 15_000)), None);
        f.start(ms(t0, 16_000));
        assert_eq!(f.status(), Status::PrepareSearch);
    }

    #[test]
    fn a_moving_sheet_is_followed_and_given_up_on_after_ten_seconds() {
        let t0 = Instant::now();
        let mut f = Flow::new(Kind::Text, SIZE, t0);
        let mut t = ms(t0, 200);
        let mut dx = 0.0;
        while t <= ms(t0, 10_200) {
            if f.poll(t) == Some(Step::Detect) {
                assert_eq!(f.detected(Some(sheet(dx)), t), None);
                assert_eq!(f.points(), sheet(dx));
                dx += 100.0;
            }
            t += Duration::from_millis(50);
        }
        assert_eq!(f.status(), Status::SecondError);
        assert_eq!(f.poll(ms(t0, 20_000)), None, "it stopped looking");
        // A late result is not taken.
        assert_eq!(f.detected(Some(sheet(0.0)), ms(t0, 20_000)), None);
        assert_eq!(f.status(), Status::SecondError);
        // 重新扫描.
        f.start(ms(t0, 21_000));
        assert_eq!(f.status(), Status::PrepareSearch);
        assert_eq!(f.poll(ms(t0, 21_200)), Some(Step::Detect));
    }

    #[test]
    fn the_timeout_counts_from_the_first_sighting() {
        let t0 = Instant::now();
        let mut f = Flow::new(Kind::Text, SIZE, t0);
        f.poll(ms(t0, 200));
        f.detected(Some(sheet(0.0)), ms(t0, 5000));
        f.poll(ms(t0, 5200));
        f.detected(Some(sheet(500.0)), ms(t0, 5200));
        f.poll(ms(t0, 14_999));
        assert_eq!(f.status(), Status::Search);
        f.poll(ms(t0, 15_000));
        assert_eq!(f.status(), Status::SecondError);
    }

    #[test]
    fn a_still_sheet_lost_from_sight_is_an_error_until_seen_again() {
        let t0 = Instant::now();
        let mut f = Flow::new(Kind::Text, SIZE, t0);
        f.poll(ms(t0, 200));
        f.detected(Some(sheet(0.0)), ms(t0, 200));
        f.poll(ms(t0, 400));
        assert!(matches!(
            f.detected(Some(sheet(0.0)), ms(t0, 400)),
            Some(Step::Enhance(_))
        ));
        // The clean-up failed; the next look sees nothing.
        assert!(!f.enhanced(false, ms(t0, 500)));
        assert_eq!(f.poll(ms(t0, 700)), Some(Step::Detect));
        assert_eq!(f.detected(None, ms(t0, 700)), None);
        assert_eq!(f.status(), Status::FirstError);
        // Seen again, moving.
        f.poll(ms(t0, 900));
        assert_eq!(f.detected(Some(sheet(300.0)), ms(t0, 900)), None);
        assert_eq!(f.status(), Status::Search);
    }

    #[test]
    fn once_still_a_failed_clean_up_is_tried_again_on_the_next_sighting() {
        // As in 4419: the still mark stays until the sheet is lost.
        let t0 = Instant::now();
        let mut f = Flow::new(Kind::Text, SIZE, t0);
        f.poll(ms(t0, 200));
        f.detected(Some(sheet(0.0)), ms(t0, 200));
        f.poll(ms(t0, 400));
        f.detected(Some(sheet(0.0)), ms(t0, 400));
        f.enhanced(false, ms(t0, 450));
        f.poll(ms(t0, 650));
        assert_eq!(
            f.detected(Some(sheet(400.0)), ms(t0, 650)),
            Some(Step::Enhance(sheet(400.0)))
        );
    }

    #[test]
    fn results_at_the_deadline_expire_even_before_the_timer_polls() {
        let t0 = Instant::now();
        let mut detection = Flow::new(Kind::Text, SIZE, t0);
        detection.poll(ms(t0, 200));
        detection.detected(Some(sheet(0.0)), ms(t0, 200));
        detection.poll(ms(t0, 400));
        assert_eq!(detection.detected(Some(sheet(0.0)), ms(t0, 10_200)), None);
        assert_eq!(detection.status(), Status::SecondError);

        let mut f = Flow::new(Kind::Text, SIZE, t0);
        f.poll(ms(t0, 200));
        f.detected(Some(sheet(0.0)), ms(t0, 200));
        f.poll(ms(t0, 400));
        f.detected(Some(sheet(0.0)), ms(t0, 400));
        assert!(!f.enhanced(true, ms(t0, 10_300)));
        assert_eq!(f.status(), Status::SecondError);
    }
}
