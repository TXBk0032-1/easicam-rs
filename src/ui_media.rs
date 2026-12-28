//! A video page's controls (4419 `MediaEditor` and the `Video` element's
//! play button): the 770 x 48 bar at the bottom of the picture, above the
//! toolbar, with play / pause, the time, the progress track and the volume
//! button whose bubble holds the volume track; and the 64 x 64 play button
//! in the middle of a video that is not playing.
//!
//! Platform-independent like the rest of the UI: the window feeds presses
//! in and carries out the [`MediaAction`]s that come back.

use super::*;

/// `Video.PlayState` (Close is the page gone).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayState {
    /// At the start, showing the poster frame and the play button.
    Stop,
    Play,
    Pause,
}

/// What the window must do to the player.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MediaAction {
    Play,
    Pause,
    Retry,
    /// Go to this many seconds; while dragging, show the frame there.
    Seek(f64),
    /// 0..=1.
    Volume(f64),
    Step(bool),
    Rate(f64),
}

const RATES: [f64; 6] = [0.25, 0.5, 0.75, 1., 1.5, 2.];

const BAR_W: f32 = 770.0;
const BAR_H: f32 = 48.0;
const BAR_RADIUS: f32 = 24.0;
const BAR_BG: Color = Color(0xCC333333);
const BAR_BORDER: Color = Color(0x14FFFFFF);
const BAR_PAD: f32 = 6.0;
const BUTTON: f32 = 48.0;
const ICON: Color = Color(0xCCFFFFFF);
const TIME_FONT: f32 = 20.0;
/// The progress slider's margin 12 left, 10 right.
const TRACK_LEFT: f32 = 12.0;
const TRACK_RIGHT: f32 = 10.0;
/// Style.MediaTimeSpanSlider: an 8 px track, 4 px corners, a 24 px thumb.
const TRACK_H: f32 = 8.0;
const THUMB: f32 = 24.0;
const PLAYED: Color = Color(0xFF3BAAF0);
const UNPLAYED: Color = Color(0xFFD3D3D3);
const THUMB_STROKE: Color = Color(0xFF7A7A7A);
/// VolumeAdjustBorder: right margin 4, 68 above the bar's top; its drawing
/// is 146 x 57 stretched to the 116 px slider plus margins 9, 12, 9, 21.
const BUBBLE_RIGHT: f32 = 4.0;
const BUBBLE_ABOVE: f32 = 68.0;
const VOLUME_TRACK_W: f32 = 116.0;
const BUBBLE_W: f32 = 9.0 + VOLUME_TRACK_W + 9.0;
const BUBBLE_H: f32 = 12.0 + THUMB + 21.0;
const BUBBLE_FRAME: Color = Color(0x33FFFFFF);
const BUBBLE_FILL: Color = Color(0xCC333333);
/// The Video element's PlayButton.
const PLAY_BUTTON: f32 = 64.0;
/// The bar hides this long after playing starts, once per page.
const AUTO_HIDE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Drag {
    /// Dragging the progress; play again on release if it was playing.
    Progress {
        resume: bool,
    },
    Volume,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Toggle,
    Step(bool),
    RateButton,
    Rate(usize),
    Progress,
    VolumeButton,
    VolumeTrack,
    PlayButton,
    Retry,
    /// On the bar or the bubble but on nothing that acts.
    Absorb,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    Failed,
    Retrying,
}

/// Where everything is, in window pixels.
#[derive(Debug, Clone, Copy)]
struct Layout {
    bar: Rect,
    previous: Rect,
    toggle: Rect,
    next: Rect,
    rate: Rect,
    rates: Rect,
    time: Rect,
    /// The slider: the thumb's centre travels from `x + THUMB / 2` to
    /// `right() - THUMB / 2`.
    track: Rect,
    volume: Rect,
    bubble: Rect,
    volume_track: Rect,
    k: f32,
}

/// The controls of the video page now shown.
#[derive(Debug, Clone)]
pub struct MediaBar {
    pub state: PlayState,
    /// Seconds.
    pub position: f64,
    pub duration: f64,
    pub volume: f64,
    pub rate: f64,
    rate_open: bool,
    /// The bar is showing (and, while not playing, the play button).
    pub visible: bool,
    /// The volume bubble is open (the volume button is checked).
    pub volume_open: bool,
    /// The middle of the picture, where the play button goes.
    pub center: Option<(f32, f32)>,
    hide_at: Option<Instant>,
    /// The one automatic hide of this page was armed.
    auto_hide_used: bool,
    drag: Option<Drag>,
    pressed: Option<Part>,
    preview: bool,
    failure: Option<Failure>,
}

