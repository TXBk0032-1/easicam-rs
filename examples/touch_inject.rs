//! Synthetic touch and pen input, to try the app's touch handling without a
//! touchscreen. With the app open on the primary screen:
//!
//! ```text
//! cargo run --release --example touch_inject -- <gesture> [x y]
//! ```
//!
//! `x y` is where it happens, in physical pixels of the primary screen; the
//! centre by default. The gestures:
//! - `tap`: a finger taps;
//! - `write`: a finger writes a wave;
//! - `pinch`: two fingers land together and spread out to 2.5 times as far;
//! - `hands`: three fingers of each hand land one after another within 200 ms,
//!   then the hands move apart;
//! - `hands-late`: the same, but one finger lands 300 ms before the others;
//! - `apart`: two fingers land 300 ms apart and write at the same time;
//! - `pen`: a pen writes, pressing harder and harder;
//! - `eraser`: a pen's eraser end sweeps across;
//! - `palm`: a palm sweeps across;
//! - `cancel`: a finger writes and the digitizer cancels it (Windows 11
//!   passes a synthetic cancel on as a plain lift, so its stroke stays);
//! - `hand`: a hand touches the board, then the pen in it writes;
//! - `rest`: a pen writes while a palm rests on its ink.
//!
//! Input goes only where the app's window is: the gesture stops as soon as a
//! contact would land on anything else.
//!
//! Windows refuses to create the synthetic devices (access denied) for a
//! program started at Low integrity, which is what any exe under a folder
//! with a Low integrity label runs at; copy it elsewhere then.

