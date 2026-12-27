//! Core logic for the resident presenter process.
//!
//! Platform-independent: the device lifecycle state machine ([`state`]), the main
//! loop ([`resident`]), the control-pipe wire format ([`ipc`]) and the bounded frame
//! buffer pool ([`pool`]).
//!
//! Windows-only: the named-pipe server (`pipe`) and the launcher watchdog
//! (`watchdog`). Media Foundation capture (`mf`), the
//! presenter window and renderer (`view`) and the platform layer tying them to the main
//! loop (`platform`).

/// 预发布展示名沿用 alpha0.1 的编号习惯，包版本继续使用 Cargo 的完整版本号。
pub fn display_version() -> String {
    let version = env!("CARGO_PKG_VERSION");
    match version.strip_prefix("0.1.0-alpha.") {
        Some(number) => format!("alpha0.{number}"),
        None => version.to_owned(),
    }
}

pub mod camera;
pub mod canvas;
#[cfg(any(windows, test))]
mod denoise;
#[cfg(any(windows, test))]
mod device_path;
pub mod diagnostics;
pub mod doc_scan;
pub mod enhance;
#[cfg(any(windows, test))]
mod frame_layout;
pub mod icons;
pub mod ink_predict;
pub mod ipc;
pub mod layout;
#[cfg(any(windows, test))]
mod pending_io;
pub mod perf;
pub mod photo_gallery;
pub mod pool;
pub mod resident;
pub mod session;
#[cfg(any(windows, test))]
mod software_focus;
pub mod state;
#[cfg(any(windows, test))]
pub mod still;
pub mod storage;
pub mod theme;
pub mod touch;
pub mod ui;
pub mod whiteboard;
pub mod yuy2;

#[cfg(test)]
mod test_rng;

#[macro_export]
macro_rules! diagnostic {
    ($($argument:tt)*) => {{
        let message = format!($($argument)*);
        $crate::diagnostics::record(&message);
        eprintln!("{message}");
    }};
}

#[cfg(windows)]
pub mod device_control;
#[cfg(windows)]
pub mod device_keys;
#[cfg(windows)]
pub mod dialogs;
#[cfg(windows)]
pub mod live_texture;
#[cfg(windows)]
pub mod mf;
#[cfg(windows)]
pub mod mjpeg;
#[cfg(windows)]
mod pdf;
#[cfg(windows)]
pub mod pipe;
#[cfg(windows)]
pub mod platform;
#[cfg(windows)]
pub mod render_canvas;
#[cfg(windows)]
pub mod video;
#[cfg(windows)]
pub mod view;
#[cfg(windows)]
pub mod watchdog;
#[cfg(windows)]
mod win_compat;
