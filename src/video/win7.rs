//! Win7 用 Source Reader 取帧，以单调时钟驱动播放。

#[cfg(test)]
use super::reader_poster as probe;
use super::win7_audio::Audio;
use super::win7_frames::VideoReader;
use super::{Control, POLL, Slots, failed, seek_target};
use std::io;
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Instant;

const TICKS_PER_SECOND: f64 = 10_000_000.0;

fn ticks(seconds: f64) -> i64 {
    (seconds * TICKS_PER_SECOND).round() as i64
}

struct Clock {
    rate: f64,
    position: i64,
    started: Option<Instant>,
}

impl Clock {
    fn position(&self) -> i64 {
        self.position.saturating_add(
            self.started
                .map_or(0, |start| ticks(start.elapsed().as_secs_f64() * self.rate)),
        )
    }

    fn set_playing(&mut self, playing: bool) {
        if playing != self.started.is_some() {
            self.position = self.position();
            self.started = playing.then(Instant::now);
        }
    }

    fn seek(&mut self, position: i64) {
        self.position = position;
        self.started = self.started.map(|_| Instant::now());
    }
}

fn audio_step(audio: &mut Option<Audio>, run: impl FnOnce(&mut Audio) -> io::Result<()>) {
    if let Some(output) = audio
        && let Err(error) = run(output)
    {
        crate::diagnostic!("Win7 音频：{error}");
        *audio = None;
    }
}

