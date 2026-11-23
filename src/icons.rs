//! Seewo 4419 toolbar icons extracted from original WPF Geometry resources.
//! Source keys and reproducible export are recorded in assets/seewo/manifest.json.

use crate::canvas::{Canvas, Color, Rect};
#[path = "seewo_media_icons.rs"]
mod media;
/// The image menu's icons; only some are drawn so far.
#[allow(dead_code)]
#[path = "seewo_popup_icons.rs"]
mod popup;
#[path = "seewo_icons.rs"]
mod seewo;
#[derive(Debug, Clone, Copy)]
pub enum Icon {
    Menu,
    Minimize,
    Move,
    Pen,
    Eraser,
    Undo,
    Photo,
    Light,
    Adjust,
    Settings,
    ChevronUp,
    ChevronDown,
    More,
    Exit,
    About,
    Help,
    Plus,
    Timer,
    Compare,
    Save,
    Collapse,
    Import,
    EmptyAlbumArrow,
    RotateLeft,
    RotateRight,
    /// MediaEditor's play / pause toggle and volume button (48 x 48).
    MediaPlay,
    MediaPause,
    MediaVolume,
    /// Image.PlayVideo: the play button over a video that is not playing.
    PlayVideo,
    /// 自动扫描 (Geometry.ImageEnhance).
    Scan,
    /// Drawn by an extension: `(canvas, box, colour, stroke width)`.
    Custom(fn(&mut dyn Canvas, Rect, Color, f32)),
}

impl Icon {
    /// Draw the original filled vector in its 32x32 grid; custom icons keep the extension API.
    pub fn draw(self, c: &mut dyn Canvas, r: Rect, color: Color, bg: Color, stroke: f32) {
        let _ = bg;
        let vector = match self {
            Icon::Menu => &seewo::MENU,
            Icon::Minimize => &seewo::MINIMIZE,
            Icon::Move => &seewo::MOVE,
            Icon::Pen => &seewo::PEN,
            Icon::Eraser => &seewo::ERASER,
            Icon::Undo => &seewo::UNDO,
            Icon::Photo => &seewo::PHOTO,
            Icon::Light => &seewo::LIGHT,
            Icon::Adjust => &seewo::ADJUST,
            Icon::Settings => &seewo::SETTINGS,
            Icon::ChevronUp => &seewo::CHEVRON_UP,
            Icon::ChevronDown => &seewo::CHEVRON_DOWN,
            Icon::More => &seewo::MORE,
            Icon::Exit => &seewo::EXIT,
            Icon::About => &seewo::ABOUT,
            Icon::Help => &seewo::HELP,
            Icon::Plus => &seewo::PLUS,
            Icon::Timer => &seewo::TIMER,
            Icon::Compare => &seewo::COMPARE,
            Icon::Save => &seewo::SAVE,
            Icon::Collapse => &seewo::COLLAPSE,
            Icon::Import => &seewo::IMPORT,
            Icon::EmptyAlbumArrow => &seewo::EMPTY_ALBUM_ARROW,
            Icon::RotateLeft => &popup::ROTATE_LEFT,
            Icon::RotateRight => &popup::ROTATE_RIGHT,
            Icon::MediaPlay => &media::MEDIA_PLAY,
            Icon::MediaPause => &media::MEDIA_PAUSE,
            Icon::MediaVolume => &media::MEDIA_VOLUME,
            Icon::PlayVideo => &media::PLAY_VIDEO,
            Icon::Scan => &seewo::IMAGE_ENHANCE,
            Icon::Custom(f) => return f(c, r, color, stroke),
        };
        let scale = (r.w / vector.width).min(r.h / vector.height);
        let ox = r.x + (r.w - vector.width * scale) * 0.5;
        let oy = r.y + (r.h - vector.height * scale) * 0.5;
        let contours: Vec<Vec<(f32, f32)>> = vector
            .contours
            .iter()
            .map(|contour| {
                contour
                    .iter()
                    .map(|&(x, y)| (ox + x * scale, oy + y * scale))
                    .collect()
            })
            .collect();
        c.fill_path(&contours, color);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::canvas::Recorder;

    const ALL: [Icon; 28] = [
        Icon::Menu,
        Icon::Minimize,
        Icon::Move,
        Icon::Pen,
        Icon::Eraser,
        Icon::Undo,
        Icon::Photo,
        Icon::Light,
        Icon::Adjust,
        Icon::Settings,
        Icon::ChevronUp,
        Icon::ChevronDown,
        Icon::More,
        Icon::Exit,
        Icon::About,
        Icon::Help,
        Icon::Plus,
        Icon::Timer,
        Icon::Compare,
        Icon::Save,
        Icon::Collapse,
        Icon::Import,
        Icon::EmptyAlbumArrow,
        Icon::MediaPlay,
        Icon::MediaPause,
        Icon::MediaVolume,
        Icon::PlayVideo,
        Icon::Scan,
    ];

    #[test]
    fn every_icon_stays_inside_its_box() {
        let r = Rect::new(100.0, 50.0, 48.0, 48.0);
        for icon in ALL {
            let mut rec = Recorder::default();
            icon.draw(&mut rec, r, Color(0xFF000000), Color(0xFFFFFFFF), 2.0);
            assert!(!rec.ops.is_empty(), "{icon:?} drew nothing");
            for &(x, y) in &rec.points {
                assert!(
                    r.inflate(0.01).contains(x, y),
                    "{icon:?} point ({x}, {y}) outside {r:?}"
                );
            }
        }
    }
}
