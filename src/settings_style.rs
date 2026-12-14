//! 设置窗的外框、固定导航和控件外观。控件值、键盘和辅助功能仍由原生窗口处理。
use super::*;
use crate::canvas::{Align, Canvas, Color, Rect};
use crate::icons::Icon;
use crate::render_canvas::GdiCanvas;
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    IsWindowEnabled, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};

pub(super) const RAIL: i32 = 168;
pub(super) const HEADER: i32 = 64;
const WHITE: Color = Color(0xFFFFFFFF);
const PANE: Color = Color(0xFFF2F6FC);
const INK: Color = Color(0xFF172C48);
const DIM: Color = Color(0xFF526680);
const BLUE: Color = Color(0xFF126BD6);
const PALE: Color = Color(0xFFEAF3FF);
const BORDER: Color = Color(0xFFCBDAEA);
const MUTED: Color = Color(0xFF8393A9);

fn rgb(c: Color) -> COLORREF {
    COLORREF(u32::from(c.r()) | (u32::from(c.g()) << 8) | (u32::from(c.b()) << 16))
}

pub(super) struct Scroll {
    pub view: i32,
    pub offset: i32,
    content: i32,
    min_thumb: i32,
}

impl Scroll {
    pub fn new(view: i32, content: i32, offset: i32, min_thumb: i32) -> Self {
        let view = view.max(1);
        let content = content.max(view);
        Self {
            view,
            content,
            offset: offset.clamp(0, content - view),
            min_thumb,
        }
    }

    pub fn limit(&self) -> i32 {
        self.content - self.view
    }

    pub fn thumb(&self) -> (i32, i32) {
        if self.limit() == 0 {
            return (0, self.view);
        }
        let size = ((self.view as i64 * self.view as i64 / self.content as i64) as i32)
            .max(self.min_thumb)
            .min(self.view);
        let top = self.offset as i64 * (self.view - size) as i64 / self.limit() as i64;
        (top as i32, size)
    }

    pub fn offset_at(&self, top: i32) -> i32 {
        let travel = (self.view - self.thumb().1).max(1);
        (top.clamp(0, travel) as i64 * self.limit() as i64 / travel as i64) as i32
    }
}

pub(super) fn point(lp: LPARAM) -> (i32, i32) {
    (lp.0 as i16 as i32, (lp.0 >> 16) as i16 as i32)
}

pub(super) fn hit_test(hwnd: HWND, lp: LPARAM) -> LRESULT {
    let (x, y) = point(lp);
    let mut p = POINT { x, y };
    unsafe {
        let _ = ScreenToClient(hwnd, &mut p);
    }
    let r = client_rect(hwnd);
    let scale = |n| n * crate::win_compat::window_dpi(hwnd) as i32 / 96;
    let edge = scale(5);
    let hit = match (
        p.x < edge,
        p.x >= r.right - edge,
        p.y < edge,
        p.y >= r.bottom - edge,
    ) {
        (true, _, true, _) => HTTOPLEFT,
        (_, true, true, _) => HTTOPRIGHT,
        (true, _, _, true) => HTBOTTOMLEFT,
        (_, true, _, true) => HTBOTTOMRIGHT,
        (true, _, _, _) => HTLEFT,
        (_, true, _, _) => HTRIGHT,
        (_, _, true, _) => HTTOP,
        (_, _, _, true) => HTBOTTOM,
        _ if p.y < scale(HEADER) && p.x < r.right - scale(60) => HTCAPTION,
        _ => HTCLIENT,
    };
    LRESULT(hit as isize)
}

pub(super) fn client_rect(hwnd: HWND) -> RECT {
    let mut r = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut r);
    }
    r
}

pub(super) fn repaint(hwnd: HWND) {
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

pub(super) fn paint(hwnd: HWND, draw: impl FnOnce(HDC)) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(hwnd, &mut ps);
        if !dc.is_invalid() {
            draw(dc);
        }
        let _ = EndPaint(hwnd, &ps);
    }
}

