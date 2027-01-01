//! 设置窗的外框、固定导航和控件外观。控件值、键盘和辅助功能仍由原生窗口处理。
use super::*;
use crate::canvas::{Align, Canvas, Color, Rect};
use crate::icons::Icon;
use crate::render_canvas::GdiCanvas;
use crate::theme::{self, ACCENT, CHECKED};
use std::cell::Cell;
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    IsWindowEnabled, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};

use super::super::window_style::*;

// 同一线程只有一个设置窗。绘制可由原生控件同步触发，不能再借用 WINDOW。
thread_local! {
    static APPEARANCE: Cell<Appearance> = const { Cell::new(Appearance::Light) };
}

pub(super) fn set_appearance(value: Appearance) -> bool {
    APPEARANCE.replace(value) != value
}

fn color(value: Color) -> Color {
    APPEARANCE.get().chrome_color(value)
}

fn paper() -> Color {
    APPEARANCE.get().form_bg()
}

pub(super) fn frame(w: &Window, dc: HDC) {
    let r = client_rect(w.hwnd);
    let mut c = GdiCanvas(dc);
    let px = |n| w.px(n) as f32;
    let (width, height) = (r.right as f32, r.bottom as f32);
    solid(dc, &r, rgb(paper()));
    solid(
        dc,
        &RECT {
            right: w.px(RAIL),
            ..r
        },
        rgb(color(theme::PANEL)),
    );
    let border = color(theme::FORM_BORDER);
    c.stroke_round_rect(Rect::new(0., 0., width, height), 0., border, 1.);
    let line = px(HEADER - 1);
    c.polyline(&[(px(RAIL), line), (width - 1., line)], border, 1.);
    let ink = color(theme::ICON);
    Icon::Settings.draw(
        &mut c,
        Rect::new(px(22), px(19), px(26), px(26)),
        ink,
        color(theme::PANEL),
        px(2),
    );
    c.text("设置", Rect::new(px(49), 0., px(56), px(HEADER)), px(18), ink);
    let area = w.scroll_area();
    if area.limit() > 0 {
        let (y, h) = area.thumb();
        let thumb = if w.thumb_drag.is_some() {
            ACCENT
        } else {
            color(theme::SIDEBAR_HINT)
        };
        c.fill_round_rect(
            Rect::new(width - px(15), px(HEADER) + y as f32, px(8), h as f32),
            px(2),
            thumb,
        );
    }
}

pub(super) fn navigation(w: &Window, item: &DRAWITEMSTRUCT, page: Page, name: &str) {
    smooth(item.hDC, item.rcItem, |dc| {
        draw_tab(w, item, page, name, dc)
    });
}

fn draw_tab(w: &Window, item: &DRAWITEMSTRUCT, page: Page, name: &str, dc: HDC) {
    let mut c = GdiCanvas(dc);
    let px = |n| w.px(n) as f32;
    let r = Rect::new(0., 0., item.rcItem.right as f32, item.rcItem.bottom as f32);
    let selected = page == w.page;
    let panel = color(theme::PANEL);
    let bg = if selected {
        ACCENT
    } else if item.itemState.0 & ODS_SELECTED.0 != 0 {
        APPEARANCE.get().pressed().over(panel)
    } else if hovered(item.hwndItem) {
        APPEARANCE.get().hover().over(panel)
    } else {
        panel
    };
    let fg = if selected { CHECKED } else { color(theme::ICON) };
    solid(dc, &item.rcItem, rgb(bg));
    let icon = match page {
        Page::Camera => Icon::Adjust,
        Page::Capture => Icon::Photo,
        Page::Display => Icon::Pen,
        Page::Prediction => Icon::Move,
        Page::Files => Icon::Save,
    };
    let side = (r.h - px(30)).clamp(px(18), px(32));
    let y = (r.h - side - px(24)) * 0.5;
    icon.draw(
        &mut c,
        Rect::new((r.w - side) * 0.5, y, side, side),
        fg,
        bg,
        px(2),
    );
    c.text(name, Rect::new(0., y + side, r.w, px(24)), px(16), fg);
    if item.itemState.0 & ODS_FOCUS.0 != 0 {
        c.stroke_round_rect(r.inflate(-px(3)), px(2), if selected { CHECKED } else { ACCENT }, 1.);
    }
}

