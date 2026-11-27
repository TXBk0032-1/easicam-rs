use std::mem::transmute;
use std::sync::OnceLock;
use windows::Win32::Foundation::{FARPROC, HWND};
use windows::Win32::Graphics::Gdi::{GetDC, GetDeviceCaps, LOGPIXELSX, ReleaseDC};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::SetProcessDPIAware;
use windows::core::{BOOL, PCSTR, s, w};

pub(crate) fn user32_proc(name: PCSTR) -> FARPROC {
    // 应用直接导入 User32 的基础 API，模块在进程退出前一直有效。
    let user32 = unsafe { GetModuleHandleW(w!("user32.dll")) }.ok()?;
    unsafe { GetProcAddress(user32, name) }
}

pub(crate) fn enable_dpi_awareness() {
    type SetContext = unsafe extern "system" fn(DPI_AWARENESS_CONTEXT) -> BOOL;

    if let Some(proc) = user32_proc(s!("SetProcessDpiAwarenessContext")) {
        // 签名与 Win32 的 SetProcessDpiAwarenessContext 一致。
        let set_context =
            unsafe { transmute::<unsafe extern "system" fn() -> isize, SetContext>(proc) };
        if unsafe {
            set_context(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).as_bool()
                || set_context(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE).as_bool()
        } {
            return;
        }
    }
    // 未提供新版 API 的系统至少使用系统 DPI。
    let _ = unsafe { SetProcessDPIAware() };
}

pub(crate) fn window_dpi(hwnd: HWND) -> u32 {
    type GetDpi = unsafe extern "system" fn(HWND) -> u32;
    static GET_DPI: OnceLock<Option<GetDpi>> = OnceLock::new();

    let get_dpi = GET_DPI.get_or_init(|| {
        user32_proc(s!("GetDpiForWindow"))
            // 签名与 Win32 的 GetDpiForWindow 一致。
            .map(|proc| unsafe { transmute::<unsafe extern "system" fn() -> isize, GetDpi>(proc) })
    });
    if let Some(get_dpi) = get_dpi {
        let dpi = unsafe { get_dpi(hwnd) };
        if dpi != 0 {
            return dpi;
        }
    }

    let dc = unsafe { GetDC(Some(hwnd)) };
    if !dc.is_invalid() {
        let dpi = unsafe { GetDeviceCaps(Some(dc), LOGPIXELSX) };
        unsafe { ReleaseDC(Some(hwnd), dc) };
        if dpi > 0 {
            return dpi as u32;
        }
    }
    96
}
