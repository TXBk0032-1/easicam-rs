//! 自动扫描 on screen: the mode dialog (4419 EnhanceModesDialog), the tips over
//! the picture for each status (DisplayToolbar.GetTipsAdorner) and the
//! 退出扫描／重新扫描 buttons under them (EnhanceToolbar).
//!
//! Sizes are 4419's DIP, scaled like the rest of the window.

use super::{Command, Hit, Model};
use crate::canvas::{Canvas, Color, Rect};
use crate::doc_scan::Kind;
use crate::doc_scan::flow::Status;
use crate::theme::{self, Metrics};
use std::f32::consts::PI;
use std::time::Instant;

/// A running scan, as the window reports it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScanState {
    pub status: Status,
    /// When the status began, for its animation.
    pub since: Instant,
    /// The countdown to the next scan, 5 to 1, while [`Status::Rescan`].
    pub countdown: Option<u8>,
}

const WHITE: Color = Color(0xFFFFFFFF);
/// EnhanceRectAnimationAdorner and the PrepareSearch area.
pub const AREA_FILL: Color = Color(0x4E0096E0);
pub const AREA_EDGE: Color = Color(0xFF0096E0);
/// The middle of the band's horizontal gradient.
const BAND_DARK: u32 = 0xB3;
/// ToolBar.NormalBackgroundBrush behind 退出扫描.
const BUTTON_BG: Color = Color(0xCCF8F8F8);
const DIALOG_BG: Color = Color(0xFFF0F0F0);
const DIALOG_TEXT: Color = Color(0xFF666666);
const CLOSE: Color = Color(0xFF808080);
const CLOSE_HOVER: Color = Color(0xFFCC5252);
/// The mode buttons' card and blue bar: normal, hover, pressed.
const CARD: [Color; 3] = [Color(0xFFFFFFFF), Color(0xFFF7F7F7), Color(0xFFF2F2F2)];
const CARD_BAR: [Color; 3] = [Color(0xFF3BAAF0), Color(0xFF39A4E8), Color(0xFF37A1E3)];

/// How tall a line of text of `size` is.
fn line(size: f32) -> f32 {
    size * 1.33
}

/// The dialog's parts, in window pixels.
pub(super) struct Dialog {
    pub rect: Rect,
    pub close: Rect,
    pub notice: Rect,
    /// 彩色模式 and 文本模式.
    pub modes: [(Kind, Rect); 2],
}

impl Model {
    /// One DIP in window pixels.
    fn dip(&self) -> f32 {
        self.metrics.radius / Metrics::BASE.radius
    }

    /// 4419 doubles nothing, but makes the scan's buttons half as big again
    /// on windows 3000 DIP wide or more.
    fn scan_button_scale(&self) -> f32 {
        if self.size.0 / self.dip() >= 3000.0 {
            1.5
        } else {
            1.0
        }
    }

    pub(super) fn scan_dialog_layout(&self) -> Option<Dialog> {
        if !self.scan_dialog {
            return None;
        }
        let s = self.dip();
        let (w, h) = self.size;
        let rect = Rect::new(
            (w - 640.0 * s) / 2.0,
            (h - 440.0 * s) / 2.0,
            640.0 * s,
            440.0 * s,
        );
        let close = Rect::new(rect.right() - 60.0 * s, rect.y, 60.0 * s, 48.0 * s);
        let notice = Rect::new(rect.x, rect.y + 60.0 * s, rect.w, line(20.0) * s);
        let top = notice.bottom() + 24.0 * s + 24.0 * s;
        let left = rect.x + (rect.w - 480.0 * s) / 2.0 + 24.0 * s;
        let card = |x: f32| Rect::new(x, top, 192.0 * s, 240.0 * s);
        Some(Dialog {
            rect,
            close,
            notice,
            modes: [
                (Kind::Color, card(left)),
                (Kind::Text, card(left + 240.0 * s)),
            ],
        })
    }

    pub(super) fn scan_dialog_hit(&self, x: f32, y: f32) -> Option<Hit> {
        let d = self.scan_dialog_layout()?;
        if d.close.contains(x, y) {
            return Some(Hit::ScanClose);
        }
        if let Some((kind, _)) = d.modes.iter().find(|(_, r)| r.contains(x, y)) {
            return Some(Hit::ScanMode(*kind));
        }
        // Modal: nothing behind it takes a press.
        Some(Hit::Absorb)
    }

