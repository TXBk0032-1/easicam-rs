//! Command-line entry point.
//!
//! - `easicam resident`  run the resident process (pipe server + main loop)
//! - `easicam show`      launcher: show the window, starting or restarting the resident process as needed
//! - `easicam status`    probe the resident process
//! - `easicam release`   ask the resident process to release the camera
//! - `easicam quit`      ask the resident process to exit
//! - `easicam probe`     list cameras, then open the presenter and time 60 frames
//!
//! The resident process drives the real presenter window and Media Foundation capture
//! ([`easicam::platform::LivePlatform`]).
//! The binary is Windows-only; on other platforms `main` only prints a message.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("easicam runs on Windows only");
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

        // Bind before starting anything else, so a second resident process fails here
        // with a clear error instead of exiting from a background thread.
        let listener = pipe::bind(&pipe::pipe_name()?)?;

        // Start serving the pipe BEFORE creating the platform (which starts the UI thread).
        // This way, the launcher's watchdog can connect immediately after spawn.
        thread::spawn(move || listener.serve(req_tx));

        // Now safe to create the platform and UI thread.
        let settings = easicam::storage::Store::read_settings()?;
        let platform = LivePlatform::new_with_settings(inbox_tx.clone(), settings)?;
        let bridge_inbox = inbox_tx.clone();
        thread::spawn(move || resident::forward_pipe(req_rx, bridge_inbox));
        drop(inbox_tx);

        Resident::new(platform).run(&inbox_rx);
        Ok(())
    }

    /// Diagnostics on real hardware: every camera MF sees, then the presenter's formats
    /// and the measured frame rate of the chosen one. Frames are not kept.
    fn probe() -> windows::core::Result<String> {
        use easicam::mf::{self, Camera, MfThread, Read};
        use std::time::Instant;
        let _mf = MfThread::init()?;
        let devices = mf::enumerate()?;
        for d in &devices {
            println!(
                "camera {:?} model={:?}
  {}",
                d.name, d.model, d.link
            );
        }
        let Some(dev) = devices.into_iter().find(|d| d.model.is_some()) else {
            return Ok("no supported presenter".into());
        };
        for f in mf::formats(&dev)? {
            println!(
                "  {:?} {}x{} {}/{}",
                f.subtype, f.width, f.height, f.fps_num, f.fps_den
            );
        }
        let t0 = Instant::now();
        let cam = Camera::open(&dev, None, true)?;
        println!(
            "opened in {:?}: native {:?}, output {}x{}",
            t0.elapsed(),
            cam.native,
            cam.width,
            cam.height
        );
        let mut buf = vec![0u8; cam.frame_len()];
        let (mut frames, mut empty) = (0u32, 0u32);
        let mut first = None;
        let t1 = Instant::now();
        while frames < 60 {
            match cam.read(&mut buf) {
                Read::Frame => {
                    frames += 1;
                    first.get_or_insert_with(|| t1.elapsed());
                }
                Read::Nothing => empty += 1,
                Read::Lost => return Ok(format!("lost after {frames} frames")),
            }
        }
        let first = first.unwrap_or_default();
        let fps = (frames - 1) as f64 / (t1.elapsed() - first).as_secs_f64();
        let mean = buf
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| p[1] as u64)
            .sum::<u64>()
            / (buf.len() / 4) as u64;
        Ok(format!(
            "first frame {first:?}, {fps:.1} fps, {empty} empty reads, mean green {mean}"
        ))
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

    /// Send one command to a running resident process, if there is one.
    fn send_to_resident(cmd: Command) -> io::Result<bool> {
        match watchdog::probe(PING_TIMEOUT)? {
            Probe::Alive(mut file) => {
                ipc::write_command(&mut file, cmd)?;
                if cmd == Command::Release {
                    let (reply, answer) = channel();
                    thread::spawn(move || {
                        let _ = reply.send(ipc::read_frame(&mut file));
                    });
                    match answer.recv_timeout(std::time::Duration::from_secs(5)) {
                        Ok(Ok(Some(Ok(Command::Pong)))) => {}
                        _ => {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "camera release was not acknowledged",
                            ));
                        }
                    }
                }
                Ok(true)
            }
            Probe::NoServer => Ok(false),
            Probe::Unresponsive { pid } => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("resident process is not responding (pid {pid:?})"),
            )),
        }
    }

    pub fn main() -> ExitCode {
        easicam::diagnostics::install_panic_hook();
        let result = match std::env::args().nth(1).as_deref() {
            Some("resident") => run_resident().map(|_| "resident stopped".to_string()),
            None | Some("show") => {
                watchdog::launch(spawn_resident, PING_TIMEOUT).map(|o| format!("{o:?}"))
            }
            Some("status") => watchdog::probe(PING_TIMEOUT).map(|p| match p {
                Probe::Alive(_) => "alive".to_string(),
                Probe::NoServer => "not running".to_string(),
                Probe::Unresponsive { pid } => format!("unresponsive (pid {pid:?})"),
            }),
            Some("release") => send_to_resident(Command::Release)
                .map(|sent| if sent { "released" } else { "not running" }.to_string()),
            Some("quit") => send_to_resident(Command::Quit)
                .map(|sent| if sent { "quit sent" } else { "not running" }.to_string()),
            Some("probe") => probe().map_err(|e| io::Error::other(e.to_string())),
            _ => {
                eprintln!("usage: easicam <resident|show|status|release|quit|probe>");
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