pub(super) fn label(dc: HDC, hwnd: HWND) -> LRESULT {
    unsafe {
        let id = GetDlgCtrlID(hwnd);
        let hint = id == Id::Status as i32
            || id == Id::LearnStatus as i32
            || id == Id::CalibrationStatus as i32
            || id == Id::DeskStatus as i32
            || id == Id::Points as i32
            || (id == 0
                && client_rect(hwnd).bottom > 28 * crate::win_compat::window_dpi(hwnd) as i32 / 96);
        let fg = if hint { theme::NO_CAMERA_TEXT } else { theme::LABEL };
        SetTextColor(dc, rgb(color(fg)));
        SetBkColor(dc, rgb(paper()));
        SetDCBrushColor(dc, rgb(paper()));
        LRESULT(GetStockObject(DC_BRUSH).0 as isize)
    }
}

// 单独的子窗口负责裁剪，滚动时任何输入框都不会越过标题或侧栏。
pub(super) fn viewport(parent: HWND, instance: HINSTANCE) -> Result<HWND> {
    unsafe {
        let hwnd = CreateWindowExW(
            WS_EX_CONTROLPARENT,
            w!("STATIC"),
            w!(""),
            WS_CHILD | WS_CLIPCHILDREN,
            0,
            0,
            0,
            0,
            Some(parent),
            None,
            Some(instance),
            None,
        )?;
        SetWindowSubclass(hwnd, Some(body_proc), 1, 0).ok()?;
        Ok(hwnd)
    }
}

unsafe extern "system" fn body_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        match msg {
            WM_ERASEBKGND => LRESULT(1),
            WM_PRINTCLIENT if wp.0 != 0 => {
                let dc = HDC(wp.0 as *mut _);
                solid(dc, &client_rect(hwnd), rgb(paper()));
                with_window(|w| draw_fields(w, dc));
                LRESULT(0)
            }
            WM_PAINT => {
                paint(hwnd, |dc| {
                    solid(dc, &client_rect(hwnd), rgb(paper()));
                    with_window(|w| draw_fields(w, dc));
                });
                LRESULT(0)
            }
            WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
                label(HDC(wp.0 as *mut _), HWND(lp.0 as *mut _))
            }
            WM_COMMAND | WM_HSCROLL | WM_MOUSEWHEEL => {
                if let Ok(parent) = GetParent(hwnd) {
                    return SendMessageW(parent, msg, Some(wp), Some(lp));
                }
                LRESULT(0)
            }
            WM_NCHITTEST => LRESULT(HTCLIENT as isize),
            _ => DefSubclassProc(hwnd, msg, wp, lp),
        }
    }
}

fn draw_fields(w: &Window, dc: HDC) {
    let mut c = GdiCanvas(dc);
    let rules: &[i32] = match w.page {
        Page::Camera => &[236, 438, 778, 966],
        Page::Capture => &[200, 334],
        Page::Display => &[158, 334],
        Page::Files => &[292],
        Page::Prediction => &[],
    };
    for &y in rules {
        let y = (w.px(y - HEADER) - w.scroll) as f32;
        c.polyline(
            &[
                (w.px(CONTENT - RAIL) as f32, y),
                ((client_rect(w.body).right - w.px(4)) as f32, y),
            ],
            color(theme::FORM_SEPARATOR),
            1.,
        );
    }
    for widget in &w.controls {
        if widget.page != Some(w.page) || !matches!(widget.kind, Kind::Edit | Kind::Path) {
            continue;
        }
        unsafe {
            let mut r = RECT::default();
            if GetWindowRect(widget.hwnd, &mut r).is_err() {
                continue;
            }
            let mut p = POINT {
                x: r.left,
                y: r.top,
            };
            let _ = ScreenToClient(w.body, &mut p);
            let border = if GetFocus() == widget.hwnd {
                ACCENT
            } else {
                color(theme::FORM_BORDER)
            };
            c.stroke_round_rect(
                Rect::new(
                    (p.x - w.px(7)) as f32,
                    (p.y - w.px(9)) as f32,
                    (r.right - r.left + w.px(14)) as f32,
                    (r.bottom - r.top + w.px(16)) as f32,
                ),
                w.px(2) as f32,
                border,
                1.,
            );
        }
    }
}