pub(super) fn frame(w: &Window, dc: HDC) {
    let r = client_rect(w.hwnd);
    let mut c = GdiCanvas(dc);
    let px = |n| w.px(n) as f32;
    let (width, height) = (r.right as f32, r.bottom as f32);
    solid(dc, &r, rgb(WHITE));
    solid(
        dc,
        &RECT {
            right: w.px(RAIL),
            ..r
        },
        rgb(PANE),
    );
    c.stroke_round_rect(Rect::new(0., 0., width, height), 0., BORDER, 1.);
    c.polyline(
        &[(px(RAIL), 1.), (px(RAIL), height - 1.)],
        Color(0xFFE4ECF6),
        1.,
    );
    c.polyline(
        &[
            (px(CONTENT), px(HEADER - 1)),
            (width - px(24), px(HEADER - 1)),
        ],
        Color(0xFFE4ECF6),
        1.,
    );
    let logo = Rect::new(px(20), px(16), px(32), px(32));
    c.fill_round_rect(logo, px(9), BLUE);
    Icon::Settings.draw(&mut c, logo.inflate(-px(6)), WHITE, BLUE, px(2));
    c.text_in(
        "EasiCam",
        Rect::new(px(62), 0., px(102), px(64)),
        px(19),
        INK,
        Align::Left,
    );
    let area = w.scroll_area();
    if area.limit() > 0 {
        let (y, h) = area.thumb();
        let color = if w.thumb_drag.is_some() {
            BLUE
        } else {
            Color(0xFFB5C7DC)
        };
        c.fill_round_rect(
            Rect::new(width - px(13), px(HEADER) + y as f32, px(6), h as f32),
            px(3),
            color,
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
    let bg = if selected {
        BLUE
    } else if hovered(item.hwndItem) || item.itemState.0 & ODS_SELECTED.0 != 0 {
        Color(0xFFE1EBF9)
    } else {
        PANE
    };
    let fg = if selected { WHITE } else { DIM };
    solid(dc, &item.rcItem, rgb(PANE));
    c.fill_round_rect(r, px(10), bg);
    let icon = match page {
        Page::Camera => Icon::Adjust,
        Page::Capture => Icon::Photo,
        Page::Display => Icon::Pen,
        Page::Prediction => Icon::Move,
        Page::Files => Icon::Save,
    };
    icon.draw(
        &mut c,
        Rect::new(px(14), px(11), px(20), px(20)),
        fg,
        bg,
        px(2),
    );
    c.text_in(
        name,
        Rect::new(px(44), 0., r.w - px(46), r.h),
        px(15),
        fg,
        Align::Left,
    );
    if !selected && item.itemState.0 & ODS_FOCUS.0 != 0 {
        c.stroke_round_rect(r.inflate(-1.), px(9), BLUE, 1.);
    }
}

pub(super) fn label(dc: HDC, hwnd: HWND) -> LRESULT {
    unsafe {
        let id = GetDlgCtrlID(hwnd);
        let small = [
            Id::Status,
            Id::LearnStatus,
            Id::CalibrationStatus,
            Id::DeskStatus,
            Id::Points,
        ]
        .iter()
        .any(|v| id == *v as i32);
        let hint = small
            || (id == 0
                && client_rect(hwnd).bottom > 32 * crate::win_compat::window_dpi(hwnd) as i32 / 96);
        SetTextColor(dc, rgb(if hint { DIM } else { INK }));
        SetBkColor(dc, rgb(WHITE));
        LRESULT(GetStockObject(WHITE_BRUSH).0 as isize)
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
                solid(dc, &client_rect(hwnd), rgb(WHITE));
                with_window(|w| draw_fields(w, dc));
                LRESULT(0)
            }
            WM_PAINT => {
                paint(hwnd, |dc| {
                    solid(dc, &client_rect(hwnd), rgb(WHITE));
                    with_window(|w| draw_fields(w, dc));
                });
                LRESULT(0)
            }
            WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT => label(HDC(wp.0 as *mut _), HWND(lp.0 as *mut _)),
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
        Page::Camera => &[236, 516, 650, 811],
        Page::Capture => &[184, 335],
        Page::Display => &[255],
        Page::Files => &[],
        Page::Prediction => &[],
    };
    for &y in rules {
        let y = (w.px(y - HEADER) - w.scroll) as f32;
        c.polyline(
            &[
                (w.px(CONTENT - RAIL) as f32, y),
                ((client_rect(w.body).right - w.px(4)) as f32, y),
            ],
            Color(0xFFE4ECF6),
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
                BLUE
            } else {
                BORDER
            };
            c.stroke_round_rect(
                Rect::new(
                    (p.x - w.px(7)) as f32,
                    (p.y - w.px(5)) as f32,
                    (r.right - r.left + w.px(14)) as f32,
                    (r.bottom - r.top + w.px(9)) as f32,
                ),
                w.px(7) as f32,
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
                solid(dc, &rect, rgb(WHITE));
                GdiCanvas(dc).text_in(
                    &read_text(hwnd),
                    Rect::new(0., 0., rect.right as f32, rect.bottom as f32),
                    14. * s,
                    if IsWindowEnabled(hwnd).as_bool() {
                        INK
                    } else {
                        MUTED
                    },
                    Align::Left,
                );
                return LRESULT(0);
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

// 将小控件以两倍尺寸绘制到内存后一次缩小，平滑圆角和图标并避免悬停时闪白。
// 只处理有界的小区域，资源不足或驱动不支持缩放时直接绘制。
fn smooth(target: HDC, rect: RECT, draw: impl Fn(HDC)) {
    let (w, h) = (rect.right, rect.bottom);
    if !(1..=1600).contains(&w) || !(1..=120).contains(&h) {
        draw(target);
        return;
    }
    unsafe {
        let dc = CreateCompatibleDC(Some(target));
        if dc.is_invalid() {
            draw(target);
            return;
        }
        let bitmap = CreateCompatibleBitmap(target, w * 2, h * 2);
        let mut copied = false;
        if !bitmap.is_invalid() {
            let old = SelectObject(dc, bitmap.into());
            if !old.is_invalid() {
                if SetMapMode(dc, MM_ANISOTROPIC) != 0
                    && SetWindowExtEx(dc, 1, 1, None).as_bool()
                    && SetViewportExtEx(dc, 2, 2, None).as_bool()
                {
                    draw(dc);
                    if SetMapMode(dc, MM_TEXT) != 0 {
                        copied = shrink(dc, target, w, h);
                    }
                }
                SelectObject(dc, old);
            }
        }
        let _ = DeleteDC(dc);
        if !bitmap.is_invalid() {
            let _ = DeleteObject(bitmap.into());
        }
        if !copied {
            draw(target);
        }
    }
}

fn shrink(dc: HDC, target: HDC, w: i32, h: i32) -> bool {
    unsafe {
        let saved = SaveDC(target);
        if saved == 0 {
            return false;
        }
        SetStretchBltMode(target, HALFTONE);
        let _ = SetBrushOrgEx(target, 0, 0, None);
        let copied =
            StretchBlt(target, 0, 0, w, h, Some(dc), 0, 0, w * 2, h * 2, SRCCOPY).as_bool();
        let _ = RestoreDC(target, saved);
        copied
    }
}

fn draw_control(hwnd: HWND, tag: usize, dc: HDC) {
    smooth(dc, client_rect(hwnd), |buffer| draw_face(hwnd, tag, buffer));
}

fn draw_face(hwnd: HWND, tag: usize, dc: HDC) {
    let mut c = GdiCanvas(dc);
    let rect = client_rect(hwnd);
    let s = crate::win_compat::window_dpi(hwnd) as f32 / 96.;
    let r = Rect::new(0., 0., rect.right as f32, rect.bottom as f32);
    let mid = r.h * 0.5;
    let active = unsafe { IsWindowEnabled(hwnd).as_bool() };
    let hot = active && hovered(hwnd);
    let focused = unsafe { GetFocus() == hwnd };
    let down = hot && unsafe { GetCapture() == hwnd };
    let id = unsafe { GetDlgCtrlID(hwnd) };
    let fg = if active { INK } else { MUTED };
    let edge = if focused {
        BLUE
    } else if hot {
        Color(0xFF77ABEF)
    } else {
        BORDER
    };
    solid(dc, &rect, rgb(WHITE));
    if id == Id::Close as i32 {
        let x = r.w * 0.5;
        let a = 6. * s;
        if hot {
            c.fill_round_rect(r, 9. * s, Color(0xFFFFEBEE));
        }
        for dy in [a, -a] {
            c.polyline(
                &[(x - a, mid - dy), (x + a, mid + dy)],
                if hot { Color(0xFFC12B42) } else { DIM },
                1.8 * s,
            );
        }
    } else if tag == Kind::Combo as usize {
        let box_rect = r.inflate(-1.);
        c.fill_round_rect(
            box_rect,
            7. * s,
            if !active {
                PANE
            } else if hot {
                Color(0xFFF7FAFF)
            } else {
                WHITE
            },
        );
        c.stroke_round_rect(box_rect, 7. * s, edge, if focused { 2. } else { 1. });
        let x = r.w - 18. * s;
        c.polyline(
            &[
                (x - 4. * s, mid - 2. * s),
                (x, mid + 2. * s),
                (x + 4. * s, mid - 2. * s),
            ],
            if hot { BLUE } else { DIM },
            1.6 * s,
        );
        c.text_in(
            &read_text(hwnd),
            Rect::new(12. * s, 0., r.w - 44. * s, r.h),
            14. * s,
            fg,
            Align::Left,
        );
        return;
    } else if tag == Kind::Slider as usize {
        // 使用系统给出的滑块位置，拖动命中区与绘制位置相同。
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
        let y = mid;
        let left = track.left as f32;
        let accent = if active { BLUE } else { Color(0xFFB3C4D9) };
        c.fill_round_rect(
            Rect::new(left, y - 2. * s, (track.right - track.left) as f32, 4. * s),
            2. * s,
            Color(0xFFE5ECF5),
        );
        if x > left {
            c.fill_round_rect(
                Rect::new(left, y - 2. * s, x - left, 4. * s),
                2. * s,
                accent,
            );
        }
        let radius = if hot { 9. * s } else { 8. * s };
        c.fill_ellipse(x, y, radius, radius, accent);
        c.fill_ellipse(x, y, 4. * s, 4. * s, WHITE);
    } else if tag == Kind::CheckBox as usize || tag == Kind::Radio as usize {
        let checked = unsafe { SendMessageW(hwnd, BM_GETCHECK, None, None).0 != 0 };
        let accent = if !active {
            MUTED
        } else if down {
            Color(0xFF0755A7)
        } else {
            BLUE
        };
        let offset = if tag == Kind::CheckBox as usize {
            let bg = if checked {
                accent
            } else if hot {
                MUTED
            } else {
                Color(0xFFADBDD0)
            };
            c.fill_round_rect(Rect::new(s, mid - 10. * s, 36. * s, 20. * s), 10. * s, bg);
            c.fill_ellipse(
                if checked { 27. * s } else { 11. * s },
                mid,
                7. * s,
                7. * s,
                WHITE,
            );
            46. * s
        } else {
            c.fill_ellipse(
                11. * s,
                mid,
                9. * s,
                9. * s,
                if checked || hot { accent } else { MUTED },
            );
            c.fill_ellipse(11. * s, mid, 7. * s, 7. * s, WHITE);
            if checked {
                c.fill_ellipse(11. * s, mid, 4.5 * s, 4.5 * s, accent);
            }
            26. * s
        };
        c.text_in(
            &read_text(hwnd),
            Rect::new(offset, 0., r.w - offset, r.h),
            14. * s,
            fg,
            Align::Left,
        );
    } else {
        let primary = [Id::Apply, Id::ApplyPrediction, Id::ApplyPressure]
            .iter()
            .any(|v| id == *v as i32);
        let (bg, fg) = if !active {
            (PANE, MUTED)
        } else if primary {
            (
                if down {
                    Color(0xFF064996)
                } else if hot {
                    Color(0xFF065ABC)
                } else {
                    BLUE
                },
                WHITE,
            )
        } else {
            (
                if down {
                    Color(0xFFC8E2FF)
                } else if hot {
                    Color(0xFFD9EBFF)
                } else {
                    PALE
                },
                Color(0xFF135DAF),
            )
        };
        c.fill_round_rect(r, 7. * s, bg);
        c.text(&read_text(hwnd), r, 14. * s, fg);
    }
    if focused {
        c.stroke_round_rect(r.inflate(-1.), 6. * s, edge, 1.);
    }
}
