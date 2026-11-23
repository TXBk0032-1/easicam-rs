//! The scan's image work on a thread of its own, so the window keeps drawing
//! and taking ink while a picture is looked at or cleaned up.
//!
//! Every job carries a ticket; the window drops answers to tickets it no
//! longer waits for (the scan was left or started again).

use super::{Kind, Pixels, Quad, detect, enhance, rectify};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::{self, JoinHandle};

pub enum Job {
    /// Look for the sheet in a camera picture.
    Detect(Pixels),
    /// Straighten and clean up `quad` of the picture.
    Enhance(Pixels, Quad, Kind),
}

pub enum Done {
    /// The sheet found, if any, and the picture looked at, handed back.
    Detected(Option<Quad>, Pixels),
    /// The cleaned-up sheet; none when the corners made no sheet.
    Enhanced(Option<Pixels>),
}

pub struct Worker {
    tx: Option<Sender<(u64, Job)>>,
    rx: Receiver<(u64, Done)>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    /// Start the thread; `notify` runs on it after each answer is ready.
    pub fn spawn(notify: impl Fn() + Send + 'static) -> Self {
        let (tx, jobs) = channel::<(u64, Job)>();
        let (out, rx) = channel();
        let thread = thread::Builder::new()
            .name("doc-scan".into())
            .spawn(move || {
                for (ticket, job) in jobs {
                    let done = match job {
                        Job::Detect(picture) => Done::Detected(detect(&picture), picture),
                        Job::Enhance(picture, quad, kind) => Done::Enhanced(
                            rectify(&picture, &quad).map(|flat| enhance(&flat, kind)),
                        ),
                    };
                    if out.send((ticket, done)).is_err() {
                        break;
                    }
                    notify();
                }
            })
            .ok();
        Self {
            tx: Some(tx),
            rx,
            thread,
        }
    }

    /// Queue `job`; false when the thread is gone.
    pub fn submit(&self, ticket: u64, job: Job) -> bool {
        self.thread.is_some()
            && self
                .tx
                .as_ref()
                .is_some_and(|tx| tx.send((ticket, job)).is_ok())
    }

    /// An answer, if one is ready.
    pub fn try_recv(&self) -> Option<(u64, Done)> {
        self.rx.try_recv().ok()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::synth::{self, Sheet};
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn it_looks_and_cleans_up_off_the_calling_thread() {
        let notified = Arc::new(AtomicUsize::new(0));
        let n = notified.clone();
        let worker = Worker::spawn(move || {
            n.fetch_add(1, Ordering::SeqCst);
        });
        let s = Sheet::upright(60.0, 50.0, 260.0, 180.0);
        assert!(worker.submit(7, Job::Detect(synth::picture(400, 300, &s, 1))));
        let wait = || {
            let started = std::time::Instant::now();
            loop {
                if let Some(answer) = worker.try_recv() {
                    return answer;
                }
                assert!(started.elapsed() < Duration::from_secs(30), "no answer");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let (ticket, done) = wait();
        assert_eq!(ticket, 7);
        let Done::Detected(Some(quad), picture) = done else {
            panic!("no sheet");
        };
        assert_eq!((picture.width, picture.height), (400, 300));
        assert!(worker.submit(8, Job::Enhance(picture, quad, Kind::Text)));
        let (ticket, done) = wait();
        assert_eq!(ticket, 8);
        let Done::Enhanced(Some(flat)) = done else {
            panic!("no result");
        };
        assert_eq!((flat.width, flat.height), (260, 180));
        assert_eq!(notified.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_sheet_that_makes_no_sheet_comes_back_empty() {
        let worker = Worker::spawn(|| {});
        let picture = synth::desk(64, 48, 1);
        let line = Quad([(0.0, 0.0), (10.0, 10.0), (20.0, 20.0), (0.0, 20.0)]);
        assert!(worker.submit(1, Job::Enhance(picture, line, Kind::Color)));
        let started = std::time::Instant::now();
        let answer = loop {
            if let Some(a) = worker.try_recv() {
                break a;
            }
            assert!(started.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(matches!(answer, (1, Done::Enhanced(None))));
    }
}