fn hovered(hwnd: HWND) -> bool {
    unsafe {
        let mut p = POINT::default();
        GetCursorPos(&mut p).is_ok()
            && ScreenToClient(hwnd, &mut p).as_bool()
            && PtInRect(&client_rect(hwnd), p).as_bool()
    }
}

pub(super) fn skin(hwnd: HWND, kind: Kind) -> Result<()> {
    if kind == Kind::Label {
        return Ok(());
    }
    // 只传递控件种类的数值，子类过程不保存 Window 或控件数组的地址。
    unsafe { SetWindowSubclass(hwnd, Some(control_proc), 1, kind as usize).ok() }
}

unsafe extern "system" fn control_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _: usize,
    tag: usize,
) -> LRESULT {
    unsafe {
        let edit = tag == Kind::Edit as usize || tag == Kind::Path as usize;
        let custom = !edit && tag != Kind::Navigation as usize;
        match msg {
            // 隐藏的原生编辑框不会通过 WM_PRINT 输出文本。屏幕上的选区和光标仍由系统绘制。
            WM_PRINT | WM_PRINTCLIENT if edit && wp.0 != 0 => {
                let dc = HDC(wp.0 as *mut _);
                let rect = client_rect(hwnd);
                let s = crate::win_compat::window_dpi(hwnd) as f32 / 96.;
                solid(dc, &rect, rgb(paper()));
                GdiCanvas(dc).text_in(
                    &read_text(hwnd),
                    Rect::new(0., 0., rect.right as f32, rect.bottom as f32),
                    16. * s,
                    if IsWindowEnabled(hwnd).as_bool() {
                        color(theme::LABEL)
                    } else {
                        color(theme::SIDEBAR_HINT)
                    },
                    Align::Left,
                );
                return LRESULT(0);
            }
            // 已选中的半边不再切换。点击行标题、空格和辅助功能仍使用原生复选框。
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK if tag == Kind::CheckBox as usize => {
                let width = client_rect(hwnd).right;
                let dpi = crate::win_compat::window_dpi(hwnd);
                let checked = SendMessageW(hwnd, BM_GETCHECK, None, None).0 != 0;
                if segment_at(width, dpi, point(lp).0) == Some(checked) {
                    return LRESULT(0);
                }
            }
            // 收起的下拉框不应在滚动设置页时意外切换摄像头。
            WM_MOUSEWHEEL
                if tag == Kind::Combo as usize
                    && SendMessageW(hwnd, CB_GETDROPPEDSTATE, None, None).0 == 0 =>
            {
                if let Ok(body) = GetParent(hwnd) {
                    return SendMessageW(body, msg, Some(wp), Some(lp));
                }
            }
            WM_ERASEBKGND if custom => return LRESULT(1),
            WM_PAINT if custom => {
                paint(hwnd, |dc| draw_control(hwnd, tag, dc));
                return LRESULT(0);
            }
            WM_PRINTCLIENT if custom && wp.0 != 0 => {
                draw_control(hwnd, tag, HDC(wp.0 as *mut _));
                return LRESULT(0);
            }
            WM_MOUSEMOVE if !edit => {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    ..Default::default()
                };
                let _ = TrackMouseEvent(&mut track);
            }
            WM_SETFOCUS | WM_KILLFOCUS if edit => {
                if let Ok(body) = GetParent(hwnd) {
                    repaint(body);
                }
            }
            _ => {}
        }
        let result = DefSubclassProc(hwnd, msg, wp, lp);
        if !edit
            && matches!(
                msg,
                WM_MOUSEMOVE
                    | WM_MOUSELEAVE
                    | WM_LBUTTONDOWN
                    | WM_LBUTTONUP
                    | WM_SETFOCUS
                    | WM_KILLFOCUS
                    | WM_ENABLE
                    | WM_KEYDOWN
                    | WM_KEYUP
                    | BM_SETCHECK
                    | BM_SETSTATE
                    | CB_SETCURSEL
                    | CB_SHOWDROPDOWN
                    | TBM_SETPOS
                    | WM_CAPTURECHANGED
            )
        {
            repaint(hwnd);
        }
        result
    }
}

