//! Command-line entry point.
//!
//! - `easicam resident`  run the resident process (pipe server + main loop)
//! - `easicam show`      launcher: show the window, starting or restarting the resident process as needed
//! - `easicam status`    probe the resident process
//! - `easicam release`   ask the resident process to release the camera
//! - `easicam quit`      请求常驻进程退出并等待结束
//! - `easicam --debug`  打开展台窗口并开启直播性能统计
//!
//! The resident process drives the real presenter window and Media Foundation capture
//! ([`easicam::platform::LivePlatform`]).
//! Linux 实验版使用桌面系统提供的 GTK 和 GStreamer。

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(any(windows, test))]
mod launch_source;

#[cfg(target_os = "linux")]
mod linux_scan;

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, ExitCode};

    let mut args = std::env::args_os().skip(1);
    let command = args.next();
    let result = match command.as_deref().and_then(|s| s.to_str()) {
        Some("--linux-scan-worker") => Some(linux_scan::run()),
        Some("whiteboard-check") => Some(easicam::whiteboard::check_available()),
        Some("whiteboard-send") => {
            let paths = args
                .by_ref()
                .map(std::path::PathBuf::from)
                .collect::<Vec<_>>();
            Some(easicam::whiteboard::send(&paths))
        }
        _ => None,
    };
    if let Some(result) = result {
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        };
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            eprintln!("无法定位展台程序：{error}");
            return ExitCode::FAILURE;
        }
    };
    // 安装版只从系统目录加载界面；源码树里的构建使用同一份模块。
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let modules = if exe.starts_with(source.join("target")) {
        source.join("src")
    } else {
        std::path::PathBuf::from("/usr/lib/easicam")
    };
    // GTK 端与 Windows 共用完整能力表，避免第二套设备编号逐渐偏离。
    let ids = serde_json::to_string(easicam::camera::PRESENTERS).expect("展台表可序列化");
    let error = Command::new("/usr/bin/python3")
        .arg("-I")
        .env("EASICAM_VERSION", easicam::display_version())
        .arg(modules.join("linux_preview.py"))
        .arg(ids)
        .arg(exe)
        .args(command)
        .args(args)
        .exec();
    eprintln!("无法启动 Linux 展台，请检查系统 Python 3：{error}");
    ExitCode::FAILURE
}

#[cfg(not(any(windows, target_os = "linux")))]
fn main() -> std::process::ExitCode {
    eprintln!("当前系统暂不支持 EasiCam");
    std::process::ExitCode::FAILURE
}

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    win::main()
}

#[cfg(windows)]
mod win {
    use easicam::ipc::{self, Command, Request};
    use easicam::pipe;
    use easicam::platform::LivePlatform;
    use easicam::resident::{self, Msg, Resident};
    use easicam::watchdog::{self, PING_TIMEOUT, Probe};
    use std::io;
    use std::process::{self, ExitCode, Stdio};
    use std::sync::mpsc::channel;
    use std::thread;

    fn run_resident() -> io::Result<()> {
        let (req_tx, req_rx) = channel::<Request>();
        let (inbox_tx, inbox_rx) = channel::<Msg>();

        let name = pipe::pipe_name()?;
        // 即使管道短暂无实例，也要等常驻进程清理完才能创建新实例。
        let _instance = pipe::reserve_instance(&name)?;
        let listener = pipe::bind(&name)?;
        let lifecycle = listener.lifecycle();
        lifecycle.starting();
        thread::spawn(move || listener.serve(req_tx));

        let settings = easicam::storage::Store::read_settings()?;
        let platform = LivePlatform::new_with_settings(inbox_tx.clone(), settings)?;
        let bridge_inbox = inbox_tx.clone();
        thread::spawn(move || resident::forward_pipe(req_rx, bridge_inbox));
        drop(inbox_tx);

        let mut resident = Resident::new(platform);
        lifecycle.ready();
        resident.run_until_shutdown(&inbox_rx, || lifecycle.stopping());
        drop(resident);
        Ok(())
    }

