//! How long a wrong guess of where the pen is going stays on screen. With
//! the app showing a picture on the primary screen and its pen tool chosen
//! (ink is drawn on photos and camera frames, not on the placeholder shown
//! without a camera):
//!
//! ```text
//! cargo run --release --example ink_latency -- [runs] [x y]
//! ```
//!
//! A synthetic pen writes left to right at 1250 pixels a second, a brisk
//! hand, and then turns back (`reverse`), turns down (`corner`), stops while
//! still pressing (`stop`), or stops and sends nothing more until it lifts
//! (`silent`, a digitizer that only reports movement). Ahead of its last
//! sample the app draws where it guesses the tip is by now; once the pen has
//! turned, the guess that ran on past the turn is wrong.
//!
//! Desktop Duplication watches the strip just past the turn and says when
//! each new picture of the screen was presented, on the same clock as the
//! input (QueryPerformanceCounter). Each run gives the time from the pen's
//! first sample after the turn (for `silent`, its last sample) to the first
//! picture without ink in that strip. That is the time from the input being
//! made to the screen leaving the wrong ink behind; the panel's own scan-out
//! and the digitizer's delay come on top of it.
//!
//! Each run writes a line of its own, 40 pixels below the one before: `runs`
//! (5 by default) runs of each kind are 20 lines. `--frames` also lists the
//! pictures around each turn: milliseconds from it, and pixels of ink past
//! it. `--unstamped` sends the samples without the high-resolution time
//! digitizers' samples carry, as some drivers and the mouse do. It needs to
//! run at medium integrity (see `synthetic`).

use crate::synthetic::{Device, app_at, in_contact, info};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::Win32::Foundation::{E_INVALIDARG, HMODULE, POINT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_FLAG, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_MODE_ROTATION, DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_ROTATE90,
    DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270, DXGI_MODE_ROTATION_UNSPECIFIED,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter1,
    IDXGIFactory1, IDXGIOutput, IDXGIOutput1, IDXGIResource,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::UI::Controls::{POINTER_TYPE_INFO, POINTER_TYPE_INFO_0};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::Pointer::{
    POINTER_FLAG_INRANGE, POINTER_FLAG_UP, POINTER_FLAG_UPDATE, POINTER_FLAGS, POINTER_PEN_INFO,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, PEN_MASK_PRESSURE, PT_PEN, SM_CXSCREEN, SM_CYSCREEN,
};
use windows::core::{Error, Interface};

/// Time between samples: a 125 Hz digitizer.
const FRAME_MS: f64 = 8.0;
/// Samples the pen hovers before it lands and after it lifts.
const HOVER: usize = 4;
/// How fast it writes, in pixels a second.
const SPEED: f32 = 1250.0;
/// Samples it writes before it turns.
const BEFORE_TURN: usize = 30;
/// The strip watched starts this far past the turn and is this wide and
/// high (pixels); the round end of the ink itself may reach into it, and
/// counts as no more than what is there once the pen has lifted.
const STRIP_GAP: i32 = 4;
const STRIP: (u32, u32) = (40, 13);
/// A pixel this different from before the pen came, in any channel, is ink.
const INKED: u8 = 60;
/// ... and a strip with more such pixels than once the pen has lifted shows
/// ink past the turn.
const SPECKS: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Case {
    Reverse,
    Corner,
    Stop,
    Silent,
}

impl Case {
    const ALL: [Self; 4] = [Self::Reverse, Self::Corner, Self::Stop, Self::Silent];
    fn name(self) -> &'static str {
        match self {
            Self::Reverse => "reverse",
            Self::Corner => "corner",
            Self::Stop => "stop",
            Self::Silent => "silent",
        }
    }
}

/// Part of the screen, in its pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Strip {
    left: i32,
    top: i32,
}