/// The current time as the bar shows it (MediaEditor's Progress): to the
/// nearest second, rounding up only past 500 ms and only while the next
/// second is still within the length.
pub fn shown_position(position: f64, duration: f64) -> Duration {
    let position = position.max(0.0);
    let whole = position.floor();
    let ms = (position - whole) * 1000.0;
    let seconds = if ms > 500.0 && whole + 1.0 <= duration {
        whole + 1.0
    } else {
        whole
    };
    Duration::from_secs_f64(seconds)
}

/// How often the bar's time and progress refresh: once a second, ten times
/// for a video shorter than that.
pub fn refresh_interval(duration: f64) -> Duration {
    if duration < 1.0 {
        Duration::from_millis(100)
    } else {
        Duration::from_secs(1)
    }
}

impl MediaBar {
    /// A video page just shown: stopped at the start, the bar showing.
    pub fn new(duration: f64, volume: f64) -> Self {
        Self {
            state: PlayState::Stop,
            position: 0.0,
            duration: duration.max(0.0),
            volume: volume.clamp(0.0, 1.0),
            rate: 1.,
            rate_open: false,
            visible: true,
            volume_open: false,
            center: None,
            hide_at: None,
            auto_hide_used: false,
            drag: None,
            pressed: None,
            preview: false,
            failure: None,
        }
    }

    /// Start playing. The first time on a page the bar hides 2 s later.
    pub fn play(&mut self) -> MediaAction {
        self.state = PlayState::Play;
        if !self.auto_hide_used {
            self.auto_hide_used = true;
            self.hide_at = Some(Instant::now() + AUTO_HIDE);
        }
        MediaAction::Play
    }

    pub fn pause(&mut self) -> MediaAction {
        self.state = PlayState::Pause;
        self.show();
        MediaAction::Pause
    }

    /// Played to the end (MediaEnded): back to the start, stopped.
    pub fn ended(&mut self) {
        self.state = PlayState::Stop;
        self.position = 0.0;
        self.drag = None;
        self.preview = false;
        self.show();
    }

    pub fn failed(&mut self) {
        self.ended();
        self.pressed = None;
        self.volume_open = false;
        self.rate_open = false;
        self.failure = Some(Failure::Failed);
    }

    pub fn retrying(&mut self) {
        self.failure = Some(Failure::Retrying);
        self.pressed = None;
    }

    pub fn recovered(&mut self, resume: bool) {
        self.failure = None;
        if resume {
            self.play();
        }
    }

    pub fn is_failed(&self) -> bool {
        self.failure == Some(Failure::Failed)
    }

    pub fn shows_frame(&self) -> bool {
        self.state != PlayState::Stop || self.preview
    }

    fn show(&mut self) {
        self.visible = true;
        self.hide_at = None;
    }

    fn hide(&mut self) {
        self.visible = false;
        self.volume_open = false;
        self.rate_open = false;
    }

    /// A press on the picture in the move mode shows or hides the bar.
    pub fn toggle_visible(&mut self) {
        if self.failure.is_some() {
            return;
        }
        self.hide_at = None;
        if self.visible {
            self.hide();
        } else {
            self.visible = true;
        }
    }

