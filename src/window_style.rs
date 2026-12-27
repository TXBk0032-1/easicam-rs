//! 设置和导入窗口共用的颜色、滚动条和无边框窗口行为。
use crate::canvas::Color;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::*;
pub(super) const RAIL: i32 = 168;
pub(super) const HEADER: i32 = 64;
pub(super) const WHITE: Color = Color(0xFFFFFFFF);
pub(super) const PANE: Color = Color(0xFFF2F6FC);
pub(super) const INK: Color = Color(0xFF172C48);
pub(super) const DIM: Color = Color(0xFF526680);
pub(super) const BLUE: Color = Color(0xFF126BD6);
pub(super) const PALE: Color = Color(0xFFEAF3FF);
pub(super) const BORDER: Color = Color(0xFFCBDAEA);
pub(super) const MUTED: Color = Color(0xFF8393A9);

pub(super) fn rgb(c: Color) -> COLORREF {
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

pub(super) fn hit_test(hwnd: HWND, lp: LPARAM, header: i32, buttons: i32, dpi: i32) -> LRESULT {
    let (x, y) = point(lp);
    let mut p = POINT { x, y };
    unsafe {
        let _ = ScreenToClient(hwnd, &mut p);
    }
    let r = client_rect(hwnd);
    let scale = |n| n * dpi / 96;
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
        _ if p.y < scale(header) && p.x < r.right - scale(buttons) => HTCAPTION,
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
// 在有界的内存位图上以两倍尺寸绘制，再缩小一次以平滑圆角和图标。
// 只处理有界的小区域，资源不足或驱动不支持缩放时直接绘制。
pub(super) fn smooth(target: HDC, rect: RECT, draw: impl Fn(HDC)) {
    let (w, h) = (rect.right, rect.bottom);
    if !(1..=1600).contains(&w) || !(1..=1000).contains(&h) {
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

pub(super) fn shrink(dc: HDC, target: HDC, w: i32, h: i32) -> bool {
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

// 用隐藏测试窗口绘制离屏预览。
#[cfg(test)]
pub(super) fn snapshot(hwnd: HWND, path: &std::path::Path) {
    let r = client_rect(hwnd);
    let (w, h) = (r.right, r.bottom);
    assert!((1..=4096).contains(&w) && (1..=4096).contains(&h));
    let mut pixels = vec![0u8; (w * h * 4) as usize];
    unsafe {
        let screen = GetDC(Some(hwnd));
        let dc = CreateCompatibleDC(Some(screen));
        let bitmap = CreateCompatibleBitmap(screen, w, h);
        ReleaseDC(Some(hwnd), screen);
        assert!(!bitmap.is_invalid() && !dc.is_invalid());
        let old = SelectObject(dc, bitmap.into());
        FillRect(dc, &r, HBRUSH(GetStockObject(WHITE_BRUSH).0));
        SendMessageW(
            hwnd,
            WM_PRINT,
            Some(windows::Win32::Foundation::WPARAM(dc.0 as usize)),
            Some(LPARAM((PRF_CLIENT | PRF_CHILDREN) as isize)),
        );
        SelectObject(dc, old);
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        // 32 位整行无需填充，缓冲区恰好容纳 h 行，位图已从 DC 取出。
        let lines = GetDIBits(
            dc,
            bitmap,
            0,
            h as u32,
            Some(pixels.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        );
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(dc);
        assert_eq!(lines, h);
    }
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
        pixel[3] = 255;
    }
    image::save_buffer(
        path,
        &pixels,
        w as u32,
        h as u32,
        image::ExtendedColorType::Rgba8,
    )
    .unwrap();
}
