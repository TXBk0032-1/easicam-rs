//! Colours and metrics of the presenter UI.
//!
//! Values follow the 4419 WPF toolbar resources (grey floating panels,
//! icon above a small label, blue background for the checked mode) so
//! teachers find things where they expect them. Metrics are at 96 DPI and scaled by
//! [`Metrics::scaled`].

use crate::canvas::Color;

pub const PANEL: Color = Color(0xFFD0D0D0);
pub const PANEL_BORDER: Color = Color(0x14000000);
pub const HOVER: Color = Color(0x0D000000);
pub const PRESSED: Color = Color(0x14000000);
pub const SEPARATOR: Color = Color(0x19000000);
pub const ICON: Color = Color(0xFF666666);
pub const LABEL: Color = Color(0xFF666666);
pub const DISABLED: Color = Color(0x4C2B2D33);
pub const ACCENT: Color = Color(0xFF0096E0);
pub const ACCENT_BG: Color = ACCENT;
/// Swipe-to-clear progress behind the eraser popup's content.
pub const CLEAR_PROGRESS: Color = Color(0x660096E0);
pub const CHECKED: Color = Color(0xFFFFFFFF);
pub const BADGE: Color = Color(0xFFD96547);
/// ToolBar.LightOnBrush: the lamp glyph while the lamp is on.
pub const LIGHT_ON: Color = Color(0x99FF9400);
/// Behind the video and the placeholder: 4419 MainWindow Background.
pub const VIDEO_BG: Color = Color(0xFF333333);
/// NoCameraPromote: Image.NoCamera glyph and the StackPanel's text.
pub const NO_CAMERA_GLYPH: Color = Color(0xFF646464);
pub const NO_CAMERA_TEXT: Color = Color(0xFF797979);
/// ImageMenu / SystemSettingMenu surfaces (Style.Camera.SimpleButton brushes).
pub const FORM_BG: Color = Color(0xFFFFFFFF);
pub const FORM_BORDER: Color = Color(0xFFDDDDDD);
pub const FORM_HOVER: Color = Color(0xFFF4F4F4);
pub const FORM_PRESSED: Color = Color(0xFFE4E4E4);
pub const FORM_DISABLED: Color = Color(0xFFF2F2F2);
pub const FORM_SEPARATOR: Color = Color(0xFFEEEEEE);
/// SlideManagerView MaskLayerBorder over the selected or flashing thumbnail.
pub const THUMB_MASK: Color = Color(0x88000000);
/// Image.CameraBackTipsIcon: white at 60 %.
pub const BACK_TO_LIVE_ICON: Color = Color(0x99FFFFFF);
pub const PLACEHOLDER_TEXT: Color = Color(0xFFA0A0A0);
pub const TOAST_BG: Color = Color(0xCC000000);
pub const TOAST_TEXT: Color = Color(0xFFFFFFFF);
pub const SIDEBAR_TAB: Color = Color(0xFF707070);
pub const SIDEBAR_SELECTED: Color = Color(0xFF29A8F6);
pub const SIDEBAR_HINT: Color = Color(0xFF999999);

/// Original SlidePanel / SlideManagerView adaptive values, in physical pixels.
pub struct SidebarMetrics {
    pub width: f32,
    pub tab_h: f32,
    pub bottom_h: f32,
    pub import_w: f32,
    pub import_h: f32,
    pub margin: f32,
    pub font: f32,
    pub thumb_w: f32,
    pub thumb_h: f32,
    pub index_w: f32,
    pub gap: f32,
    pub scale: f32,
}

