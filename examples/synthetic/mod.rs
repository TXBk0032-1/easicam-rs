//! Synthetic pointer devices for the examples that try the app's input.
//!
//! Windows refuses to create the synthetic devices (access denied) for a
//! program started at Low integrity, which is what any exe under a folder
//! with a Low integrity label runs at; copy it elsewhere then.

#![allow(dead_code)]

use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Controls::{
    CreateSyntheticPointerDevice, DestroySyntheticPointerDevice, HSYNTHETICPOINTERDEVICE,
    POINTER_FEEDBACK_DEFAULT, POINTER_TYPE_INFO,
};
use windows::Win32::UI::Input::Pointer::{
    InjectSyntheticPointerInput, POINTER_FLAG_DOWN, POINTER_FLAG_INCONTACT, POINTER_FLAG_INRANGE,
    POINTER_FLAG_UPDATE, POINTER_FLAGS, POINTER_INFO,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GetAncestor, GetClassNameW, POINTER_INPUT_TYPE, WindowFromPoint,
};

/// A synthetic touch screen or pen, gone when dropped (and its contacts with it).
pub struct Device(HSYNTHETICPOINTERDEVICE);

impl Device {
    pub fn new(kind: POINTER_INPUT_TYPE, contacts: usize) -> Self {
        let device = unsafe {
            CreateSyntheticPointerDevice(kind, contacts as u32, POINTER_FEEDBACK_DEFAULT)
        }
        .expect("a synthetic pointer device");
        Self(device)
    }
    /// One frame: every contact in it, at once.
    pub fn send(&self, frame: &[POINTER_TYPE_INFO]) {
        unsafe { InjectSyntheticPointerInput(self.0, frame) }.expect("injected input");
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        unsafe { DestroySyntheticPointerDevice(self.0) }
    }
}

pub fn info(
    kind: POINTER_INPUT_TYPE,
    id: u32,
    (x, y): (f32, f32),
    flags: POINTER_FLAGS,
) -> POINTER_INFO {
    POINTER_INFO {
        pointerType: kind,
        pointerId: id,
        pointerFlags: flags,
        ptPixelLocation: POINT {
            x: x.round() as i32,
            y: y.round() as i32,
        },
        ..Default::default()
    }
}

/// The flags of a contact touching the screen, landing on `first`.
pub fn in_contact(first: bool) -> POINTER_FLAGS {
    let moving = if first {
        POINTER_FLAG_DOWN
    } else {
        POINTER_FLAG_UPDATE
    };
    moving | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
}

/// Whether the app's window is at `point`.
pub fn app_at(point: POINT) -> bool {
    unsafe {
        let root = GetAncestor(WindowFromPoint(point), GA_ROOT);
        let mut name = [0u16; 64];
        let n = GetClassNameW(root, &mut name).max(0) as usize;
        String::from_utf16_lossy(&name[..n]) == "EasiCamPresenter"
    }
}