    /// The band the status tips sit in: 720 by 300, in the middle.
    fn scan_band(&self) -> Rect {
        let s = self.dip();
        let v = self.video_rect();
        Rect::new(
            v.x + (v.w - 720.0 * s) / 2.0,
            v.y + (v.h - 300.0 * s) / 2.0,
            720.0 * s,
            300.0 * s,
        )
    }

    /// 退出扫描, and 重新扫描 left of it after giving up: centred at the bottom.
    pub(super) fn scan_buttons(&self) -> Vec<(Command, &'static str, Rect)> {
        let Some(scan) = self.scan else {
            return Vec::new();
        };
        let s = self.dip();
        let k = self.scan_button_scale();
        let mut buttons = Vec::new();
        if matches!(scan.status, Status::SecondError | Status::SaveError) {
            buttons.push((Command::Rescan, "重新扫描"));
        }
        buttons.push((Command::ExitScan, "退出扫描"));
        let (bw, bh, gap) = (144.0 * k * s, 60.0 * k * s, 24.0 * s);
        let total = buttons.len() as f32 * bw + (buttons.len() - 1) as f32 * gap;
        let v = self.video_rect();
        let mut x = v.x + (v.w - total) / 2.0;
        let y = v.bottom() - 6.0 * s - bh;
        buttons
            .into_iter()
            .map(|(cmd, label)| {
                let r = Rect::new(x, y, bw, bh);
                x += bw + gap;
                (cmd, label, r)
            })
            .collect()
    }

    pub(super) fn draw_scan_dialog(&self, c: &mut dyn Canvas) {
        let Some(d) = self.scan_dialog_layout() else {
            return;
        };
        let s = self.dip();
        c.fill_round_rect(d.rect.inflate(1.0), 5.0 * s, Color(0x33000000));
        c.fill_round_rect(d.rect, 4.0 * s, DIALOG_BG);
        // The title bar has only the close button.
        let hot = self.hover == Some(Hit::ScanClose) || self.pressed == Some(Hit::ScanClose);
        let (cx, cy, arm) = (
            d.close.x + d.close.w / 2.0,
            d.close.y + d.close.h / 2.0,
            8.0 * s,
        );
        let colour = if hot { CLOSE_HOVER } else { CLOSE };
        c.polyline(
            &[(cx - arm, cy - arm), (cx + arm, cy + arm)],
            colour,
            3.0 * s,
        );
        c.polyline(
            &[(cx + arm, cy - arm), (cx - arm, cy + arm)],
            colour,
            3.0 * s,
        );
        c.text(
            "选择以下模式，我们将会自动为您扫描文件",
            d.notice,
            20.0 * s,
            DIALOG_TEXT,
        );
        for (kind, r) in d.modes {
            let hit = Hit::ScanMode(kind);
            let state = if self.pressed == Some(hit) {
                2
            } else if self.hover == Some(hit) {
                1
            } else {
                0
            };
            draw_mode_card(c, r, kind, state, s);
        }
    }

