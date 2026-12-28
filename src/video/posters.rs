//! 只缓存解码后的数据。后台线程可共用同一文件的在途请求，锁内不执行解码或文件 IO。
use super::{Info, PAGE, Pixels, THUMBNAIL_PAGE, probe_page};
use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

type Decoded = (Info, Pixels);
type Shared = Arc<OnceLock<io::Result<Decoded>>>;
type Size = (u32, u32);

#[derive(PartialEq, Eq)]
struct Key {
    path: PathBuf,
    size: u64,
    modified: SystemTime,
}

impl Key {
    fn read(path: &Path) -> Option<Self> {
        let metadata = path.metadata().ok()?;
        Some(Self {
            path: path.to_owned(),
            size: metadata.len(),
            modified: metadata.modified().ok()?,
        })
    }
}

struct Entry {
    key: Key,
    page: Size,
    data: Shared,
    used: Instant,
}

static CACHE: Mutex<VecDeque<Entry>> = Mutex::new(VecDeque::new());

fn prune(cache: &mut VecDeque<Entry>, trim: bool) {
    // 高清 3 × 3.52 MiB，缩略图 64 × 56 KiB。最近使用的条目排在前面。
    let mut full = 0;
    let mut small = 0;
    cache.retain(|item| {
        if item.used.elapsed() > Duration::from_secs(300) {
            return false;
        }
        if item.page == PAGE {
            full += 1;
            !trim && full <= 3
        } else {
            small += 1;
            small <= 64
        }
    });
}

pub(crate) fn trim_posters() {
    prune(&mut CACHE.lock().unwrap(), true);
}

pub(crate) fn expire_posters() {
    prune(&mut CACHE.lock().unwrap(), false);
}

/// 在源文件与已完成复制的相册文件之间共享封面。
pub(crate) fn reuse_poster(from: &Path, to: &Path) {
    let (Some(from), Some(to)) = (Key::read(from), Key::read(to)) else {
        return;
    };
    if from.size != to.size {
        return;
    }
    let mut cache = CACHE.lock().unwrap();
    prune(&mut cache, false);
    if let Some(data) = cache
        .iter()
        .find(|i| i.key == from && i.page == THUMBNAIL_PAGE)
        .map(|i| i.data.clone())
    {
        cache.push_front(Entry {
            key: to,
            page: THUMBNAIL_PAGE,
            data,
            used: Instant::now(),
        });
        prune(&mut cache, false);
    }
}

pub(super) fn load(path: &Path, page: Size) -> io::Result<Decoded> {
    let Some(key) = Key::read(path) else {
        return probe_page(path, page);
    };
    let data = {
        let mut cache = CACHE.lock().unwrap();
        prune(&mut cache, false);
        let data = cache
            .iter()
            .position(|i| i.key == key && i.page == page)
            .map(|i| cache.remove(i).unwrap().data)
            .unwrap_or_default();
        cache.push_front(Entry {
            key,
            page,
            data: data.clone(),
            used: Instant::now(),
        });
        prune(&mut cache, false);
        data
    };
    match data.get_or_init(|| probe_page(path, page)) {
        Ok(decoded) => Ok(decoded.clone()),
        Err(e) => {
            CACHE
                .lock()
                .unwrap()
                .retain(|entry| !Arc::ptr_eq(&entry.data, &data));
            Err(io::Error::new(e.kind(), e.to_string()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_shares_a_thumbnail_and_replaced_files_are_rechecked() {
        let dir = std::env::temp_dir().join(format!("video-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("原件.avi");
        let copied = dir.join("副本.avi");
        let _mf = crate::mf::MfThread::init().unwrap();
        crate::video::fixture::write_avi(&input, 64, 48, 10, 32);
        let sample = load(&input, THUMBNAIL_PAGE).unwrap();
        std::fs::copy(&input, &copied).unwrap();
        reuse_poster(&input, &copied);
        let cached = |path: &Path| {
            CACHE
                .lock()
                .unwrap()
                .iter()
                .find(|e| e.key.path == path)
                .unwrap()
                .data
                .clone()
        };
        assert!(Arc::ptr_eq(&cached(&input), &cached(&copied)));
        assert_eq!(load(&copied, THUMBNAIL_PAGE).unwrap(), sample);
        std::fs::write(&copied, b"bad video").unwrap();
        assert!(load(&copied, THUMBNAIL_PAGE).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