    /// Start `easicam resident` as a detached process, so it survives the launcher exiting.
    fn spawn_resident() -> io::Result<()> {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

        process::Command::new(std::env::current_exe()?)
            .arg("resident")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
            .spawn()?;
        Ok(())
    }

    /// 请常驻进程释放摄像头，等采集线程确认。
    fn release_camera() -> io::Result<bool> {
        match watchdog::probe(PING_TIMEOUT)? {
            Probe::Alive(mut file) => {
                ipc::write_command(&mut file, Command::Release)?;
                let (reply, answer) = channel();
                thread::spawn(move || {
                    let _ = reply.send(ipc::read_frame(&mut file));
                });
                match answer.recv_timeout(std::time::Duration::from_secs(5)) {
                    Ok(Ok(Some(Ok(Command::Pong)))) => Ok(true),
                    _ => Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "camera release was not acknowledged",
                    )),
                }
            }
            Probe::NoServer => Ok(false),
            Probe::Starting(_) => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "resident process is starting",
            )),
            Probe::Stopping(_) => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "resident process is stopping",
            )),
            Probe::Busy => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "resident process is busy (every pipe instance is taken)",
            )),
            Probe::Unresponsive(process) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("resident process is not responding (pid {})", process.id()),
            )),
        }
    }

    pub fn main() -> ExitCode {
        easicam::diagnostics::install_panic_hook();
        let arguments: Vec<_> = std::env::args().skip(1).collect();
        let mut args = arguments.iter();
        let action = args.next().map(String::as_str);
        let legacy = super::launch_source::legacy_command(arguments.iter().map(String::as_str));
        let result = match action {
            Some("resident") => run_resident().map(|_| "resident stopped".to_string()),
            None | Some("show" | "--debug") => {
                let debug =
                    action == Some("--debug") || args.next().map(String::as_str) == Some("--debug");
                watchdog::launch(spawn_resident, PING_TIMEOUT, debug).map(|o| format!("{o:?}"))
            }
            _ if legacy == Some(Command::Show) => {
                watchdog::launch(spawn_resident, PING_TIMEOUT, false).map(|o| format!("{o:?}"))
            }
            _ if action == Some("show-from-whiteboard")
                || legacy == Some(Command::ShowFromWhiteboard) =>
            {
                easicam::diagnostics::record("白板拉起展台");
                watchdog::launch_from_whiteboard(spawn_resident, PING_TIMEOUT)
                    .map(|o| format!("{o:?}"))
            }
            Some("status") => watchdog::probe(PING_TIMEOUT).map(|p| match p {
                Probe::Alive(_) => "alive".to_string(),
                Probe::Starting(_) => "starting".to_string(),
                Probe::Stopping(_) => "stopping".to_string(),
                Probe::NoServer => "not running".to_string(),
                Probe::Busy => "busy".to_string(),
                Probe::Unresponsive(process) => format!("unresponsive (pid {})", process.id()),
            }),
            Some("release") => release_camera()
                .map(|sent| if sent { "released" } else { "not running" }.to_string()),
            Some("prepare-upgrade") => match watchdog::prepare_upgrade() {
                Ok(true) => Ok("ready for upgrade".to_string()),
                Ok(false) => return ExitCode::from(10),
                Err(e) => Err(e),
            },
            Some("quit") => watchdog::quit().map(|sent| {
                if sent {
                    "resident stopped"
                } else {
                    "not running"
                }
                .to_string()
            }),
            _ => {
                eprintln!(
                    "usage: easicam [show] [--debug] | easicam -from <en5|en3|en3C|default> | easicam <show-from-whiteboard|resident|status|release|quit|prepare-upgrade>"
                );
                return ExitCode::from(2);
            }
        };

        match result {
            Ok(msg) => {
                easicam::diagnostics::record(&msg);
                println!("{msg}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                easicam::diagnostics::record(format_args!("error: {e}"));
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        }
    }
}
