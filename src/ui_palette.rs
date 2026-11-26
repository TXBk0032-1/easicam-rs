//! 色板: the pen popup as 4419's ColorPopup hosting PenSettingMenu. A grey title
//! bar (drag to move, × to close) over three stroke widths and a 4 × 3 colour grid.
//! Choices act at once and leave the palette open.

use super::*;
use crate::canvas::Align;

/// PenSettingMenu ColorBrush, in its order.
pub(super) const PEN_COLORS: [u32; 12] = [
    0xFFFF1000, 0xFF000000, 0xFFFF8B00, 0xFFFFC510, 0xFF321EB5, 0xFF326ED9, 0xFF306C00, 0xFF66D552,
    0xFFFF1ECF, 0xFF4EA1B7, 0xFF8B7E6E, 0xFFFFFFFF,
];
/// PenSettingMenu StrokeThickness, in DIP.
pub(super) const PEN_WIDTHS: [u8; 3] = [3, 6, 10];

/// ColorPopup in DIP: a 36 px title row, then PenSettingMenu with Margin 12 and
/// Padding 2 around two ListBoxes (1 px padding each): widths 4 + 36 + 18 wide,
/// colours 4 × (48 + 2) by 3 × (40 + 2).
const TITLE_H: f32 = 36.0;
const CLOSE_W: f32 = 42.0;
const INSET: f32 = 14.0;
const WIDTHS_W: f32 = 60.0;
const CELL_W: f32 = 50.0;
const CELL_H: f32 = 42.0;
const GRID_W: f32 = 4.0 * CELL_W + 2.0;
const GRID_H: f32 = 3.0 * CELL_H + 2.0;
const WIDTH: f32 = INSET + WIDTHS_W + GRID_W + INSET;
const HEIGHT: f32 = TITLE_H + INSET + GRID_H + INSET;
const TITLE_BG: Color = Color(0xFFEEEEEE);
const CLOSE: Color = Color(0xFF808080);
const CLOSE_PRESSED: Color = Color(0xFFCC2936);

pub(super) struct Palette {
    pub rect: Rect,
    /// Drag handle, the whole title row.
    pub title: Rect,
    pub close: Rect,
    /// 36 px circles of the width list.
    pub widths: Vec<(u8, Rect)>,
    pub colors: Vec<(u32, Rect)>,
    pub scale: f32,
}

impl Model {
    /// TopCenter above the pen button, or where the teacher dragged it; always
    /// inside the window.
    pub(super) fn palette_layout(&self, anchor: Rect, bottom: f32) -> Palette {
        let (window_w, window_h) = self.size;
        let dpi = self.metrics.radius / Metrics::BASE.radius;
        let margin = self.metrics.side_margin;
        let k = dpi
            .min((bottom - margin) / HEIGHT)
            .min((window_w - 2.0 * margin) / WIDTH)
            .max(0.1);
        let (w, h) = (WIDTH * k, HEIGHT * k);
        let (x, y) = match self.palette_pos {
            Some((x, y)) => (
                x.clamp(0.0, (window_w - w).max(0.0)),
                y.clamp(0.0, (window_h - h).max(0.0)),
            ),
            None => (
                (anchor.x + anchor.w / 2.0 - w / 2.0)
                    .clamp(margin, (window_w - w - margin).max(margin)),
                (bottom - h).max(0.0),
            ),
        };
        let rect = Rect::new(x, y, w, h);
        let body_y = y + (TITLE_H + INSET + 1.0) * k;
        let widths = PEN_WIDTHS
            .iter()
            .enumerate()
            .map(|(n, &width)| {
                let top = body_y + (n as f32 * CELL_H + (CELL_H - 36.0) / 2.0) * k;
                (
                    width,
                    Rect::new(x + (INSET + 1.0 + 4.0) * k, top, 36.0 * k, 36.0 * k),
                )
            })
            .collect();
        let grid_x = x + (INSET + WIDTHS_W + 1.0) * k;
        let colors = PEN_COLORS
            .iter()
            .enumerate()
            .map(|(n, &color)| {
                let (col, row) = ((n % 4) as f32, (n / 4) as f32);
                let cell = Rect::new(
                    grid_x + (col * CELL_W + 1.0) * k,
                    body_y + (row * CELL_H + 1.0) * k,
                    48.0 * k,
                    40.0 * k,
                );
                (color, cell)
            })
            .collect();
        Palette {
            rect,
            title: Rect::new(x, y, w, TITLE_H * k),
            close: Rect::new(x + w - CLOSE_W * k, y, CLOSE_W * k, TITLE_H * k),
            widths,
            colors,
            scale: k,
        }
    }

