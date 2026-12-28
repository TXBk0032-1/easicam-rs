//! 只在导入窗口所在的 UI 线程使用。窗口销毁时释放内存 DC 和选入的位图。
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Gdi::*;

#[derive(Default)]
pub struct Buffer {
    pub(super) dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    capacity: (i32, i32),
}

impl Buffer {
    pub(super) fn prepare(&mut self, target: HDC, width: i32, height: i32, smooth: bool) -> bool {
        // 按物理像素分块扩容。拖动时只使用所需区域，不拉伸上一帧。
        let scale = if smooth { 2 } else { 1 };
        let (w, h) = (width * scale, height * scale);
        if self.capacity.0 >= w && self.capacity.1 >= h {
            return true;
        }
        let capacity = ((w + 127) & !127, (h + 63) & !63);
        *self = Self::default();
        unsafe {
            self.dc = CreateCompatibleDC(Some(target));
            if self.dc.is_invalid() {
                return false;
            }
            self.bitmap = CreateCompatibleBitmap(target, capacity.0, capacity.1);
            if self.bitmap.is_invalid() {
                return false;
            }
            self.previous = SelectObject(self.dc, self.bitmap.into());
            if self.previous.is_invalid() {
                return false;
            }
        }
        self.capacity = capacity;
        true
    }

    pub(super) fn render(
        &mut self,
        target: HDC,
        width: i32,
        height: i32,
        smooth: bool,
        draw: impl FnOnce(HDC),
    ) -> bool {
        if !self.prepare(target, width, height, smooth) {
            return false;
        }
        let dc = self.dc;
        unsafe {
            // 每一帧均从初始坐标、裁剪区和拉伸模式开始，避免影响下次绘制。
            let saved = SaveDC(dc);
            if saved == 0 {
                return false;
            }
            let ready = !smooth
                || (SetMapMode(dc, MM_ANISOTROPIC) != 0
                    && SetWindowExtEx(dc, 1, 1, None).as_bool()
                    && SetViewportExtEx(dc, 2, 2, None).as_bool());
            // 目标 DC 的裁剪区由 BeginPaint 设置，内存 DC 需要显式同步。
            let mut clip = RECT::default();
            GetClipBox(target, &mut clip);
            let (x, y) = (clip.left.max(0), clip.top.max(0));
            let (right, bottom) = (clip.right.min(width), clip.bottom.min(height));
            let (w, h) = (right - x, bottom - y);
            if ready && w > 0 && h > 0 {
                IntersectClipRect(dc, x, y, right, bottom);
                draw(dc);
            }
            if !RestoreDC(dc, saved).as_bool() || !ready {
                return false;
            }
            if w <= 0 || h <= 0 {
                return true;
            }
            if smooth {
                let saved = SaveDC(target);
                if saved == 0 {
                    return false;
                }
                SetStretchBltMode(target, HALFTONE);
                let _ = SetBrushOrgEx(target, 0, 0, None);
                let copied = StretchBlt(
                    target,
                    x,
                    y,
                    w,
                    h,
                    Some(dc),
                    x * 2,
                    y * 2,
                    w * 2,
                    h * 2,
                    SRCCOPY,
                )
                .as_bool();
                let _ = RestoreDC(target, saved);
                copied
            } else {
                BitBlt(target, x, y, w, h, Some(dc), x, y, SRCCOPY).is_ok()
            }
        }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        unsafe {
            if !self.dc.is_invalid() {
                if !self.previous.is_invalid() {
                    SelectObject(self.dc, self.previous);
                }
                let _ = DeleteDC(self.dc);
            }
            if !self.bitmap.is_invalid() {
                let _ = DeleteObject(self.bitmap.into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repaint_is_limited_to_invalid_region() {
        let mut target = Buffer::default();
        let mut buffer = Buffer::default();
        unsafe {
            let screen = GetDC(None);
            let ready = target.prepare(screen, 100, 60, false);
            ReleaseDC(None, screen);
            assert!(ready);
            let _ = PatBlt(target.dc, 0, 0, 100, 60, BLACKNESS);
            IntersectClipRect(target.dc, 10, 20, 40, 45);
            for smooth in [false, true] {
                assert!(buffer.render(target.dc, 100, 60, smooth, |dc| {
                    let mut clip = RECT::default();
                    GetClipBox(dc, &mut clip);
                    assert_eq!(
                        clip,
                        RECT {
                            left: 10,
                            top: 20,
                            right: 40,
                            bottom: 45
                        }
                    );
                    let _ = PatBlt(dc, 0, 0, 100, 60, WHITENESS);
                }));
            }
            SelectClipRgn(target.dc, None);
            assert_eq!(GetPixel(target.dc, 20, 40).0, 0x00ff_ffff);
            assert_eq!(GetPixel(target.dc, 45, 40).0, 0);
        }
    }

    #[test]
    fn scrolling_reuses_bitmap_and_restores_dc_between_frames() {
        let mut target = Buffer::default();
        unsafe {
            let screen = GetDC(None);
            let ok = target.prepare(screen, 80, 48, false);
            ReleaseDC(None, screen);
            assert!(ok);
        }
        let mut buffer = Buffer::default();
        let draw = |dc| unsafe {
            assert!(PatBlt(dc, 0, 0, 80, 48, WHITENESS).as_bool());
            IntersectClipRect(dc, 0, 0, 2, 2);
        };
        assert!(buffer.render(target.dc, 80, 48, true, draw));
        let cached = (buffer.dc, buffer.bitmap);
        for smooth in [false, false, true] {
            unsafe {
                let _ = PatBlt(target.dc, 0, 0, 80, 48, BLACKNESS);
                let _ = PatBlt(buffer.dc, 0, 0, 160, 96, BLACKNESS);
            }
            assert!(buffer.render(target.dc, 80, 48, smooth, draw));
            assert_eq!(cached, (buffer.dc, buffer.bitmap));
            assert_eq!(unsafe { GetMapMode(buffer.dc) }, MM_TEXT);
            assert_eq!(unsafe { GetPixel(target.dc, 79, 47) }.0, 0x00ff_ffff);
        }
        assert!(buffer.render(target.dc, 64, 48, false, draw));
        for width in 64..100 {
            assert!(buffer.render(target.dc, width, 49, true, draw));
            assert_eq!(cached, (buffer.dc, buffer.bitmap));
        }
        assert!(buffer.prepare(target.dc, 160, 80, true));
        assert!(buffer.capacity.0 >= 320 && buffer.capacity.1 >= 160);
    }
}
