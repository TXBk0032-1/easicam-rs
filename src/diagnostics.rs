//! Event-driven, bounded diagnostics kept separately from the photo tree.

use std::fmt::Display;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Mutex, Once};

const FILE_LIMIT: u64 = 5 * 1024 * 1024;
const MESSAGE_LIMIT: usize = 64 * 1024;
static LOG_LOCK: Mutex<()> = Mutex::new(());
static PANIC_HOOK: Once = Once::new();

/// Appends one timestamped event. Logging failures never interrupt the caller.
pub fn record(message: impl Display) {
    let mut message = message.to_string();
    if message.len() > MESSAGE_LIMIT {
        let mut end = MESSAGE_LIMIT;
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        message.truncate(end);
        message.push_str(" [truncated]");
    }
    // Keep one event on one line, including panic messages and device names.
    let message = message.replace('\r', "\\r").replace('\n', "\\n");
    let line = format!(
        "{} pid={} {}\n",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f %:z"),
        std::process::id(),
        message
    );
    let _guard = match LOG_LOCK.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let _ = append(line.as_bytes());
}

/// Installs once and preserves the previous hook's stderr/debugger reporting.
pub fn install_panic_hook() {
    PANIC_HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            record(format_args!("panic: {info}"));
            previous(info);
        }));
    });
}

fn directory() -> Option<PathBuf> {
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return Some(PathBuf::from(appdata).join("easicam").join("logs"));
    }
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE").map(|profile| {
            PathBuf::from(profile)
                .join("AppData")
                .join("Roaming")
                .join("easicam")
                .join("logs")
        })
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state"))
            })
            .map(|state| state.join("easicam/logs"))
    }
}

fn append(line: &[u8]) -> io::Result<()> {
    let Some(directory) = directory() else {
        return Ok(());
    };
    fs::create_dir_all(&directory)?;
    let current = directory.join("current.log");
    let previous = directory.join("previous.log");
    let length = match fs::metadata(&current) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
        Err(error) => return Err(error),
    };
    if length.saturating_add(line.len() as u64) > FILE_LIMIT {
        match fs::remove_file(&previous) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        fs::rename(&current, &previous)?;
    }
    let mut output = OpenOptions::new().create(true).append(true).open(current)?;
    output.write_all(line)
}