impl SidebarMetrics {
    pub fn for_window(width: f32, scale: f32) -> Self {
        let values = match width / scale {
            w if w >= 3000.0 => (
                555.0, 64.0, 115.0, 478.0, 76.0, 86.0, 24.0, 428.8, 240.0, 72.0, 19.0,
            ),
            w if w >= 1500.0 => (
                347.0, 40.0, 72.0, 299.0, 48.0, 54.0, 16.0, 268.0, 150.0, 45.0, 12.0,
            ),
            w if w >= 1100.0 => (
                298.0, 34.0, 60.0, 262.0, 36.0, 41.0, 14.0, 236.0, 130.0, 39.0, 6.0,
            ),
            _ => (
                230.0, 28.0, 60.0, 209.0, 36.0, 32.0, 11.0, 188.0, 104.0, 31.0, 4.0,
            ),
        };
        Self {
            width: values.0 * scale,
            tab_h: values.1 * scale,
            bottom_h: values.2 * scale,
            import_w: values.3 * scale,
            import_h: values.4 * scale,
            margin: values.5 * scale,
            font: values.6 * scale,
            thumb_w: values.7 * scale,
            thumb_h: values.8 * scale,
            index_w: values.9 * scale,
            gap: values.10 * scale,
            scale,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Metrics {
    pub item_w: f32,
    pub item_h: f32,
    pub icon: f32,
    pub label_size: f32,
    pub label_h: f32,
    pub stroke: f32,
    pub radius: f32,
    pub panel_pad: f32,
    pub panel_gap: f32,
    /// Gap between the toolbar panels and the window bottom.
    pub bottom_margin: f32,
    pub side_margin: f32,
    pub separator_h: f32,
    pub separator_gap: f32,
    pub placeholder_size: f32,
    pub tab_h: f32,
    pub popup_item_h: f32,
    pub popup_w: f32,
}

impl Metrics {
    pub const BASE: Metrics = Metrics {
        item_w: 72.0,
        item_h: 60.0,
        icon: 32.0,
        label_size: 12.0,
        label_h: 22.0,
        stroke: 1.7,
        radius: 4.0,
        panel_pad: 4.0,
        panel_gap: 8.0,
        bottom_margin: 6.0,
        side_margin: 6.0,
        separator_h: 38.0,
        separator_gap: 6.0,
        placeholder_size: 18.0,
        tab_h: 36.0,
        popup_item_h: 44.0,
        popup_w: 160.0,
    };

    /// Metrics for `dpi` (96 = 100 %).
    pub fn scaled(dpi: u32) -> Metrics {
        let s = dpi.max(96) as f32 / 96.0;
        let b = Self::BASE;
        Metrics {
            item_w: b.item_w * s,
            item_h: b.item_h * s,
            icon: b.icon * s,
            label_size: b.label_size * s,
            label_h: b.label_h * s,
            stroke: b.stroke * s,
            radius: b.radius * s,
            panel_pad: b.panel_pad * s,
            panel_gap: b.panel_gap * s,
            bottom_margin: b.bottom_margin * s,
            side_margin: b.side_margin * s,
            separator_h: b.separator_h * s,
            separator_gap: b.separator_gap * s,
            placeholder_size: b.placeholder_size * s,
            tab_h: b.tab_h * s,
            popup_item_h: b.popup_item_h * s,
            popup_w: b.popup_w * s,
        }
    }

    /// Match the original AdaptiveValues widths, measured in WPF device-independent pixels.
    pub fn for_window(dpi: u32, width: u32) -> Metrics {
        let s = dpi.max(96) as f32 / 96.0;
        let mut m = Self::scaled(dpi);
        let (w, h, icon, label_h, label_size) = match width as f32 / s {
            w if w >= 3000.0 => (108.0, 90.0, 48.0, 33.0, 24.0),
            w if w >= 1500.0 => (72.0, 60.0, 32.0, 22.0, 12.0),
            w if w >= 1100.0 => (56.0, 48.0, 24.0, 18.0, 12.0),
            _ => (52.0, 48.0, 24.0, 18.0, 11.0),
        };
        m.item_w = w * s;
        m.item_h = h * s;
        m.icon = icon * s;
        m.label_h = label_h * s;
        m.label_size = label_size * s;
        // 4K 档的图标和文字需要更宽的弹层。
        m.popup_w *= (icon / Self::BASE.icon).max(1.0);
        m
    }
}
