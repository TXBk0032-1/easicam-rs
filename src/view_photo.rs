//! 将相册里可点击的页面解析到实际文件，后台任务不需要复制整份登记信息。
use crate::storage::{Pixels, SavedPhoto, Store};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[path = "whiteboard_pages.rs"]
mod pages;
pub(super) use pages::start_cleanup;

pub(super) struct PhotoRequest {
    pub id: u64,
    path: PathBuf,
    page: Option<u32>,
}

impl PhotoRequest {
    pub fn new(photo: &SavedPhoto, id: u64) -> Self {
        debug_assert!(photo.contains_id(id));
        Self {
            id,
            path: photo.path.clone(),
            page: photo.pdf.as_ref().map(|_| (id - photo.id) as u32),
        }
    }

    pub fn load(&self, thumbnail: bool) -> io::Result<Pixels> {
        if let Some(page) = self.page {
            let (w, h) = if thumbnail {
                (384, 240)
            } else {
                (crate::pdf::PAGE_SIDE, crate::pdf::PAGE_SIDE)
            };
            return crate::pdf::render(&self.path, page, w, h);
        }
        match (crate::storage::is_video_path(&self.path), thumbnail) {
            (true, true) => crate::video::probe_thumbnail(&self.path).map(|(_, poster)| poster),
            (true, false) => crate::video::probe(&self.path).map(|(_, poster)| poster),
            (false, true) => Store::load_thumbnail(&self.path, 160, 160),
            (false, false) => Store::load_pixels(&self.path),
        }
    }

    pub fn export_name(&self, source: &SavedPhoto) -> PathBuf {
        if let (Some(pdf), Some(page)) = (&source.pdf, self.page) {
            let stem = Path::new(&pdf.name)
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy();
            return PathBuf::from(format!("{stem}-第{}页.png", page + 1));
        }
        self.path.clone()
    }

    pub fn export(&self, to: &Path) -> io::Result<&'static str> {
        if let Some(page) = self.page {
            let png = crate::pdf::png(&self.path, page)?;
            export_verified(&self.path, to, png.len() as u64, || fs::write(to, &png))?;
            Ok("当前页已导出")
        } else {
            let size = fs::metadata(&self.path)?.len();
            export_verified(&self.path, to, size, || fs::copy(&self.path, to).map(drop))?;
            Ok(if crate::video::is_video(&self.path) {
                "视频已导出"
            } else {
                "照片已导出"
            })
        }
    }

    pub fn send(&self) -> io::Result<()> {
        let Some(page) = self.page else {
            return crate::whiteboard::send_and_return(std::slice::from_ref(&self.path));
        };
        // 白板服务先接受转发请求，业务层稍后才读取文件，超时也可能已接受转发。
        let bytes = crate::pdf::png(&self.path, page)?;
        let path = pages::save(&bytes)?;
        crate::whiteboard::send_and_return(&[path])
    }
}

/// 直接写入目标。只核对文件类型和长度，避免为验证大视频再读一遍全部内容。
fn export_verified(
    source: &Path,
    to: &Path,
    expected: u64,
    mut write: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    let identity = crate::watchdog::file_identity(source)?;
    let mut attempt = || {
        match crate::watchdog::file_identity(to) {
            Ok(id) if id == identity => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "请选择与原文件不同的保存位置",
                ));
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        write()?;
        let meta = fs::metadata(to)?;
        if !meta.is_file() || meta.len() != expected {
            return Err(io::Error::other("导出文件不完整"));
        }
        Ok(())
    };
    attempt().or_else(|_| attempt())
}