    /// The automatic hide; true when it changed what shows.
    pub fn tick(&mut self, now: Instant) -> bool {
        match self.hide_at {
            Some(at) if now >= at => {
                self.hide_at = None;
                if self.state == PlayState::Play && self.drag.is_none() {
                    self.hide();
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    /// A track is being dragged: the player's position is not shown meanwhile.
    pub fn dragging(&self) -> bool {
        self.drag.is_some()
    }

    /// The play button shows over a video that is not playing, with the bar.
    pub fn play_button_shown(&self) -> bool {
        self.failure.is_none()
            && self.state != PlayState::Play
            && self.visible
            && self.center.is_some()
    }

    fn play_button(&self, k: f32) -> Option<Rect> {
        let (x, y) = self.center?;
        let s = PLAY_BUTTON * k;
        Some(Rect::new(x - s / 2.0, y - s / 2.0, s, s))
    }

    fn time_text(&self) -> String {
        let length = if self.duration > 0.0 {
            format_time(Duration::from_secs_f64(self.duration))
        } else {
            "--:--".into()
        };
        format!(
            "{} / {length}",
            format_time(shown_position(self.position, self.duration)),
        )
    }

    fn failure_button(&self, k: f32) -> Option<Rect> {
        let (x, y) = self.center?;
        Some(Rect::new(x - 95.0 * k, y - 24.0 * k, 190.0 * k, 48.0 * k))
    }

    /// The bar centred at the bottom of `video`, its bottom at `bottom`.
    fn layout(&self, video: Rect, bottom: f32, k: f32) -> Layout {
        let k = k.min((video.w / 560.).max(0.01));
        let w = (BAR_W * k).min(video.w);
        let h = BAR_H * k;
        let bar = Rect::new(video.x + (video.w - w) / 2.0, bottom - h, w, h);
        let pad = BAR_PAD * k;
        let previous = Rect::new(bar.x + pad, bar.y, BUTTON * k, h);
        let toggle = Rect::new(previous.right(), bar.y, BUTTON * k, h);
        let next = Rect::new(toggle.right(), bar.y, BUTTON * k, h);
        let time_w = time_text_width(&self.time_text(), TIME_FONT * k);
        let time = Rect::new(next.right(), bar.y, time_w, h);
        let volume = Rect::new(bar.right() - pad - BUTTON * k, bar.y, BUTTON * k, h);
        let left = time.right() + TRACK_LEFT * k;
        let rate = Rect::new(volume.x - 70. * k, bar.y, 70. * k, h);
        let rates = Rect::new(bar.right() - 222. * k, bar.y - 106. * k, 216. * k, 96. * k);
        let right = (rate.x - TRACK_RIGHT * k).max(left + THUMB * k);
        let track = Rect::new(left, bar.y, right - left, h);
        let bubble = Rect::new(
            bar.right() - (BUBBLE_RIGHT + BUBBLE_W) * k,
            bar.y - BUBBLE_ABOVE * k,
            BUBBLE_W * k,
            BUBBLE_H * k,
        );
        let volume_track = Rect::new(
            bubble.x + 9.0 * k,
            bubble.y + 12.0 * k,
            VOLUME_TRACK_W * k,
            THUMB * k,
        );
        Layout {
            bar,
            previous,
            toggle,
            next,
            rate,
            rates,
            time,
            track,
            volume,
            bubble,
            volume_track,
            k,
        }
    }

    fn rate_rect(l: &Layout, index: usize) -> Rect {
        let w = l.rates.w / 3.;
        let h = l.rates.h / 2.;
        Rect::new(
            l.rates.x + (index % 3) as f32 * w,
            l.rates.y + (index / 3) as f32 * h,
            w,
            h,
        )
    }

    fn part_at(&self, l: &Layout, x: f32, y: f32) -> Option<Part> {
        if let Some(failure) = self.failure {
            return self
                .failure_button(l.k)
                .filter(|r| r.contains(x, y))
                .map(|_| {
                    if failure == Failure::Failed {
                        Part::Retry
                    } else {
                        Part::Absorb
                    }
                });
        }
        if self.rate_open && l.rates.contains(x, y) {
            return Some(
                (0..RATES.len())
                    .find(|&i| Self::rate_rect(l, i).contains(x, y))
                    .map_or(Part::Absorb, Part::Rate),
            );
        }
        if self.play_button_shown() && self.play_button(l.k).is_some_and(|r| r.contains(x, y)) {
            return Some(Part::PlayButton);
        }
        if !self.visible {
            return None;
        }
        if self.volume_open && l.bubble.contains(x, y) {
            return Some(if l.volume_track.contains(x, y) {
                Part::VolumeTrack
            } else {
                Part::Absorb
            });
        }
        if !l.bar.contains(x, y) {
            return None;
        }
        Some(if l.toggle.contains(x, y) {
            Part::Toggle
        } else if l.previous.contains(x, y) {
            Part::Step(false)
        } else if l.next.contains(x, y) {
            Part::Step(true)
        } else if l.rate.contains(x, y) {
            Part::RateButton
        } else if l.volume.contains(x, y) {
            Part::VolumeButton
        } else if self.duration > 0.0 && l.track.contains(x, y) {
            Part::Progress
        } else {
            Part::Absorb
        })
    }

    /// The share of `track` at `x`, as its thumb would sit there.
    fn fraction(track: Rect, x: f32, k: f32) -> f64 {
        let travel = (track.w - THUMB * k).max(1.0);
        (((x - track.x - THUMB * k / 2.0) / travel).clamp(0.0, 1.0)) as f64
    }

    fn seek_to(&mut self, l: &Layout, x: f32) -> Option<MediaAction> {
        if self.duration <= 0.0 {
            return None;
        }
        self.position = Self::fraction(l.track, x, l.k) * self.duration;
        self.preview = true;
        Some(MediaAction::Seek(self.position))
    }

    fn volume_to(&mut self, l: &Layout, x: f32) -> MediaAction {
        self.volume = Self::fraction(l.volume_track, x, l.k);
        MediaAction::Volume(self.volume)
    }

    /// Whether a press at (x, y) is the controls'.
    fn takes(&self, l: &Layout, x: f32, y: f32) -> bool {
        self.part_at(l, x, y).is_some()
    }

    fn down(&mut self, l: &Layout, x: f32, y: f32) -> Vec<MediaAction> {
        let part = self.part_at(l, x, y);
        if !matches!(part, Some(Part::RateButton | Part::Rate(_))) {
            self.rate_open = false;
        }
        self.pressed = part;
        let mut actions = vec![];
        match part {
            // IsMoveToPointEnabled: the thumb jumps to the press, and the drag
            // goes on from there. A playing video pauses meanwhile.
            Some(Part::Progress) => {
                let resume = self.state == PlayState::Play;
                if resume {
                    self.state = PlayState::Pause;
                    actions.push(MediaAction::Pause);
                }
                self.drag = Some(Drag::Progress { resume });
                self.hide_at = None;
                actions.extend(self.seek_to(l, x));
            }
            Some(Part::VolumeTrack) => {
                self.drag = Some(Drag::Volume);
                actions.push(self.volume_to(l, x));
            }
            _ => {}
        }
        actions
    }

    fn moved(&mut self, l: &Layout, x: f32) -> Vec<MediaAction> {
        match self.drag {
            Some(Drag::Progress { .. }) => self.seek_to(l, x).into_iter().collect(),
            Some(Drag::Volume) => vec![self.volume_to(l, x)],
            None => vec![],
        }
    }

    fn up(&mut self, l: &Layout, x: f32, y: f32) -> Vec<MediaAction> {
        let pressed = self.pressed.take();
        match self.drag.take() {
            Some(Drag::Progress { resume }) => {
                let mut actions: Vec<_> = self.seek_to(l, x).into_iter().collect();
                if resume {
                    actions.push(self.play());
                }
                return actions;
            }
            Some(Drag::Volume) => return vec![self.volume_to(l, x)],
            None => {}
        }
        // A click: released on what it pressed.
        if pressed.is_none() || self.part_at(l, x, y) != pressed {
            return vec![];
        }
        match pressed {
            Some(Part::Toggle) => vec![if self.state == PlayState::Play {
                self.pause()
            } else {
                self.play()
            }],
            Some(Part::PlayButton) => vec![self.play()],
            Some(Part::Retry) => vec![MediaAction::Retry],
            Some(Part::Step(forward)) => {
                self.state = PlayState::Pause;
                self.show();
                vec![MediaAction::Step(forward)]
            }
            Some(Part::RateButton) => {
                self.rate_open = !self.rate_open;
                self.volume_open = false;
                self.show();
                vec![]
            }
            Some(Part::Rate(i)) => {
                self.rate_open = false;
                self.rate = RATES[i];
                vec![MediaAction::Rate(self.rate)]
            }
            Some(Part::VolumeButton) => {
                self.volume_open = !self.volume_open;
                vec![]
            }
            _ => vec![],
        }
    }

    /// The press was taken away: a drag ends where it is.
    fn cancel(&mut self) -> Vec<MediaAction> {
        self.pressed = None;
        match self.drag.take() {
            Some(Drag::Progress { resume: true }) => vec![self.play()],
            _ => vec![],
        }
    }

    fn draw(&self, c: &mut dyn Canvas, l: &Layout) {
        let k = l.k;
        if let Some(failure) = self.failure {
            if let Some(r) = self.failure_button(k) {
                c.fill_round_rect(r, 8.0 * k, BAR_BG);
                let text = if failure == Failure::Failed {
                    "播放失败 · 重试"
                } else {
                    "正在重试…"
                };
                c.text(text, r, TIME_FONT * k, Color(0xFFFFFFFF));
            }
            return;
        }
        if self.play_button_shown()
            && let Some(r) = self.play_button(k)
        {
            Icon::PlayVideo.draw(c, r, ICON, Color(0), 0.0);
        }
        if !self.visible {
            return;
        }
        c.fill_round_rect(l.bar, BAR_RADIUS * k, BAR_BG);
        c.stroke_round_rect(l.bar.inflate(-0.5 * k), BAR_RADIUS * k, BAR_BORDER, k);
        // IsChecked while playing: the pause glyph.
        let glyph = if self.state == PlayState::Play {
            Icon::MediaPause
        } else {
            Icon::MediaPlay
        };
        glyph.draw(c, l.toggle, ICON, BAR_BG, 0.0);
        for (r, direction) in [(l.previous, -1.), (l.next, 1.)] {
            let x = r.x + r.w / 2.;
            let y = r.y + r.h / 2.;
            let dx = k * direction;
            c.polyline(
                &[
                    (x - 7. * dx, y - 9. * k),
                    (x + 3. * dx, y),
                    (x - 7. * dx, y + 9. * k),
                ],
                ICON,
                2.8 * k,
            );
            c.polyline(
                &[(x + 8. * dx, y - 10. * k), (x + 8. * dx, y + 10. * k)],
                ICON,
                2.8 * k,
            );
        }
        c.text(&format!("{}×", self.rate), l.rate, TIME_FONT * k, ICON);
        if self.rate_open {
            c.fill_round_rect(l.rates, 12. * k, BAR_BG);
            for (i, speed) in RATES.iter().enumerate() {
                let r = Self::rate_rect(l, i);
                if *speed == self.rate {
                    c.fill_round_rect(r.inflate(-4. * k), 8. * k, PLAYED);
                }
                c.text(&format!("{speed}×"), r, 18. * k, Color(0xFFFFFFFF));
            }
        }
        c.text(&self.time_text(), l.time, TIME_FONT * k, Color(0xFFFFFFFF));
        if self.duration > 0.0 {
            let played = (self.position / self.duration).clamp(0.0, 1.0);
            slider(c, l.track, played, k);
        } else {
            let h = TRACK_H * k;
            let track = Rect::new(l.track.x, l.track.y + (l.track.h - h) / 2.0, l.track.w, h);
            c.fill_round_rect(track, h / 2.0, THUMB_STROKE);
        }
        Icon::MediaVolume.draw(c, l.volume, ICON, BAR_BG, 0.0);
        if self.volume_open {
            c.fill_path(&[bubble_outline(l.bubble, 0.0)], BUBBLE_FRAME);
            c.fill_path(&[bubble_outline(l.bubble, k)], BUBBLE_FILL);
            slider(c, l.volume_track, self.volume, k);
        }
    }
}

/// Style.MediaTimeSpanSlider across `r` at `value` (0..=1): blue up to the
/// thumb, light grey after, the white thumb with its grey ring.
fn slider(c: &mut dyn Canvas, r: Rect, value: f64, k: f32) {
    let thumb = THUMB * k;
    let cx = r.x + thumb / 2.0 + (r.w - thumb).max(0.0) * value as f32;
    let cy = r.y + r.h / 2.0;
    let h = TRACK_H * k;
    let y = cy - h / 2.0;
    c.fill_round_rect(Rect::new(r.x, y, r.w, h), h / 2.0, UNPLAYED);
    if cx > r.x {
        c.fill_round_rect(Rect::new(r.x, y, cx - r.x, h), h / 2.0, PLAYED);
    }
    c.fill_ellipse(cx, cy, thumb / 2.0, thumb / 2.0, Color(0xFFFFFFFF));
    c.stroke_ellipse(
        cx,
        cy,
        thumb / 2.0 - 0.5 * k,
        thumb / 2.0 - 0.5 * k,
        THUMB_STROKE,
        k,
    );
}

/// VolumeAdjustBorder's drawing in `r`, `inset` inside its edge: a box with
/// 4 px corners over a notch that points down at the volume button.
fn bubble_outline(r: Rect, inset: f32) -> Vec<(f32, f32)> {
    // The drawing's 146 x 57 grid: the box is 47.84 high, the notch from 109
    // to 127 with its tip at 118, 57.
    let sx = r.w / 146.0;
    let sy = r.h / 57.0;
    let at = |x: f32, y: f32| (r.x + x * sx, r.y + y * sy);
    let d = inset / sx.max(f32::EPSILON);
    let dy = inset / sy.max(f32::EPSILON);
    let (left, top, right, bottom) = (d, dy, 146.0 - d, 47.84 - dy);
    let radius = 4.0;
    let mut pts = vec![];
    let corner = |pts: &mut Vec<(f32, f32)>, cx: f32, cy: f32, from: f32| {
        for i in 0..=4 {
            let a = (from + i as f32 * 22.5).to_radians();
            pts.push(at(cx + radius * a.cos(), cy + radius * a.sin()));
        }
    };
    corner(&mut pts, left + radius, top + radius, 180.0);
    corner(&mut pts, right - radius, top + radius, 270.0);
    corner(&mut pts, right - radius, bottom - radius, 0.0);
    pts.push(at(127.0 - d, bottom));
    pts.push(at(118.0, 57.0 - dy * 1.5));
    pts.push(at(109.0 + d, bottom));
    corner(&mut pts, left + radius, bottom - radius, 90.0);
    pts
}

impl Model {
    /// The bar's frame: the picture area, the toolbar's top below it, and
    /// the DIP scale.
    fn media_layout(&self, bar: &MediaBar) -> Layout {
        let k = self.metrics.radius / Metrics::BASE.radius;
        let bottom = self.toolbar_top() - self.metrics.bottom_margin;
        bar.layout(self.video_rect(), bottom, k)
    }

    /// Whether a press at (x, y) is on the video controls.
    pub fn media_takes(&self, x: f32, y: f32) -> bool {
        self.media
            .as_ref()
            .is_some_and(|bar| bar.takes(&self.media_layout(bar), x, y))
    }

    pub fn media_down(&mut self, x: f32, y: f32) -> Vec<MediaAction> {
        let Some(bar) = self.media.as_ref() else {
            return vec![];
        };
        let l = self.media_layout(bar);
        self.media.as_mut().map_or(vec![], |b| b.down(&l, x, y))
    }

    pub fn media_move(&mut self, x: f32) -> Vec<MediaAction> {
        let Some(bar) = self.media.as_ref() else {
            return vec![];
        };
        let l = self.media_layout(bar);
        self.media.as_mut().map_or(vec![], |b| b.moved(&l, x))
    }

    pub fn media_up(&mut self, x: f32, y: f32) -> Vec<MediaAction> {
        let Some(bar) = self.media.as_ref() else {
            return vec![];
        };
        let l = self.media_layout(bar);
        self.media.as_mut().map_or(vec![], |b| b.up(&l, x, y))
    }

    pub fn media_cancel(&mut self) -> Vec<MediaAction> {
        self.media.as_mut().map_or(vec![], MediaBar::cancel)
    }

    /// Drawn over the picture, under the toolbar and the sidebar.
    pub(super) fn draw_media(&self, c: &mut dyn Canvas) {
        if let Some(bar) = &self.media {
            bar.draw(c, &self.media_layout(bar));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canvas::Recorder;

    fn layout(bar: &MediaBar) -> Layout {
        bar.layout(Rect::new(0.0, 0.0, 1920.0, 1080.0), 1000.0, 1.0)
    }

    fn center(r: Rect) -> (f32, f32) {
        (r.x + r.w / 2.0, r.y + r.h / 2.0)
    }

    fn click(bar: &mut MediaBar, at: (f32, f32)) -> Vec<MediaAction> {
        let l = layout(bar);
        let mut actions = bar.down(&l, at.0, at.1);
        actions.extend(bar.up(&l, at.0, at.1));
        actions
    }

    #[test]
    fn the_bar_is_770_by_48_centred_above_the_toolbar() {
        let bar = MediaBar::new(90.0, 0.5);
        let l = layout(&bar);
        assert_eq!(l.bar, Rect::new(575.0, 952.0, 770.0, 48.0));
        assert_eq!(l.previous, Rect::new(581.0, 952.0, 48.0, 48.0));
        assert_eq!(l.volume, Rect::new(1291.0, 952.0, 48.0, 48.0));
        assert_eq!(l.track.x, l.time.right() + 12.0);
        assert_eq!(l.track.right(), l.rate.x - 10.0);
        // The bubble's notch points at the volume button.
        assert_eq!(l.bubble, Rect::new(1207.0, 884.0, 134.0, 57.0));
        let tip = bubble_outline(l.bubble, 0.0)
            .into_iter()
            .fold((0.0, 0.0), |a: (f32, f32), p| if p.1 > a.1 { p } else { a });
        assert!((tip.0 - center(l.volume).0).abs() < 1.0, "{tip:?}");
        assert_eq!(tip.1, l.bubble.bottom());
        // A narrow window keeps it inside.
        let narrow = bar.layout(Rect::new(0.0, 0.0, 600.0, 400.0), 380.0, 1.0);
        assert_eq!((narrow.bar.x, narrow.bar.w), (0.0, 600.0));
        let big = bar.layout(Rect::new(0.0, 0.0, 3840.0, 2160.0), 2000.0, 2.0);
        assert_eq!((big.bar.w, big.bar.h), (1540.0, 96.0));
    }

    #[test]
    fn frame_buttons_pause_and_speed_choices_are_reachable() {
        let mut bar = MediaBar::new(10., 0.5);
        let l = layout(&bar);
        bar.play();
        for (button, dir) in [(l.previous, false), (l.next, true)] {
            assert_eq!(click(&mut bar, center(button)), [MediaAction::Step(dir)]);
            assert_eq!(bar.state, PlayState::Pause);
        }
        for (i, speed) in RATES.iter().enumerate() {
            assert!(click(&mut bar, center(l.rate)).is_empty());
            assert_eq!(
                click(&mut bar, center(MediaBar::rate_rect(&l, i))),
                [MediaAction::Rate(*speed)]
            );
            assert_eq!(bar.rate, *speed);
        }
    }

    #[test]
    fn time_rounds_up_only_past_half_a_second_and_within_the_length() {
        let s = |p, d| shown_position(p, d).as_secs();
        assert_eq!(s(0.0, 10.0), 0);
        assert_eq!(s(3.5, 10.0), 3);
        assert_eq!(s(3.501, 10.0), 4);
        assert_eq!(s(9.9, 10.0), 10);
        assert_eq!(s(9.9, 9.95), 9);
        assert_eq!(s(-1.0, 9.95), 0);
        let mut bar = MediaBar::new(83.4, 0.5);
        bar.position = 61.7;
        assert_eq!(bar.time_text(), "01:02 / 01:23");
        assert_eq!(refresh_interval(0.5), Duration::from_millis(100));
        assert_eq!(refresh_interval(1.0), Duration::from_secs(1));
    }

    #[test]
    fn play_pause_toggle_and_the_play_button() {
        let mut bar = MediaBar::new(10.0, 0.5);
        assert_eq!(bar.state, PlayState::Stop);
        assert!(!bar.play_button_shown(), "no picture placed yet");
        bar.center = Some((960.0, 540.0));
        assert!(bar.play_button_shown());
        assert_eq!(click(&mut bar, (960.0, 540.0)), [MediaAction::Play]);
        assert_eq!(bar.state, PlayState::Play);
        assert!(!bar.play_button_shown());
        // The button is gone: a press there is the picture's again.
        assert!(!bar.takes(&layout(&bar), 960.0, 540.0));
        let toggle = center(layout(&bar).toggle);
        assert_eq!(click(&mut bar, toggle), [MediaAction::Pause]);
        assert_eq!(bar.state, PlayState::Pause);
        assert!(bar.play_button_shown());
        assert_eq!(click(&mut bar, toggle), [MediaAction::Play]);
        bar.ended();
        assert_eq!((bar.state, bar.position), (PlayState::Stop, 0.0));
        assert!(bar.visible && bar.play_button_shown());
        // Released elsewhere: no click.
        let l = layout(&bar);
        bar.down(&l, toggle.0, toggle.1);
        assert!(bar.up(&l, 10.0, 10.0).is_empty());
    }

    #[test]
    fn the_bar_hides_two_seconds_into_the_first_play_only() {
        let mut bar = MediaBar::new(60.0, 0.5);
        let start = Instant::now();
        bar.play();
        assert!(!bar.tick(start + Duration::from_millis(1900)));
        assert!(bar.visible);
        assert!(bar.tick(start + Duration::from_millis(2100)));
        assert!(!bar.visible);
        // Pausing shows it again; playing on keeps it.
        bar.pause();
        assert!(bar.visible);
        bar.play();
        assert!(!bar.tick(start + Duration::from_secs(60)));
        assert!(bar.visible);
        // A press on the picture shows and hides it.
        bar.toggle_visible();
        assert!(!bar.visible);
        assert!(!bar.takes(&layout(&bar), 960.0, 976.0));
        bar.toggle_visible();
        assert!(bar.visible);
        // Paused before the 2 s are up: it stays.
        let mut early = MediaBar::new(60.0, 0.5);
        early.play();
        early.pause();
        assert!(!early.tick(start + Duration::from_secs(3)));
        assert!(early.visible);
    }

    #[test]
    fn dragging_the_progress_pauses_follows_and_plays_on() {
        let mut bar = MediaBar::new(100.0, 0.5);
        bar.play();
        let l = layout(&bar);
        let y = center(l.track).1;
        let at = |f: f32| l.track.x + 12.0 + f * (l.track.w - 24.0);
        assert_eq!(
            bar.down(&l, at(0.25), y),
            [MediaAction::Pause, MediaAction::Seek(25.0)]
        );
        assert_eq!(bar.state, PlayState::Pause);
        let moved = bar.moved(&l, at(0.5));
        assert_eq!(moved.len(), 1);
        let MediaAction::Seek(s) = moved[0] else {
            panic!()
        };
        assert!((s - 50.0).abs() < 1e-3);
        // Past the end it stops at the end.
        assert_eq!(bar.moved(&l, 5000.0), [MediaAction::Seek(100.0)]);
        let up = bar.up(&l, at(0.75), y);
        assert_eq!(up.len(), 2);
        assert!(matches!(up[0], MediaAction::Seek(s) if (s - 75.0).abs() < 1e-3));
        assert_eq!(up[1], MediaAction::Play);
        assert_eq!(bar.state, PlayState::Play);
        // 停止状态下显示定位画面，仍保持停止。
        let mut stopped = MediaBar::new(100.0, 0.5);
        assert_eq!(stopped.down(&l, at(0.5), y), [MediaAction::Seek(50.0)]);
        assert_eq!(stopped.up(&l, at(0.5), y), [MediaAction::Seek(50.0)]);
        assert_eq!(stopped.state, PlayState::Stop);
        assert_eq!(stopped.position, 50.0);
        assert!(stopped.shows_frame());
        stopped.ended();
        assert!(!stopped.shows_frame());
    }

    #[test]
    fn unknown_duration_disables_seeking_and_failure_offers_retry() {
        let mut bar = MediaBar::new(0.0, 0.5);
        let button = (960.0, 540.0);
        bar.center = Some(button);
        let progress = center(layout(&bar).track);
        assert!(click(&mut bar, progress).is_empty());
        assert_eq!(bar.time_text(), "00:00 / --:--");
        bar.failed();
        bar.toggle_visible();
        assert_eq!(click(&mut bar, button), [MediaAction::Retry]);
        bar.retrying();
        assert!(click(&mut bar, button).is_empty());
        bar.recovered(true);
        assert!(bar.shows_frame());
    }

    #[test]
    fn the_volume_button_opens_a_bubble_with_its_track() {
        let mut bar = MediaBar::new(10.0, 0.5);
        let l = layout(&bar);
        assert!(!bar.takes(&l, center(l.volume_track).0, center(l.volume_track).1));
        assert!(click(&mut bar, center(l.volume)).is_empty());
        assert!(bar.volume_open);
        let y = center(l.volume_track).1;
        assert_eq!(
            bar.down(&l, l.volume_track.x, y),
            [MediaAction::Volume(0.0)]
        );
        assert_eq!(
            bar.up(&l, l.volume_track.right(), y),
            [MediaAction::Volume(1.0)]
        );
        assert_eq!(bar.volume, 1.0);
        // Hiding the bar closes it.
        bar.toggle_visible();
        assert!(!bar.volume_open);
    }

    #[test]
    fn drawing_stays_on_the_bar_bubble_and_button() {
        let mut bar = MediaBar::new(10.0, 0.5);
        bar.center = Some((960.0, 540.0));
        bar.volume_open = true;
        let l = layout(&bar);
        let mut rec = Recorder::default();
        bar.draw(&mut rec, &l);
        assert!(rec.ops.iter().any(|o| o == "text 00:00 / 00:10 ffffffff"));
        let button = bar.play_button(1.0).unwrap();
        for &(x, y) in &rec.points {
            assert!(
                l.bar.inflate(0.5).contains(x, y)
                    || l.bubble.inflate(0.5).contains(x, y)
                    || button.inflate(0.5).contains(x, y),
                "({x}, {y})"
            );
        }
        bar.visible = false;
        let mut hidden = Recorder::default();
        bar.draw(&mut hidden, &l);
        assert!(hidden.ops.is_empty());
    }
}
