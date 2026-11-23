//! Command-line entry point.
//!
//! - `easicam resident`  run the resident process (pipe server + main loop)
//! - `easicam show`      launcher: show the window, starting or restarting the resident process as needed
//! - `easicam status`    probe the resident process
//! - `easicam release`   ask the resident process to release the camera
//! - `easicam quit`      ask the resident process to exit
//! - `easicam probe [WxH] [--native|--upload]` list cameras, then stream the presenter for 10 s from a cold
//!   start: frame rate, brightness over time and how far frames fall behind; with
//!   `--native`, only the device's own rate, without decoding; with `--upload`, no
//!   camera: how fast this GPU takes frames of that size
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

    /// Diagnostics on real hardware: every camera MF sees, the presenter's formats,
    /// then ten seconds of the format the app would stream (or `size`, as `WxH`)
    /// from a cold start: frame rate, mean brightness and how far frames fall
    /// behind, to see how fast auto exposure settles. Frames are not kept.
    fn probe(size: Option<&str>, native: bool, upload: bool) -> windows::core::Result<String> {
        use easicam::mf::{self, Camera, MfThread, Read};
        use std::time::{Duration, Instant};
        let bad_size = || {
            windows::core::Error::new(
                windows::Win32::Foundation::E_INVALIDARG,
                "size is WxH, e.g. 1920x1080",
            )
        };
        let size = match size {
            Some(s) => {
                let (w, h) = s.split_once('x').ok_or_else(bad_size)?;
                Some((
                    w.parse().map_err(|_| bad_size())?,
                    h.parse().map_err(|_| bad_size())?,
                ))
            }
            None => None,
        };
        if upload {
            // The GPU only: no camera is opened.
            let (w, h) = size.unwrap_or((3264, 2448));
            for line in easicam::live_texture::benchmark(w, h, 40)? {
                println!("{line}");
            }
            return Ok("upload benchmark done".into());
        }
        let settings = easicam::storage::Store::read_settings().unwrap_or_default();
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
        let resolution = size.or(settings.resolution);
        println!(
            "settings: resolution {:?}, prefer high frame rate {}",
            settings.resolution, settings.prefer_high_frame_rate
        );
        if native {
            let run = mf::probe_native(
                &dev,
                resolution,
                settings.prefer_high_frame_rate,
                Duration::from_secs(10),
            )?;
            let fps = run.frames.saturating_sub(1) as f64 / run.span.as_secs_f64().max(1e-9);
            // Time WIC, which the app decodes MJPEG with, on the kept frames.
            if run.format.subtype == easicam::camera::Subtype::Mjpeg && !run.kept.is_empty() {
                let (w, h) = (run.format.width, run.format.height);
                let wic = easicam::mjpeg::Wic::new()?;
                let mut out = vec![0; w as usize * h as usize * 4];
                let t = Instant::now();
                let decoded = run
                    .kept
                    .iter()
                    .filter(|jpeg| wic.decode(jpeg, w, h, &mut out).unwrap_or(false))
                    .count();
                println!(
                    "WIC decoded {decoded} of {} kept frames to BGRA, {:.1} ms per frame",
                    run.kept.len(),
                    t.elapsed().as_secs_f64() * 1000.0 / run.kept.len() as f64
                );
            }
            return Ok(format!(
                "native {:?} {}x{} @ {}/{}: {} frames, {fps:.1} fps, {:.0} KiB per frame, undecoded",
                run.format.subtype,
                run.format.width,
                run.format.height,
                run.format.fps_num,
                run.format.fps_den,
                run.frames,
                run.bytes as f64 / run.frames.max(1) as f64 / 1024.0
            ));
        }
        let t0 = Instant::now();
        let cam = Camera::open(&dev, resolution, settings.prefer_high_frame_rate)?;
        println!(
            "opened in {:?}: native {:?}, output {}x{}",
            t0.elapsed(),
            cam.native,
            cam.width,
            cam.height
        );
        // Mean Rec.601 luma of every 61st pixel (odd, so it does not lock onto columns).
        let luma = |buf: &[u8]| {
            let px = buf.as_chunks::<4>().0;
            let (sum, n) = px.iter().step_by(61).fold((0u64, 0u64), |(s, n), p| {
                (
                    s + (29 * p[0] as u64 + 150 * p[1] as u64 + 77 * p[2] as u64) / 256,
                    n + 1,
                )
            });
            sum as f64 / n.max(1) as f64
        };
        const RUN: Duration = Duration::from_secs(10);
        const ROW: Duration = Duration::from_millis(250);
        let mut buf = vec![0u8; cam.frame_len()];
        let mut stamp = 0i64;
        let mut first: Option<(Duration, i64)> = None;
        let mut seen: Vec<(f64, f64)> = Vec::new();
        let (mut frames, mut empty, mut row_frames) = (0u32, 0u32, 0u32);
        let mut next_row = ROW;
        println!("   time  fps  luma  behind");
        let t1 = Instant::now();
        let mut read_time = Duration::ZERO;
        while t1.elapsed() < RUN {
            let read_started = Instant::now();
            let read = cam.read_stamped(&mut buf, &mut stamp);
            read_time += read_started.elapsed();
            match read {
                Read::Frame => {
                    let at = t1.elapsed();
                    frames += 1;
                    row_frames += 1;
                    let (t_first, s_first) = *first.get_or_insert((at, stamp));
                    // Wall time minus sample time since the first frame: grows when
                    // frames queue up instead of arriving fresh.
                    let behind =
                        (at - t_first).as_secs_f64() * 1000.0 - (stamp - s_first) as f64 / 10_000.0;
                    let y = luma(&buf);
                    seen.push((at.as_secs_f64(), y));
                    if at >= next_row {
                        println!(
                            "  {:5.2}s {:4.1} {:5.1} {:+6.0}ms",
                            at.as_secs_f64(),
                            row_frames as f64 / ROW.as_secs_f64(),
                            y,
                            behind
                        );
                        row_frames = 0;
                        while next_row <= at {
                            next_row += ROW;
                        }
                    }
                }
                Read::Nothing => empty += 1,
                Read::Lost => return Ok(format!("lost after {frames} frames")),
            }
        }
        let Some((t_first, _)) = first else {
            return Ok(format!("no frame in {RUN:?}, {empty} empty reads"));
        };
        let fps = (frames - 1) as f64 / (t1.elapsed() - t_first).as_secs_f64();
        // Settled: from when on every frame stays within 3 of the last second's mean.
        let end = seen.last().map_or(0.0, |s| s.0);
        let tail: Vec<f64> = seen
            .iter()
            .filter(|s| s.0 >= end - 1.0)
            .map(|s| s.1)
            .collect();
        let fin = tail.iter().sum::<f64>() / tail.len() as f64;
        let settled = seen
            .iter()
            .rposition(|s| (s.1 - fin).abs() > 3.0)
            .map_or(seen[0].0, |i| seen.get(i + 1).map_or(end, |s| s.0));
        // ReadSample blocks for the device and decodes; the copy converts to BGRA.
        let per_frame = |d: Duration| d.as_secs_f64() * 1000.0 / frames as f64;
        let convert = cam.convert_time.get();
        println!(
            "per frame: {:.1} ms in read, of which {:.1} ms decoding or converting to BGRA",
            per_frame(read_time),
            per_frame(convert)
        );
        Ok(format!(
            "first frame {t_first:?}, {fps:.1} fps, {empty} empty reads, final luma {fin:.1}, settled at {settled:.2}s"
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
            Probe::Busy => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "resident process is busy (every pipe instance is taken)",
            )),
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
                Probe::Busy => "busy".to_string(),
                Probe::Unresponsive { pid } => format!("unresponsive (pid {pid:?})"),
            }),
            Some("release") => send_to_resident(Command::Release)
                .map(|sent| if sent { "released" } else { "not running" }.to_string()),
            Some("quit") => send_to_resident(Command::Quit)
                .map(|sent| if sent { "quit sent" } else { "not running" }.to_string()),
            Some("probe") => {
                let rest: Vec<String> = std::env::args().skip(2).collect();
                let native = rest.iter().any(|a| a == "--native");
                let upload = rest.iter().any(|a| a == "--upload");
                let size = rest.iter().find(|a| !a.starts_with("--"));
                probe(size.map(String::as_str), native, upload)
                    .map_err(|e| io::Error::other(e.to_string()))
            }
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
