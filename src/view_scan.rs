//! 自动扫描 in the window (4419 `ImageDiscernViewModel`, the status handler of
//! `DisplayToolbar`): the scan's state machine ([`Flow`]) is polled on a timer,
//! each look takes the newest camera picture to the scan's own thread, and the
//! live picture shows the picture being cleaned up, then the result, which is
//! saved to the gallery like a photo.
//!
//! While scanning the ink of the live picture is hidden and takes no input;
//! 退出扫描 brings everything back.

use super::*;
use crate::doc_scan::Kind;
use crate::doc_scan::flow::{Flow, Status, Step};
use crate::doc_scan::worker::{Done, Job as ScanJob, Worker as ScanWorker};
use crate::ui::ScanState;

/// Polls the scan's clocks.
pub(super) const SCAN_TIMER: usize = 4;
/// The scan's thread has an answer.
pub(super) const WM_APP_SCAN: u32 = WM_APP + 9;
/// How often the clocks are polled: well under the 200 ms between looks.
const SCAN_POLL_MS: u32 = 20;

/// A running scan.
pub(super) struct Scan {
    flow: Flow,
    /// Answers to other tickets belong to a scan left or started again.
    ticket: u64,
    /// What the live picture shows instead of the camera: the picture being
    /// cleaned up, then the result.
    pub(super) shown: Option<Frame>,
}

fn frame(p: Pixels) -> Frame {
    Frame {
        data: p.data,
        width: p.width,
        height: p.height,
    }
}

impl Ui {
    /// A mode was chosen (`EnterImageEnhance`): fit the picture, thaw it and
    /// start looking.
    pub(super) fn start_scan(&mut self, hwnd: HWND, kind: Kind) {
        if self.session.comparison_active || self.session.current().source != Source::Live {
            return;
        }
        let Some(size) = self
            .current
            .as_ref()
            .map(|f| (f.width as f32, f.height as f32))
        else {
            self.toast(hwnd, "正在连接展台，请稍候");
            return;
        };
        self.frozen = false;
        self.fit_live();
        self.touches.cancel(&mut self.session);
        if self.scan_worker.is_none() {
            let target = self.handle;
            self.scan_worker = Some(ScanWorker::spawn(move || target.post(WM_APP_SCAN)));
        }
        self.scan_ticket += 1;
        self.scan = Some(Scan {
            flow: Flow::new(kind, size, Instant::now()),
            ticket: self.scan_ticket,
            shown: None,
        });
        unsafe {
            SetTimer(Some(hwnd), SCAN_TIMER, SCAN_POLL_MS, None);
        }
        self.scan_sync(hwnd);
    }

    /// 重新扫描: fit the picture again and start a new round.
    pub(super) fn rescan(&mut self, hwnd: HWND) {
        self.fit_live();
        self.scan_ticket += 1;
        if let Some(scan) = &mut self.scan {
            scan.ticket = self.scan_ticket;
            scan.flow.start(Instant::now());
        }
        self.scan_sync(hwnd);
    }

    /// 退出扫描, a camera switch or the window going: the live picture and its
    /// ink come back, fitted.
    pub(super) fn exit_scan(&mut self, hwnd: HWND) {
        self.model.close_scan_dialog();
        if self.scan.take().is_none() {
            return;
        }
        self.scan_ticket += 1;
        unsafe {
            let _ = KillTimer(Some(hwnd), SCAN_TIMER);
        }
        self.fit_live();
        self.upload = true;
        self.scan_sync(hwnd);
    }

    /// The scan's clocks moved on: look again when due.
    pub(super) fn scan_tick(&mut self, hwnd: HWND) {
        let now = Instant::now();
        let Some(scan) = &mut self.scan else {
            unsafe {
                let _ = KillTimer(Some(hwnd), SCAN_TIMER);
            }
            return;
        };
        if scan.flow.poll(now) == Some(Step::Detect) {
            let picture = self.current.as_ref().map(|f| Pixels {
                data: f.data.clone(),
                width: f.width,
                height: f.height,
            });
            let sent = match (picture, &self.scan_worker) {
                (Some(p), Some(worker)) => worker.submit(scan.ticket, ScanJob::Detect(p)),
                _ => false,
            };
            if !sent {
                // Nothing to look at (the camera is gone): nothing seen.
                scan.flow.detected(None, now);
            }
        }
        self.scan_sync(hwnd);
    }

