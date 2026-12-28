//! 主画面独占一条加载通道，侧栏最多两个并发。UI 取走结果前不放开额度。
use super::*;

pub(super) struct Loads {
    full: Sender<Job>,
    thumbs: Sender<Job>,
    threads: Vec<JoinHandle<()>>,
}

impl Loads {
    pub(super) fn spawn(
        out: &Sender<WorkResult>,
        view: ViewHandle,
        closing: &Arc<AtomicBool>,
    ) -> Self {
        let mut threads = Vec::new();
        let mut lane = |count| {
            let (tx, rx) = channel();
            let rx = Arc::new(Mutex::new(rx));
            for _ in 0..count {
                let (tasks, out, closing) = (rx.clone(), out.clone(), closing.clone());
                threads.push(thread::spawn(move || {
                    let _mf = crate::mf::MfThread::init().ok();
                    loop {
                        let job = if count == 1 {
                            match tasks.lock().unwrap().recv_timeout(Duration::from_secs(30)) {
                                Ok(job) => Ok(job),
                                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                                    crate::video::expire_posters();
                                    continue;
                                }
                                Err(_) => break,
                            }
                        } else {
                            tasks.lock().unwrap().recv()
                        };
                        if closing.load(Ordering::Relaxed) {
                            break;
                        }
                        let result = match job {
                            Ok(Job::Load(g, photo)) => {
                                WorkResult::Loaded(g, photo.id, photo.load(false).map(frame_of))
                            }
                            Ok(Job::Thumbnail(g, photo)) => {
                                WorkResult::Thumbnail(g, photo.id, photo.load(true).map(frame_of))
                            }
                            _ => break,
                        };
                        if out.send(result).is_err() {
                            break;
                        }
                        view.post(WM_APP_WORK);
                    }
                }));
            }
            tx
        };
        Self {
            full: lane(1),
            thumbs: lane(2),
            threads,
        }
    }

    pub(super) fn sender(&self, default: &Sender<Job>, class: WorkClass) -> Sender<Job> {
        match class {
            WorkClass::Load => self.full.clone(),
            WorkClass::Thumbnail => self.thumbs.clone(),
            _ => default.clone(),
        }
    }
}
impl Drop for Loads {
    fn drop(&mut self) {
        let _ = self.full.send(Job::Quit);
        for _ in 0..2 {
            let _ = self.thumbs.send(Job::Quit);
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

#[derive(Default)]
pub(super) struct Progress {
    pub(super) current: Mutex<Option<Transfer>>,
    ended: AtomicU64,
}
pub(super) struct Transfer {
    pub(super) generation: u64,
    start: Instant,
    total: usize,
    sizes: Vec<u64>,
    total_bytes: u64,
    done: usize,
    previous: u64,
    copying: u64,
    pub(super) cancelled: bool,
}

impl Transfer {
    pub(super) fn display(&self) -> Option<(String, u8)> {
        let elapsed = self.start.elapsed().as_secs_f64();
        if elapsed < 0.45 || (self.total < 10 && self.total_bytes < 32 * 1024 * 1024) {
            return None;
        }
        let bytes = self.previous.saturating_add(self.copying);
        let fraction = if self.total_bytes == 0 {
            self.done as f64 / self.total.max(1) as f64
        } else {
            bytes as f64 / self.total_bytes as f64
        };
        let percent = (fraction * 100.).clamp(0., 99.) as u8;
        let eta = if elapsed >= 1. && fraction > 0. && fraction < 1. {
            let secs = (elapsed * (1. - fraction) / fraction).ceil() as u64;
            if secs > 90 {
                format!("，约剩 {} 分钟", secs.div_ceil(60))
            } else {
                format!("，约剩 {secs} 秒")
            }
        } else {
            String::new()
        };
        let status = if self.cancelled {
            "正在取消".to_owned()
        } else {
            format!(
                "正在导入 {}/{}  ·  {percent}%{eta}",
                (self.done + 1).min(self.total),
                self.total
            )
        };
        Some((status, percent))
    }
}

impl Progress {
    pub(super) fn expired(&self, generation: u64) -> bool {
        generation <= self.ended.load(Ordering::Acquire)
    }
    pub(super) fn end_session(&self, generation: u64) {
        self.ended.store(generation, Ordering::Release);
        self.cancel(generation);
    }
    pub(super) fn begin(&self, generation: u64, paths: &[PathBuf], stop: &AtomicBool) {
        // 目录在移动盘上时，统计文件大小也可能较慢。先允许用户取消。
        let mut current = self.current.lock().unwrap();
        *current = Some(Transfer {
            generation,
            start: Instant::now(),
            total: paths.len(),
            total_bytes: 0,
            sizes: Vec::new(),
            done: 0,
            previous: 0,
            copying: 0,
            cancelled: self.expired(generation),
        });
        drop(current);
        let mut sizes = Vec::with_capacity(paths.len());
        for path in paths {
            if stop.load(Ordering::Relaxed) || self.cancelled() {
                return;
            }
            sizes.push(path.metadata().map(|m| m.len()).unwrap_or(0));
        }
        let bytes = sizes.iter().copied().fold(0u64, u64::saturating_add);
        if let Some(t) = self.current.lock().unwrap().as_mut() {
            t.total_bytes = bytes;
            t.sizes = sizes;
        }
    }
    pub(super) fn cancel(&self, generation: u64) {
        if let Some(t) = self
            .current
            .lock()
            .unwrap()
            .as_mut()
            .filter(|t| t.generation == generation)
        {
            t.cancelled = true;
        }
    }
    pub(super) fn cancelled(&self) -> bool {
        self.current
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|t| t.cancelled)
    }
    pub(super) fn update(&self, bytes: u64) -> bool {
        let mut lock = self.current.lock().unwrap();
        if let Some(t) = lock.as_mut() {
            t.copying = bytes;
            return !t.cancelled;
        }
        true
    }
    pub(super) fn next(&self, remaining: usize) {
        if let Some(t) = self.current.lock().unwrap().as_mut() {
            while t.done < t.total.saturating_sub(remaining) {
                t.previous = t
                    .previous
                    .saturating_add(t.sizes.get(t.done).copied().unwrap_or(0));
                t.done += 1;
            }
            t.copying = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_is_reserved_for_large_transfers_and_uses_copied_bytes() {
        let mut t = Transfer {
            generation: 1,
            start: Instant::now() - Duration::from_secs(3),
            total: 1,
            sizes: vec![],
            total_bytes: 100,
            done: 0,
            previous: 0,
            copying: 25,
            cancelled: false,
        };
        assert!(t.display().is_none());
        t.total = 10;
        let (text, percent) = t.display().unwrap();
        assert!(text.contains("约剩"));
        assert_eq!(percent, 25);
        t.total = 1;
        t.total_bytes = 32 << 20;
        t.copying = 16 << 20;
        assert_eq!(t.display().unwrap().1, 50);
        t.start = Instant::now();
        assert!(t.display().is_none());
    }

    #[test]
    fn ending_a_session_also_cancels_imports_that_have_not_started() {
        let p = Progress::default();
        let stop = AtomicBool::new(false);
        p.end_session(1);
        p.begin(1, &[], &stop);
        assert!(!p.update(0));
        p.begin(2, &[], &stop);
        p.cancel(1);
        assert!(p.update(0));
        p.cancel(2);
        assert!(!p.update(100));
        p.begin(2, &[], &stop);
        assert!(p.update(0));
    }
}