pub(super) fn play(
    path: &Path,
    volume: f64,
    rx: &Receiver<Control>,
    slots: &Slots,
    wake: &(impl Fn() + ?Sized),
) -> io::Result<()> {
    let mut reader = VideoReader::open(path, super::PAGE)?;
    let mut pending = reader.next_frame()?;
    if pending.is_none() {
        return Err(failed("没有视频画面"));
    }
    let duration = reader.info().duration.as_secs_f64();
    let mut audio = match Audio::open(path, volume) {
        Ok(audio) => audio,
        Err(error) => {
            crate::diagnostic!("Win7 音频：{error}");
            None
        }
    };
    {
        let mut status = slots.status.lock().unwrap();
        status.ready = true;
        status.duration = duration;
    }
    wake();

    let mut clock = Clock {
        rate: 1.,
        position: 0,
        started: None,
    };
    let mut last_pts = 0;
    let mut eof = false;
    loop {
        let mut order = match rx.recv_timeout(POLL) {
            Ok(order) => Some(order),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        let mut seek = None;
        let mut playing = clock.started.is_some();
        while let Some(command) = order {
            match command {
                Control::Play => playing = true,
                Control::Pause => playing = false,
                Control::Seek(seconds) => {
                    if let Some(seconds) = seek_target(seconds, duration) {
                        seek = Some(ticks(seconds));
                    }
                }
                Control::Rate(rate) => {
                    if audio.as_mut().is_none_or(|a| a.set_rate(rate).is_ok()) {
                        clock.seek(clock.position());
                        clock.rate = rate;
                    } else {
                        *slots.warning.lock().unwrap() = Some(("音频设备不支持此倍速", clock.rate));
                        wake();
                    }
                }
                Control::Step(forward) => {
                    playing = false;
                    seek = Some(reader.adjacent_pts(seek.unwrap_or(last_pts), forward)?);
                }
                Control::Volume(volume) => {
                    if let Some(audio) = &mut audio {
                        audio.set_volume(volume);
                    }
                }
            }
            order = rx.try_recv().ok();
        }

        let mut frame = None;
        if let Some(target) = seek {
            clock.set_playing(false);
            audio_step(&mut audio, |audio| audio.set_playing(false));
            audio_step(&mut audio, |audio| audio.seek(target));
            reader.seek(target)?;
            pending = reader.next_frame()?;
            eof = pending.is_none();
            if let Some((pts, picture)) = pending.take() {
                last_pts = pts;
                frame = Some(picture);
            }
            clock.seek(target);
        }
        if playing != clock.started.is_some() {
            audio_step(&mut audio, |audio| audio.set_playing(playing));
            clock.set_playing(playing);
        }
        if playing {
            audio_step(&mut audio, Audio::pump);
            // 预读一帧，落后时每轮赶最多三帧，让控制消息优先。
            for _ in 0..3 {
                if pending.is_none() && !eof {
                    pending = reader.next_frame()?;
                    eof = pending.is_none();
                }
                if pending
                    .as_ref()
                    .is_none_or(|(pts, _)| *pts > clock.position())
                {
                    break;
                }
                if let Some((pts, picture)) = pending.take() {
                    last_pts = pts;
                    frame = Some(picture);
                }
            }
        }

        let position = clock.position();
        let end = if duration > 0.0 {
            ticks(duration).max(last_pts)
        } else {
            last_pts
        };
        let ended = playing
            && eof
            && position >= end
            && (duration > 0.0 || audio.as_ref().is_none_or(Audio::is_drained));
        if ended {
            clock.set_playing(false);
            audio_step(&mut audio, |audio| audio.set_playing(false));
            audio_step(&mut audio, |audio| audio.seek(0));
            reader.seek(0)?;
            pending = reader.next_frame()?;
            eof = pending.is_none();
            last_pts = 0;
            clock.seek(0);
            *slots.frame.lock().unwrap() = None;
            frame = None;
        }
        {
            let mut status = slots.status.lock().unwrap();
            status.position = clock.position() as f64 / TICKS_PER_SECOND;
            if duration > 0.0 {
                status.position = status.position.min(duration);
            }
            if ended {
                status.ends = status.ends.saturating_add(1);
            }
        }
        let has_frame = frame.is_some();
        if has_frame {
            *slots.frame.lock().unwrap() = frame;
        }
        if ended || has_frame || seek.is_some() {
            wake();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::fixture;
    use std::sync::Arc;
    use std::sync::mpsc::channel;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn legacy_backend_probes_seeks_and_rewinds() {
        let root = std::env::temp_dir().join(format!("easicam-win7-video-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("短片.avi");
        fixture::write_avi(&path, 64, 48, 10, 40);
        let mf = crate::mf::MfThread::init().unwrap();
        let (info, poster) = probe(&path, crate::video::PAGE).unwrap();
        assert_eq!((poster.width, poster.height), crate::video::PAGE);
        assert!(info.duration > Duration::from_secs(2));
        assert!(
            poster
                .data
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[0..3] != [0; 3])
        );
        let (thumbnail_info, thumbnail) = probe(&path, crate::video::THUMBNAIL_PAGE).unwrap();
        assert_eq!(thumbnail_info, info);
        assert_eq!(
            (thumbnail.width, thumbnail.height),
            crate::video::THUMBNAIL_PAGE
        );
        let pixel = |x: usize, y: usize| {
            let at = (y * thumbnail.width as usize + x) * 4;
            &thumbnail.data[at..at + 4]
        };
        assert_eq!(pixel(2, 45), [0, 0, 0, 255]);
        assert!(pixel(80, 45)[..3] != [0, 0, 0]);
        drop(mf);

        let (tx, rx) = channel();
        let (wake, notified) = channel();
        let slots = Arc::new(Slots::default());
        let shared = slots.clone();
        let input = path.clone();
        let player = thread::spawn(move || {
            let _mf = crate::mf::MfThread::init().unwrap();
            play(&input, 0.5, &rx, &shared, &|| {
                let _ = wake.send(());
            })
            .unwrap();
        });
        notified.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(slots.status.lock().unwrap().ready);
        let duration = info.duration.as_secs_f64();
        tx.send(Control::Seek(duration - 0.20)).unwrap();
        notified.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(slots.frame.lock().unwrap().is_some());
        assert!(slots.status.lock().unwrap().position >= duration - 0.21);
        tx.send(Control::Play).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while slots.status.lock().unwrap().ends == 0 {
            notified
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
        }
        assert_eq!(slots.status.lock().unwrap().position, 0.0);
        drop(tx);
        player.join().unwrap();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(root).unwrap();
    }
}
