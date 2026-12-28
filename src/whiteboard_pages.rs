//! PDF 页发送到白板时的短期文件。仅清理本模块创建的文件，不递归进入子目录。
use std::fs;
use std::io::{self, Write};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

const LIFETIME: Duration = Duration::from_secs(15 * 60);
const MAX_PAGES: usize = 1500;
const MAX_BYTES: u64 = 1 << 30;
const RETRY: Duration = Duration::from_secs(30);

// 清理和新建文件共用一把锁。缓存为空时没有常驻的清理线程。
static SCHEDULED: Mutex<bool> = Mutex::new(false);

fn directory() -> PathBuf {
    std::env::temp_dir().join("easicam-whiteboard-pages")
}

fn managed(name: &str) -> bool {
    name.strip_prefix("page-")
        .and_then(|s| s.strip_suffix(".png"))
        .is_some_and(|id| id.len() == 40 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// 返回下一次到期前的时间。写入前先为新页面留出空间。
fn trim(dir: &Path, pages: usize, bytes: u64, now: SystemTime) -> io::Result<Option<Duration>> {
    let root = fs::symlink_metadata(dir)?;
    if !root.is_dir() || root.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "白板临时目录无效",
        ));
    }
    let mut files = Vec::new();
    let mut total = 0u64;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_name().to_str().is_some_and(managed) {
            continue;
        }
        let meta = entry.metadata()?;
        if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            continue;
        }
        total = total.saturating_add(meta.len());
        files.push((meta.modified()?, entry.path(), meta.len()));
    }
    files.sort_unstable();
    let mut left = files.len();
    let mut next = None;
    for (modified, path, len) in files {
        let age = now.duration_since(modified).unwrap_or_default();
        if age < LIFETIME && left <= pages && total <= bytes {
            return Ok(Some(next.unwrap_or(LIFETIME).min(LIFETIME - age)));
        }
        if let Err(e) = fs::remove_file(&path)
            && e.kind() != io::ErrorKind::NotFound
        {
            // 白板可能正打开文件，稍后重试，仍可继续清理其他过期页。
            next = Some(RETRY);
            continue;
        }
        total -= len;
        left -= 1;
    }
    if left > pages || total > bytes {
        return Err(io::Error::other("白板临时文件占用超限，请稍后重试"));
    }
    Ok(next)
}

fn schedule(active: &mut bool, mut delay: Duration) {
    if *active {
        return;
    }
    let result = std::thread::Builder::new()
        .name("whiteboard-cache".into())
        .spawn(move || {
            loop {
                std::thread::sleep(delay);
                let mut guard = SCHEDULED.lock().unwrap();
                match trim(&directory(), MAX_PAGES, MAX_BYTES, SystemTime::now()) {
                    Ok(Some(next)) => delay = next,
                    Ok(None) => {
                        *guard = false;
                        break;
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
                        ) =>
                    {
                        *guard = false;
                        break;
                    }
                    Err(e) => {
                        crate::diagnostic!("白板临时文件清理失败：{e}");
                        delay = RETRY;
                    }
                }
            }
        });
    if let Err(e) = result {
        crate::diagnostic!("白板临时文件清理线程启动失败：{e}");
    } else {
        *active = true;
    }
}

pub(in crate::view) fn start_cleanup() {
    let mut guard = SCHEDULED.lock().unwrap();
    if directory().exists() {
        schedule(&mut guard, Duration::ZERO);
    }
}

pub(super) fn save(bytes: &[u8]) -> io::Result<PathBuf> {
    let mut guard = SCHEDULED.lock().unwrap();
    let dir = directory();
    fs::create_dir_all(&dir)?;
    let available = MAX_BYTES
        .checked_sub(bytes.len() as u64)
        .ok_or_else(|| io::Error::other("白板图片过大"))?;
    let next = trim(&dir, MAX_PAGES - 1, available, SystemTime::now())?;
    let path = write_page(&dir, bytes)?;
    schedule(&mut guard, next.unwrap_or(LIFETIME));
    Ok(path)
}

fn write_page(dir: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let path = dir.join(format!(
        "page-{stamp:016x}{:08x}{sequence:016x}.png",
        std::process::id()
    ));
    let mut file = fs::File::create_new(&path)?;
    let result = file.write_all(bytes);
    drop(file);
    if let Err(e) = result {
        let _ = fs::remove_file(path);
        return Err(e);
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Sandbox(PathBuf);
    impl Sandbox {
        fn new() -> Self {
            static TEST: AtomicU64 = AtomicU64::new(0);
            let root = std::env::temp_dir().join(format!(
                "easicam-whiteboard-test-{}-{}",
                std::process::id(),
                TEST.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
    }
    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn pages_expire_after_fifteen_minutes_without_removing_unrelated_files() {
        let sandbox = Sandbox::new();
        let dir = &sandbox.0;
        let unrelated = dir.join("page-other.png");
        fs::write(&unrelated, b"keep").unwrap();
        let page = write_page(dir, b"page").unwrap();
        let written = fs::metadata(&page).unwrap().modified().unwrap();
        let end = written + Duration::from_secs(900);
        let remaining = Duration::from_secs(1);
        assert_eq!(
            trim(dir, MAX_PAGES, MAX_BYTES, end - remaining).unwrap(),
            Some(remaining)
        );
        assert!(page.exists());
        assert_eq!(trim(dir, MAX_PAGES, MAX_BYTES, end).unwrap(), None);
        assert!(!page.exists() && unrelated.exists());
    }

    #[test]
    fn oldest_pages_go_first_at_either_limit() {
        let sandbox = Sandbox::new();
        let dir = &sandbox.0;
        let now = SystemTime::now();
        let paths = [1, 2, 3].map(|i| {
            let path = dir.join(format!("page-{i:040x}.png"));
            let mut file = fs::File::create_new(&path).unwrap();
            file.write_all(&[0; 10]).unwrap();
            file.set_modified(now - Duration::from_secs(i * 10))
                .unwrap();
            path
        });
        trim(dir, 2, 30, now).unwrap();
        assert!(paths[0].exists() && paths[1].exists() && !paths[2].exists());
        trim(dir, 2, 10, now).unwrap();
        assert!(paths[0].exists() && !paths[1].exists());
    }

    #[test]
    fn export_retries_missing_or_short_copy_and_refuses_hard_link_to_source() {
        let sandbox = Sandbox::new();
        let source = sandbox.0.join("photo.jpg");
        let target = sandbox.0.join("copy.jpg");
        fs::write(&source, b"abc").unwrap();
        let mut calls = 0;
        super::super::export_verified(&source, &target, 3, || {
            calls += 1;
            if calls == 1 {
                return Ok(());
            }
            fs::write(&target, b"abc")
        })
        .unwrap();
        assert_eq!(calls, 2);
        calls = 0;
        assert!(
            super::super::export_verified(&source, &target, 3, || {
                calls += 1;
                fs::write(&target, b"a")
            })
            .is_err()
        );
        assert_eq!(calls, 2);
        fs::remove_file(&target).unwrap();
        fs::hard_link(&source, &target).unwrap();
        assert!(super::super::export_verified(&source, &target, 3, || panic!()).is_err());
        assert_eq!(fs::read(&source).unwrap(), b"abc");
    }
}
