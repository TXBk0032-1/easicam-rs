//! 独立于会话恢复，正常退出仍保留最近 128 份课件的阅读位置。
use super::SavedPhoto;
use std::{fs, io, path::Path};
const FILE: &str = "pdf-reading.json";
const LIMIT: usize = 128;

#[derive(Clone, Default)]
pub(super) struct ReadingHistory(Vec<(u64, u32)>);

impl ReadingHistory {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join(FILE);
        if !path
            .metadata()
            .is_ok_and(|m| m.is_file() && m.len() <= 16384)
        {
            return Self::default();
        }
        let mut records: Vec<(u64, u32)> = fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        records.truncate(LIMIT);
        Self(records)
    }
    pub fn save(&self, dir: &Path) -> io::Result<()> {
        fs::write(dir.join(FILE), serde_json::to_vec(&self.0)?)
    }

    fn key(photo: &SavedPhoto) -> Option<u64> {
        let pdf = photo.pdf.as_ref()?;
        // 旧版登记没有内容指纹时，只记住当前相册副本。
        Some(if pdf.fingerprint == 0 {
            photo.id
        } else {
            pdf.fingerprint
        })
    }
    pub fn page(&self, photo: &SavedPhoto) -> Option<u32> {
        let key = Self::key(photo)?;
        self.0.iter().find(|(id, _)| *id == key).map(|p| p.1)
    }
    pub fn record(&mut self, photo: &SavedPhoto, page: u32) -> bool {
        let Some(key) = Self::key(photo) else {
            return false;
        };
        if self.0.first() == Some(&(key, page)) {
            return false;
        }
        self.0.retain(|(id, _)| *id != key);
        self.0.insert(0, (key, page));
        self.0.truncate(LIMIT);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_position_survives_restart_and_follows_the_imported_copy() {
        let dir = std::env::temp_dir().join(format!("pdf-history-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut photo = SavedPhoto {
            id: 10,
            path: "原件.pdf".into(),
            width: 100,
            height: 150,
            created: jiff::ZonedDateTime::now(),
            duration_ms: None,
            pdf: Some(crate::storage::PdfInfo {
                name: "课件.pdf".into(),
                pages: 24,
                fingerprint: 501,
            }),
        };
        let mut history = ReadingHistory::default();
        assert!(history.record(&photo, 13));
        assert!(!history.record(&photo, 13));
        history.save(&dir).unwrap();
        photo.id = 150;
        photo.path = "副本.pdf".into();
        let loaded = ReadingHistory::load(&dir);
        assert_eq!(loaded.page(&photo), Some(13));
        photo.pdf.as_mut().unwrap().fingerprint = 502;
        assert_eq!(loaded.page(&photo), None);
        fs::remove_file(dir.join(FILE)).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