    pub(super) fn palette_hit(p: &Palette, x: f32, y: f32) -> Option<Hit> {
        if !p.rect.contains(x, y) {
            return None;
        }
        if p.close.contains(x, y) {
            return Some(Hit::PaletteClose);
        }
        if p.title.contains(x, y) {
            return Some(Hit::PaletteTitle);
        }
        if let Some((width, _)) = p.widths.iter().find(|(_, r)| r.contains(x, y)) {
            return Some(Hit::Popup(Command::PenWidth(*width)));
        }
        if let Some((color, _)) = p.colors.iter().find(|(_, r)| r.contains(x, y)) {
            return Some(Hit::Popup(Command::PenColor(*color)));
        }
        Some(Hit::Absorb)
    }

    pub(super) fn draw_palette(&self, c: &mut dyn Canvas, p: &Palette) {
        let k = p.scale;
        let r = p.rect;
        c.fill_round_rect(r.inflate(k), 5.0 * k, Color(0x1F000000));
        c.fill_round_rect(r, 4.0 * k, self.appearance.form_bg());
        // 标题栏只有上缘倒圆角，底部有一条细分隔线。
        let t = p.title;
        let title_bg = if self.appearance == Appearance::Dark {
            theme::FORM_HOVER
        } else {
            TITLE_BG
        };
        c.fill_round_rect(t, 4.0 * k, title_bg);
        c.fill_round_rect(
            Rect::new(t.x, t.y + t.h / 2.0, t.w, t.h / 2.0),
            0.0,
            title_bg,
        );
        c.fill_round_rect(
            Rect::new(t.x, t.bottom() - k, t.w, k),
            0.0,
            theme::FORM_BORDER,
        );
        c.text_in(
            "色板",
            Rect::new(t.x + 18.0 * k, t.y, 4.0 * 16.0 * k, t.h),
            16.0 * k,
            theme::LABEL,
            Align::Left,
        );
        let x_color =
            if self.pressed == Some(Hit::PaletteClose) && self.hover == Some(Hit::PaletteClose) {
                CLOSE_PRESSED
            } else {
                CLOSE
            };
        let (cx, cy, d) = (
            p.close.x + p.close.w / 2.0,
            p.close.y + p.close.h / 2.0,
            7.0 * k,
        );
        c.polyline(&[(cx - d, cy - d), (cx + d, cy + d)], x_color, 2.0 * k);
        c.polyline(&[(cx + d, cy - d), (cx - d, cy + d)], x_color, 2.0 * k);

        for &(width, wr) in &p.widths {
            let (cx, cy) = (wr.x + wr.w / 2.0, wr.y + wr.h / 2.0);
            if width == self.pen_width {
                let rr = wr.w / 2.0 - 0.5 * k;
                c.stroke_ellipse(cx, cy, rr, rr, theme::ACCENT, k);
            }
            let dot = width as f32 * k;
            let color = if self.appearance == Appearance::Dark {
                theme::CHECKED
            } else {
                Color(0xFF000000)
            };
            c.fill_ellipse(cx, cy, dot, dot, color);
        }
        for &(color, cr) in &p.colors {
            c.fill_round_rect(cr, 2.0 * k, Color(color));
            if color == 0xFFFFFFFF {
                c.stroke_round_rect(cr.inflate(-0.5 * k), 2.0 * k, theme::FORM_BORDER, k);
            }
            if color == self.pen_color {
                draw_selected_sign(c, cr.x + cr.w / 2.0, cr.y + cr.h / 2.0, k);
            }
        }
    }
}

/// Image.Camera.Selected: a 16 px accent disc in a white ring with a white tick.
fn draw_selected_sign(c: &mut dyn Canvas, cx: f32, cy: f32, k: f32) {
    c.fill_ellipse(cx, cy, 8.0 * k, 8.0 * k, Color(0xFFFFFFFF));
    c.fill_ellipse(cx, cy, 7.0 * k, 7.0 * k, theme::ACCENT);
    c.polyline(
        &[
            (cx - 3.5 * k, cy),
            (cx - 1.0 * k, cy + 2.5 * k),
            (cx + 3.5 * k, cy - 2.5 * k),
        ],
        Color(0xFFFFFFFF),
        1.5 * k,
    );
}