fn draw_control(hwnd: HWND, tag: usize, dc: HDC) {
    smooth(dc, client_rect(hwnd), |buffer| draw_face(hwnd, tag, buffer));
}

// 两个按钮的绘制与命中共用同一组物理像素边界。
fn segment_width(dpi: u32) -> i32 {
    78 * dpi as i32 / 96
}

fn segment_at(width: i32, dpi: u32, x: i32) -> Option<bool> {
    let unit = segment_width(dpi);
    (width - 2 * unit..width).contains(&x).then_some(x < width - unit)
}

struct Face {
    scale: f32,
    active: bool,
    hot: bool,
    down: bool,
}

impl Face {
    fn fill(&self) -> Color {
        if !self.active {
            color(theme::FORM_DISABLED)
        } else if self.down {
            color(theme::FORM_PRESSED)
        } else if self.hot {
            color(theme::FORM_HOVER)
        } else {
            paper()
        }
    }

    fn text(&self) -> Color {
        color(if self.active { theme::LABEL } else { theme::SIDEBAR_HINT })
    }

    fn button(&self, c: &mut GdiCanvas, r: Rect, label: &str, selected: bool) {
        let (bg, fg) = if selected && self.active {
            let overlay = if self.down {
                theme::PRESSED
            } else if self.hot {
                theme::HOVER
            } else {
                Color(0)
            };
            (overlay.over(ACCENT), CHECKED)
        } else if selected {
            (color(theme::FORM_BORDER), self.text())
        } else {
            (self.fill(), self.text())
        };
        let rect = r.inflate(-1.);
        c.fill_round_rect(rect, 2. * self.scale, bg);
        if !selected {
            c.stroke_round_rect(rect, 2. * self.scale, color(theme::FORM_BORDER), 1.);
        }
        c.text(label, r, 16. * self.scale, fg);
    }
}

