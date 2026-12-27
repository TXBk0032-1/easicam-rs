//! 将相册里可点击的页面解析到实际文件，后台任务不需要复制整份登记信息。
use crate::storage::{Pixels, SavedPhoto, Store};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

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
            std::fs::write(to, png)?;
            Ok("当前页已导出")
        } else {
            std::fs::copy(&self.path, to)?;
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
        // 白板接受图片路径，等它确认插入后再释放这页临时文件。
        let bytes = crate::pdf::png(&self.path, page)?;
        let path = std::env::temp_dir().join(format!(
            "easicam-page-{}-{}.png",
            std::process::id(),
            self.id
        ));
        let mut file = std::fs::File::create_new(&path)?;
        let written = file.write_all(&bytes);
        drop(file);
        let result =
            written.and_then(|_| crate::whiteboard::send_and_return(std::slice::from_ref(&path)));
        let _ = std::fs::remove_file(path);
        result
    }
}