    /// The tips for the scan's status, under the toolbar.
    pub(super) fn draw_scan_tips(&self, c: &mut dyn Canvas) {
        let Some(scan) = self.scan else {
            return;
        };
        let s = self.dip();
        let t = scan.since.elapsed().as_secs_f32();
        let v = self.video_rect();
        let band = self.scan_band();
        let cx = band.x + band.w / 2.0;
        let text_at = |c: &mut dyn Canvas, text: &str, top: f32, size: f32| {
            c.text(
                text,
                Rect::new(v.x, top, v.w, line(size) * s),
                size * s,
                WHITE,
            );
        };
        // The bottom-anchored line of the band: 51 DIP above its bottom.
        let bottom_line = |c: &mut dyn Canvas, text: &str| {
            text_at(c, text, band.bottom() - (51.0 + line(48.0)) * s, 48.0);
        };
        match scan.status {
            Status::PrepareSearch | Status::Rescan => {
                let area = Rect::new(v.x + v.w * 0.3125, v.y + v.h * 0.1, v.w * 0.375, v.h * 0.8);
                c.fill_round_rect(area, 0.0, AREA_FILL);
                c.stroke_round_rect(area.inflate(-2.0 * s), 0.0, Color(0xCC0096E0), 4.0 * s);
                c.stroke_round_rect(area.inflate(-6.0 * s), 0.0, Color(0x4D0096E0), 4.0 * s);
                let mid = area.y + area.h / 2.0;
                if scan.status == Status::PrepareSearch {
                    let total = line(48.0) + 40.0 + line(36.0);
                    let top = mid - total * s / 2.0;
                    text_at(c, "文档平放在此区域", top, 48.0);
                    text_at(c, "清理背景，避免遮挡", top + (line(48.0) + 40.0) * s, 36.0);
                } else {
                    let total = line(128.0) + 39.0 + line(48.0);
                    let top = mid - total * s / 2.0;
                    let n = scan.countdown.unwrap_or(5).to_string();
                    text_at(c, &n, top, 128.0);
                    text_at(c, "准备进入下次扫描", top + (line(128.0) + 39.0) * s, 48.0);
                }
            }
            Status::Search => {
                draw_band(c, band);
                // Image.Enhance.Search, 94 by 94, round a circle of 44.5 every 2 s.
                let a = PI + (t / 2.0).fract() * 2.0 * PI;
                let (ox, oy) = (44.5 * a.cos() * s, 44.5 * a.sin() * s);
                let centre = (cx + ox, band.y + (51.0 + 47.0) * s + oy);
                draw_magnifier(c, centre, 94.0 * s);
                bottom_line(c, "正在搜索文档");
            }
            Status::Enhance => {
                draw_band(c, band);
                // CirCleAnimationElement: 120 across, filled over 0.8 s.
                let centre = (cx, band.y + 111.0 * s);
                let r = 57.0 * s;
                c.stroke_ellipse(centre.0, centre.1, r, r, Color(0x4DFFFFFF), 6.0 * s);
                let done = (t / 0.8).min(1.0);
                if done > 0.0 {
                    let steps = (done * 72.0).ceil().max(2.0) as usize;
                    let arc: Vec<(f32, f32)> = (0..=steps)
                        .map(|i| {
                            let a = -PI / 2.0 + done * 2.0 * PI * i as f32 / steps as f32;
                            (centre.0 + r * a.cos(), centre.1 + r * a.sin())
                        })
                        .collect();
                    c.stroke_path(&arc, WHITE, 6.0 * s);
                }
                bottom_line(c, "正在扫描，请勿移动");
            }
            Status::Saving => {
                draw_band(c, band);
                text_at(c, "正在保存扫描结果", band.y + 93.0 * s, 48.0);
            }
            Status::FinishEnhance => {
                // The band and all on it go once the tick has come down (0.7 s).
                if t < 0.7 {
                    draw_band(c, band);
                    let centre = (cx, band.y + 111.0 * s);
                    c.stroke_ellipse(centre.0, centre.1, 57.0 * s, 57.0 * s, WHITE, 6.0 * s);
                    let top = 110.0 - 21.0 * (t / 0.7);
                    draw_tick(
                        c,
                        Rect::new(cx - 30.0 * s, band.y + top * s, 60.0 * s, 44.0 * s),
                        s,
                    );
                    bottom_line(c, "扫描完成！");
                }
            }
            Status::FirstError => {
                draw_band(c, band);
                text_at(c, "保持文档完整的在区域内", band.y + 63.0 * s, 48.0);
                text_at(c, "清理背景，避免遮挡", band.y + 169.0 * s, 36.0);
            }
            Status::SecondError => {
                draw_band(c, band);
                text_at(c, "纸张检测有误", band.y + 93.0 * s, 48.0);
                text_at(c, "清理背景，避免遮挡", band.y + 169.0 * s, 36.0);
            }
            Status::SaveError => {
                draw_band(c, band);
                text_at(c, "扫描结果保存失败", band.y + 93.0 * s, 48.0);
            }
        }
        let k = self.scan_button_scale();
        for (cmd, label, r) in self.scan_buttons() {
            c.fill_round_rect(r, 4.0 * s, BUTTON_BG);
            let hit = Hit::ScanButton(cmd);
            if self.pressed == Some(hit) {
                c.fill_round_rect(r, 4.0 * s, theme::PRESSED);
            } else if self.hover == Some(hit) {
                c.fill_round_rect(r, 4.0 * s, theme::HOVER);
            }
            c.text(label, r, 20.0 * k * s, theme::LABEL);
        }
    }