fn draw_face(hwnd: HWND, tag: usize, dc: HDC) {
    let mut c = GdiCanvas(dc);
    let rect = client_rect(hwnd);
    let dpi = crate::win_compat::window_dpi(hwnd);
    let s = dpi as f32 / 96.;
    let r = Rect::new(0., 0., rect.right as f32, rect.bottom as f32);
    let mid = r.h * 0.5;
    let active = unsafe { IsWindowEnabled(hwnd).as_bool() };
    let hot = active && hovered(hwnd);
    let focused = unsafe { GetFocus() == hwnd };
    let down = hot && unsafe { GetCapture() == hwnd };
    let id = unsafe { GetDlgCtrlID(hwnd) };
    let face = Face { scale: s, active, hot, down };
    solid(dc, &rect, rgb(paper()));
    if id == Id::Close as i32 {
        let x = r.w * 0.5;
        let a = 7. * s;
        c.fill_round_rect(r, 2. * s, face.fill());
        for dy in [a, -a] {
            c.polyline(
                &[(x - a, mid - dy), (x + a, mid + dy)],
                if hot { ACCENT } else { color(theme::ICON) },
                1.8 * s,
            );
        }
    } else if tag == Kind::RowLabel as usize {
        let heading = id == Id::Heading as i32;
        let size = if heading { 20. } else { 16. };
        let fg = if heading { color(Color(0xFF2B2D33)) } else { face.text() };
        c.text_in(&read_text(hwnd), r, size * s, fg, Align::Left);
    } else if tag == Kind::Combo as usize {
        let field = r.inflate(-1.);
        c.fill_round_rect(field, 2. * s, face.fill());
        c.stroke_round_rect(field, 2. * s, color(theme::FORM_BORDER), 1.);
        let x = r.w - 20. * s;
        c.polyline(
            &[
                (x - 5. * s, mid - 2. * s),
                (x, mid + 3. * s),
                (x + 5. * s, mid - 2. * s),
            ],
            if hot { ACCENT } else { face.text() },
            1.8 * s,
        );
        c.text_in(
            &read_text(hwnd),
            Rect::new(12. * s, 0., r.w - 48. * s, r.h),
            16. * s,
            face.text(),
            Align::Left,
        );
    } else if tag == Kind::Slider as usize {
        // 跟随系统滑块的位置，保留键盘步进和拖动范围。
        let bounds = |message| {
            let mut rc = RECT::default();
            unsafe {
                SendMessageW(hwnd, message, None, Some(LPARAM((&raw mut rc) as isize)));
            }
            rc
        };
        let thumb = bounds(TBM_GETTHUMBRECT);
        let track = bounds(TBM_GETCHANNELRECT);
        let x = (thumb.left + thumb.right) as f32 / 2.;
        let left = track.left as f32;
        let accent = if active { ACCENT } else { color(theme::SIDEBAR_HINT) };
        c.fill_round_rect(
            Rect::new(left, mid - 2. * s, (track.right - track.left) as f32, 4. * s),
            2. * s,
            color(theme::FORM_BORDER),
        );
        if x > left {
            c.fill_round_rect(
                Rect::new(left, mid - 2. * s, x - left, 4. * s),
                2. * s,
                accent,
            );
        }
        let radius = if hot { 10. * s } else { 9. * s };
        c.fill_ellipse(x, mid, radius, radius, accent);
        c.fill_ellipse(x, mid, 5. * s, 5. * s, paper());
    } else if tag == Kind::CheckBox as usize {
        let checked = unsafe { SendMessageW(hwnd, BM_GETCHECK, None, None).0 != 0 };
        let unit = segment_width(dpi) as f32;
        let start = r.w - 2. * unit;
        c.text_in(
            &read_text(hwnd),
            Rect::new(0., 0., start - 8. * s, r.h),
            16. * s,
            face.text(),
            Align::Left,
        );
        for (x, label, selected) in [(start, "启用", checked), (start + unit, "不启用", !checked)] {
            face.button(&mut c, Rect::new(x, 0., unit, r.h), label, selected);
        }
    } else {
        let selected = if tag == Kind::Radio as usize {
            unsafe { SendMessageW(hwnd, BM_GETCHECK, None, None).0 != 0 }
        } else {
            [Id::Apply, Id::ApplyPrediction, Id::ApplyPressure]
                .iter()
                .any(|v| id == *v as i32)
        };
        face.button(&mut c, r, &read_text(hwnd), selected);
    }
    if focused {
        c.stroke_round_rect(r.inflate(-1.), 2. * s, ACCENT, 2.);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_edges_follow_dpi_and_leave_the_label_clickable() {
        for dpi in [96, 120, 144, 192] {
            let width = 416 * dpi as i32 / 96;
            let unit = segment_width(dpi);
            assert_eq!(segment_at(width, dpi, width - 2 * unit - 1), None);
            assert_eq!(segment_at(width, dpi, width - 2 * unit), Some(true));
            assert_eq!(segment_at(width, dpi, width - unit - 1), Some(true));
            assert_eq!(segment_at(width, dpi, width - unit), Some(false));
            assert_eq!(segment_at(width, dpi, width), None);
        }
    }
}