fn texture_box(
    strip: Strip,
    origin: POINT,
    (width, height): (u32, u32),
    rotation: DXGI_MODE_ROTATION,
) -> Option<D3D11_BOX> {
    let left = u32::try_from(strip.left.checked_sub(origin.x)?).ok()?;
    let top = u32::try_from(strip.top.checked_sub(origin.y)?).ok()?;
    let right = left.checked_add(STRIP.0)?;
    let bottom = top.checked_add(STRIP.1)?;
    // DXGI 返回未旋转的纹理。把桌面上的半开矩形逆旋转到纹理中。
    let (left, top, right, bottom) = match rotation {
        DXGI_MODE_ROTATION_ROTATE90 => (top, height.checked_sub(right)?, bottom, height - left),
        DXGI_MODE_ROTATION_ROTATE180 => (
            width.checked_sub(right)?,
            height.checked_sub(bottom)?,
            width - left,
            height - top,
        ),
        DXGI_MODE_ROTATION_ROTATE270 => (width.checked_sub(bottom)?, left, width - top, right),
        DXGI_MODE_ROTATION_IDENTITY | DXGI_MODE_ROTATION_UNSPECIFIED => (left, top, right, bottom),
        _ => return None,
    };
    (right <= width && bottom <= height).then_some(D3D11_BOX {
        left,
        top,
        front: 0,
        right,
        bottom,
        back: 1,
    })
}

/// What the capture thread and the pen share.
#[derive(Default)]
struct Shared {
    /// The strip to watch: what it shows when set is how it looks without ink.
    strip: Mutex<Option<Strip>>,
    /// The strip being watched has its baseline.
    ready: AtomicBool,
    /// When each new picture of the screen was presented (QPC), and how many
    /// pixels of the strip were ink in it.
    frames: Mutex<Vec<(i64, usize)>>,
    stop: AtomicBool,
}

fn now() -> i64 {
    let mut t = 0;
    unsafe { QueryPerformanceCounter(&mut t) }.expect("a performance counter");
    t
}

fn frequency() -> f64 {
    let mut f = 0;
    unsafe { QueryPerformanceFrequency(&mut f) }.expect("a performance counter");
    f as f64
}

/// The adapter and output showing `at`, and where that output's top left is.
fn output_at(at: POINT) -> (IDXGIAdapter1, IDXGIOutput, POINT) {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().expect("a DXGI factory");
        for a in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(a) else {
                break;
            };
            for o in 0.. {
                let Ok(output) = adapter.EnumOutputs(o) else {
                    break;
                };
                let r = output
                    .GetDesc()
                    .expect("an output description")
                    .DesktopCoordinates;
                if (r.left..r.right).contains(&at.x) && (r.top..r.bottom).contains(&at.y) {
                    return (
                        adapter,
                        output,
                        POINT {
                            x: r.left,
                            y: r.top,
                        },
                    );
                }
            }
        }
        panic!("no screen shows ({}, {})", at.x, at.y);
    }
}