    /// Whether the scan's tips move and need drawing at the screen's rate.
    pub fn scan_animating(&self) -> bool {
        self.scan.is_some_and(|scan| match scan.status {
            Status::Search | Status::Rescan => true,
            Status::Enhance => scan.since.elapsed().as_secs_f32() < 0.85,
            Status::FinishEnhance => scan.since.elapsed().as_secs_f32() < 0.75,
            _ => false,
        })
    }
}

/// The band behind the tips: clear at both ends, dark in the middle.
fn draw_band(c: &mut dyn Canvas, band: Rect) {
    const STRIPS: usize = 96;
    // Whole pixels apart, so that neighbouring strips neither overlap nor
    // leave a seam.
    let edge = |i: usize| (band.x + band.w * i as f32 / STRIPS as f32).round();
    for i in 0..STRIPS {
        let t = (i as f32 + 0.5) / STRIPS as f32;
        let a = (BAND_DARK as f32 * (1.0 - (2.0 * t - 1.0).abs())).round() as u32;
        let (x0, x1) = (edge(i), edge(i + 1));
        if x1 > x0 {
            let r = Rect::new(x0, band.y.round(), x1 - x0, band.h.round());
            c.fill_round_rect(r, 0.0, Color(a << 24));
        }
    }
}

/// Image.Enhance.Search: a white magnifier in a `size` box around `centre`.
fn draw_magnifier(c: &mut dyn Canvas, centre: (f32, f32), size: f32) {
    let k = size / 94.0;
    let (x0, y0) = (centre.0 - size / 2.0, centre.1 - size / 2.0);
    let at = |x: f32, y: f32| (x0 + x * k, y0 + y * k);
    let lens = at(40.0, 40.0);
    c.stroke_ellipse(lens.0, lens.1, 26.0 * k, 26.0 * k, WHITE, 7.0 * k);
    c.polyline(&[at(60.0, 60.0), at(82.0, 82.0)], WHITE, 11.0 * k);
}

/// Image.EnhanceImageResultView.FinishEnhance: the tick, 60 by 44.
fn draw_tick(c: &mut dyn Canvas, r: Rect, s: f32) {
    let k = r.w / 60.0;
    let at = |x: f32, y: f32| (r.x + x * k, r.y + y * k);
    c.stroke_path(
        &[at(5.0, 23.0), at(22.0, 39.0), at(55.0, 5.0)],
        WHITE,
        6.0 * s,
    );
}

/// One of the dialog's two mode buttons (Image.PhotoMode, Image.PaperMode):
/// sheets of paper on a card with a blue bar and the mode's name. `state` is
/// 0 normal, 1 hover, 2 pressed.
fn draw_mode_card(c: &mut dyn Canvas, r: Rect, kind: Kind, state: usize, s: f32) {
    let k = r.w / 192.0;
    let at = |x: f32, y: f32| (r.x + x * k, r.y + y * k);
    let rect = |x: f32, y: f32, w: f32, h: f32| Rect::new(r.x + x * k, r.y + y * k, w * k, h * k);
    c.fill_round_rect(r, 0.0, CARD[state]);
    c.stroke_round_rect(r, 0.0, Color(0xFFE6E6E6), 1.0);
    // A sheet behind, turned a little, and one in front.
    let back = vec![
        at(44.0, 30.0),
        at(152.0, 22.0),
        at(160.0, 168.0),
        at(52.0, 176.0),
    ];
    c.fill_path(std::slice::from_ref(&back), Color(0xFFFFFFFF));
    let mut outline = back;
    outline.push(outline[0]);
    c.polyline(&outline, Color(0xFFDDDDDD), 1.0);
    let front = rect(46.0, 26.0, 104.0, 150.0);
    c.fill_round_rect(front, 0.0, Color(0xFFFFFFFF));
    c.stroke_round_rect(front, 0.0, Color(0xFFD5D5D5), 1.0);
    let mut first_line = 40.0;
    if kind == Kind::Color {
        // A landscape: sky, hills and a field.
        c.fill_round_rect(rect(56.0, 36.0, 84.0, 22.0), 0.0, Color(0xFF79BCE7));
        c.fill_round_rect(rect(56.0, 58.0, 84.0, 10.0), 0.0, Color(0xFF8DB36A));
        c.fill_round_rect(rect(56.0, 68.0, 84.0, 18.0), 0.0, Color(0xFFE2B84A));
        first_line = 96.0;
    }
    let mut y = first_line;
    let mut n = 0;
    while y < 168.0 {
        let w = if n % 5 == 4 { 48.0 } else { 80.0 };
        c.fill_round_rect(rect(58.0, y, w, 2.0), 0.0, Color(0xFFB8B8B8));
        y += 9.0;
        n += 1;
    }
    let bar = rect(0.0, 192.0, 192.0, 48.0);
    c.fill_round_rect(bar, 0.0, CARD_BAR[state]);
    let label = match kind {
        Kind::Color => "彩色模式",
        Kind::Text => "文本模式",
    };
    c.text(
        label,
        Rect::new(
            r.x,
            r.bottom() - (14.0 + line(20.0)) * k,
            r.w,
            line(20.0) * k,
        ),
        20.0 * s,
        WHITE,
    );
}

