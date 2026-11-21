//! Photo gallery: stores and manages photos taken in the current session.
//!
//! Photos are kept in memory (JPEG bytes); when a frame is successfully taken,
//! it's added to the gallery. The gallery can be cleared, and individual photos
//! can be selected for preview or export.

use std::fmt;

/// A photo in the session gallery.
#[derive(Clone)]
pub struct Photo {
    /// Unique ID (timestamp-based or sequence number).
    pub id: u64,
    /// JPEG data (the original compressed frame from the camera).
    pub data: Vec<u8>,
    /// Width and height of the original frame.
    pub width: u32,
    pub height: u32,
    /// Friendly label shown in the session gallery.
    pub name: String,
}

impl fmt::Debug for Photo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Photo")
            .field("id", &self.id)
            .field("data_len", &self.data.len())
            .field("width", &self.width)
            .field("height", &self.height)
            .finish()
    }
}

/// The session photo gallery.
#[derive(Default)]
pub struct Gallery {
    photos: Vec<Photo>,
    /// Running ID for the next photo.
    next_id: u64,
}

impl Gallery {
    pub fn new() -> Self {
        Self {
            photos: Vec::new(),
            next_id: 1,
        }
    }

    /// Add a photo. Returns the ID of the new photo.
    pub fn add(&mut self, data: Vec<u8>, width: u32, height: u32) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.photos.push(Photo {
            id,
            data,
            width,
            height,
            name: format!("照片 {id}"),
        });
        id
    }

    /// Add a photo with a caller-provided display name.
    pub fn add_named(
        &mut self,
        name: impl Into<String>,
        data: Vec<u8>,
        width: u32,
        height: u32,
    ) -> u64 {
        let id = self.add(data, width, height);
        if let Some(photo) = self.photos.last_mut() {
            photo.name = name.into();
        }
        id
    }

    /// Get all photos in chronological order (oldest first).
    pub fn all(&self) -> &[Photo] {
        &self.photos
    }

    /// Get a photo by ID, or None if not found.
    pub fn get(&self, id: u64) -> Option<&Photo> {
        self.photos.iter().find(|p| p.id == id)
    }

    /// Get a photo by index (0 = oldest).
    pub fn get_by_index(&self, idx: usize) -> Option<&Photo> {
        self.photos.get(idx)
    }

    /// Remove a photo by ID. Returns true if found and removed.
    pub fn remove(&mut self, id: u64) -> bool {
        if let Some(pos) = self.photos.iter().position(|p| p.id == id) {
            self.photos.remove(pos);
            return true;
        }
        false
    }

    /// Clear all photos.
    pub fn clear(&mut self) {
        self.photos.clear();
    }

    /// Return the number of photos in the gallery.
    pub fn count(&self) -> usize {
        self.photos.len()
    }

    /// Return total memory used by all photos (in bytes).
    pub fn total_size(&self) -> usize {
        self.photos.iter().map(|p| p.data.len()).sum()
    }
}

impl fmt::Debug for Gallery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Gallery")
            .field("photos", &self.photos.len())
            .field("total_size", &self.total_size())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gallery_add_photo() {
        let mut g = Gallery::new();
        let id1 = g.add(vec![1, 2, 3], 100, 200);
        assert_eq!(g.count(), 1);
        let id2 = g.add(vec![4, 5, 6], 150, 250);
        assert_eq!(g.count(), 2);
        assert_ne!(id1, id2);
    }

    #[test]
    fn gallery_get_photo() {
        let mut g = Gallery::new();
        let id = g.add(vec![1, 2, 3], 100, 200);
        let photo = g.get(id).unwrap();
        assert_eq!(photo.data, vec![1, 2, 3]);
        assert_eq!(photo.width, 100);
        assert_eq!(photo.height, 200);
    }

    #[test]
    fn gallery_remove_photo() {
        let mut g = Gallery::new();
        let id = g.add(vec![1, 2, 3], 100, 200);
        assert_eq!(g.count(), 1);
        let removed = g.remove(id);
        assert!(removed);
        assert_eq!(g.count(), 0);
        assert!(g.get(id).is_none());
    }

    #[test]
    fn gallery_clear() {
        let mut g = Gallery::new();
        g.add(vec![1, 2, 3], 100, 200);
        g.add(vec![4, 5, 6], 150, 250);
        assert_eq!(g.count(), 2);
        g.clear();
        assert_eq!(g.count(), 0);
    }

    #[test]
    fn gallery_total_size() {
        let mut g = Gallery::new();
        g.add(vec![1, 2, 3], 100, 200);
        g.add(vec![4, 5, 6, 7], 150, 250);
        assert_eq!(g.total_size(), 7);
    }

    #[test]
    fn gallery_get_by_index() {
        let mut g = Gallery::new();
        let id1 = g.add(vec![1, 2, 3], 100, 200);
        let id2 = g.add(vec![4, 5], 150, 250);
        let photo1 = g.get_by_index(0).unwrap();
        assert_eq!(photo1.id, id1);
        let photo2 = g.get_by_index(1).unwrap();
        assert_eq!(photo2.id, id2);
    }
}