use std::f32::consts::TAU;
use std::thread::sleep;
use std::time::Duration;
use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::Graphics::Gdi::{GetDC, GetDeviceCaps, HORZRES, HORZSIZE, ReleaseDC};
use windows::Win32::UI::Controls::{
    CreateSyntheticPointerDevice, DestroySyntheticPointerDevice, HSYNTHETICPOINTERDEVICE,
    POINTER_FEEDBACK_DEFAULT, POINTER_TYPE_INFO, POINTER_TYPE_INFO_0,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::Pointer::{
    InjectSyntheticPointerInput, POINTER_FLAG_CANCELED, POINTER_FLAG_DOWN, POINTER_FLAG_INCONTACT,
    POINTER_FLAG_INRANGE, POINTER_FLAG_UP, POINTER_FLAG_UPDATE, POINTER_FLAGS, POINTER_INFO,
    POINTER_PEN_INFO, POINTER_TOUCH_INFO,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GetAncestor, GetClassNameW, WindowFromPoint,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, PEN_FLAG_ERASER, PEN_FLAG_INVERTED, PEN_MASK_PRESSURE, POINTER_INPUT_TYPE,
    PT_PEN, PT_TOUCH, SM_CXSCREEN, SM_CYSCREEN, TOUCH_MASK_CONTACTAREA, TOUCH_MASK_ORIENTATION,
    TOUCH_MASK_PRESSURE,
};

/// Time between frames: a 125 Hz digitizer.
const FRAME: Duration = Duration::from_millis(8);
/// Frames a pen hovers before it lands and after it lifts.
const HOVER: usize = 4;

type Path = Box<dyn Fn(f32) -> (f32, f32)>;

/// A finger or palm on the board from frame `from` to frame `to`, at
/// `path(t)` with `t` going from 0 to 1 meanwhile.
struct Touch {
    from: usize,
    to: usize,
    path: Path,
    /// Width and height of the contact, in pixels.
    size: (f32, f32),
    /// The digitizer gives up on it instead of lifting it.
    cancel: bool,
}

/// A pen on the board from frame `from` to frame `to`, hovering before and
/// after.
struct Pen {
    from: usize,
    to: usize,
    path: Path,
    /// 0..=1 along the way.
    pressure: Box<dyn Fn(f32) -> f32>,
    eraser: bool,
}

struct Device(HSYNTHETICPOINTERDEVICE);
impl Device {
    fn new(kind: POINTER_INPUT_TYPE, contacts: usize) -> Self {
        let device =
            unsafe { CreateSyntheticPointerDevice(kind, contacts as u32, POINTER_FEEDBACK_DEFAULT) }
                .expect("a synthetic pointer device");
        Self(device)
    }
    fn send(&self, frame: &[POINTER_TYPE_INFO]) {
        unsafe { InjectSyntheticPointerInput(self.0, frame) }.expect("injected input");
    }
}
impl Drop for Device {
    fn drop(&mut self) {
        unsafe { DestroySyntheticPointerDevice(self.0) }
    }
}

fn info(kind: POINTER_INPUT_TYPE, id: u32, (x, y): (f32, f32), flags: POINTER_FLAGS) -> POINTER_INFO {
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

fn in_contact(first: bool) -> POINTER_FLAGS {
    let moving = if first { POINTER_FLAG_DOWN } else { POINTER_FLAG_UPDATE };
    moving | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
}

/// Contact `id` of a touch frame.
fn touch(id: u32, t: &Touch, frame: usize) -> POINTER_TYPE_INFO {
    let progress = (frame - t.from) as f32 / (t.to - t.from).max(1) as f32;
    let at = (t.path)(progress);
    let flags = match frame {
        f if f == t.to && t.cancel => POINTER_FLAG_UP | POINTER_FLAG_CANCELED,
        f if f == t.to => POINTER_FLAG_UP,
        f => in_contact(f == t.from),
    };
    let (w, h) = (t.size.0 * 0.5, t.size.1 * 0.5);
    POINTER_TYPE_INFO {
        r#type: PT_TOUCH,
        Anonymous: POINTER_TYPE_INFO_0 {
            touchInfo: POINTER_TOUCH_INFO {
                pointerInfo: info(PT_TOUCH, id, at, flags),
                touchMask: TOUCH_MASK_CONTACTAREA | TOUCH_MASK_ORIENTATION | TOUCH_MASK_PRESSURE,
                rcContact: RECT {
                    left: (at.0 - w).round() as i32,
                    top: (at.1 - h).round() as i32,
                    right: (at.0 + w).round() as i32,
                    bottom: (at.1 + h).round() as i32,
                },
                orientation: 90,
                pressure: 512,
                ..Default::default()
            },
        },
    }
}

/// The pen's frame, if it is in range.
fn pen(p: &Pen, frame: usize) -> Option<POINTER_TYPE_INFO> {
    let start = p.from.saturating_sub(HOVER);
    if frame < start || frame > p.to + HOVER {
        return None;
    }
    let progress = (frame.clamp(p.from, p.to) - p.from) as f32 / (p.to - p.from).max(1) as f32;
    let touching = (p.from..p.to).contains(&frame);
    let flags = match frame {
        f if f == p.to => POINTER_FLAG_UP | POINTER_FLAG_INRANGE,
        f if f == p.to + HOVER => POINTER_FLAG_UPDATE,
        f if touching => in_contact(f == p.from),
        _ => POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE,
    };
    let pen_flags = match (p.eraser, touching) {
        (false, _) => 0,
        (true, false) => PEN_FLAG_INVERTED,
        (true, true) => PEN_FLAG_INVERTED | PEN_FLAG_ERASER,
    };
    let pressure = if touching { (p.pressure)(progress).clamp(0.0, 1.0) } else { 0.0 };
    Some(POINTER_TYPE_INFO {
        r#type: PT_PEN,
        Anonymous: POINTER_TYPE_INFO_0 {
            penInfo: POINTER_PEN_INFO {
                pointerInfo: info(PT_PEN, 0, (p.path)(progress), flags),
                penFlags: pen_flags,
                penMask: PEN_MASK_PRESSURE,
                pressure: (pressure * 1024.0).round() as u32,
                ..Default::default()
            },
        },
    })
}

/// Whether the app's window is at `point`.
fn app_at(point: POINT) -> bool {
    unsafe {
        let root = GetAncestor(WindowFromPoint(point), GA_ROOT);
        let mut name = [0u16; 64];
        let n = GetClassNameW(root, &mut name).max(0) as usize;
        String::from_utf16_lossy(&name[..n]) == "EasiCamPresenter"
    }
}

fn located(info: &POINTER_TYPE_INFO) -> POINT {
    unsafe {
        if info.r#type == PT_PEN {
            info.Anonymous.penInfo.pointerInfo.ptPixelLocation
        } else {
            info.Anonymous.touchInfo.pointerInfo.ptPixelLocation
        }
    }
}

/// Play the gesture; false when it stopped because the app was not there.
fn play(touches: &[Touch], pens: Option<&Pen>) -> bool {
    let fingers = (!touches.is_empty()).then(|| Device::new(PT_TOUCH, touches.len()));
    let stylus = pens.map(|_| Device::new(PT_PEN, 1));
    let end = touches
        .iter()
        .map(|t| t.to)
        .chain(pens.map(|p| p.to + HOVER))
        .max()
        .unwrap_or(0);
    for frame in 0..=end {
        let contacts: Vec<_> = touches
            .iter()
            .enumerate()
            .filter(|(_, t)| (t.from..=t.to).contains(&frame))
            .map(|(id, t)| touch(id as u32, t, frame))
            .collect();
        let tip = pens.and_then(|p| pen(p, frame));
        if let Some(away) = contacts.iter().chain(&tip).map(located).find(|p| !app_at(*p)) {
            // Dropping the devices ends their contacts.
            eprintln!("stopped: the app is not at ({}, {})", away.x, away.y);
            return false;
        }
        if let Some(d) = &fingers
            && !contacts.is_empty()
        {
            d.send(&contacts);
        }
        if let (Some(d), Some(info)) = (&stylus, tip) {
            d.send(&[info]);
        }
        sleep(FRAME);
    }
    true
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let (sw, sh) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    let number = |k: usize, or: i32| args.get(k).and_then(|a| a.parse().ok()).unwrap_or(or) as f32;
    let (cx, cy) = (number(1, sw / 2), number(2, sh / 2));
    let per_mm = unsafe {
        let hdc = GetDC(None);
        let (mm, px) = (GetDeviceCaps(Some(hdc), HORZSIZE), GetDeviceCaps(Some(hdc), HORZRES));
        ReleaseDC(None, hdc);
        if mm > 0 { px as f32 / mm as f32 } else { 96.0 / 25.4 }
    };
    let finger = (8.0 * per_mm, 9.0 * per_mm);
    let palm = (50.0 * per_mm, 70.0 * per_mm);
    // Gestures scale with the screen.
    let u = sh as f32 / 10.0;
    let line = move |y: f32, wave: f32, turns: f32| -> Path {
        Box::new(move |t| (cx - 3.0 * u + 6.0 * u * t, cy + y * u + wave * u * (TAU * turns * t).sin()))
    };
    let still = move |x: f32, y: f32| -> Path { Box::new(move |_| (cx + x * u, cy + y * u)) };
    let finger_on = |from, to, path| Touch {
        from,
        to,
        path,
        size: finger,
        cancel: false,
    };
    let played = match args.first().map(String::as_str) {
        Some("tap") => play(&[finger_on(0, 3, still(0.0, 0.0))], None),
        Some("write") => play(&[finger_on(0, 60, line(0.0, 0.6, 1.5))], None),
        Some("pinch") => {
            let side = move |s: f32| -> Path { Box::new(move |t| (cx + s * (1.0 + 1.5 * t) * u, cy)) };
            play(&[finger_on(0, 40, side(-1.0)), finger_on(0, 40, side(1.0))], None)
        }
        Some(g @ ("hands" | "hands-late")) => {
            // Fingers 0.3 apart on each hand, the hands 4 apart, moving to 7
            // apart between frames 60 and 100.
            let late = g == "hands-late";
            let mut fingers = Vec::new();
            for (hand, side) in [-1.0f32, 1.0].into_iter().enumerate() {
                for k in 0..3usize {
                    let n = hand * 3 + k;
                    let from = match (late, n) {
                        (false, _) => 5 * n,
                        (true, 0) => 0,
                        (true, _) => 38 + 5 * n,
                    };
                    let to = 104 + 2 * n;
                    let y = (k as f32 - 1.0) * 0.3;
                    fingers.push(finger_on(
                        from,
                        to,
                        Box::new(move |t| {
                            let frame = from as f32 + t * (to - from) as f32;
                            let m = ((frame - 60.0) / 40.0).clamp(0.0, 1.0);
                            (cx + side * (2.0 + 1.5 * m) * u, cy + y * u)
                        }),
                    ));
                }
            }
            play(&fingers, None)
        }
        Some("apart") => play(
            &[finger_on(0, 80, line(-1.0, 0.0, 0.0)), finger_on(38, 80, line(1.0, 0.3, 2.0))],
            None,
        ),
        Some("pen") => play(
            &[],
            Some(&Pen {
                from: HOVER,
                to: HOVER + 80,
                path: line(0.0, 0.4, 1.0),
                pressure: Box::new(|t| 0.02 + 0.98 * t),
                eraser: false,
            }),
        ),
        Some("eraser") => play(
            &[],
            Some(&Pen {
                from: HOVER,
                to: HOVER + 60,
                path: Box::new(move |t| (cx - 3.5 * u + 7.0 * u * t, cy + 0.5 * u * (TAU * 2.0 * t).sin())),
                pressure: Box::new(|_| 0.5),
                eraser: true,
            }),
        ),
        Some("palm") => play(
            &[Touch {
                size: palm,
                ..finger_on(0, 60, line(0.0, 0.0, 0.0))
            }],
            None,
        ),
        Some("cancel") => play(
            &[Touch {
                cancel: true,
                ..finger_on(0, 40, line(0.5, 0.3, 1.0))
            }],
            None,
        ),
        Some("hand") => play(
            &[finger_on(0, 90, Box::new(move |t| (cx + 1.5 * u + 0.2 * u * t, cy + u)))],
            Some(&Pen {
                from: 20,
                to: 90,
                path: Box::new(move |t| (cx - 2.0 * u + 3.0 * u * t, cy - 0.3 * u)),
                pressure: Box::new(|_| 0.6),
                eraser: false,
            }),
        ),
        Some("rest") => play(
            &[Touch {
                size: palm,
                ..finger_on(60, 120, Box::new(move |t| (cx - 2.0 * u + u * t, cy + 0.2 * u)))
            }],
            Some(&Pen {
                from: HOVER,
                to: 120,
                path: line(0.0, 0.0, 0.0),
                pressure: Box::new(|_| 0.5),
                eraser: false,
            }),
        ),
        _ => {
            eprintln!(
                "usage: touch_inject <tap|write|pinch|hands|hands-late|apart|pen|eraser|palm|cancel|hand|rest> [x y]"
            );
            std::process::exit(2);
        }
    };
    if !played {
        std::process::exit(3);
    }
}