    /// Answers from the scan's thread.
    pub(super) fn scan_results(&mut self, hwnd: HWND) {
        let (turns, mirror) = {
            let t = self.session.current().transform;
            (t.quarter_turns, t.mirror)
        };
        while let Some((ticket, done)) = self.scan_worker.as_ref().and_then(|w| w.try_recv()) {
            let Some(scan) = self.scan.as_mut().filter(|s| s.ticket == ticket) else {
                continue;
            };
            let now = Instant::now();
            match done {
                Done::Detected(found, picture) => {
                    if let Some(Step::Enhance(quad)) = scan.flow.detected(found, now) {
                        // The picture being cleaned up stands in for the camera.
                        scan.shown = Some(Frame {
                            data: picture.data.clone(),
                            width: picture.width,
                            height: picture.height,
                        });
                        self.upload = true;
                        let job = ScanJob::Enhance(picture, quad, scan.flow.kind());
                        if !self
                            .scan_worker
                            .as_ref()
                            .is_some_and(|w| w.submit(ticket, job))
                        {
                            scan.flow.enhanced(false, now);
                        }
                    }
                }
                Done::Enhanced(result) => {
                    let ok = result.is_some();
                    if scan.flow.enhanced(ok, now)
                        && let Some(result) = result
                    {
                        // 等待保存时预览扫描结果，保存时沿用直播画面的方向。
                        scan.shown = Some(frame(result.clone()));
                        self.upload = true;
                        if !self.worker.submit(Job::Save(
                            self.generation,
                            PhotoOrigin::Scan(ticket),
                            result,
                            turns,
                            mirror,
                            false,
                        )) {
                            scan.flow.saved(false, now);
                            self.toast(hwnd, "暂时无法保存扫描结果，请重新扫描");
                        }
                    }
                }
            }
        }
        self.scan_sync(hwnd);
    }

    pub(super) fn scan_save_finished(&mut self, hwnd: HWND, ticket: u64, ok: bool) {
        if let Some(scan) = self.scan.as_mut().filter(|s| s.ticket == ticket) {
            scan.flow.saved(ok, Instant::now());
            self.scan_sync(hwnd);
        }
    }

    /// Bring the model and the shown picture in line with the scan.
    fn scan_sync(&mut self, hwnd: HWND) {
        let now = Instant::now();
        let state = self.scan.as_mut().map(|scan| {
            let status = scan.flow.status();
            // The stand-ins go with the statuses that show them.
            if !matches!(
                status,
                Status::Enhance | Status::Saving | Status::FinishEnhance | Status::SaveError
            ) && scan.shown.take().is_some()
            {
                self.upload = true;
            }
            ScanState {
                status,
                since: scan.flow.since(),
                countdown: scan.flow.countdown(now),
            }
        });
        if self.model.scan != state {
            self.model.scan = state;
            // Moving tips run the animation timer; only on a change, as
            // setting it again restarts it.
            self.animate(hwnd);
            self.invalidate(hwnd);
        }
    }

    fn fit_live(&mut self) {
        let t = &mut self.session.current_mut().transform;
        t.zoom = 1.0;
        t.pan_x = 0.0;
        t.pan_y = 0.0;
    }

    /// The picture the live region shows: the camera's, or the scan's stand-in.
    pub(super) fn live_frame(&self) -> Option<&Frame> {
        self.scan
            .as_ref()
            .and_then(|s| s.shown.as_ref())
            .or(self.current.as_deref())
    }

    /// The picture whose ink is hidden: the live one while scanning.
    pub(super) fn inkless(&self) -> Option<u64> {
        self.scan.as_ref().map(|_| self.session.current().id)
    }

    /// The sheet last seen, in window pixels, while 正在搜索 and 正在扫描
    /// (EnhanceRectAnimationAdorner): it follows the picture's view.
    pub(super) fn scan_outline(&self) -> Option<Vec<(f32, f32)>> {
        let scan = self.scan.as_ref()?;
        if !matches!(scan.flow.status(), Status::Search | Status::Enhance) {
            return None;
        }
        let f = self.live_frame()?;
        let (i, r) = self
            .regions()
            .into_iter()
            .find(|(i, _)| i.source == Source::Live)?;
        let m = transform_matrix(i, r, f.width as f32, f.height as f32);
        Some(
            scan.flow
                .points()
                .0
                .iter()
                .map(|&(x, y)| (x * m.M11 + y * m.M21 + m.M31, x * m.M12 + y * m.M22 + m.M32))
                .collect(),
        )
    }
}

/// The sheet's outline: filled light blue, edged in blue 6 DIP wide.
pub(super) fn draw_scan_outline(c: &mut dyn Canvas, outline: &[(f32, f32)], dip: f32) {
    if outline.len() < 3 {
        return;
    }
    c.fill_path(&[outline.to_vec()], crate::ui::AREA_FILL);
    let mut closed = outline.to_vec();
    closed.push(outline[0]);
    c.stroke_path(&closed, crate::ui::AREA_EDGE, 6.0 * dip);
}
