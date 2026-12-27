//! 目录、照片、Shell/视频封面和长按预览互不排队。每条通道只保留最新的待办工作。
use super::{Kind, Listing, Location, READY, Reply, Store, Task, folder_image};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

type Item = (usize, PathBuf, Kind);

#[derive(Default)]
struct Previews {
    version: usize,
    images: VecDeque<Item>,
    media: VecDeque<Item>,
    // 从开始解码直到界面接收结果。滚动后重叠部分仍复用正在进行的工作。
    active: HashMap<usize, (usize, PathBuf, Kind)>,
}

impl Previews {
    fn replace(&mut self, items: Vec<Item>) {
        self.version = self.version.wrapping_add(1);
        self.images.clear();
        self.media.clear();
        let mut old = std::mem::take(&mut self.active);
        for (index, path, kind) in items {
            if let Some((version, old_path, old_kind)) = old.remove(&index)
                && old_path == path
                && old_kind == kind
            {
                self.active.insert(index, (version, path, kind));
            } else if kind == Kind::Image {
                self.images.push_back((index, path, kind));
            } else {
                self.media.push_back((index, path, kind));
            }
        }
    }

    fn start(&mut self, images: bool) -> Option<(usize, Item)> {
        let queue = if images {
            &mut self.images
        } else {
            &mut self.media
        };
        let item = queue.pop_front()?;
        self.active
            .insert(item.0, (self.version, item.1.clone(), item.2));
        Some((self.version, item))
    }

    fn current(&self, version: usize, index: usize) -> bool {
        self.active.get(&index).is_some_and(|v| v.0 == version)
    }

    fn accept(&mut self, version: usize, index: usize) -> bool {
        if !self.current(version, index) {
            return false;
        }
        self.active.remove(&index);
        true
    }
}

struct Read {
    id: usize,
    location: Location,
    by_source: bool,
    anchors: Vec<PathBuf>,
}

#[derive(Default)]
struct Pending {
    closed: bool,
    drives: bool,
    read: Option<Read>,
    previews: Previews,
    enlarge_id: usize,
    enlarge: Option<(usize, PathBuf, u32, u32)>,
    // 大图不占缩略图结果队列，界面来不及处理时也只保留一张。
    enlarged: Option<Reply>,
}

impl Pending {
    fn cancel_enlarge(&mut self) {
        self.enlarge_id = self.enlarge_id.wrapping_add(1);
        self.enlarge = None;
        self.enlarged = None;
    }
}

struct Jobs {
    address: isize,
    results: SyncSender<(usize, Reply)>,
    directory: AtomicUsize,
    pending: Mutex<Pending>,
    wake: Condvar,
}

impl Jobs {
    // 等待期间和实际读盘期间都不占用队列锁。
    fn next<T>(&self, take: impl Fn(&mut Pending) -> Option<T>) -> Option<T> {
        let mut jobs = self.pending.lock().unwrap();
        while !jobs.closed {
            if let Some(job) = take(&mut jobs) {
                return Some(job);
            }
            jobs = self.wake.wait(jobs).unwrap();
        }
        None
    }

    fn send(&self, id: usize, reply: Reply) {
        if self.results.send((id, reply)).is_ok() {
            self.notify();
        }
    }

    fn notify(&self) {
        // 消息只负责唤醒界面。结果由窗口私有的通道传递，不随 HWND 复用。
        unsafe {
            let _ = PostMessageW(
                Some(HWND(self.address as *mut _)),
                READY,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }

    fn browse(&self, album: &Path, store: &Store) {
        while let Some(job) = self.next(|q| {
            if let Some(read) = q.read.take() {
                Some(Some(read))
            } else {
                std::mem::take(&mut q.drives).then_some(None)
            }
        }) {
            let Some(read) = job else {
                self.send(0, Reply::Drives(super::super::places::drives()));
                continue;
            };
            let stale = || self.directory.load(Ordering::Relaxed) != read.id;
            let listing = Listing::read(
                read.location,
                read.by_source,
                read.anchors,
                album,
                store,
                stale,
            );
            if !stale() {
                self.send(read.id, Reply::Folder(listing));
            }
        }
    }

    fn enlarge(&self) {
        while let Some((id, path, width, height)) = self.next(|q| q.enlarge.take()) {
            let pixels = if crate::storage::is_pdf_path(&path) {
                crate::pdf::render(&path, 0, width, height)
            } else {
                Store::load_thumbnail(&path, width, height)
            }
            .ok();
            let mut pending = self.pending.lock().unwrap();
            if !pending.closed && pending.enlarge_id == id {
                pending.enlarged = Some(Reply::Enlarged(pixels));
                drop(pending);
                self.notify();
            }
        }
    }

    fn thumbnails(&self, images: bool) {
        let com = (!images)
            .then(|| unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) })
            .and_then(|hr| hr.ok().ok())
            .map(|_| super::super::super::ComApartment(std::marker::PhantomData));
        let mut media = None;
        while let Some((version, (index, path, kind))) = self.next(|q| q.previews.start(images)) {
            let pixels = match kind {
                Kind::Pdf => crate::pdf::render(&path, 0, 240, 160).ok(),
                Kind::Image => Store::load_thumbnail(&path, 240, 160).ok(),
                Kind::Folder => com.as_ref().and_then(|_| folder_image(&path)),
                Kind::Video => media
                    .get_or_insert_with(|| crate::mf::MfThread::init().ok())
                    .as_ref()
                    .and_then(|_| crate::video::probe_thumbnail(&path).ok().map(|(_, p)| p)),
                Kind::Batch { .. } => None, // 虚拟文件夹通过 Entry::preview 提供实际类型。
            };
            if self
                .pending
                .lock()
                .unwrap()
                .previews
                .current(version, index)
            {
                self.send(version, Reply::Preview(index, pixels));
            }
        }
    }
}