#[cfg(test)]
mod tests {
    use super::super::{Group, Model};
    use super::*;
    use crate::canvas::Recorder;
    use std::time::Duration;

    fn model() -> Model {
        let mut m = Model::new(Metrics::BASE);
        m.resize(1280.0, 760.0);
        m.presenter = crate::camera::presenter("vid_1ff7&pid_0f51");
        m
    }

    fn click(m: &mut Model, (x, y): (f32, f32)) -> Option<Command> {
        m.pointer_down(x, y);
        m.pointer_up(x, y)
    }

    fn click_scan(m: &mut Model) -> Option<Command> {
        let p = m.item_center("scan").expect("自动扫描 shown");
        click(m, p)
    }

    fn centre(r: Rect) -> (f32, f32) {
        (r.x + r.w / 2.0, r.y + r.h / 2.0)
    }

    fn shown(m: &Model) -> Vec<&'static str> {
        let l = m.layout();
        l.items.iter().map(|(i, _)| m.items[*i].id).collect()
    }

    fn scanning(m: &mut Model, status: Status) {
        m.scan = Some(ScanState {
            status,
            since: Instant::now(),
            countdown: (status == Status::Rescan).then_some(5),
        });
    }

    #[test]
    fn the_button_shows_only_for_a_seewo_presenter_after_the_countdown() {
        let mut m = model();
        let ids = shown(&m);
        let at = ids.iter().position(|&i| i == "scan").expect("shown");
        assert_eq!(&ids[at - 1..=at + 1], ["countdown", "scan", "light"]);
        m.presenter = None;
        assert!(!shown(&m).contains(&"scan"));
    }

    #[test]
    fn it_opens_the_mode_dialog_and_a_mode_starts_the_scan() {
        let mut m = model();
        assert_eq!(click_scan(&mut m), None);
        assert!(m.scan_dialog_open());
        let d = m.scan_dialog_layout().unwrap();
        // Modal: a press anywhere else is taken and does nothing.
        assert!(m.takes(5.0, 5.0));
        assert_eq!(click(&mut m, (5.0, 5.0)), None);
        assert!(m.scan_dialog_open());
        assert_eq!(
            click(&mut m, centre(d.modes[1].1)),
            Some(Command::StartScan(Kind::Text))
        );
        assert!(!m.scan_dialog_open());
        click_scan(&mut m);
        let d = m.scan_dialog_layout().unwrap();
        assert_eq!(
            click(&mut m, centre(d.modes[0].1)),
            Some(Command::StartScan(Kind::Color))
        );
        click_scan(&mut m);
        let d = m.scan_dialog_layout().unwrap();
        assert_eq!(click(&mut m, centre(d.close)), None);
        assert!(!m.scan_dialog_open());
    }

    #[test]
    fn the_dialog_follows_4419s_sizes() {
        let mut m = model();
        click_scan(&mut m);
        let d = m.scan_dialog_layout().unwrap();
        assert_eq!((d.rect.w, d.rect.h), (640.0, 440.0));
        assert_eq!((d.close.w, d.close.h), (60.0, 48.0));
        for (_, r) in d.modes {
            assert_eq!((r.w, r.h), (192.0, 240.0));
            assert!(r.bottom() <= d.rect.bottom());
        }
        assert_eq!(d.modes[1].1.x - d.modes[0].1.right(), 48.0);
        let mut rec = Recorder::default();
        m.draw_top(&mut rec);
        for text in [
            "选择以下模式，我们将会自动为您扫描文件",
            "彩色模式",
            "文本模式",
        ] {
            assert!(rec.ops.iter().any(|o| o.contains(text)), "{text}");
        }
    }

    #[test]
    fn away_from_the_live_picture_it_asks_to_return() {
        let mut m = model();
        m.is_live = false;
        assert_eq!(click_scan(&mut m), None);
        assert!(!m.scan_dialog_open());
        assert_eq!(m.toast.as_deref(), Some("返回直播画面即可使用"));
    }

    #[test]
    fn while_scanning_only_the_right_bar_and_the_exit_remain() {
        let mut m = model();
        scanning(&mut m, Status::Search);
        let ids = shown(&m);
        assert!(ids.iter().all(|id| {
            m.items
                .iter()
                .any(|i| i.id == *id && i.group == Group::Right)
        }));
        assert!(!ids.is_empty());
        // The right bar takes a press but does nothing.
        let save = m.item_center("save-selected").unwrap();
        assert!(m.takes(save.0, save.1));
        assert_eq!(click(&mut m, save), None);
        // The picture takes no press of the UI.
        assert!(!m.takes(640.0, 300.0));
        let buttons = m.scan_buttons();
        assert_eq!(buttons.len(), 1);
        let (cmd, label, r) = buttons[0];
        assert_eq!((cmd, label), (Command::ExitScan, "退出扫描"));
        assert_eq!((r.w, r.h), (144.0, 60.0));
        assert_eq!(r.bottom(), 760.0 - 6.0);
        assert_eq!(click(&mut m, centre(r)), Some(Command::ExitScan));
    }

    #[test]
    fn after_giving_up_rescan_sits_left_of_exit() {
        let mut m = model();
        scanning(&mut m, Status::SecondError);
        let buttons = m.scan_buttons();
        let labels: Vec<_> = buttons.iter().map(|b| b.1).collect();
        assert_eq!(labels, ["重新扫描", "退出扫描"]);
        assert_eq!(click(&mut m, centre(buttons[0].2)), Some(Command::Rescan));
    }

    #[test]
    fn big_windows_get_bigger_buttons() {
        let mut m = model();
        m.resize(3840.0, 2160.0);
        scanning(&mut m, Status::Search);
        let (_, _, r) = m.scan_buttons()[0];
        assert_eq!((r.w, r.h), (216.0, 90.0));
    }

    #[test]
    fn each_status_says_what_4419_says() {
        for (status, texts) in [
            (
                Status::PrepareSearch,
                &["文档平放在此区域", "清理背景，避免遮挡"][..],
            ),
            (Status::Search, &["正在搜索文档"]),
            (Status::Enhance, &["正在扫描，请勿移动"]),
            (Status::Saving, &["正在保存扫描结果"]),
            (Status::FinishEnhance, &["扫描完成！"]),
            (Status::SaveError, &["扫描结果保存失败", "重新扫描"]),
            (
                Status::FirstError,
                &["保持文档完整的在区域内", "清理背景，避免遮挡"],
            ),
            (
                Status::SecondError,
                &["纸张检测有误", "清理背景，避免遮挡", "重新扫描"],
            ),
            (Status::Rescan, &["5", "准备进入下次扫描"]),
        ] {
            let mut m = model();
            scanning(&mut m, status);
            let mut rec = Recorder::default();
            m.draw_base(&mut rec);
            for text in texts.iter().chain(&["退出扫描"]) {
                assert!(
                    rec.ops
                        .iter()
                        .any(|o| o.starts_with(&format!("text {text} "))),
                    "{status:?}: {text}"
                );
            }
        }
    }

    #[test]
    fn the_result_tips_go_once_the_tick_is_down() {
        let mut m = model();
        m.scan = Some(ScanState {
            status: Status::FinishEnhance,
            since: Instant::now() - Duration::from_millis(800),
            countdown: None,
        });
        let mut rec = Recorder::default();
        m.draw_base(&mut rec);
        assert!(!rec.ops.iter().any(|o| o.contains("扫描完成！")));
        assert!(rec.ops.iter().any(|o| o.contains("退出扫描")));
        assert!(!m.scan_animating());
    }
}