/// Watch the strip in [`Shared`] on every new picture of the screen showing
/// `at`, until told to stop.
fn capture(shared: &Shared, at: POINT) -> windows::core::Result<()> {
    unsafe {
        let (adapter, output, origin) = output_at(at);
        let (mut device, mut ctx): (Option<ID3D11Device>, Option<ID3D11DeviceContext>) =
            (None, None);
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_FLAG(0),
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut ctx),
        )?;
        let (device, ctx) = (device.unwrap(), ctx.unwrap());
        let duplication = output.cast::<IDXGIOutput1>()?.DuplicateOutput(&device)?;
        let rotation = duplication.GetDesc().Rotation;
        let readable_size = match rotation {
            DXGI_MODE_ROTATION_ROTATE90 | DXGI_MODE_ROTATION_ROTATE270 => (STRIP.1, STRIP.0),
            _ => STRIP,
        };
        // The screen kept on the GPU between pictures, and the strip readable.
        let mut screen: Option<ID3D11Texture2D> = None;
        let mut screen_size = (0, 0);
        let mut readable: Option<ID3D11Texture2D> = None;
        let mut watched: Option<(Strip, Vec<u8>)> = None;
        let read = |screen: &ID3D11Texture2D, readable: &ID3D11Texture2D, size, s: Strip| {
            let region = texture_box(s, origin, size, rotation).ok_or_else(|| {
                Error::new(
                    E_INVALIDARG,
                    "the watched strip is outside the captured screen",
                )
            })?;
            ctx.CopySubresourceRegion(readable, 0, 0, 0, 0, screen, 0, Some(&region));
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(readable, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let mut px = Vec::with_capacity((STRIP.0 * STRIP.1 * 4) as usize);
            for row in 0..readable_size.1 as usize {
                px.extend_from_slice(std::slice::from_raw_parts(
                    (map.pData as *const u8).add(row * map.RowPitch as usize),
                    readable_size.0 as usize * 4,
                ));
            }
            ctx.Unmap(readable, 0);
            windows::core::Result::Ok(px)
        };
        while !shared.stop.load(Ordering::Relaxed) {
            let mut frame = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            let presented = match duplication.AcquireNextFrame(20, &mut frame, &mut resource) {
                Ok(()) => {
                    let presented = frame.LastPresentTime;
                    if presented != 0 {
                        let desktop: ID3D11Texture2D = resource.unwrap().cast()?;
                        if screen.is_none() {
                            let mut desc = D3D11_TEXTURE2D_DESC::default();
                            desktop.GetDesc(&mut desc);
                            screen_size = (desc.Width, desc.Height);
                            let mut keep = D3D11_TEXTURE2D_DESC {
                                Usage: D3D11_USAGE_DEFAULT,
                                BindFlags: 0,
                                CPUAccessFlags: 0,
                                MiscFlags: 0,
                                ..desc
                            };
                            let mut t = None;
                            device.CreateTexture2D(&keep, None, Some(&mut t))?;
                            screen = t;
                            (keep.Width, keep.Height) = readable_size;
                            keep.Usage = D3D11_USAGE_STAGING;
                            keep.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                            let mut t = None;
                            device.CreateTexture2D(&keep, None, Some(&mut t))?;
                            readable = t;
                        }
                        ctx.CopyResource(screen.as_ref().unwrap(), &desktop);
                    }
                    duplication.ReleaseFrame()?;
                    presented
                }
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => 0,
                Err(e) => return Err(e),
            };
            let (Some(screen), Some(readable)) = (&screen, &readable) else {
                continue;
            };
            let strip = *shared.strip.lock().unwrap();
            match (strip, &watched) {
                (None, _) => watched = None,
                (Some(s), Some((w, _))) if *w == s => {}
                (Some(s), _) => {
                    watched = Some((s, read(screen, readable, screen_size, s)?));
                    shared.ready.store(true, Ordering::Release);
                    continue;
                }
            }
            if let (true, Some((s, before))) = (presented != 0, &watched) {
                let now = read(screen, readable, screen_size, *s)?;
                let inked = now
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(before.as_chunks::<4>().0)
                    .filter(|(a, b)| (0..3).any(|c| a[c].abs_diff(b[c]) > INKED))
                    .count();
                shared.frames.lock().unwrap().push((presented, inked));
            }
        }
        Ok(())
    }
}

fn pen_at(at: (f32, f32), flags: POINTER_FLAGS, touching: bool) -> POINTER_TYPE_INFO {
    POINTER_TYPE_INFO {
        r#type: PT_PEN,
        Anonymous: POINTER_TYPE_INFO_0 {
            penInfo: POINTER_PEN_INFO {
                pointerInfo: info(PT_PEN, 0, at, flags),
                penMask: PEN_MASK_PRESSURE,
                pressure: if touching { 512 } else { 0 },
                ..Default::default()
            },
        },
    }
}

/// The samples of one run turning at `turn` (none where the pen sends
/// nothing), and which one is the first after the turn (for `Silent`, the
/// last before it).
fn samples(case: Case, turn: (f32, f32)) -> (Vec<Option<POINTER_TYPE_INFO>>, usize) {
    let step = SPEED * (FRAME_MS / 1000.0) as f32;
    let (tx, ty) = turn;
    let mut out = Vec::new();
    let start = (tx - step * BEFORE_TURN as f32, ty);
    for _ in 0..HOVER {
        out.push(Some(pen_at(
            start,
            POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE,
            false,
        )));
    }
    for k in 0..=BEFORE_TURN {
        let at = (start.0 + step * k as f32, ty);
        out.push(Some(pen_at(at, in_contact(k == 0), true)));
    }
    let mark = match case {
        Case::Silent => out.len() - 1,
        _ => out.len(),
    };
    let after: Vec<Option<(f32, f32)>> = match case {
        Case::Reverse => (1..=15).map(|k| Some((tx - step * k as f32, ty))).collect(),
        Case::Corner => (1..=15).map(|k| Some((tx, ty + step * k as f32))).collect(),
        Case::Stop => (0..40).map(|_| Some(turn)).collect(),
        Case::Silent => (0..40).map(|_| None).collect(),
    };
    let end = after.iter().rev().flatten().next().copied().unwrap_or(turn);
    for at in after {
        out.push(at.map(|at| pen_at(at, in_contact(false), true)));
    }
    out.push(Some(pen_at(
        end,
        POINTER_FLAG_UP | POINTER_FLAG_INRANGE,
        false,
    )));
    for _ in 0..HOVER {
        out.push(Some(pen_at(
            end,
            POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE,
            false,
        )));
    }
    out.push(Some(pen_at(end, POINTER_FLAG_UPDATE, false)));
    (out, mark)
}