pub(in super::super) struct Loader {
    jobs: Arc<Jobs>,
    rx: Receiver<(usize, Reply)>,
}

impl Loader {
    pub fn new(hwnd: HWND, album: PathBuf, store: Store) -> io::Result<Self> {
        let (results, rx) = mpsc::sync_channel(8);
        let jobs = Arc::new(Jobs {
            address: hwnd.0 as isize,
            results,
            directory: AtomicUsize::new(0),
            pending: Mutex::default(),
            wake: Condvar::new(),
        });
        let loader = Self { jobs, rx };
        let jobs = loader.jobs.clone();
        std::thread::Builder::new()
            .name("import-browser".into())
            .spawn(move || jobs.browse(&album, &store))?;
        for (name, images) in [("import-images", true), ("import-media", false)] {
            let jobs = loader.jobs.clone();
            std::thread::Builder::new()
                .name(name.into())
                .spawn(move || jobs.thumbnails(images))?;
        }
        let jobs = loader.jobs.clone();
        std::thread::Builder::new()
            .name("import-enlarge".into())
            .spawn(move || jobs.enlarge())?;
        Ok(loader)
    }

    pub fn refresh_drives(&self) {
        self.request(Task::Drives);
    }

    pub fn cancel_enlarge(&self) {
        self.jobs.pending.lock().unwrap().cancel_enlarge();
    }

    pub fn request(&self, task: Task) -> bool {
        let mut q = self.jobs.pending.lock().unwrap();
        if q.closed {
            return false;
        }
        match task {
            Task::Drives => q.drives = true,
            Task::Read {
                location,
                by_source,
                anchors,
            } => {
                let id = self
                    .jobs
                    .directory
                    .fetch_add(1, Ordering::Relaxed)
                    .wrapping_add(1);
                q.read = Some(Read {
                    id,
                    location,
                    by_source,
                    anchors,
                });
                q.previews.replace(Vec::new());
                q.cancel_enlarge();
            }
            Task::Previews(items) => q.previews.replace(items),
            Task::Enlarge {
                path,
                width,
                height,
            } => {
                q.cancel_enlarge();
                q.enlarge = Some((q.enlarge_id, path, width, height));
            }
        }
        drop(q);
        self.jobs.wake.notify_all();
        true
    }

    pub fn take(&self) -> Option<Reply> {
        if let Some(large) = self.jobs.pending.lock().unwrap().enlarged.take() {
            return Some(large);
        }
        while let Ok((id, reply)) = self.rx.try_recv() {
            let current = match &reply {
                Reply::Drives(_) => true,
                Reply::Folder(_) => self.jobs.directory.load(Ordering::Relaxed) == id,
                Reply::Preview(index, _) => self
                    .jobs
                    .pending
                    .lock()
                    .unwrap()
                    .previews
                    .accept(id, *index),
                Reply::Enlarged(_) => false, // 大图直接取自独立槽。
            };
            if current {
                return Some(reply);
            }
        }
        None
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        self.jobs.directory.fetch_add(1, Ordering::Relaxed);
        self.jobs.pending.lock().unwrap().closed = true;
        self.jobs.wake.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrolling_preserves_overlapping_work_but_invalidates_changed_cover_and_directory() {
        let image = |id| (id, PathBuf::from(format!("{id}.png")), Kind::Image);
        let mut previews = Previews::default();
        previews.replace(vec![image(5), image(6), image(7)]);
        let (a, first) = previews.start(true).unwrap();
        assert_eq!(first, image(5));
        previews.replace(vec![image(8), image(5), image(6)]);
        assert!(previews.accept(a, 5));
        assert_eq!(previews.start(true).unwrap().1, image(8));
        let (b, second) = previews.start(true).unwrap();
        assert_eq!(second, image(6));
        assert!(previews.start(true).is_none());
        previews.replace(vec![(6, "6.avi".into(), Kind::Video)]);
        let (c, _) = previews.start(false).unwrap();
        assert!(!previews.accept(b, 6));
        assert!(previews.current(c, 6));
        previews.replace(vec![(6, "other.avi".into(), Kind::Video)]);
        let (d, _) = previews.start(false).unwrap();
        assert!(!previews.accept(c, 6));
        previews.replace(vec![]); // 换目录，哪怕相同索引和相同路径也不能复用旧结果。
        previews.replace(vec![(6, "other.avi".into(), Kind::Video)]);
        let (e, _) = previews.start(false).unwrap();
        assert!(!previews.accept(d, 6));
        assert!(previews.accept(e, 6));
    }
}
