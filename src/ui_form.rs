//! 画面调节、图像设置和应用设置的表单，支持分段按钮、步进按钮及下拉框。

use super::*;
use crate::canvas::Align;

/// Drop-down lists of the settings form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComboId {
    Camera,
    Resolution,
    Retention,
}

/// Glyphs drawn inside form buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Glyph {
    RotateLeft,
    RotateRight,
    Minus,
    Plus,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Content {
    Text(String),
    Glyph(Glyph),
}

pub(super) struct Control {
    pub rect: Rect,
    pub hit: Hit,
    pub content: Content,
    pub checked: bool,
    pub enabled: bool,
    /// Drop-down box: text on the left and a chevron.
    pub combo: bool,
}

/// A drop-down row: its rect, command, text and whether it is the current value.
pub(super) type Entry = (Rect, Command, String, bool);

pub(super) struct Dropdown {
    pub rect: Rect,
    pub entries: Vec<Entry>,
    pub offset: usize,
    pub max_offset: usize,
}

pub(super) struct Form {
    pub rect: Rect,
    pub title: Option<(Rect, &'static str)>,
    pub separator: Option<Rect>,
    pub labels: Vec<(Rect, &'static str, bool)>,
    pub controls: Vec<Control>,
    pub dropdown: Option<Dropdown>,
    pub scale: f32,
}

/// One control of a row before layout, in DIPs.
struct Spec {
    w: f32,
    /// Space before this control: 0 inside a segmented group, 4 between groups.
    gap: f32,
    hit: Hit,
    content: Content,
    checked: bool,
    combo: bool,
}

struct Row {
    label: &'static str,
    enabled: bool,
    controls: Vec<Spec>,
}

fn button(w: f32, gap: f32, cmd: Command, content: Content, checked: bool) -> Spec {
    Spec {
        w,
        gap,
        hit: Hit::Popup(cmd),
        content,
        checked,
        combo: false,
    }
}

fn text(s: &str) -> Content {
    Content::Text(s.to_string())
}

fn combo(id: ComboId, value: String) -> Spec {
    Spec {
        w: 144.0,
        gap: 0.0,
        hit: Hit::Combo(id),
        content: Content::Text(value),
        checked: false,
        combo: true,
    }
}

/// Two radio buttons (72 wide each) for an on/off style choice.
fn pair(a: (&str, Command, bool), b: (&str, Command, bool)) -> Vec<Spec> {
    vec![
        button(72.0, 0.0, a.1, text(a.0), a.2),
        button(72.0, 0.0, b.1, text(b.0), b.2),
    ]
}

fn resolution_text((w, h): (u32, u32)) -> String {
    format!("{w} × {h}")
}

fn retention_text(enabled: bool, days: u16) -> String {
    if enabled {
        format!("保留 {days} 天")
    } else {
        "不自动清理".into()
    }
}

const FORM_WIDTH: f32 = 276.0;
const ROW_H: f32 = 32.0;
const LABEL_FONT: f32 = 16.0;
const CONTROL_FONT: f32 = 12.0;
const LABEL_GAP: f32 = 20.0;
const ENTRY_H: f32 = 32.0;

impl Model {
    pub(super) fn form_open(&self) -> bool {
        matches!(
            self.popup,
            Some(Popup::Adjust | Popup::Settings | Popup::AppSettings)
        )
    }

    fn adjust_rows(&self) -> Vec<Row> {
        use Command as C;
        let live = self.is_live && !self.compare;
        let mut rows = vec![
            Row {
                label: "旋转",
                enabled: true,
                controls: vec![
                    button(
                        70.0,
                        0.0,
                        C::RotateLeft,
                        Content::Glyph(Glyph::RotateLeft),
                        false,
                    ),
                    button(
                        70.0,
                        4.0,
                        C::RotateRight,
                        Content::Glyph(Glyph::RotateRight),
                        false,
                    ),
                ],
            },
            Row {
                label: "缩放",
                enabled: true,
                controls: vec![
                    button(70.0, 0.0, C::Fit, text("自适应"), false),
                    button(35.0, 4.0, C::ZoomOut, Content::Glyph(Glyph::Minus), false),
                    button(35.0, 0.0, C::ZoomIn, Content::Glyph(Glyph::Plus), false),
                ],
            },
            Row {
                label: "亮度",
                enabled: live,
                controls: vec![
                    button(
                        70.0,
                        0.0,
                        C::AutoBrightness,
                        text("自动"),
                        self.auto_brightness,
                    ),
                    button(
                        35.0,
                        4.0,
                        C::BrightnessDown,
                        Content::Glyph(Glyph::Minus),
                        false,
                    ),
                    button(
                        35.0,
                        0.0,
                        C::BrightnessUp,
                        Content::Glyph(Glyph::Plus),
                        false,
                    ),
                ],
            },
        ];
        // CameraToCameraModeVisibilityConverter: only presenters have the modes.
        if self.camera_is_seewo {
            rows.push(Row {
                label: "情景模式",
                enabled: live,
                controls: vec![
                    button(
                        48.0,
                        0.0,
                        C::ImageMode,
                        text("图像"),
                        self.picture == PictureKind::Image,
                    ),
                    button(
                        48.0,
                        0.0,
                        C::TextMode,
                        text("文本"),
                        self.picture == PictureKind::Text,
                    ),
                    button(
                        48.0,
                        0.0,
                        C::DynamicMode,
                        text("动态"),
                        self.picture == PictureKind::Dynamic,
                    ),
                ],
            });
        }
        rows.push(Row {
            label: "画面锁定",
            enabled: live,
            controls: pair(
                ("启用", C::SetFreeze(true), self.frozen),
                ("不启用", C::SetFreeze(false), !self.frozen),
            ),
        });
        rows.push(Row {
            label: "画面镜像",
            enabled: true,
            controls: pair(
                ("启用", C::SetMirror(true), self.mirrored),
                ("不启用", C::SetMirror(false), !self.mirrored),
            ),
        });
        rows
    }

    fn image_settings_rows(&self) -> Vec<Row> {
        use Command as C;
        let camera = self
            .current_camera
            .and_then(|id| self.cameras.iter().find(|(i, _)| *i == id))
            .map(|(_, name)| name.clone())
            .unwrap_or_else(|| "未检测到设备".into());
        let resolution = self
            .current_resolution
            .map(resolution_text)
            .unwrap_or_else(|| "未检测到设备".into());
        let open = self.current_camera.is_some() && self.is_live;
        vec![
            Row {
                label: "信号源",
                enabled: !self.cameras.is_empty(),
                controls: vec![combo(ComboId::Camera, camera)],
            },
            Row {
                label: "对焦",
                enabled: open,
                controls: pair(
                    ("锁定", C::FocusLock, !self.focus_auto),
                    ("自动", C::FocusAuto, self.focus_auto),
                ),
            },
            Row {
                label: "帧率",
                enabled: open,
                controls: pair(
                    (
                        "低",
                        C::SetHighFrameRate(false),
                        !self.prefer_high_frame_rate,
                    ),
                    ("高", C::SetHighFrameRate(true), self.prefer_high_frame_rate),
                ),
            },
            Row {
                label: "分辨率",
                enabled: open && !self.resolutions.is_empty(),
                controls: vec![combo(ComboId::Resolution, resolution)],
            },
        ]
    }

    fn app_settings_rows(&self) -> Vec<Row> {
        use Command as C;
        vec![
            Row {
                label: "数据目录",
                enabled: true,
                controls: vec![button(144.0, 0.0, C::OpenDataFolder, text("打开"), false)],
            },
            Row {
                label: "主题",
                enabled: true,
                controls: pair(
                    (
                        "浅色",
                        C::SetAppearance(Appearance::Light),
                        self.appearance == Appearance::Light,
                    ),
                    (
                        "深色",
                        C::SetAppearance(Appearance::Dark),
                        self.appearance == Appearance::Dark,
                    ),
                ),
            },
            Row {
                label: "照片位置",
                enabled: true,
                controls: vec![
                    button(70.0, 0.0, C::OpenPhotoFolder, text("打开"), false),
                    button(70.0, 4.0, C::ChangePhotoFolder, text("更改"), false),
                ],
            },
            Row {
                label: "自动清理",
                enabled: true,
                controls: vec![combo(
                    ComboId::Retention,
                    retention_text(self.retention_enabled, self.retention_days),
                )],
            },
        ]
    }

    fn combo_entries(&self, id: ComboId) -> Vec<(Command, String, bool)> {
        match id {
            ComboId::Camera => self
                .cameras
                .iter()
                .map(|(id, name)| {
                    (
                        Command::SelectCamera(*id),
                        name.clone(),
                        self.current_camera == Some(*id),
                    )
                })
                .collect(),
            ComboId::Resolution => self
                .resolutions
                .iter()
                .map(|&size| {
                    (
                        Command::SetResolution(size.0, size.1),
                        resolution_text(size),
                        self.current_resolution == Some(size),
                    )
                })
                .collect(),
            ComboId::Retention => {
                let mut entries = vec![(
                    Command::RetentionOff,
                    retention_text(false, 0),
                    !self.retention_enabled,
                )];
                entries.extend([30, 90, 180, 365].map(|days| {
                    (
                        Command::SetRetention(days),
                        retention_text(true, days),
                        self.retention_enabled && self.retention_days == days,
                    )
                }));
                entries
            }
        }
    }

    /// 将表单放在入口按钮上方。
    pub(super) fn form_layout(&self, popup: Popup, anchor: Rect, bottom: f32) -> Form {
        let (window_w, _) = self.size;
        let dpi = self.metrics.radius / Metrics::BASE.radius;
        let (rows, title) = match popup {
            Popup::Settings => (self.image_settings_rows(), Some("图像设置")),
            Popup::AppSettings => (self.app_settings_rows(), Some("应用设置")),
            _ => (self.adjust_rows(), None),
        };
        // 设置表单预留标题与分隔线，画面调节直接显示控件。
        let (row_gap, top_pad, header) = if title.is_some() {
            (20.0, 10.0, 42.0)
        } else {
            (22.0, 9.0, 0.0)
        };
        let units_h = header + 2.0 * top_pad + rows.len() as f32 * (ROW_H + row_gap);
        // ThisControl grows on UHD windows; its Viewbox also shrinks the whole form
        // uniformly when the window has no room for it.
        let margin = self.metrics.side_margin;
        let k = (dpi * if window_w / dpi >= 3000.0 { 1.25 } else { 1.0 })
            .min((bottom - margin) / units_h)
            .min((window_w - 2.0 * margin) / FORM_WIDTH)
            .max(0.1);
        let w = FORM_WIDTH * k;
        let h = units_h * k;
        // A window narrower than the form and its margins keeps the left one.
        let x = (anchor.x + anchor.w / 2.0 - w / 2.0).clamp(
            self.metrics.side_margin,
            (window_w - w - self.metrics.side_margin).max(self.metrics.side_margin),
        );
        let rect = Rect::new(x, (bottom - h).max(0.0), w, h);

        let label_w = |label: &str| label.chars().count() as f32 * LABEL_FONT;
        let row_w = |row: &Row| {
            label_w(row.label) + LABEL_GAP + row.controls.iter().map(|c| c.w + c.gap).sum::<f32>()
        };
        let grid_w = rows.iter().map(row_w).fold(0.0, f32::max) * k;
        let grid_right = rect.x + (w + grid_w) / 2.0;

        let mut form = Form {
            rect,
            title: title.map(|label| {
                (
                    Rect::new(
                        rect.x + 18.0 * k,
                        rect.y,
                        label.chars().count() as f32 * LABEL_FONT * k,
                        header * k,
                    ),
                    label,
                )
            }),
            separator: title.map(|_| Rect::new(rect.x, rect.y + header * k, w, 0.0)),
            labels: Vec::new(),
            controls: Vec::new(),
            dropdown: None,
            scale: k,
        };
        let mut y = rect.y + (header + top_pad + row_gap / 2.0) * k;
        for row in rows {
            let controls_w: f32 = row.controls.iter().map(|c| c.w + c.gap).sum::<f32>() * k;
            let mut cx = grid_right - controls_w;
            let lw = label_w(row.label) * k;
            form.labels.push((
                Rect::new(cx - LABEL_GAP * k - lw, y, lw, ROW_H * k),
                row.label,
                row.enabled,
            ));
            for spec in row.controls {
                cx += spec.gap * k;
                let r = Rect::new(cx, y, spec.w * k, ROW_H * k);
                cx += spec.w * k;
                if let (Hit::Combo(id), true) = (spec.hit, row.enabled)
                    && self.combo_open == Some(id)
                {
                    form.dropdown = self.dropdown_layout(id, r, k);
                }
                form.controls.push(Control {
                    rect: r,
                    hit: spec.hit,
                    content: spec.content,
                    checked: spec.checked,
                    enabled: row.enabled,
                    combo: spec.combo,
                });
            }
            y += (ROW_H + row_gap) * k;
        }
        form
    }

    fn dropdown_layout(&self, id: ComboId, control: Rect, scale: f32) -> Option<Dropdown> {
        let entries = self.combo_entries(id);
        let row_h = ENTRY_H * scale;
        let bottom = self.size.1 - scale;
        let above = control.y - 2.0 * scale;
        let below = control.bottom() + 2.0 * scale;
        let capacity = |height: f32| (height / row_h) as usize;
        let rows_above = capacity(above - scale);
        let rows_below = capacity(bottom - below);

        // 优先向下展开，放不下时选择能容纳更多完整选项的一侧。
        let open_below = rows_below >= entries.len() || rows_below >= rows_above;
        let available = if open_below { rows_below } else { rows_above };
        let visible = available.max(1).min(entries.len());
        if visible == 0 || bottom <= scale {
            return None;
        }
        let height = (visible as f32 * row_h).min(bottom - scale);
        let top = if open_below { below } else { above - height };
        let top = top.clamp(scale, (bottom - height).max(scale));
        let rect = Rect::new(control.x, top, control.w, height);
        let max_offset = entries.len() - visible;
        let offset = self.combo_offset.min(max_offset);
        let entries = entries
            .into_iter()
            .skip(offset)
            .take(visible)
            .enumerate()
            .map(|(n, (cmd, label, selected))| {
                let row = Rect::new(rect.x, rect.y + n as f32 * row_h, rect.w, row_h.min(height));
                (row, cmd, label, selected)
            })
            .collect();
        Some(Dropdown {
            rect,
            entries,
            offset,
            max_offset,
        })
    }

    pub(super) fn open_dropdown(&self) -> Option<Dropdown> {
        self.combo_open?;
        if self.scan.is_some() || self.scan_dialog || self.info_dialog.is_some() {
            return None;
        }
        self.layout().form?.dropdown
    }

    /// 下拉框打开时截获其范围内的滚轮，达到首尾时也不会传给底图。
    pub fn scroll_form_at(&mut self, x: f32, y: f32, delta: i32) -> bool {
        let Some(list) = self.open_dropdown().filter(|list| list.rect.contains(x, y)) else {
            return false;
        };
        let step = -(delta.signum() as isize);
        if self.scroll_dropdown_rows(&list, step) {
            self.pointer_move(x, y);
        }
        true
    }

    pub(super) fn scroll_dropdown_rows(&mut self, list: &Dropdown, step: isize) -> bool {
        let next = list.offset.saturating_add_signed(step).min(list.max_offset);
        self.combo_offset = next;
        next != list.offset
    }

    pub(super) fn form_hit(form: &Form, x: f32, y: f32) -> Option<Hit> {
        if let Some(list) = &form.dropdown
            && list.rect.contains(x, y)
        {
            if let Some((_, cmd, ..)) = list.entries.iter().find(|e| e.0.contains(x, y)) {
                return Some(Hit::Popup(*cmd));
            }
            return Some(Hit::Absorb);
        }
        if let Some(control) = form.controls.iter().find(|c| c.rect.contains(x, y)) {
            // A checked radio button ignores clicks (IsHitTestVisible = !IsChecked),
            // except camera settings: the device may not be in the state shown, and
            // sending the command again puts it there.
            let resend = matches!(
                control.hit,
                Hit::Popup(
                    Command::AutoBrightness
                        | Command::ImageMode
                        | Command::TextMode
                        | Command::DynamicMode
                        | Command::FocusAuto
                        | Command::FocusLock
                )
            );
            return Some(
                if control.enabled && (resend || !(control.checked && !control.combo)) {
                    control.hit
                } else {
                    Hit::Absorb
                },
            );
        }
        form.rect.contains(x, y).then_some(Hit::Absorb)
    }

    pub(super) fn draw_form(&self, c: &mut dyn Canvas, form: &Form) {
        let k = form.scale;
        let r = form.rect;
        c.fill_round_rect(r.inflate(k), 6.0 * k, Color(0x1F000000));
        c.fill_round_rect(r, 5.0 * k, self.appearance.form_bg());
        if let Some((r, title)) = form.title {
            c.text_in(title, r, LABEL_FONT * k, theme::LABEL, Align::Left);
        }
        if let Some(s) = form.separator {
            c.polyline(&[(s.x, s.y), (s.right(), s.y)], theme::FORM_SEPARATOR, k);
        }
        for &(lr, label, enabled) in &form.labels {
            let color = if enabled {
                theme::LABEL
            } else {
                faded(theme::LABEL)
            };
            c.text_in(label, lr, LABEL_FONT * k, color, Align::Right);
        }
        for control in &form.controls {
            self.draw_control(c, control, k);
        }
        if let Some(list) = &form.dropdown {
            c.fill_round_rect(list.rect.inflate(k), 3.0 * k, theme::FORM_BORDER);
            c.fill_round_rect(list.rect, 2.0 * k, self.appearance.form_bg());
            for (er, cmd, label, selected) in &list.entries {
                if self.hover == Some(Hit::Popup(*cmd)) {
                    c.fill_round_rect(*er, 0.0, theme::FORM_HOVER);
                }
                let color = if *selected {
                    theme::ACCENT
                } else {
                    theme::LABEL
                };
                let tr = Rect::new(er.x + 10.0 * k, er.y, er.w - 20.0 * k, er.h);
                c.text_in(label, tr, CONTROL_FONT * k, color, Align::Left);
            }
            if list.max_offset > 0 {
                let visible = list.entries.len();
                let fraction = visible as f32 / (visible + list.max_offset) as f32;
                let height = (list.rect.h * fraction).max(8.0 * k).min(list.rect.h);
                let y = list.rect.y
                    + (list.rect.h - height) * list.offset as f32 / list.max_offset as f32;
                let thumb = Rect::new(list.rect.right() - 5.0 * k, y, 3.0 * k, height);
                c.fill_round_rect(thumb, 1.5 * k, theme::SIDEBAR_HINT);
            }
        }
    }

    fn draw_control(&self, c: &mut dyn Canvas, control: &Control, k: f32) {
        let r = control.rect;
        let (bg, border, fg) = if control.checked && !control.combo {
            (theme::ACCENT, theme::ACCENT, theme::CHECKED)
        } else if !control.enabled {
            (
                theme::FORM_DISABLED,
                theme::FORM_BORDER,
                faded(theme::LABEL),
            )
        } else if self.pressed == Some(control.hit) {
            (theme::FORM_PRESSED, theme::FORM_BORDER, theme::LABEL)
        } else if self.hover == Some(control.hit) {
            (theme::FORM_HOVER, theme::FORM_BORDER, theme::LABEL)
        } else {
            (self.appearance.form_bg(), theme::FORM_BORDER, theme::LABEL)
        };
        c.fill_round_rect(r, 2.0 * k, border);
        c.fill_round_rect(r.inflate(-k), 1.5 * k, bg);
        match &control.content {
            Content::Text(s) if control.combo => {
                let tr = Rect::new(r.x + 8.0 * k, r.y, r.w - 32.0 * k, r.h);
                c.text_in(s, tr, CONTROL_FONT * k, fg, Align::Left);
                let size = 16.0 * k;
                Icon::ChevronDown.draw(
                    c,
                    Rect::new(
                        r.right() - 8.0 * k - size,
                        r.y + (r.h - size) / 2.0,
                        size,
                        size,
                    ),
                    fg,
                    bg,
                    k,
                );
            }
            Content::Text(s) => c.text(s, r, CONTROL_FONT * k, fg),
            Content::Glyph(g) => draw_glyph(c, *g, r, fg, k),
        }
    }
}

fn faded(c: Color) -> Color {
    Color(((c.a() as u32) / 2) << 24 | (c.0 & 0xFF_FFFF))
}

/// Image.Adjust.*: the original rotate arrows, and minus and plus drawn as
/// strokes.
fn draw_glyph(c: &mut dyn Canvas, glyph: Glyph, r: Rect, color: Color, k: f32) {
    let (cx, cy) = (r.x + r.w / 2.0, r.y + r.h / 2.0);
    let stroke = 1.6 * k;
    match glyph {
        Glyph::Minus | Glyph::Plus => {
            let half = 6.0 * k;
            c.polyline(&[(cx - half, cy), (cx + half, cy)], color, stroke);
            if glyph == Glyph::Plus {
                c.polyline(&[(cx, cy - half), (cx, cy + half)], color, stroke);
            }
        }
        Glyph::RotateLeft | Glyph::RotateRight => {
            // The original's icons, 20 DIP square.
            let icon = if glyph == Glyph::RotateLeft {
                Icon::RotateLeft
            } else {
                Icon::RotateRight
            };
            let side = 20.0 * k;
            let square = Rect {
                x: cx - side / 2.0,
                y: cy - side / 2.0,
                w: side,
                h: side,
            };
            icon.draw(c, square, color, color, stroke);
        }
    }
}