/// What one run saw.
struct Seen {
    /// Milliseconds from the mark to the first picture without ink past the
    /// turn; none when no picture showed any.
    cleared: Option<f64>,
    /// The most pixels past the turn that were ink.
    most: usize,
    /// Milliseconds between one picture of the screen and the next.
    frames: Vec<f64>,
    /// Each picture from shortly before the mark on: milliseconds from the
    /// mark, and pixels past the turn that were ink.
    around: Vec<(f64, usize)>,
}

/// One run.
fn run(
    shared: &Shared,
    case: Case,
    turn: (f32, f32),
    freq: f64,
    stamped: bool,
) -> Result<Seen, String> {
    let (frames, mark) = samples(case, turn);
    let strip = Strip {
        left: turn.0 as i32 + STRIP_GAP,
        top: turn.1 as i32 - STRIP.1 as i32 / 2,
    };
    for corner in [(0, 0), (STRIP.0 as i32, STRIP.1 as i32)] {
        let p = POINT {
            x: strip.left + corner.0,
            y: strip.top + corner.1,
        };
        if !app_at(p) {
            return Err(format!("the app is not at ({}, {})", p.x, p.y));
        }
    }
    shared.ready.store(false, Ordering::Release);
    *shared.strip.lock().unwrap() = Some(strip);
    let waited = std::time::Instant::now();
    while !shared.ready.load(Ordering::Acquire) {
        if waited.elapsed() > Duration::from_secs(3) {
            return Err("no picture of the screen came".into());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let pen = Device::new(PT_PEN, 1);
    let frame_ticks = FRAME_MS / 1000.0 * freq;
    let start = now();
    let mut sent = Vec::with_capacity(frames.len());
    for (k, f) in frames.iter().enumerate() {
        let due = start + (k as f64 * frame_ticks) as i64;
        while now() < due {
            std::hint::spin_loop();
        }
        if let Some(f) = f {
            let at = unsafe { f.Anonymous.penInfo.pointerInfo.ptPixelLocation };
            if !app_at(at) {
                return Err(format!("the app is not at ({}, {})", at.x, at.y));
            }
            // Stamped as the input stack stamps a digitizer's samples.
            let mut f = *f;
            let t = now();
            if stamped {
                f.Anonymous.penInfo.pointerInfo.PerformanceCount = t as u64;
            }
            sent.push(t);
            pen.send(std::slice::from_ref(&f));
        } else {
            sent.push(now());
        }
    }
    drop(pen);
    std::thread::sleep(Duration::from_millis(300));
    *shared.strip.lock().unwrap() = None;
    let marked = sent[mark];
    let seen: Vec<(i64, usize)> = std::mem::take(&mut *shared.frames.lock().unwrap())
        .into_iter()
        .filter(|(t, _)| *t >= start)
        .collect();
    summarize(&seen, marked, freq)
}

fn summarize(seen: &[(i64, usize)], marked: i64, freq: f64) -> Result<Seen, String> {
    let Some(&(_, last)) = seen.last().filter(|(presented, _)| *presented >= marked) else {
        return Err("no new desktop frame after the turn".into());
    };
    let ms = |ticks: i64| ticks as f64 / freq * 1000.0;
    let most = seen
        .iter()
        .map(|(_, n)| n.saturating_sub(last))
        .max()
        .unwrap_or(0);
    let frames = seen.windows(2).map(|w| ms(w[1].0 - w[0].0)).collect();
    let around = seen
        .iter()
        .map(|(t, n)| (ms(t - marked), *n))
        .filter(|(t, _)| (-40.0..120.0).contains(t))
        .collect();
    // The picture after the last one with ink past the turn; the last one
    // of all, once the pen has lifted, has none.
    let cleared = seen
        .iter()
        .rposition(|(_, n)| *n > last + SPECKS)
        .map(|inked| ms(seen[inked + 1].0 - marked));
    Ok(Seen {
        cleared,
        most,
        frames,
        around,
    })
}

pub(super) fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    // `--frames` lists the pictures around each turn.
    let trace = args.iter().any(|a| a == "--frames");
    // `--unstamped` sends samples without the time a digitizer's carry.
    let stamped = !args.iter().any(|a| a == "--unstamped");
    args.retain(|a| !a.starts_with("--"));
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let (sw, sh) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    let number = |k: usize, or: i32| args.get(k).and_then(|a| a.parse().ok()).unwrap_or(or);
    let runs = number(0, 5).max(1) as usize;
    let (cx, cy) = (number(1, sw / 2) as f32, number(2, sh / 2) as f32);
    let freq = frequency();
    let shared = Arc::new(Shared::default());
    let watcher = {
        let shared = shared.clone();
        let at = POINT {
            x: cx as i32,
            y: cy as i32,
        };
        std::thread::spawn(move || capture(&shared, at))
    };
    let lines = Case::ALL.len() * runs;
    let top = cy - 20.0 * (lines - 1) as f32;
    let mut line = 0;
    let mut failed = false;
    let mut frames = Vec::new();
    println!("{runs} runs of each, writing at {SPEED} px/s, a sample every {FRAME_MS} ms");
    'cases: for case in Case::ALL {
        let mut times = Vec::new();
        for _ in 0..runs {
            let turn = (cx + 150.0, top + 40.0 * line as f32);
            line += 1;
            match run(&shared, case, turn, freq, stamped) {
                Ok(seen) => {
                    frames.extend(seen.frames);
                    if trace {
                        let list: Vec<String> = seen
                            .around
                            .iter()
                            .map(|(t, n)| format!("{t:.1}:{n}"))
                            .collect();
                        println!("          {}", list.join(" "));
                    }
                    match seen.cleared {
                        Some(ms) => {
                            println!(
                                "{:>8}: {ms:5.1} ms (ink in up to {} pixels past the turn)",
                                case.name(),
                                seen.most
                            );
                            times.push(ms);
                        }
                        None => println!("{:>8}: no ink past the turn", case.name()),
                    }
                }
                Err(e) => {
                    eprintln!("stopped: {e}");
                    failed = true;
                    break 'cases;
                }
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        if !times.is_empty() {
            times.sort_by(f64::total_cmp);
            let median = times[times.len() / 2];
            println!(
                "{:>8}: median {median:.1} ms, {:.1} to {:.1}",
                case.name(),
                times[0],
                times[times.len() - 1]
            );
        }
    }
    if !frames.is_empty() {
        frames.sort_by(f64::total_cmp);
        println!(
            "a new picture of the screen every {:.1} ms (median)",
            frames[frames.len() / 2]
        );
    }
    shared.stop.store(true, Ordering::Relaxed);
    match watcher.join() {
        Ok(Err(e)) => {
            eprintln!("screen capture failed: {e}");
            failed = true;
        }
        Err(_) => failed = true,
        Ok(Ok(())) => {}
    }
    if failed {
        std::process::exit(3);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_a_strip_on_displays_with_negative_origins() {
        let origin = POINT { x: -100, y: -200 };
        let strip = Strip {
            left: -93,
            top: -189,
        };
        for (rotation, expected) in [
            (DXGI_MODE_ROTATION_IDENTITY, (7, 11, 47, 24)),
            (DXGI_MODE_ROTATION_ROTATE90, (11, 33, 24, 73)),
            (DXGI_MODE_ROTATION_ROTATE180, (73, 56, 113, 69)),
            (DXGI_MODE_ROTATION_ROTATE270, (96, 7, 109, 47)),
        ] {
            let region = texture_box(strip, origin, (120, 80), rotation).unwrap();
            assert_eq!(
                (region.left, region.top, region.right, region.bottom),
                expected
            );
        }
        assert!(texture_box(strip, origin, (120, 40), DXGI_MODE_ROTATION_ROTATE90).is_none());
    }

    #[test]
    fn requires_a_frame_after_the_turn_to_report_no_extra_ink() {
        assert!(summarize(&[], 10, 1000.0).is_err());
        assert!(summarize(&[(9, 0)], 10, 1000.0).is_err());
        assert!(summarize(&[(11, 0)], 10, 1000.0).unwrap().cleared.is_none());
        assert_eq!(
            summarize(&[(9, 8), (11, 1)], 10, 1000.0).unwrap().cleared,
            Some(1.0)
        );
    }
}
