//! 展台内的帮助与关于弹窗。

use super::{Hit, Model};
use crate::canvas::{Canvas, Color, Rect};
use crate::theme;

#[derive(Clone, Copy)]
pub(crate) enum InfoDialog {
    Help,
    About,
}

const HELP: &[(&str, &str)] = &[
    ("画面操作", "在选择模式下拖动画面，双指或滚轮缩放。"),
    ("批注", "点击笔可选颜色和粗细，在橡皮菜单中滑动可清屏。"),
    ("照片", "在照片面板导入、对比或发送照片到希沃白板。"),
    (
        "对比教学",
        "在选择模式下长按格子可拖动贴靠，拖至中央可临时全屏。",
    ),
    ("结束会话", "关闭窗口会结束本次会话，已拍照片会保留。"),
];

struct Layout {
    panel: Rect,
    close: Rect,
    dismiss: Rect,
    scale: f32,
}

impl Model {
    pub(crate) fn show_info_dialog(&mut self, dialog: InfoDialog) {
        self.reset_transient();
        self.info_dialog = Some(dialog);
    }

    pub(crate) fn info_dialog_open(&self) -> bool {
        self.info_dialog.is_some()
    }

    pub(crate) fn close_info_dialog(&mut self) -> bool {
        if self.info_dialog.take().is_none() {
            return false;
        }
        self.pointer_cancel();
        self.hover = None;
        true
    }

    fn info_layout(&self, dialog: InfoDialog) -> Layout {
        let (w, h) = self.size;
        let (width, height) = match dialog {
            InfoDialog::Help => (512.0, 418.0),
            InfoDialog::About => (396.0, 223.0),
        };
        // 正常尺寸按 DPI 缩放，紧凑窗口里整块面板缩到可见范围。
        let dpi_scale = self.metrics.radius / theme::Metrics::BASE.radius;
        let scale = dpi_scale.min(w / (width + 24.0)).min(h / (height + 24.0));
        let (pw, ph) = (width * scale, height * scale);
        let panel = Rect::new((w - pw) / 2.0, (h - ph) / 2.0, pw, ph);
        Layout {
            panel,
            close: Rect::new(
                panel.right() - 58.0 * scale,
                panel.y + 10.0 * scale,
                44.0 * scale,
                44.0 * scale,
            ),
            dismiss: Rect::new(
                panel.right() - 114.0 * scale,
                panel.bottom() - 64.0 * scale,
                90.0 * scale,
                42.0 * scale,
            ),
            scale,
        }
    }

    pub(super) fn info_dialog_hit(&self, x: f32, y: f32) -> Option<Hit> {
        let l = self.info_layout(self.info_dialog?);
        Some(if l.close.contains(x, y) {
            Hit::InfoClose
        } else if l.dismiss.contains(x, y) {
            Hit::InfoDismiss
        } else {
            Hit::Absorb
        })
    }

    pub(crate) fn draw_info_dialog(&self, c: &mut dyn Canvas) {
        let Some(dialog) = self.info_dialog else {
            return;
        };
        let l = self.info_layout(dialog);
        let (r, s) = (l.panel, l.scale);
        if s <= 0.0 {
            return;
        }
        let c = &mut self.appearance.chrome(c);
        let bg = |hit| {
            if self.pressed == Some(hit) {
                theme::FORM_PRESSED
            } else if self.hover == Some(hit) {
                theme::FORM_HOVER
            } else {
                self.appearance.form_bg()
            }
        };
        let text = |c: &mut dyn Canvas, content: &str, top, size, color| {
            c.text(
                content,
                Rect::new(r.x + 24.0 * s, r.y + top * s, r.w - 48.0 * s, 24.0 * s),
                size * s,
                color,
            );
        };
        c.fill_round_rect(r, 8.0 * s, self.appearance.form_bg());
        c.stroke_round_rect(r, 8.0 * s, theme::FORM_BORDER, s);
        let title = match dialog {
            InfoDialog::Help => "帮助",
            InfoDialog::About => "关于视频展台",
        };
        let heading = Color(0xFF2B2D33);
        text(c, title, 20.0, 21.0, heading);
        c.fill_round_rect(l.close, 5.0 * s, bg(Hit::InfoClose));
        let (x, y) = (l.close.x + l.close.w / 2.0, l.close.y + l.close.h / 2.0);
        let arm = 6.0 * s;
        c.polyline(
            &[(x - arm, y - arm), (x + arm, y + arm)],
            theme::ICON,
            1.8 * s,
        );
        c.polyline(
            &[(x + arm, y - arm), (x - arm, y + arm)],
            theme::ICON,
            1.8 * s,
        );
        c.fill_round_rect(
            Rect::new(r.x + 24.0 * s, r.y + 60.0 * s, r.w - 48.0 * s, s),
            0.0,
            theme::FORM_SEPARATOR,
        );
        match dialog {
            InfoDialog::Help => {
                for (index, &(label, description)) in HELP.iter().enumerate() {
                    let top = 73.0 + index as f32 * 53.0;
                    text(c, label, top, 16.0, heading);
                    text(c, description, top + 22.0, 15.0, theme::LABEL);
                }
            }
            InfoDialog::About => {
                text(
                    c,
                    &format!("EasiCam {}", crate::display_version()),
                    74.0,
                    19.0,
                    heading,
                );
                text(c, "原生 Windows 视频展台", 101.0, 15.0, theme::LABEL);
                text(
                    c,
                    "操作基线 EasiCamera 2.1.0.4419",
                    124.0,
                    15.0,
                    theme::LABEL,
                );
            }
        }
        let button = if self.pressed == Some(Hit::InfoDismiss) {
            Color(0xFF00669A)
        } else if self.hover == Some(Hit::InfoDismiss) {
            Color(0xFF0077B3)
        } else {
            Color(0xFF0085C7)
        };
        c.fill_round_rect(l.dismiss, 5.0 * s, button);
        c.text("关闭", l.dismiss, 16.0 * s, theme::CHECKED);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Metrics;

    #[test]
    fn info_dialog_absorbs_background_and_can_close_in_compact_window() {
        let mut model = Model::new(Metrics::scaled(144));
        model.resize(420.0, 300.0);
        for dialog in [InfoDialog::Help, InfoDialog::About] {
            model.show_info_dialog(dialog);
            let l = model.info_layout(dialog);
            assert!(l.panel.x >= 0.0 && l.panel.right() <= 420.0);
            assert!(l.panel.y >= 0.0 && l.panel.bottom() <= 300.0);
            assert!(model.pointer_down(0.0, 0.0));
            assert_eq!(model.pointer_up(0.0, 0.0), None);
            assert!(model.info_dialog_open());
            for button in [l.dismiss, l.close] {
                let (x, y) = (button.x + button.w / 2.0, button.y + button.h / 2.0);
                assert!(model.touch_down(x, y));
                assert_eq!(model.pointer_up(x, y), None);
                assert!(!model.info_dialog_open());
                model.show_info_dialog(dialog);
            }
            assert!(model.close_info_dialog());
        }
    }
}
