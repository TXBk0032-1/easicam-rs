//! Presenter window UI (design doc §10): bottom toolbar, expand panel, main menu,
//! "searching" placeholder and toasts.
//!
//! Platform-independent: the window feeds pointer events in and draws through
//! [`Canvas`]; commands the window must carry out (minimise, exit, photo …) come back
//! from [`Model::pointer_up`]. Everything else (mode, panel, menu) is handled here.
//!
//! The layout follows the old app so teachers find things where they expect them:
//! floating panels at the bottom — menu/minimise on the left; selection, annotate,
//! eraser, undo and a separate camera/settings panel in the middle; expand on the right.
//! Items are ordered by `sort` like the old app's `SortHint`.
//!
//! Extension: an [`Extension`] contributes toolbar items and handles their
//! [`Command::Custom`] clicks, without touching this module.

use crate::canvas::{Canvas, Color, Rect};
use crate::icons::Icon;
use crate::photo_gallery::Gallery;
use crate::theme::{self, Appearance, Metrics, SidebarMetrics};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

#[path = "ui_form.rs"]
mod form;
#[path = "ui_pdf.rs"]
mod pdf;
pub use form::ComboId;
use form::Form;
#[path = "ui_palette.rs"]
mod palette;
use palette::Palette;
#[path = "ui_media.rs"]
mod media;
pub use media::{MediaAction, MediaBar, PlayState, refresh_interval};
#[cfg(any(windows, test))]
#[path = "ui_info.rs"]
mod info;
#[cfg(any(windows, test))]
pub(crate) use info::InfoDialog;
#[path = "ui_scan.rs"]
mod scan;
pub use scan::{AREA_EDGE, AREA_FILL, ScanState};

const PANEL_TRANSITION_DURATION: Duration = Duration::from_millis(220);
/// WPF Popup PopupAnimation="Fade": opacity 0 -> 1 over 150 ms on open.
const POPUP_FADE: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Move,
    Pen,
    Eraser,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Photos,
    Cameras,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Left,
    Center,
    Right,
}

/// What a click asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    CancelImport,
    Menu,
    Minimize,
    Mode(Mode),
    Undo,
    TakePhoto,
    OpenCountdown,
    Countdown(u8),
    Photo(u64),
    ReturnLive,
    Compare,
    AddLive,
    ExitCompare,
    RemoveCell,
    RestoreLayout,
    RotateLeft,
    RotateRight,
    ZoomIn,
    ZoomOut,
    Fit,
    Mirror,
    PenColor(u32),
    PenWidth(u8),
    Clear,
    /// Hold 撤销: clear every stroke of the current picture, keeping the tool.
    ClearInk,
    SendToWhiteboard,
    DeletePhoto(u64),
    ExportPhoto,
    OpenDataFolder,
    OpenPhotoFolder,
    SelectCamera(usize),
    SetResolution(u32, u32),
    AutoResolution,
    SetHighFrameRate(bool),
    SetFreeze(bool),
    SetMirror(bool),
    SetAppearance(Appearance),
    RetentionOff,
    BrightnessDown,
    BrightnessUp,
    AutoBrightness,
    TextMode,
    ImageMode,
    DynamicMode,
    ToggleFrameRate,
    ToggleRetention,
    SetRetention(u16),
    SetDetailedLogging(bool),
    SetJpegQuality(u8),
    SetAutoDenoise(bool),
    ChangePhotoFolder,
    Light,
    Adjust,
    Settings,
    AppSettings,
    TogglePanel,
    Help,
    About,
    Exit,
    Import,
    /// 自动扫描 on the toolbar: the mode dialog.
    OpenScan,
    /// A mode was chosen in the dialog: start scanning.
    StartScan(crate::doc_scan::Kind),
    /// 退出扫描.
    ExitScan,
    /// 重新扫描, after the scan gave up.
    Rescan,
    /// Handled by the extension that registered the item.
    Custom(&'static str),
}

#[derive(Debug, Clone)]
pub struct Item {
    pub id: &'static str,
    pub label: &'static str,
    pub icon: Icon,
    pub command: Command,
    pub group: Group,
    /// Order within the group, smallest first.
    pub sort: f32,
    /// Draw a separator line before this item.
    pub separator: bool,
    /// Start a separate floating toolbar panel before this item.
    pub panel_break: bool,
    pub enabled: bool,
}

impl Item {
    pub fn new(
        id: &'static str,
        label: &'static str,
        icon: Icon,
        command: Command,
        group: Group,
        sort: f32,
    ) -> Self {
        Self {
            id,
            label,
            icon,
            command,
            group,
            sort,
            separator: false,
            panel_break: false,
            enabled: true,
        }
    }

    pub fn separated(mut self) -> Self {
        self.separator = true;
        self
    }

    pub fn new_panel(mut self) -> Self {
        self.panel_break = true;
        self
    }
}

/// A feature that adds toolbar items.
pub trait Extension {
    fn items(&self) -> Vec<Item>;
    /// Handle the click on one of this extension's `Command::Custom(id)` items.
    /// Returns a message to show as a toast, if any.
    fn on_command(&mut self, id: &'static str) -> Option<String>;
}

/// The old app's toolbar, minus account and AI features (non-goals, §2).
pub fn default_items() -> Vec<Item> {
    use Command as C;
    use Group::*;
    vec![
        Item::new("menu", "菜单", Icon::Menu, C::Menu, Left, 1.0),
        Item::new(
            "minimize",
            "最小化",
            Icon::Minimize,
            C::Minimize,
            Left,
            11.0,
        ),
        Item::new(
            "move",
            "移动",
            Icon::Move,
            C::Mode(Mode::Move),
            Center,
            41.0,
        ),
        Item::new("pen", "批注", Icon::Pen, C::Mode(Mode::Pen), Center, 51.0),
        Item::new(
            "eraser",
            "橡皮",
            Icon::Eraser,
            C::Mode(Mode::Eraser),
            Center,
            61.0,
        ),
        Item::new("undo", "撤销", Icon::Undo, C::Undo, Center, 71.0),
        Item::new("photo", "拍照", Icon::Photo, C::TakePhoto, Center, 91.0).new_panel(),
        Item::new(
            "countdown",
            "倒计时",
            Icon::Timer,
            C::OpenCountdown,
            Center,
            92.0,
        ),
        // ImageEnhanceDisplayToolBarItem, between the countdown and the lamp.
        Item::new("scan", "自动扫描", Icon::Scan, C::OpenScan, Center, 101.0),
        Item::new("light", "展台灯", Icon::Light, C::Light, Center, 121.0),
        Item::new("adjust", "画面调节", Icon::Adjust, C::Adjust, Center, 131.0).separated(),
        Item::new(
            "settings",
            "设置",
            Icon::Settings,
            C::Settings,
            Center,
            132.0,
        ),
        Item::new(
            "panel",
            "展开",
            Icon::ChevronUp,
            C::TogglePanel,
            Right,
            141.0,
        ),
        Item::new(
            "compare-teaching",
            "对比教学",
            Icon::Compare,
            C::Compare,
            Right,
            142.0,
        ),
        Item::new(
            "save-selected",
            "保存",
            Icon::Save,
            C::ExportPhoto,
            Right,
            143.0,
        ),
    ]
}

/// Entries of the main menu (button "菜单").
///
/// 「设置」原版菜单里没有，这里多放一个，教师在左下角也能打开设置。
const MAIN_MENU_SCALE: f32 = 1.25;
const MENU: [(Command, &str, Icon); 4] = [
    (Command::AppSettings, "设置", Icon::Settings),
    (Command::Help, "帮助", Icon::Help),
    (Command::About, "关于我们", Icon::About),
    (Command::Exit, "退出", Icon::Exit),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hit {
    Item(usize),
    Tab(Tab),
    Entry(Command),
    Camera(usize),
    Import,
    Popup(Command),
    Photo(u64),
    PdfCover(u64),
    CollapsePdf(u64),
    PdfKey(pdf::Key),
    SidebarList,
    /// 色板 title row (drag to move) and its close button.
    PaletteTitle,
    PaletteClose,
    /// 自动扫描's mode dialog: a mode, and its close button.
    ScanMode(crate::doc_scan::Kind),
    ScanClose,
    #[cfg(any(windows, test))]
    InfoClose,
    #[cfg(any(windows, test))]
    InfoDismiss,
    /// 退出扫描 or 重新扫描.
    ScanButton(Command),
    /// Inside a panel or popup but on nothing clickable.
    Absorb,
}

struct SidePanel {
    rect: Rect,
    tabs: [(Tab, Rect); 2],
    body: Rect,
    list: Rect,
    /// 当前页第一张可见照片在相册里的下标。
    photo_offset: usize,
    rows: Vec<(Hit, Rect)>,
}

/// A row of a menu or popup list: what it does, its label and icon, its box.
type Entry = (Command, &'static str, Icon, Rect);

struct Layout {
    toolbar_top: f32,
    panels: Vec<Rect>,
    items: Vec<(usize, Rect)>,
    separators: Vec<Rect>,
    /// Index in `panels` of the right bar (展开/对比教学/保存). The same bar is the
    /// sidebar's bottom row when expanded, so it is drawn above the sidebar and
    /// moves with it instead of being replaced by separate sidebar buttons.
    right_panel: Option<usize>,
    right_separators: Vec<Rect>,
    side: Option<SidePanel>,
    menu: Option<(Rect, Vec<Entry>)>,
    popup: Option<(Rect, Vec<Entry>)>,
    /// 画面调节 or 设置.
    form: Option<Form>,
    /// 色板 of the pen.
    palette: Option<Palette>,
}

/// 情景模式 of a presenter (UsageMode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PictureKind {
    Image,
    Text,
    Dynamic,
}

struct PanelTransition {
    started: Instant,
    from: f32,
    to: f32,
    tab: Tab,
}

impl PanelTransition {
    fn duration(&self) -> Duration {
        PANEL_TRANSITION_DURATION.mul_f32((self.to - self.from).abs())
    }
}

struct ListTouch {
    tab: Tab,
    row_h: f32,
    start_y: f32,
    steps: isize,
    scrolling: bool,
}

pub struct Model {
    pub metrics: Metrics,
    pub appearance: Appearance,
    items: Vec<Item>,
    extensions: Vec<Box<dyn Extension>>,
    pub mode: Mode,
    pub panel: Option<Tab>,
    panel_progress: f32,
    panel_transition: Option<PanelTransition>,
    menu_open: bool,
    hover: Option<Hit>,
    pressed: Option<Hit>,
    /// When the current press started, for long-press menus.
    pressed_at: Option<Instant>,
    /// The current press already opened a menu; its release does nothing.
    long_pressed: bool,
    pub has_frame: bool,
    pub connection_status: String,
    pub cameras: Vec<(usize, String)>,
    pub current_camera: Option<usize>,
    pub gallery: Gallery,
    /// Display rows supplied by storage/session. This keeps the UI independent of image bytes.
    pub photo_rows: Vec<(u64, String)>,
    pdf_stacks: Vec<pdf::Stack>,
    photo_index: BTreeMap<u64, usize>,
    pdf_jump: Option<u32>,
    /// The length of each video in the list, shown over its thumbnail.
    pub video_durations: BTreeMap<u64, Duration>,
    /// The controls of the video page shown, if it is one.
    pub media: Option<MediaBar>,
    pub selected_photo: Option<u64>,
    pub compare: bool,
    pub is_live: bool,
    pub from_whiteboard: bool,
    pub fullscreen: bool,
    pub add_enabled: bool,
    pub can_add_live: bool,
    /// Lamp state reported by the camera; the lamp icon turns orange while it is on.
    pub light_on: bool,
    /// No SC06 has been found for 15 s while the window was visible.
    pub no_camera_hint: bool,
    pub auto_brightness: bool,
    pub picture: PictureKind,
    /// 画面锁定: the live picture holds its last frame.
    pub frozen: bool,
    pub mirrored: bool,
    /// 仅展示当前机型支持的功能。
    pub presenter: Option<&'static crate::camera::Presenter>,
    pub current_resolution: Option<(u32, u32)>,
    pub preferred_resolution: Option<(u32, u32)>,
    /// A just-captured photo whose thumbnail flashes (SlideEnphasizeEffectStoryBoard).
    emphasis: Option<(u64, Instant)>,
    popup: Option<Popup>,
    /// 照片列表的起始偏移，从底部数起。
    pub scroll_offset: usize,
    /// 展台与照片列表各自保留滚动位置。
    camera_scroll: usize,
    list_touch: Option<ListTouch>,
    pub resolutions: Vec<(u32, u32)>,
    pub prefer_high_frame_rate: bool,
    pub retention_enabled: bool,
    pub retention_days: u16,
    pub storage_path: String,
    pub pen_color: u32,
    /// Stroke width in DIP.
    pub pen_width: u8,
    pub ink_pressure: u8,
    pub prediction: crate::ink_predict::PredictionSettings,
    /// Top-left of a 色板 the teacher dragged; None places it above the pen.
    palette_pos: Option<(f32, f32)>,
    /// Pointer offset inside the 色板 while its title row is dragged.
    palette_drag: Option<(f32, f32)>,
    /// When the menu or popup now showing opened, for its fade-in.
    overlay_opened: Option<Instant>,
    /// Undo clicks in a row; the third shows how to clear everything.
    undo_clicks: u8,
    /// A command a long press produced, for the window to carry out.
    queued: Option<Command>,
    pub(crate) import_progress: Option<(String, u8)>,
    toast: Option<String>,
    /// A toast was shown since the window last started its hide timer.
    toast_fresh: bool,
    size: (f32, f32),
    clear_drag_start: Option<f32>,
    clear_drag_progress: f32,
    /// A running scan (自动扫描), as the window reports it.
    pub scan: Option<ScanState>,
    /// 自动扫描模式选择框是否打开。
    scan_dialog: bool,
    #[cfg(any(windows, test))]
    info_dialog: Option<InfoDialog>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Popup {
    Pen,
    Eraser,
    Adjust,
    Countdown,
}

impl Model {
    pub fn new(metrics: Metrics) -> Self {
        let mut m = Self {
            metrics,
            appearance: Appearance::default(),
            items: Vec::new(),
            extensions: Vec::new(),
            mode: Mode::Move,
            panel: None,
            panel_progress: 0.0,
            panel_transition: None,
            menu_open: false,
            hover: None,
            pressed: None,
            pressed_at: None,
            long_pressed: false,
            has_frame: false,
            connection_status: "正在连接展台…".into(),
            cameras: Vec::new(),
            current_camera: None,
            gallery: Gallery::new(),
            photo_rows: Vec::new(),
            pdf_stacks: Vec::new(),
            photo_index: BTreeMap::new(),
            pdf_jump: None,
            video_durations: BTreeMap::new(),
            media: None,
            selected_photo: None,
            compare: false,
            can_add_live: true,
            light_on: false,
            no_camera_hint: false,
            emphasis: None,
            auto_brightness: true,
            picture: PictureKind::Image,
            frozen: false,
            mirrored: false,
            presenter: None,
            current_resolution: None,
            preferred_resolution: None,
            popup: None,
            scroll_offset: 0,
            camera_scroll: 0,
            list_touch: None,
            resolutions: vec![(1920, 1080), (1280, 720), (640, 480)],
            prefer_high_frame_rate: false,
            retention_enabled: true,
            retention_days: 180,
            storage_path: String::new(),
            pen_color: palette::PEN_COLORS[0],
            pen_width: palette::PEN_WIDTHS[0],
            ink_pressure: 100,
            prediction: Default::default(),
            palette_pos: None,
            palette_drag: None,
            overlay_opened: None,
            undo_clicks: 0,
            queued: None,
            toast_fresh: false,
            is_live: true,
            from_whiteboard: false,
            fullscreen: false,
            add_enabled: true,
            import_progress: None,
            toast: None,
            size: (0.0, 0.0),
            clear_drag_start: None,
            clear_drag_progress: 0.0,
            scan: None,
            scan_dialog: false,
            #[cfg(any(windows, test))]
            info_dialog: None,
        };
        for item in default_items() {
            m.add_item(item);
        }
        m
    }

    /// Add an item, keeping each group ordered by `sort`.
    pub fn add_item(&mut self, item: Item) {
        let at = self
            .items
            .iter()
            .position(|i| i.sort > item.sort)
            .unwrap_or(self.items.len());
        self.items.insert(at, item);
    }

    pub fn register(&mut self, ext: Box<dyn Extension>) {
        for item in ext.items() {
            self.add_item(item);
        }
        self.extensions.push(ext);
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    pub fn resize(&mut self, w: f32, h: f32) {
        self.size = (w, h);
        self.clamp_sidebar_scroll();
    }

    pub fn toolbar_top(&self) -> f32 {
        self.layout().toolbar_top
    }

    /// Area of the live or photo surface: the whole window, under the toolbar.
    pub fn video_rect(&self) -> Rect {
        let (mut w, mut h) = self.size;
        // 课件两边可能写满文字。单页展示时让出悬浮控件的空间，绘制与触控共用该区域。
        if !self.compare
            && self
                .selected_photo
                .is_some_and(|id| self.pdf_for(id).is_some())
        {
            w -= self.sidebar_metrics().width * self.panel_progress;
            h -= self.metrics.bottom_margin + self.metrics.item_h;
        }
        Rect::new(0.0, 0.0, w.max(1.0), h.max(1.0))
    }

    /// Live cell that has no frame yet. With no SC06 attached this is 4419's
    /// NoCameraPromote (camera glyph, 正在查找展台设备..., a hint after 15 s);
    /// otherwise the link status, which carries open and reconnect errors.
    pub fn draw_live_placeholder(&self, c: &mut dyn Canvas, r: Rect) {
        let s = self.metrics.radius / Metrics::BASE.radius;
        if !self.cameras.is_empty() {
            c.text(
                &self.connection_status,
                r,
                20.0 * s,
                theme::PLACEHOLDER_TEXT,
            );
            return;
        }
        // StackPanel: 64x48 image, 18 + 20 px title, 36 + 24 px hint row. The hint
        // row is Hidden rather than Collapsed in 4419, so it always takes its space.
        let title_h = 28.0 * s;
        let hint_h = 34.0 * s;
        let total = 48.0 * s + 18.0 * s + title_h + 36.0 * s + hint_h;
        let top = r.y + (r.h - total) / 2.0;
        let gx = r.x + (r.w - 64.0 * s) / 2.0;
        c.fill_round_rect(
            Rect::new(gx, top, 46.0 * s, 48.0 * s),
            4.0 * s,
            theme::NO_CAMERA_GLYPH,
        );
        const LENS: [(f32, f32); 8] = [
            (42.0, 12.381),
            (58.401, 6.133),
            (61.493, 4.955),
            (64.0, 6.687),
            (64.0, 38.001),
            (61.498, 41.047),
            (58.401, 41.867),
            (42.0, 35.619),
        ];
        let lens = LENS
            .iter()
            .map(|&(x, y)| (gx + x * s, top + y * s))
            .collect();
        c.fill_path(&[lens], theme::NO_CAMERA_GLYPH);
        let title_y = top + 48.0 * s + 18.0 * s;
        c.text(
            "正在查找展台设备...",
            Rect::new(r.x, title_y, r.w, title_h),
            20.0 * s,
            theme::NO_CAMERA_TEXT,
        );
        if self.no_camera_hint {
            // 4419 links to its environment checker here; the rewrite has none.
            c.text(
                "查找不到？请检查展台的 USB 连接",
                Rect::new(r.x, title_y + title_h + 36.0 * s, r.w, hint_h),
                24.0 * s,
                theme::NO_CAMERA_TEXT,
            );
        }
    }

    fn select_tool(&mut self, mode: Mode, popup: Popup) {
        if self.mode == mode {
            self.popup = toggle_popup(self.popup, popup);
        } else {
            self.mode = mode;
            self.popup = None;
        }
    }

    /// Holding a tool with options opens them. Call periodically while a press is
    /// down; returns true when the menu just opened.
    pub fn long_press_tick(&mut self) -> bool {
        if self.long_pressed || !self.pressed_at.is_some_and(|at| at.elapsed() >= LONG_PRESS) {
            return false;
        }
        let Some(Hit::Item(i)) = self.pressed else {
            return false;
        };
        // Only while the pointer is still on the button it pressed.
        if self.hover != self.pressed {
            return false;
        }
        let (mode, popup) = match self.items[i].command {
            Command::Mode(Mode::Pen) => (Mode::Pen, Popup::Pen),
            Command::Mode(Mode::Eraser) => (Mode::Eraser, Popup::Eraser),
            // UndoButtonHold: ClearAllInk, then 长按清屏，单击撤销.
            Command::Undo => {
                self.long_pressed = true;
                self.undo_clicks = 0;
                self.queued = Some(Command::ClearInk);
                return true;
            }
            _ => return false,
        };
        let before = self.overlay_key();
        self.mode = mode;
        self.menu_open = false;
        self.popup = Some(popup);
        self.long_pressed = true;
        self.note_overlay(before);
        true
    }

    /// The command a long press produced, if any.
    pub fn take_command(&mut self) -> Option<Command> {
        self.queued.take()
    }

    /// Whether a toast appeared since the last call (the window then starts the
    /// timer that hides it).
    pub fn take_fresh_toast(&mut self) -> bool {
        std::mem::take(&mut self.toast_fresh)
    }

    /// Whether (x, y) is on the open sidebar.
    pub fn over_sidebar(&self, x: f32, y: f32) -> bool {
        self.layout()
            .side
            .is_some_and(|side| side.rect.contains(x, y))
    }

    fn overlay_key(&self) -> (bool, Option<Popup>) {
        (self.menu_open, self.popup)
    }

    /// After a change to the menu or popup: a newly shown one fades in, and a
    /// closed 色板 forgets where it was dragged (WPF re-places a reopened popup).
    fn note_overlay(&mut self, before: (bool, Option<Popup>)) {
        let (menu, popup) = self.overlay_key();
        if (menu && !before.0) || (popup.is_some() && popup != before.1) {
            self.overlay_opened = Some(Instant::now());
        }
        if popup != Some(Popup::Pen) {
            self.palette_pos = None;
            self.palette_drag = None;
        }
    }

    /// Whether a menu or popup is still fading in.
    pub fn popup_fade_active(&self) -> bool {
        self.overlay_opened
            .is_some_and(|at| at.elapsed() < POPUP_FADE)
    }

    /// Centre of toolbar item `id`, for tests that drive the model by clicks.
    #[cfg(test)]
    pub(crate) fn item_center(&self, id: &str) -> Option<(f32, f32)> {
        let l = self.layout();
        l.items
            .iter()
            .find(|(i, _)| self.items[*i].id == id)
            .map(|(_, r)| (r.x + r.w / 2.0, r.y + r.h / 2.0))
    }

    /// Finish the sidebar slide and popup fade at once, for still pictures.
    #[cfg(all(windows, test))]
    pub(crate) fn settle(&mut self) {
        if let Some(t) = self.panel_transition.as_mut() {
            t.started = Instant::now() - PANEL_TRANSITION_DURATION;
            self.advance_panel_transition();
        }
        if self.overlay_opened.is_some() {
            self.overlay_opened = Some(Instant::now() - POPUP_FADE);
        }
    }

    fn popup_opacity(&self) -> f32 {
        self.overlay_opened.map_or(1.0, |at| {
            (at.elapsed().as_secs_f32() / POPUP_FADE.as_secs_f32()).min(1.0)
        })
    }

    /// Pen stroke width in window pixels.
    pub fn pen_stroke_px(&self) -> f32 {
        self.pen_width as f32 * self.metrics.radius / Metrics::BASE.radius
    }

    /// Our own photo actions above the import button (4419 has none here; its
    /// selected thumbnail itself says 再次点击，返回直播).
    fn photo_context_commands(&self) -> Vec<Command> {
        let mut commands = Vec::new();
        if self.from_whiteboard && (self.is_live || self.selected_photo.is_some()) {
            commands.push(Command::SendToWhiteboard);
        }
        if let Some(id) = self.selected_photo {
            if self.active_pdf().is_some() {
                commands.push(Command::Compare);
            }
            commands.push(Command::DeletePhoto(id));
        }
        if self.compare {
            commands.push(Command::AddLive);
            commands.push(Command::RemoveCell);
            if self.fullscreen {
                commands.push(Command::RestoreLayout);
            }
        }
        commands
    }

    fn photo_context_height(&self) -> f32 {
        let rows = self
            .photo_context_commands()
            .len()
            .div_ceil(PHOTO_CONTEXT_PER_ROW);
        rows as f32 * 32.0 * self.sidebar_metrics().scale
    }

    fn sidebar_body_height(&self, sm: &SidebarMetrics) -> f32 {
        let m = &self.metrics;
        (self.size.1 - m.bottom_margin - m.item_h - sm.tab_h - 13.0 * sm.scale).max(0.0)
    }

    fn photo_list_height(&self, sm: &SidebarMetrics) -> f32 {
        (self.sidebar_body_height(sm) - sm.import_h - sm.gap - self.photo_context_height()).max(0.0)
    }

    /// 照片列表能完整显示的行数。
    fn photo_capacity(&self) -> usize {
        let sm = self.sidebar_metrics();
        (self.photo_list_height(&sm) / (sm.thumb_h + sm.gap)) as usize
    }

    fn camera_capacity(&self) -> usize {
        (self.sidebar_body_height(&self.sidebar_metrics()) / self.camera_row_h()) as usize
    }

    fn max_scroll_offset(&self, tab: Tab) -> usize {
        match tab {
            Tab::Photos => self
                .photo_count()
                .saturating_sub(self.photo_capacity().max(1)),
            Tab::Cameras => self
                .cameras
                .len()
                .saturating_sub(self.camera_capacity().max(1)),
        }
    }

    pub fn clamp_sidebar_scroll(&mut self) {
        self.scroll_offset = self.scroll_offset.min(self.max_scroll_offset(Tab::Photos));
        self.camera_scroll = self.camera_scroll.min(self.max_scroll_offset(Tab::Cameras));
    }

    /// Show the photo page if the sidebar is hidden (4419 only selects the photo
    /// page when it has to open the sidebar).
    fn show_photo_sidebar(&mut self) {
        let now = Instant::now();
        self.advance_panel_at(now);
        if !self.panel_opening() {
            self.transition_panel(now, Tab::Photos, 1.0);
        }
    }

    /// 将指定照片滚动到可见范围内。
    fn scroll_into_view(&mut self, index: usize) {
        let capacity = self.photo_capacity().max(1);
        self.scroll_offset = self.scroll_offset.min(self.max_scroll_offset(Tab::Photos));
        if index < self.scroll_offset {
            self.scroll_offset = index;
        } else if index >= self.scroll_offset + capacity {
            self.scroll_offset = index + 1 - capacity;
        }
    }

    /// Take-photo while a photo is shown: 4419 shows 返回直播画面即可拍照 and
    /// RaiseTryToSetSelectedItemVisible (open the sidebar, scroll to the photo).
    pub fn remind_return_to_live(&mut self) {
        self.remind_live("返回直播画面即可拍照");
    }

    /// Say `text`, open the sidebar and bring the shown photo into its view.
    fn remind_live(&mut self, text: &str) {
        self.popup = None;
        self.show_toast(text);
        self.show_photo_sidebar();
        if let Some(index) = self.selected_photo.and_then(|id| {
            if self.photo_rows.is_empty() {
                self.gallery.all().iter().position(|p| p.id == id)
            } else {
                self.photo_position(id)
            }
        }) {
            self.scroll_into_view(index);
        }
    }

    /// A new capture: open the photo page if hidden, scroll to the end and flash
    /// the new thumbnail. The view itself stays where it is.
    pub fn photo_captured(&mut self, id: u64) {
        self.show_photo_sidebar();
        self.scroll_to_end();
        self.emphasis = Some((id, Instant::now()));
    }

    /// 照片列表有新增时滚动到最新一页。
    pub fn scroll_to_end(&mut self) {
        self.scroll_offset = self.max_scroll_offset(Tab::Photos);
    }

    /// Whether a thumbnail is flashing; drops a finished flash.
    pub fn emphasis_active(&mut self) -> bool {
        if self
            .emphasis
            .is_some_and(|(_, at)| at.elapsed() >= EMPHASIS_DURATION * 2)
        {
            self.emphasis = None;
        }
        self.emphasis.is_some()
    }

    /// Flash opacity: 0.15 -> 1 over 1 s with PowerEase(3) EaseIn, auto-reversed.
    fn emphasis_opacity(&self, id: u64) -> Option<f32> {
        let (photo, at) = self.emphasis?;
        if photo != id {
            return None;
        }
        let e = at.elapsed().as_secs_f32() / EMPHASIS_DURATION.as_secs_f32();
        if e >= 2.0 {
            return None;
        }
        let t = if e <= 1.0 { e } else { 2.0 - e };
        Some(0.15 + 0.85 * t.powi(3))
    }

    /// Selection and flash drawn over the thumbnail bitmaps (SlideManagerView
    /// item template): mask, back-to-live hint, 4 px accent and 1 px white border.
    pub fn draw_thumbnail_overlays(&self, c: &mut dyn Canvas) {
        self.draw_thumbnail_overlays_at(c, self.thumbnails_in(&self.layout()));
    }

    fn draw_thumbnail_overlays_at(
        &self,
        c: &mut dyn Canvas,
        thumbnails: impl IntoIterator<Item = (u64, Rect)>,
    ) {
        let sm = self.sidebar_metrics();
        for (id, thumb) in thumbnails {
            if let Some(stack) = self.pdf_for(id) {
                if !stack.expanded {
                    pdf::draw_badge(c, thumb, &sm);
                } else if self.selected_photo == Some(id)
                    && !self.compare
                    && self.hover == Some(Hit::Photo(id))
                {
                    let h = sm.font * 1.6;
                    let strip = Rect::new(thumb.x, thumb.bottom() - h, thumb.w, h);
                    c.fill_round_rect(strip, 0., theme::THUMB_MASK);
                    c.text("再次点击，返回直播", strip, sm.font, theme::CHECKED);
                }
                continue;
            }
            if let Some(&length) = self.video_durations.get(&id) {
                draw_video_length(c, thumb, &sm, length);
            }
            let selected = self.selected_photo == Some(id);
            let opacity = if selected {
                Some(1.0)
            } else {
                self.emphasis_opacity(id)
            };
            let Some(opacity) = opacity else {
                continue;
            };
            let alpha =
                |c: Color| Color(((c.a() as f32 * opacity) as u32) << 24 | (c.0 & 0xFF_FFFF));
            if selected && self.compare {
                // Comparison picks keep only the frame.
                c.stroke_round_rect(
                    thumb.inflate(-2.0 * sm.scale),
                    0.0,
                    theme::SIDEBAR_SELECTED,
                    4.0 * sm.scale,
                );
                continue;
            }
            c.fill_round_rect(thumb, 0.0, alpha(theme::THUMB_MASK));
            if selected {
                let icon = back_to_live_icon_size(sm.thumb_h / sm.scale) * sm.scale;
                let text_h = sm.font * 1.4;
                let top = thumb.y + (thumb.h - icon - text_h) * 0.5;
                draw_back_to_live_icon(
                    c,
                    Rect::new(thumb.x + (thumb.w - icon) * 0.5, top, icon, icon),
                );
                c.text(
                    "再次点击，返回直播",
                    Rect::new(thumb.x, top + icon, thumb.w, text_h),
                    sm.font,
                    theme::CHECKED,
                );
                c.stroke_round_rect(
                    thumb.inflate(-3.5 * sm.scale),
                    0.0,
                    theme::CHECKED,
                    sm.scale,
                );
            }
            c.stroke_round_rect(
                thumb.inflate(-2.0 * sm.scale),
                0.0,
                alpha(theme::SIDEBAR_SELECTED),
                4.0 * sm.scale,
            );
        }
    }

    pub fn panel_transition_active(&self) -> bool {
        self.panel_transition.is_some()
    }

    /// 按经过的时间更新侧栏位置。
    pub fn advance_panel_transition(&mut self) -> bool {
        self.advance_panel_at(Instant::now())
    }

    fn advance_panel_at(&mut self, now: Instant) -> bool {
        let Some(transition) = &self.panel_transition else {
            return false;
        };
        let elapsed = now.saturating_duration_since(transition.started);
        let t = (elapsed.as_secs_f32() / transition.duration().as_secs_f32()).clamp(0.0, 1.0);
        let eased = 1.0 - (1.0 - t).powi(3);
        let progress = transition.from + (transition.to - transition.from) * eased;
        let finished = t >= 1.0;
        let target = transition.to;
        let tab = transition.tab;
        self.panel_progress = if finished { target } else { progress };
        if finished {
            self.panel = (target > 0.5).then_some(tab);
            self.panel_transition = None;
        }
        true
    }

    fn transition_panel(&mut self, now: Instant, tab: Tab, to: f32) {
        if to > 0.5 {
            self.panel = Some(tab);
        }
        let transition = PanelTransition {
            started: now,
            from: self.panel_progress,
            to,
            tab,
        };
        if transition.duration().is_zero() {
            self.panel = (to > 0.5).then_some(tab);
            self.panel_progress = to;
            self.panel_transition = None;
        } else {
            self.panel_transition = Some(transition);
        }
    }

    fn visible_panel_tab(&self) -> Option<Tab> {
        self.panel.or_else(|| {
            self.panel_transition
                .as_ref()
                .filter(|_| self.panel_progress > 0.0)
                .map(|transition| transition.tab)
        })
    }

    /// 侧栏从底部叠放，向上滚轮显示序号更大的行。
    pub fn scroll(&mut self, delta: i32) -> bool {
        self.panel
            .is_some_and(|tab| self.scroll_sidebar_rows(tab, delta.signum() as isize))
    }

    fn scroll_sidebar_rows(&mut self, tab: Tab, step: isize) -> bool {
        let max = self.max_scroll_offset(tab);
        let offset = match tab {
            Tab::Photos => &mut self.scroll_offset,
            Tab::Cameras => &mut self.camera_scroll,
        };
        let next = (*offset).min(max).saturating_add_signed(step).min(max);
        let changed = *offset != next;
        *offset = next;
        changed
    }

    /// 展台列表每行的高度为基础菜单行高的两倍。
    fn camera_row_h(&self) -> f32 {
        2.0 * self.metrics.popup_item_h
    }

    /// Visible thumbnail bounds keyed by the gallery photo id.
    pub fn thumbnail_rects(&self) -> Vec<(u64, Rect)> {
        self.thumbnails_in(&self.layout()).collect()
    }

    fn thumbnails_in<'a>(&'a self, layout: &'a Layout) -> impl Iterator<Item = (u64, Rect)> + 'a {
        layout
            .side
            .iter()
            .flat_map(|side| &side.rows)
            .filter_map(|(hit, row)| match hit {
                Hit::Photo(id) | Hit::PdfCover(id) => Some((
                    *id,
                    self.pdf_for(*id).map_or_else(
                        || self.photo_thumbnail_rect(*row),
                        |stack| self.pdf_layout(*row, stack).thumb,
                    ),
                )),
                _ => None,
            })
    }

    fn sidebar_metrics(&self) -> SidebarMetrics {
        SidebarMetrics::for_window(
            self.size.0,
            self.metrics.panel_pad / Metrics::BASE.panel_pad,
        )
    }

    /// Right bar item widths. 4419 keeps this bar (DisplayToolbar.RightContainer)
    /// fixed while the sidebar appears behind it, so the widths do not depend on
    /// the sidebar state.
    ///
    /// When the sidebar is open the bar becomes its bottom row, so it is exactly
    /// as wide as the sidebar, split 72 : 120 : 92 between 展开, 对比教学 and 保存.
    fn right_item_width(&self, command: Command) -> f32 {
        let scale = self.metrics.icon / 32.0;
        let item_w = self.metrics.item_w / scale;
        let base = |command: Command| match command {
            Command::Compare => 120.0,
            Command::ExportPhoto => 92.0,
            _ => item_w,
        };
        let right = self.items.iter().filter(|i| i.group == Group::Right);
        let natural: f32 = right.clone().map(|i| base(i.command) * scale).sum();
        let dividers = right.count().saturating_sub(1) as f32 * scale;
        let room = self.sidebar_metrics().width - self.metrics.side_margin - dividers;
        // Spread to exactly the sidebar's width, so the opened sidebar's bottom
        // row is this bar edge to edge.
        let fit = if natural > 0.0 { room / natural } else { 1.0 };
        base(command) * scale * fit
    }

    fn photo_count(&self) -> usize {
        if self.photo_rows.is_empty() {
            self.gallery.count()
        } else {
            self.photo_rows.len() + self.pdf_extra()
        }
    }

    fn photo_id(&self, index: usize) -> Option<u64> {
        if self.photo_rows.is_empty() {
            self.gallery.get_by_index(index).map(|p| p.id)
        } else {
            self.visible_photo(index)
        }
    }

    pub fn show_toast(&mut self, text: impl Into<String>) {
        self.toast = Some(text.into());
        self.toast_fresh = true;
    }

    /// Returns true if a toast was showing.
    pub fn clear_toast(&mut self) -> bool {
        self.toast.take().is_some()
    }

    /// 清除临时界面状态，保留工具模式和侧栏。
    pub fn reset_transient(&mut self) {
        self.menu_open = false;
        self.popup = None;
        self.hover = None;
        self.pressed = None;
        self.pressed_at = None;
        self.long_pressed = false;
        self.clear_drag_start = None;
        self.clear_drag_progress = 0.0;
        self.palette_pos = None;
        self.palette_drag = None;
        self.list_touch = None;
        self.toast = None;
        self.scan_dialog = false;
        #[cfg(any(windows, test))]
        {
            self.info_dialog = None;
        }
    }

    /// Returns true if the hover highlight changed.
    pub fn pointer_move(&mut self, x: f32, y: f32) -> bool {
        if let Some((dx, dy)) = self.palette_drag {
            // ColorPopup.DragPopup: the title row moves the palette.
            self.palette_pos = Some((x - dx, y - dy));
            return true;
        }
        if let Some(start) = self.clear_drag_start {
            let threshold = self.layout().popup.map(|(r, _)| r.w * 0.8).unwrap_or(100.0);
            self.clear_drag_progress = ((x - start).abs() / threshold).clamp(0.0, 1.0);
        }
        let hit = self
            .hit_test(x, y)
            .filter(|h| !matches!(h, Hit::Absorb | Hit::SidebarList));
        let changed = hit != self.hover;
        self.hover = hit;
        changed
    }

    pub fn pointer_leave(&mut self) -> bool {
        self.hover.take().is_some()
    }

    /// The press was taken away (capture lost): forget it, including a pending
    /// long press and a clear swipe.
    pub fn pointer_cancel(&mut self) {
        self.pressed = None;
        self.pressed_at = None;
        self.long_pressed = false;
        self.clear_drag_start = None;
        self.clear_drag_progress = 0.0;
        self.palette_drag = None;
        self.list_touch = None;
    }

    /// A press at (x, y) goes to the UI: it hits the toolbar or a menu, or
    /// closes the one open. What [`Self::pointer_down`] returns, without
    /// pressing anything.
    pub fn takes(&self, x: f32, y: f32) -> bool {
        self.hit_test(x, y).is_some() || self.menu_open || self.popup.is_some()
    }

    /// Returns true if the UI took the press (the video area did not get it).
    pub fn pointer_down(&mut self, x: f32, y: f32) -> bool {
        self.begin_press(x, y, false)
    }

    pub fn touch_down(&mut self, x: f32, y: f32) -> bool {
        self.begin_press(x, y, true)
    }

    fn begin_press(&mut self, x: f32, y: f32, touch: bool) -> bool {
        let hit = self.hit_test(x, y);
        self.list_touch = if touch {
            self.touch_list_at(y, hit)
        } else {
            None
        };
        self.clear_drag_start = (hit == Some(Hit::Popup(Command::Clear))).then_some(x);
        self.clear_drag_progress = 0.0;
        self.pressed = hit;
        // 触摸按下前没有悬停，用按下的位置高亮对应项。
        self.hover = hit.filter(|h| !matches!(h, Hit::Absorb | Hit::SidebarList));
        self.pressed_at = Some(Instant::now());
        self.long_pressed = false;
        if hit == Some(Hit::PaletteTitle)
            && let Some(p) = &self.layout().palette
        {
            self.palette_drag = Some((x - p.rect.x, y - p.rect.y));
        }
        if hit.is_none() && (self.menu_open || self.popup.is_some()) {
            // A press outside closes the popup and does nothing else.
            let before = self.overlay_key();
            self.menu_open = false;
            self.popup = None;
            self.note_overlay(before);
            return true;
        }
        hit.is_some()
    }

    fn touch_list_at(&self, y: f32, hit: Option<Hit>) -> Option<ListTouch> {
        let tab = self.panel?;
        if !matches!(
            hit,
            Some(
                Hit::Photo(_)
                    | Hit::PdfCover(_)
                    | Hit::CollapsePdf(_)
                    | Hit::Camera(_)
                    | Hit::SidebarList
            )
        ) {
            return None;
        }
        let sm = self.sidebar_metrics();
        let row_h = match tab {
            Tab::Photos => sm.thumb_h + sm.gap,
            Tab::Cameras => self.camera_row_h(),
        };
        Some(ListTouch {
            tab,
            row_h,
            start_y: y,
            steps: 0,
            scrolling: false,
        })
    }

    /// 更新当前触点的拖动，返回列表的可见行是否发生变化。
    pub fn move_captured_pointer(&mut self, x: f32, y: f32) -> bool {
        let changed = self.move_list_touch(y);
        if !self
            .list_touch
            .as_ref()
            .is_some_and(|touch| touch.scrolling)
        {
            self.pointer_move(x, y);
        }
        changed
    }

    fn move_list_touch(&mut self, y: f32) -> bool {
        let Some(touch) = &mut self.list_touch else {
            return false;
        };
        let dy = y - touch.start_y;
        if !touch.scrolling {
            let scale = self.metrics.radius / Metrics::BASE.radius;
            if dy.abs() < 8.0 * scale {
                return false;
            }
            // 列表开始拖动后，即使回到起点，抬手也不能触发原来的点击。
            touch.scrolling = true;
            self.pressed = None;
            self.pressed_at = None;
            self.hover = None;
        }
        let steps = (dy / touch.row_h).round() as isize;
        let step = steps.saturating_sub(touch.steps);
        touch.steps = steps;
        if step == 0 {
            return false;
        }
        let tab = touch.tab;
        self.scroll_sidebar_rows(tab, step)
    }

    /// Finish a click. Returns a command the window must carry out.
    pub fn pointer_up(&mut self, x: f32, y: f32) -> Option<Command> {
        self.move_list_touch(y);
        self.list_touch = None;
        let before = self.overlay_key();
        self.palette_drag = None;
        let result = self.release(x, y);
        self.note_overlay(before);
        result
    }

    fn release(&mut self, x: f32, y: f32) -> Option<Command> {
        if self.clear_drag_start.take().is_some() {
            let complete = self.clear_drag_progress >= 1.0;
            self.clear_drag_progress = 0.0;
            self.pressed = None;
            return if complete {
                self.run(Command::Clear)
            } else {
                None
            };
        }
        self.pressed_at = None;
        if std::mem::take(&mut self.long_pressed) {
            self.pressed = None;
            return None;
        }
        let pressed = self.pressed.take()?;
        if self.hit_test(x, y) != Some(pressed) {
            return None;
        }
        match pressed {
            Hit::Item(i) => {
                let item = &self.items[i];
                if !item.enabled
                    || (item.command == Command::Light
                        && !self
                            .presenter
                            .is_some_and(|p| p.lamp != crate::camera::Lamp::None))
                    || (item.command == Command::Compare
                        && !self.compare
                        && self.photo_count() == 0)
                    || (item.command == Command::ExportPhoto && self.selected_photo.is_none())
                {
                    return None;
                }
                let cmd = if item.command == Command::Compare && self.compare {
                    Command::ExitCompare
                } else {
                    item.command
                };
                // SetUndoButtonClickCount: the third undo in a row hints the hold.
                if cmd == Command::Undo {
                    self.undo_clicks += 1;
                    if self.undo_clicks == 3 {
                        self.undo_clicks = 0;
                        self.show_toast("长按撤销清屏");
                    }
                } else {
                    self.undo_clicks = 0;
                }
                if cmd != Command::Menu {
                    self.menu_open = false;
                }
                // 能打开弹层的按钮自行切换，其他工具栏命令先收起弹层。
                if !matches!(
                    cmd,
                    Command::Menu
                        | Command::Adjust
                        | Command::Mode(Mode::Pen | Mode::Eraser)
                        | Command::OpenCountdown
                ) {
                    self.popup = None;
                }
                self.run(cmd)
            }
            Hit::Entry(cmd) => {
                self.menu_open = false;
                self.run(cmd)
            }
            Hit::Tab(t) => {
                // 4419 only switches the page here; a camera row click returns to live.
                self.panel = Some(t);
                self.panel_progress = 1.0;
                self.panel_transition = None;
                if t == Tab::Photos {
                    self.scroll_to_end();
                } else {
                    self.camera_scroll = 0;
                }
                None
            }
            Hit::Import => Some(Command::Import),
            Hit::PaletteClose => {
                self.popup = None;
                None
            }
            Hit::PaletteTitle => None,
            Hit::PdfKey(key) => self.pdf_press(key),
            Hit::PdfCover(id) => self.toggle_pdf(id, true),
            Hit::CollapsePdf(id) => self.toggle_pdf(id, false),
            // 4419 NormalSlideMode: clicking the shown photo again deselects it and
            // goes back to the slide it was opened from, which is the live view.
            Hit::Photo(id) if !self.compare && self.selected_photo == Some(id) => {
                self.run(Command::ReturnLive)
            }
            Hit::Photo(id) => {
                self.selected_photo = Some(id);
                if self.compare && !self.add_enabled {
                    None
                } else {
                    self.run(Command::Photo(id))
                }
            }
            Hit::Popup(Command::Compare) if self.photo_count() == 0 => None,
            Hit::Popup(Command::ExportPhoto) if self.selected_photo.is_none() => None,
            Hit::Popup(Command::AddLive) if !self.can_add_live => None,
            Hit::Popup(Command::AddLive) if !self.add_enabled => None,
            Hit::Popup(cmd) => self.run(cmd),
            Hit::Camera(i) => {
                // 切换摄像头时收起弹层。普通教学模式回到直播画面。
                self.popup = None;
                self.current_camera = Some(i);
                if !self.compare {
                    self.selected_photo = None;
                }
                Some(Command::SelectCamera(i))
            }
            Hit::ScanClose => {
                self.scan_dialog = false;
                None
            }
            Hit::ScanMode(kind) => {
                self.scan_dialog = false;
                Some(Command::StartScan(kind))
            }
            Hit::ScanButton(cmd) => Some(cmd),
            #[cfg(any(windows, test))]
            Hit::InfoClose | Hit::InfoDismiss => {
                self.close_info_dialog();
                None
            }
            Hit::Absorb | Hit::SidebarList => None,
        }
    }

    /// Whether `item` is on the toolbar now: 自动扫描 only for a Seewo
    /// presenter (SeewoCameraButtonVisibilityConverter), and while scanning
    /// only the right bar (the ImageEnhance function module).
    fn item_shown(&self, item: &Item) -> bool {
        (item.command != Command::OpenScan || self.presenter.is_some_and(|p| p.scan))
            && (self.scan.is_none() || item.group == Group::Right)
    }

    /// Whether 自动扫描's mode dialog is open.
    pub fn scan_dialog_open(&self) -> bool {
        self.scan_dialog
    }

    /// Close 自动扫描's mode dialog: 4419 does on a camera switch.
    pub fn close_scan_dialog(&mut self) {
        self.scan_dialog = false;
    }

    fn run(&mut self, cmd: Command) -> Option<Command> {
        match cmd {
            Command::Mode(Mode::Move) => self.mode = Mode::Move,
            Command::Menu => {
                self.popup = None;
                self.menu_open = !self.menu_open;
            }
            Command::TogglePanel => {
                self.popup = None;
                // 两次点击之间可能没有收到计时器消息。先算出此刻的位置再反向。
                let now = Instant::now();
                self.advance_panel_at(now);
                let to = if self.panel_opening() { 0.0 } else { 1.0 };
                let tab = self.panel.unwrap_or(Tab::Photos);
                if to > 0.5 && self.panel_progress <= 0.0 {
                    self.scroll_to_end();
                    self.camera_scroll = 0;
                }
                self.transition_panel(now, tab, to);
            }
            Command::Adjust => self.popup = toggle_popup(self.popup, Popup::Adjust),
            Command::Settings | Command::AppSettings => {
                self.popup = None;
                return Some(cmd);
            }
            // A tool with options: the first click selects it, a second click on
            // the selected tool (or a long press, see long_press_tick) opens them.
            Command::Mode(Mode::Pen) => self.select_tool(Mode::Pen, Popup::Pen),
            Command::Mode(Mode::Eraser) => self.select_tool(Mode::Eraser, Popup::Eraser),
            Command::OpenCountdown if !self.is_live && !self.compare => {
                self.remind_return_to_live()
            }
            Command::OpenCountdown => self.popup = toggle_popup(self.popup, Popup::Countdown),
            // SlideToButtonDisabledConverter: only on the live picture.
            Command::OpenScan if !self.is_live || self.compare => {
                self.remind_live("返回直播画面即可使用")
            }
            Command::OpenScan => {
                self.popup = None;
                self.menu_open = false;
                self.scan_dialog = true;
            }
            Command::Countdown(_) => {
                self.popup = None;
                return Some(cmd);
            }
            Command::Photo(id) => {
                self.selected_photo = Some(id);
                // 首次选中后底部增加操作栏，可见行数可能减少。
                if self.pdf_for(id).is_some()
                    && let Some(index) = self.photo_position(id)
                {
                    self.scroll_into_view(index);
                }
                self.popup = None;
                return Some(cmd);
            }
            Command::ReturnLive => {
                self.selected_photo = None;
                self.popup = None;
                return Some(cmd);
            }
            Command::Compare => {
                self.compare = true;
                self.popup = None;
                return Some(cmd);
            }
            Command::ExitCompare => {
                self.compare = false;
                self.popup = None;
                return Some(cmd);
            }
            Command::DeletePhoto(id) => {
                if self.selected_photo == Some(id) {
                    self.selected_photo = None;
                }
                self.popup = None;
                return Some(cmd);
            }
            Command::ToggleFrameRate => {
                self.prefer_high_frame_rate = !self.prefer_high_frame_rate;
                return Some(cmd);
            }
            // Form choices act at once and leave the form open (4419 menus stay up).
            Command::SetHighFrameRate(high) => {
                self.prefer_high_frame_rate = high;
                return Some(cmd);
            }
            Command::SetFreeze(on) => {
                self.frozen = on;
                return Some(cmd);
            }
            Command::SetMirror(on) => {
                self.mirrored = on;
                return Some(cmd);
            }
            Command::AutoBrightness | Command::BrightnessDown | Command::BrightnessUp => {
                self.auto_brightness = cmd == Command::AutoBrightness;
                return Some(cmd);
            }
            Command::ImageMode | Command::TextMode | Command::DynamicMode => {
                self.picture = match cmd {
                    Command::TextMode => PictureKind::Text,
                    Command::DynamicMode => PictureKind::Dynamic,
                    _ => PictureKind::Image,
                };
                return Some(cmd);
            }
            Command::RetentionOff => {
                self.retention_enabled = false;
                return Some(cmd);
            }
            Command::ToggleRetention => {
                self.retention_enabled = !self.retention_enabled;
                return Some(cmd);
            }
            Command::SetRetention(days) => {
                self.retention_days = days;
                self.retention_enabled = true;
                if !self.form_open() {
                    self.popup = None;
                }
                return Some(cmd);
            }
            // PenSettingMenu: a choice switches to the pen and the 色板 stays open.
            Command::PenColor(color) => {
                self.pen_color = color;
                self.mode = Mode::Pen;
                return Some(cmd);
            }
            Command::PenWidth(width) => {
                self.pen_width = width;
                self.mode = Mode::Pen;
                return Some(cmd);
            }
            Command::Clear => {
                self.mode = Mode::Pen;
                self.popup = None;
                return Some(cmd);
            }
            Command::Custom(id) => {
                let item_owner = self
                    .extensions
                    .iter_mut()
                    .find(|e| e.items().iter().any(|i| i.id == id));
                if let Some(msg) = item_owner.and_then(|e| e.on_command(id)) {
                    self.show_toast(msg);
                }
            }
            other => {
                if !self.form_open() {
                    self.popup = None;
                }
                return Some(other);
            }
        }
        None
    }

    fn transfer_panel(&self, l: &Layout) -> Option<(Rect, Rect)> {
        if self.import_progress.is_none()
            || self.scan.is_some()
            || self.pdf_jump.is_some()
            || l.menu.is_some()
            || l.form.is_some()
            || l.popup.is_some()
            || l.palette.is_some()
        {
            return None;
        }
        let m = self.metrics;
        let width = (m.label_size * 33.).min(self.size.0 - 2. * m.side_margin);
        let h = m.tab_h * 1.15;
        let rect = Rect::new(
            (self.size.0 - width) / 2.,
            l.toolbar_top - m.bottom_margin * 2. - h - m.tab_h,
            width,
            h,
        );
        let button = Rect::new(rect.right() - h * 1.6, rect.y, h * 1.6, h);
        Some((rect, button))
    }

    fn hit_test(&self, x: f32, y: f32) -> Option<Hit> {
        #[cfg(any(windows, test))]
        if let Some(hit) = self.info_dialog_hit(x, y) {
            return Some(hit);
        }
        if self.scan_dialog {
            return self.scan_dialog_hit(x, y);
        }
        let l = self.layout();
        if let Some((panel, button)) = self.transfer_panel(&l)
            && panel.contains(x, y)
        {
            return Some(if button.contains(x, y) {
                Hit::Entry(Command::CancelImport)
            } else {
                Hit::Absorb
            });
        }
        if self.scan.is_some() {
            // Scanning: only 退出扫描／重新扫描 work; the right bar and the
            // sidebar stay in sight but take nothing.
            if let Some((cmd, ..)) = self.scan_buttons().into_iter().find(|b| b.2.contains(x, y)) {
                return Some(Hit::ScanButton(cmd));
            }
            let on_ui = l.panels.iter().any(|p| p.contains(x, y))
                || l.side.as_ref().is_some_and(|s| s.rect.contains(x, y));
            return on_ui.then_some(Hit::Absorb);
        }
        if self.pdf_jump.is_some() && self.active_pdf().is_some() {
            return Some(self.jump_hit(x, y));
        }
        if let Some(hit) = l.form.as_ref().and_then(|f| Self::form_hit(f, x, y)) {
            return Some(hit);
        }
        if let Some(hit) = l.palette.as_ref().and_then(|p| Self::palette_hit(p, x, y)) {
            return Some(hit);
        }
        if let Some((rect, entries)) = &l.popup {
            if let Some((cmd, ..)) = entries.iter().find(|e| e.3.contains(x, y)) {
                return Some(Hit::Popup(*cmd));
            }
            if rect.contains(x, y) {
                return Some(Hit::Absorb);
            }
        }
        if let Some((rect, entries)) = &l.menu {
            if let Some((cmd, ..)) = entries.iter().find(|e| e.3.contains(x, y)) {
                return Some(Hit::Entry(*cmd));
            }
            if rect.contains(x, y) {
                return Some(Hit::Absorb);
            }
        }
        // The toolbar is drawn above the sidebar, so it also takes hits first.
        if let Some((i, r)) = l.items.iter().find(|(_, r)| r.contains(x, y)) {
            if self.items[*i].command == Command::Compare && self.active_pdf().is_some() {
                return self
                    .page_buttons(*r)
                    .into_iter()
                    .find_map(|(key, rect)| rect.contains(x, y).then_some(Hit::PdfKey(key)));
            }
            return Some(Hit::Item(*i));
        }
        if l.panels.iter().any(|p| p.contains(x, y)) {
            return Some(Hit::Absorb);
        }
        if let Some(side) = &l.side {
            if let Some((t, _)) = side.tabs.iter().find(|t| t.1.contains(x, y)) {
                return Some(Hit::Tab(*t));
            }
            if let Some((h, _)) = side.rows.iter().find(|r| r.1.contains(x, y)) {
                return Some(*h);
            }
            if side.list.contains(x, y) {
                return Some(Hit::SidebarList);
            }
            if side.rect.contains(x, y) {
                return Some(Hit::Absorb);
            }
        }
        None
    }

    fn popup_commands(&self, popup: Popup) -> Vec<(Command, &'static str, Icon)> {
        use Command as C;
        match popup {
            Popup::Countdown => vec![
                (C::Countdown(5), "5 秒", Icon::Timer),
                (C::Countdown(10), "10 秒", Icon::Timer),
            ],
            Popup::Eraser => vec![(C::Clear, "滑动清除全部笔迹", Icon::Eraser)],
            // Forms and the 色板 have their own layouts.
            Popup::Pen | Popup::Adjust => Vec::new(),
        }
    }

    fn layout(&self) -> Layout {
        let m = &self.metrics;
        let (window_w, h) = self.size;
        let sidebar_metrics = self.sidebar_metrics();
        // The sidebar slides over the board; nothing underneath moves.
        let w = window_w;
        let panel_h = m.item_h;
        let top = h - m.bottom_margin - panel_h;
        let sep_w = 2.0 * m.separator_gap + 1.0;
        let right_scale = m.icon / 32.0;

        let group_width = |g: Group| {
            self.items
                .iter()
                .filter(|i| i.group == g && self.item_shown(i))
                .enumerate()
                .map(|(n, i)| {
                    if g == Group::Right {
                        self.right_item_width(i.command) + if n > 0 { right_scale } else { 0.0 }
                    } else {
                        m.item_w
                            + if n == 0 {
                                0.0
                            } else if i.panel_break {
                                m.panel_gap
                            } else if i.separator {
                                sep_w
                            } else {
                                0.0
                            }
                    }
                })
                .sum::<f32>()
        };
        let (lw, cw, rw) = (
            group_width(Group::Left),
            group_width(Group::Center),
            group_width(Group::Right),
        );
        // 先压缩中间组。空间连图标都放不下时，两侧组一起缩窄。
        let side_space = lw + rw + 4.0 * m.side_margin;
        let side_fit = (w / (side_space + cw * m.icon / m.item_w)).clamp(0.0, 1.0);
        let center_fit = if cw > 0.0 {
            ((w - side_space * side_fit) / cw).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let (lw, cw, rw) = (lw * side_fit, cw * center_fit, rw * side_fit);
        let margin = m.side_margin * side_fit;
        let left_x = margin;
        let right_x = w - rw - margin;
        let center_x = ((w - cw) / 2.0)
            .min(right_x - margin - cw)
            .max(left_x + lw + margin);

        let mut l = Layout {
            toolbar_top: top,
            panels: Vec::new(),
            items: Vec::new(),
            separators: Vec::new(),
            right_panel: None,
            right_separators: Vec::new(),
            side: None,
            menu: None,
            popup: None,
            form: None,
            palette: None,
        };
        let mut menu_item = None;
        for (g, gx, gw, fit) in [
            (Group::Left, left_x, lw, side_fit),
            (Group::Center, center_x, cw, center_fit),
            (Group::Right, right_x, rw, side_fit),
        ] {
            if gw <= 0.0 {
                continue;
            }
            if g == Group::Right {
                // Fixed in every sidebar state, as in 4419: the sidebar appears
                // behind this bar and reserves its bottom row for it. As tall as
                // the other panels.
                let toolbar_h = panel_h;
                let toolbar_y = top;
                l.right_panel = Some(l.panels.len());
                l.panels.push(Rect::new(gx, toolbar_y, gw, toolbar_h));
                let mut x = gx;
                for (index, (item_index, item)) in self
                    .items
                    .iter()
                    .enumerate()
                    .filter(|(_, item)| item.group == Group::Right && self.item_shown(item))
                    .enumerate()
                {
                    if index > 0 {
                        let divider_w = right_scale * fit;
                        let divider_h = 38.0 * right_scale;
                        l.right_separators.push(Rect::new(
                            x,
                            toolbar_y + (toolbar_h - divider_h) * 0.5,
                            divider_w,
                            divider_h,
                        ));
                        x += divider_w;
                    }
                    let item_w = self.right_item_width(item.command) * fit;
                    l.items.push((
                        item_index,
                        Rect::new(
                            x,
                            toolbar_y + (toolbar_h - m.item_h) * 0.5,
                            item_w,
                            m.item_h,
                        ),
                    ));
                    x += item_w;
                }
                continue;
            }
            let item_w = m.item_w * fit;
            let mut segment_x = gx;
            let mut x = gx;
            for (n, (i, item)) in self
                .items
                .iter()
                .enumerate()
                .filter(|(_, i)| i.group == g && self.item_shown(i))
                .enumerate()
            {
                if item.panel_break && n > 0 {
                    l.panels
                        .push(Rect::new(segment_x, top, x - segment_x, panel_h));
                    x += m.panel_gap * fit;
                    segment_x = x;
                } else if item.separator && n > 0 {
                    let sy = top + (panel_h - m.separator_h) / 2.0;
                    l.separators
                        .push(Rect::new(x + m.separator_gap * fit, sy, fit, m.separator_h));
                    x += sep_w * fit;
                }
                let r = Rect::new(x, top, item_w, m.item_h);
                if item.command == Command::Menu {
                    menu_item = Some(r);
                }
                l.items.push((i, r));
                x += item_w;
            }
            l.panels
                .push(Rect::new(segment_x, top, x - segment_x, panel_h));
        }

        if let Some(tab) = self.visible_panel_tab() {
            let sm = &sidebar_metrics;
            let rect = Rect::new(window_w - sm.width * self.panel_progress, 0.0, sm.width, h);
            // Tabs end where the fixed right bar starts; the bar is the bottom row.
            let action_y = h - m.bottom_margin - m.item_h;
            let tab_y = action_y - sm.tab_h;
            let tabs = [
                (
                    Tab::Photos,
                    Rect::new(rect.x, tab_y, rect.w * 0.5, sm.tab_h),
                ),
                (
                    Tab::Cameras,
                    Rect::new(rect.x + rect.w * 0.5, tab_y, rect.w * 0.5, sm.tab_h),
                ),
            ];
            let body = Rect::new(rect.x, 0.0, rect.w, self.sidebar_body_height(sm));
            let mut list = body;
            // The bottom row (收起/对比教学/保存) is the right toolbar group itself.
            let mut rows = Vec::new();
            let mut photo_offset = 0;
            match tab {
                Tab::Photos => {
                    let import = Rect::new(
                        rect.x + (rect.w - sm.import_w) * 0.5,
                        body.bottom() - sm.import_h,
                        sm.import_w,
                        sm.import_h,
                    );
                    rows.push((Hit::Import, import));
                    let commands = self.photo_context_commands();
                    let per_row = PHOTO_CONTEXT_PER_ROW;
                    let context_h = 32.0 * sm.scale;
                    let content_bottom = import.y - sm.gap - self.photo_context_height();
                    list.h = self.photo_list_height(sm);
                    for (n, command) in commands.iter().enumerate() {
                        let cols = (commands.len() - n / per_row * per_row).min(per_row);
                        let cw = rect.w / cols as f32;
                        rows.push((
                            Hit::Popup(*command),
                            Rect::new(
                                rect.x + (n % per_row) as f32 * cw,
                                content_bottom + (n / per_row) as f32 * context_h,
                                cw,
                                context_h,
                            ),
                        ));
                    }
                    let row_h = sm.thumb_h + sm.gap;
                    let visible = self.photo_capacity();
                    photo_offset = self.scroll_offset.min(self.max_scroll_offset(tab));
                    for n in 0..visible {
                        let Some(id) = self.photo_id(photo_offset + n) else {
                            break;
                        };
                        // Stacked from the bottom: the first photo sits lowest.
                        let row = Rect::new(
                            rect.x,
                            content_bottom - (n + 1) as f32 * row_h,
                            sm.index_w + sm.thumb_w + 6.0 * sm.scale,
                            row_h,
                        );
                        if let Some(stack) = self.pdf_for(id) {
                            if !stack.expanded {
                                rows.push((Hit::PdfCover(id), row));
                                continue;
                            }
                            // 子按钮先命中，点击收起不能同时打开或取消选中该页。
                            rows.push((Hit::CollapsePdf(id), self.pdf_layout(row, stack).action));
                        }
                        rows.push((Hit::Photo(id), row));
                    }
                }
                Tab::Cameras => {
                    // 展台行从列表底部向上叠放。
                    let row_h = self.camera_row_h();
                    let offset = self.camera_scroll.min(self.max_scroll_offset(tab));
                    rows.extend(
                        self.cameras
                            .iter()
                            .skip(offset)
                            .take(self.camera_capacity())
                            .enumerate()
                            .map(|(i, &(id, _))| {
                                let n = (i + 1) as f32;
                                (
                                    Hit::Camera(id),
                                    Rect::new(body.x, body.bottom() - n * row_h, body.w, row_h),
                                )
                            }),
                    );
                }
            }
            l.side = Some(SidePanel {
                rect,
                tabs,
                body,
                list,
                photo_offset,
                rows,
            });
        }

        let popup_item_h = m.popup_item_h.max(m.icon * 1.2);
        if self.menu_open
            && let Some(anchor) = menu_item
        {
            let popup_item_h = popup_item_h * MAIN_MENU_SCALE;
            let mh = MENU.len() as f32 * popup_item_h + 2.0 * m.panel_pad;
            let rect = Rect::new(
                anchor.x - m.panel_pad,
                top - m.bottom_margin - mh,
                m.popup_w * MAIN_MENU_SCALE,
                mh,
            );
            let entries = MENU
                .iter()
                .enumerate()
                .map(|(n, &(cmd, label, icon))| {
                    let r = Rect::new(
                        rect.x + m.panel_pad,
                        rect.y + m.panel_pad + n as f32 * popup_item_h,
                        rect.w - 2.0 * m.panel_pad,
                        popup_item_h,
                    );
                    (cmd, label, icon, r)
                })
                .collect();
            l.menu = Some((rect, entries));
        }
        if self.form_open()
            && let Some(anchor) = l
                .items
                .iter()
                .find(|(i, _)| self.items[*i].command == Command::Adjust)
                .map(|(_, rect)| *rect)
        {
            l.form = Some(self.form_layout(anchor, top - m.bottom_margin));
        }
        if self.popup == Some(Popup::Pen)
            && let Some(anchor) = l
                .items
                .iter()
                .find(|(i, _)| self.items[*i].command == Command::Mode(Mode::Pen))
                .map(|(_, rect)| *rect)
        {
            l.palette = Some(self.palette_layout(anchor, top - m.bottom_margin));
        }
        if let Some(popup) = self.popup.filter(|p| !self.form_open() && *p != Popup::Pen) {
            let anchor_command = match popup {
                Popup::Pen => Command::Mode(Mode::Pen),
                Popup::Eraser => Command::Mode(Mode::Eraser),
                Popup::Adjust => Command::Adjust,
                Popup::Countdown => Command::OpenCountdown,
            };
            if let Some(anchor) = l
                .items
                .iter()
                .find(|(i, _)| self.items[*i].command == anchor_command)
                .map(|(_, rect)| *rect)
            {
                let rows = self.popup_commands(popup);
                let mh = rows.len() as f32 * popup_item_h + 2.0 * m.panel_pad;
                let rect = Rect::new(
                    anchor.x - m.panel_pad,
                    top - m.bottom_margin - mh,
                    m.popup_w * 1.35,
                    mh,
                );
                let entries = rows
                    .into_iter()
                    .enumerate()
                    .map(|(n, (cmd, label, icon))| {
                        let r = Rect::new(
                            rect.x + m.panel_pad,
                            rect.y + m.panel_pad + n as f32 * popup_item_h,
                            rect.w - 2.0 * m.panel_pad,
                            popup_item_h,
                        );
                        (cmd, label, icon, r)
                    })
                    .collect();
                l.popup = Some((rect, entries));
            }
        }
        l
    }

    /// Draw everything above the video.
    pub fn draw(&self, c: &mut dyn Canvas) {
        let layout = self.layout();
        self.draw_standalone_placeholder(c);
        self.draw_base_at(c, &layout);
        self.draw_top_at(c, &layout);
        #[cfg(any(windows, test))]
        self.draw_info_dialog(c);
    }

    /// 同一帧的工具栏、缩略图和弹层共用一份布局。
    #[cfg(any(windows, test))]
    pub(crate) fn draw_chrome(&self, c: &mut dyn Canvas, mut thumbnail: impl FnMut(u64, Rect)) {
        let layout = self.layout();
        self.draw_base_at(c, &layout);
        for (id, rect) in self.thumbnails_in(&layout) {
            thumbnail(id, rect);
        }
        self.draw_thumbnail_overlays_at(c, self.thumbnails_in(&layout));
        self.draw_top_at(c, &layout);
    }

    /// Toolbar and sidebar. The view paints the sidebar thumbnails over this, then
    /// calls [`Self::draw_top`].
    pub fn draw_base(&self, c: &mut dyn Canvas) {
        self.draw_standalone_placeholder(c);
        self.draw_base_at(c, &self.layout());
    }

    // 独立绘制时补上直播提示。窗口已按区域绘制，draw_chrome 只负责界面控件。
    fn draw_standalone_placeholder(&self, c: &mut dyn Canvas) {
        if self.is_live && !self.has_frame {
            self.draw_live_placeholder(c, self.video_rect());
        }
    }

    fn draw_base_at(&self, c: &mut dyn Canvas, l: &Layout) {
        let c = &mut self.appearance.chrome(c);
        let m = self.metrics;

        // The scan's tips lie on the picture, under the toolbar.
        self.draw_scan_tips(c);

        // MainWindow: the MediaEditor lies under the SlidePanel (ZIndex 1).
        self.draw_media(c);

        if let Some(side) = &l.side {
            let sm = self.sidebar_metrics();
            // Full-height flat grey surface with the original 10-DIP outside shadow.
            for n in 0..10 {
                let alpha = (10 - n) * 2;
                c.fill_round_rect(
                    Rect::new(
                        side.rect.x - (n + 1) as f32 * sm.scale,
                        0.0,
                        sm.scale,
                        side.rect.h,
                    ),
                    0.0,
                    Color((alpha as u32) << 24),
                );
            }
            c.fill_round_rect(side.rect, 0.0, theme::PANEL);
            for &(tab, r) in &side.tabs {
                let on = self.visible_panel_tab() == Some(tab);
                if on {
                    c.fill_round_rect(r, 0.0, theme::SIDEBAR_SELECTED);
                } else if self.hover == Some(Hit::Tab(tab)) {
                    c.fill_round_rect(r, 0.0, self.appearance.hover());
                }
                c.polyline(
                    &[(r.x, r.y), (r.right(), r.y)],
                    self.appearance.separator(),
                    sm.scale,
                );
                c.polyline(
                    &[(r.x, r.bottom()), (r.right(), r.bottom())],
                    self.appearance.separator(),
                    sm.scale,
                );
                c.text(
                    if tab == Tab::Photos {
                        "相册"
                    } else {
                        "展台"
                    },
                    r,
                    sm.font,
                    if on {
                        theme::CHECKED
                    } else {
                        theme::SIDEBAR_TAB
                    },
                );
            }
            if self.visible_panel_tab() == Some(Tab::Photos)
                && self.photo_count() == 0
                && let Some((_, import)) = side.rows.iter().find(|(hit, _)| *hit == Hit::Import)
            {
                let text_y = import.y - 153.0 * sm.scale;
                let x = side.rect.x + sm.margin;
                let font = sm.font;
                let line_h = 24.0 * sm.scale;
                let prefix_w = font * 6.6;
                c.text(
                    "1、点击拍照（",
                    Rect::new(x, text_y, prefix_w, line_h),
                    font,
                    theme::SIDEBAR_HINT,
                );
                let camera = Rect::new(x + prefix_w, text_y, 24.0 * sm.scale, line_h);
                Icon::Photo.draw(c, camera, Color(0x996B6D70), theme::PANEL, m.stroke);
                c.text(
                    "）按钮记录图片",
                    Rect::new(camera.right(), text_y, font * 7.0, line_h),
                    font,
                    theme::SIDEBAR_HINT,
                );
                c.text(
                    "2、或从本地导入文件",
                    Rect::new(x, text_y + line_h + 16.0 * sm.scale, font * 11.2, line_h),
                    font,
                    theme::SIDEBAR_HINT,
                );
                Icon::EmptyAlbumArrow.draw(
                    c,
                    Rect::new(
                        side.rect.x + side.rect.w * 0.60,
                        import.y - 91.0 * sm.scale,
                        34.0 * sm.scale,
                        83.0 * sm.scale,
                    ),
                    theme::SIDEBAR_HINT,
                    theme::PANEL,
                    m.stroke,
                );
            }
            if self.visible_panel_tab() == Some(Tab::Cameras) && self.cameras.is_empty() {
                c.text("没有已连接的展台", side.body, sm.font, theme::SIDEBAR_HINT);
            }
            let mut photo_number = self.physical_row(side.photo_offset) + 1;
            for &(hit, r) in &side.rows {
                match hit {
                    Hit::Item(_) => self.button(c, hit, r, Icon::Collapse, "收起", false, true),
                    Hit::Import => {
                        self.highlight(c, hit, r, false);
                        dashed_rect(
                            c,
                            r,
                            4.0 * sm.scale,
                            2.0 * sm.scale,
                            self.appearance.import_outline(),
                        );
                        let size = 24.0 * sm.scale;
                        Icon::Import.draw(
                            c,
                            Rect::new(
                                r.x + (r.w - size) * 0.5,
                                r.y + (r.h - size) * 0.5,
                                size,
                                size,
                            ),
                            theme::ICON,
                            theme::PANEL,
                            m.stroke,
                        );
                    }
                    Hit::Photo(id) | Hit::PdfCover(id) => {
                        if let Some(stack) = self.pdf_for(id) {
                            self.draw_pdf(c, r, id, stack);
                            // 相册编号按实体文件计算，展开不改变后续照片的编号。
                            photo_number = stack.row + 2;
                            continue;
                        }
                        self.photo_row(
                            c,
                            id,
                            r,
                            photo_number,
                            self.selected_photo == Some(id),
                            !self.compare || self.add_enabled,
                        );
                        photo_number += 1;
                    }
                    Hit::Camera(id) => {
                        if let Some((_, name)) = self.cameras.iter().find(|(i, _)| *i == id) {
                            self.row(
                                c,
                                hit,
                                r,
                                Icon::Photo,
                                name,
                                self.current_camera == Some(id),
                            );
                        }
                    }
                    Hit::Popup(command) => {
                        let action = match command {
                            Command::Compare => (Icon::Compare, "对比教学", self.photo_count() > 0),
                            Command::ExitCompare => (Icon::Compare, "退出对比", true),
                            Command::ExportPhoto => {
                                (Icon::Save, "保存", self.selected_photo.is_some())
                            }
                            Command::SendToWhiteboard => (Icon::Photo, "发送白板", true),
                            Command::DeletePhoto(_) => (Icon::Eraser, "删除", true),
                            Command::ReturnLive => (Icon::Move, "返回直播", true),
                            Command::AddLive => (
                                Icon::Photo,
                                "加入直播",
                                self.can_add_live && self.add_enabled,
                            ),
                            Command::RemoveCell => (Icon::Eraser, "移除当前格", true),
                            Command::RestoreLayout => (Icon::Compare, "恢复布局", true),
                            _ => continue,
                        };
                        self.sidebar_action(c, hit, r, action, &sm);
                    }
                    _ => {}
                }
            }
        }

        // Right bar last (4419 DisplayToolbar ZIndex 3 over SlidePanel ZIndex 1): it
        // never moves, and its buttons stay visible while the sidebar opens behind it.
        // 4419 DisplayToolbar (ZIndex 3) floats above the SlidePanel (ZIndex 1).
        for (n, p) in l.panels.iter().enumerate() {
            if Some(n) != l.right_panel {
                panel(c, *p, &m);
            }
        }
        for s in &l.separators {
            c.polyline(
                &[(s.x, s.y), (s.x, s.bottom())],
                self.appearance.separator(),
                s.w,
            );
        }
        self.draw_items(c, l, false);

        if let Some(bar) = l.right_panel.map(|n| l.panels[n]) {
            panel(c, bar, &m);
        }
        for s in &l.right_separators {
            c.polyline(
                &[(s.x, s.y), (s.x, s.bottom())],
                self.appearance.separator(),
                1.0,
            );
        }
        self.draw_items(c, l, true);
    }

    /// Menus, popups, forms and the toast: drawn after the sidebar thumbnails so
    /// nothing the view paints later covers them.
    pub fn draw_top(&self, canvas: &mut dyn Canvas) {
        self.draw_top_at(canvas, &self.layout());
    }

    fn draw_top_at(&self, canvas: &mut dyn Canvas, l: &Layout) {
        let c = &mut self.appearance.chrome(canvas);
        let m = self.metrics;
        let (w, _) = self.size;

        // ContentPopup / ColorPopup fade in, drawn as one layer.
        let opacity = self.popup_opacity();
        let fading = opacity < 1.0
            && (l.menu.is_some() || l.form.is_some() || l.popup.is_some() || l.palette.is_some());
        if fading {
            c.push_opacity(opacity);
        }

        if let Some((rect, entries)) = &l.menu {
            panel(c, *rect, &m);
            for &(cmd, label, icon, r) in entries {
                self.row(c, Hit::Entry(cmd), r, icon, label, false);
            }
        }

        if let Some(form) = &l.form {
            self.draw_form(c, form);
        }

        if let Some(palette) = &l.palette {
            self.draw_palette(c, palette);
        }

        if let Some((rect, entries)) = &l.popup {
            panel(c, *rect, &m);
            let clearing = entries.iter().any(|e| e.0 == Command::Clear);
            if clearing && self.clear_drag_progress > 0.0 {
                // The swipe fills the whole box from the left, under its content.
                c.fill_round_rect(
                    Rect::new(rect.x, rect.y, rect.w * self.clear_drag_progress, rect.h),
                    m.radius,
                    theme::CLEAR_PROGRESS,
                );
            }
            for &(cmd, label, icon, r) in entries {
                let active = matches!(cmd, Command::SetRetention(days) if self.retention_enabled && days == self.retention_days)
                    || (cmd == Command::ToggleFrameRate && self.prefer_high_frame_rate);
                self.row(c, Hit::Popup(cmd), r, icon, label, active);
            }
        }
        if fading {
            c.pop_opacity();
        }

        if let Some(number) = self.pdf_jump
            && let Some((stack, page)) = self.active_pdf()
        {
            self.draw_keypad(c, number, stack.pages, page);
        }
        if let Some((panel, button)) = self.transfer_panel(l)
            && let Some((text, percent)) = &self.import_progress
        {
            c.fill_round_rect(panel, m.radius, theme::TOAST_BG);
            c.text(
                text,
                Rect::new(panel.x, panel.y, panel.w - button.w, panel.h),
                m.label_size * 1.1,
                theme::TOAST_TEXT,
            );
            c.text("取消", button, m.label_size * 1.1, Color(0xFF70CEFF));
            let width = panel.w - 4. * m.panel_pad;
            c.fill_round_rect(
                Rect::new(
                    panel.x + 2. * m.panel_pad,
                    panel.bottom() - m.panel_pad,
                    width * f32::from(*percent) / 100.,
                    2.,
                ),
                1.,
                Color(0xFF44B8FF),
            );
        }
        if let Some(t) = &self.toast {
            let tw =
                t.chars().count() as f32 * m.label_size * 1.25 + 4.0 * m.panel_pad + m.side_margin;
            let th = m.tab_h;
            let r = Rect::new((w - tw) / 2.0, l.toolbar_top - m.bottom_margin - th, tw, th);
            c.fill_round_rect(r, th / 2.0, theme::TOAST_BG);
            c.text(t, r, m.label_size * 1.15, theme::TOAST_TEXT);
        }

        // 扫描模式选择框保留原版配色和插图。
        self.draw_scan_dialog(canvas);
    }

    /// Toolbar buttons of the left/centre groups, or of the right bar.
    fn draw_items(&self, c: &mut dyn Canvas, l: &Layout, right: bool) {
        let m = &self.metrics;
        let opening = self.panel_opening();
        let right_font = m.label_size * 1.15;
        for &(i, r) in &l.items {
            let item = &self.items[i];
            if (item.group == Group::Right) != right {
                continue;
            }
            let active = matches!(item.command, Command::Mode(md) if md == self.mode)
                || (item.command == Command::Menu && self.menu_open)
                || (item.command == Command::Compare && self.compare);
            let (icon, label) = match item.command {
                Command::TogglePanel if opening => (Icon::Collapse, "收起"),
                Command::Compare if self.compare => (Icon::Compare, "退出对比"),
                _ => (item.icon, item.label),
            };
            // 4419 shows the lamp only for presenters with one.
            let enabled = item.enabled
                && self.scan.is_none()
                && (item.command != Command::OpenScan || (self.is_live && !self.compare))
                && (item.command != Command::Light
                    || self
                        .presenter
                        .is_some_and(|p| p.lamp != crate::camera::Lamp::None))
                && (item.command != Command::Compare || self.compare || self.photo_count() > 0)
                && (item.command != Command::ExportPhoto || self.selected_photo.is_some());
            if item.command == Command::Compare
                && let Some((stack, page)) = self.active_pdf()
            {
                self.draw_page_buttons(c, r, page, stack.pages);
            } else if item.group == Group::Right && item.command != Command::TogglePanel {
                self.horizontal_button(
                    c,
                    Hit::Item(i),
                    r,
                    icon,
                    label,
                    active,
                    enabled,
                    right_font,
                );
            } else {
                self.button(c, Hit::Item(i), r, icon, label, active, enabled);
            }
        }
    }

    /// Whether the sidebar is open or opening. A transition's target wins over
    /// `panel`, which stays set until a collapse finishes so content can slide out.
    fn panel_opening(&self) -> bool {
        self.panel_transition
            .as_ref()
            .map_or(self.panel.is_some(), |t| t.to > 0.5)
    }

    fn highlight(&self, c: &mut dyn Canvas, hit: Hit, r: Rect, active: bool) {
        let radius = self.metrics.radius;
        if active {
            c.fill_round_rect(r, radius, theme::ACCENT_BG);
        } else if self.pressed == Some(hit) {
            c.fill_round_rect(r, radius, self.appearance.pressed());
        } else if self.hover == Some(hit) {
            c.fill_round_rect(r, radius, self.appearance.hover());
        }
    }

    /// Toolbar button: icon above a small label.
    #[allow(clippy::too_many_arguments)]
    fn button(
        &self,
        c: &mut dyn Canvas,
        hit: Hit,
        r: Rect,
        icon: Icon,
        label: &str,
        active: bool,
        enabled: bool,
    ) {
        let m = &self.metrics;
        self.highlight(c, hit, r, active);
        let (icon_c, text_c) = match (enabled, active) {
            (false, _) => (theme::DISABLED, theme::DISABLED),
            (true, true) => (theme::CHECKED, theme::CHECKED),
            (true, false) => (theme::ICON, theme::LABEL),
        };
        // 4419 LightPoweronConverter fills only the lamp glyph, not its label.
        let lamp = matches!(hit, Hit::Item(i) if self.items.get(i).is_some_and(|it| it.command == Command::Light));
        let icon_c = if lamp && enabled && !active && self.light_on {
            theme::LIGHT_ON
        } else {
            icon_c
        };
        let icon_size = m.icon.min(r.w);
        let top = r.y + r.h - m.label_h - icon_size;
        let ir = Rect::new(r.x + (r.w - icon_size) / 2.0, top, icon_size, icon_size);
        icon.draw(
            c,
            ir,
            icon_c,
            theme::PANEL.over(Color(0xFFFFFFFF)),
            m.stroke,
        );
        c.text(
            label,
            Rect::new(r.x, top + icon_size, r.w, m.label_h),
            m.label_size.min(r.w / label.chars().count().max(1) as f32),
            text_c,
        );
    }

    /// Horizontal action button of the right bar (对比教学/保存).
    #[allow(clippy::too_many_arguments)]
    fn horizontal_button(
        &self,
        c: &mut dyn Canvas,
        hit: Hit,
        r: Rect,
        icon: Icon,
        label: &str,
        active: bool,
        enabled: bool,
        font: f32,
    ) {
        let m = &self.metrics;
        self.highlight(c, hit, r, active);
        let color = if !enabled {
            theme::DISABLED
        } else if active {
            theme::CHECKED
        } else {
            theme::ICON
        };
        let gap = 3.0 * m.icon / 32.0;
        let label_len = label.chars().count() as f32;
        let fit = (r.w / (m.icon + gap + label_len * font)).min(1.0);
        let icon_size = m.icon * fit;
        let gap = gap * fit;
        let font = font * fit;
        let text_width = label_len * font;
        let content_width = icon_size + gap + text_width;
        let content_x = r.x + (r.w - content_width) * 0.5;
        icon.draw(
            c,
            Rect::new(
                content_x,
                r.y + (r.h - icon_size) * 0.5,
                icon_size,
                icon_size,
            ),
            color,
            theme::PANEL,
            m.stroke,
        );
        c.text(
            label,
            Rect::new(content_x + icon_size + gap, r.y, text_width, r.h),
            font,
            color,
        );
    }

    /// Menu or list row: icon on the left, label after it.
    fn row(&self, c: &mut dyn Canvas, hit: Hit, r: Rect, icon: Icon, label: &str, active: bool) {
        let m = &self.metrics;
        self.highlight(c, hit, r, active);
        let color = if active { theme::CHECKED } else { theme::ICON };
        let scale = if matches!(hit, Hit::Entry(_)) {
            MAIN_MENU_SCALE
        } else {
            1.
        };
        let s = m.icon * 0.85 * scale;
        let ir = Rect::new(r.x + m.panel_pad * 3.0, r.y + (r.h - s) / 2.0, s, s);
        icon.draw(c, ir, color, theme::PANEL.over(Color(0xFFFFFFFF)), m.stroke);
        // Text box starts after the icon; the canvas centres text, so give it a box
        // whose centre sits where a left-aligned label would.
        let tx = ir.right() + m.panel_pad * 2.0;
        let tw = (label.chars().count() as f32 * m.label_size * 1.2 * scale)
            .min((r.right() - tx - m.panel_pad).max(0.0));
        c.text(
            label,
            Rect::new(tx, r.y, tw, r.h),
            m.label_size * 1.15 * scale,
            color,
        );
    }

    /// An action button of the sidebar: its icon, label and whether it is
    /// enabled.
    fn sidebar_action(
        &self,
        c: &mut dyn Canvas,
        hit: Hit,
        r: Rect,
        (icon, label, enabled): (Icon, &str, bool),
        sm: &SidebarMetrics,
    ) {
        if enabled {
            self.highlight(c, hit, r, false);
        }
        let color = if enabled {
            theme::ICON
        } else {
            theme::DISABLED
        };
        let compact = r.h < 40.0 * sm.scale;
        if compact {
            c.text(label, r, (sm.font * 0.85).max(10.0 * sm.scale), color);
            return;
        }
        let size = self.metrics.icon;
        let font = sm.font * 0.875;
        let tw = label.chars().count() as f32 * font;
        let gap = 3.0 * sm.scale;
        let start = r.x + (r.w - size - gap - tw) * 0.5;
        c.polyline(
            &[
                (r.x, r.y + 14.0 * sm.scale),
                (r.x, r.bottom() - 14.0 * sm.scale),
            ],
            self.appearance.separator(),
            sm.scale,
        );
        icon.draw(
            c,
            Rect::new(start, r.y + (r.h - size) * 0.5, size, size),
            color,
            theme::PANEL,
            self.metrics.stroke,
        );
        c.text(
            label,
            Rect::new(start + size + gap, r.y, tw, r.h),
            font,
            color,
        );
    }

    fn photo_thumbnail_rect(&self, row: Rect) -> Rect {
        let sm = self.sidebar_metrics();
        Rect::new(
            row.x + 6.0 * sm.scale + sm.index_w,
            row.y + sm.gap,
            sm.thumb_w,
            sm.thumb_h,
        )
    }

    fn photo_row(
        &self,
        c: &mut dyn Canvas,
        id: u64,
        r: Rect,
        number: usize,
        active: bool,
        enabled: bool,
    ) {
        let sm = self.sidebar_metrics();
        let thumb = self.photo_thumbnail_rect(r);
        c.text(
            &number.to_string(),
            Rect::new(r.x + 6.0 * sm.scale, thumb.y, sm.index_w, thumb.h),
            sm.font,
            theme::SIDEBAR_TAB,
        );
        c.fill_round_rect(thumb, 0.0, Color(0xFF333333));
        // The selected state is drawn over the bitmap by draw_thumbnail_overlays.
        if !active && enabled && self.hover == Some(Hit::Photo(id)) {
            c.stroke_round_rect(thumb, 0.0, theme::SIDEBAR_SELECTED, 2.0 * sm.scale);
        }
    }
}

const PHOTO_CONTEXT_PER_ROW: usize = 3;
const LONG_PRESS: Duration = Duration::from_millis(500);
const EMPHASIS_DURATION: Duration = Duration::from_secs(1);

/// TimeFormatConverter: `mm:ss`, or `hh:mm:ss` from the first hour on, each
/// part cut down to whole units as TimeSpan's format does.
pub fn format_time(t: Duration) -> String {
    let s = t.as_secs();
    let (h, m, s) = ((s / 3600) % 24, (s / 60) % 60, s % 60);
    if h == 0 {
        format!("{m:02}:{s:02}")
    } else {
        format!("{h:02}:{m:02}:{s:02}")
    }
}

/// SlideManagerView's video length over the bottom of a thumbnail: a black
/// strip a fifth of its height, white text at the right, the whole at 40 %.
fn draw_video_length(c: &mut dyn Canvas, thumb: Rect, sm: &SidebarMetrics, length: Duration) {
    // Font size and right margin per tier, keyed by thumbnail height in DIPs.
    let (font, margin) = match sm.thumb_h / sm.scale {
        h if h >= 240.0 => (24.0, 13.0),
        h if h >= 150.0 => (16.0, 8.0),
        h if h >= 130.0 => (14.0, 7.0),
        _ => (12.0, 5.6),
    };
    let h = thumb.h / 5.0;
    let strip = Rect::new(thumb.x, thumb.bottom() - h, thumb.w, h);
    let text = format_time(length);
    let size = font * sm.scale;
    let w = time_text_width(&text, size);
    c.push_opacity(0.4);
    c.fill_round_rect(strip, 0.0, Color(0xFF000000));
    c.text(
        &text,
        Rect::new(strip.right() - margin * sm.scale - w, strip.y, w, strip.h),
        size,
        Color(0xFFFFFFFF),
    );
    c.pop_opacity();
}

/// How wide a time such as `01:23 / 04:56` is in Microsoft YaHei UI at
/// `size`, for placing it by an edge: its digits are 0.55 em, the colon
/// and space 0.3 em, the slash 0.4 em.
pub fn time_text_width(s: &str, size: f32) -> f32 {
    s.chars()
        .map(|ch| match ch {
            '0'..='9' => 0.55,
            '/' => 0.4,
            _ => 0.3,
        })
        .sum::<f32>()
        * size
}

/// ImageBackToCameraVisual size per SlideManagerView tier, keyed by thumbnail
/// height in DIPs: 116 (4K), 96 (FHD), 73 (1100 px), 73 x 0.8 (smaller).
fn back_to_live_icon_size(thumb_h: f32) -> f32 {
    match thumb_h {
        h if h >= 240.0 => 116.0,
        h if h >= 150.0 => 96.0,
        h if h >= 130.0 => 73.0,
        _ => 73.0 * 0.8,
    }
}

/// Image.CameraBackTipsIcon redrawn as vectors on its 96 px grid: a round webcam
/// body with a top dot, a gap ring around the lens and a lens hole, on a stand.
fn draw_back_to_live_icon(c: &mut dyn Canvas, r: Rect) {
    let s = r.w / 96.0;
    let circle = |cx: f32, cy: f32, radius: f32| -> Vec<(f32, f32)> {
        (0..48)
            .map(|i| {
                let a = i as f32 / 48.0 * std::f32::consts::TAU;
                (
                    r.x + (cx + radius * a.cos()) * s,
                    r.y + (cy + radius * a.sin()) * s,
                )
            })
            .collect()
    };
    // Even-odd fill: body, minus the dot, minus the ring, plus the lens, minus its hole.
    c.fill_path(
        &[
            circle(48.0, 43.0, 29.0),
            circle(48.0, 23.0, 4.0),
            circle(48.0, 47.5, 14.0),
            circle(48.0, 47.5, 10.0),
            circle(48.0, 47.5, 5.0),
        ],
        theme::BACK_TO_LIVE_ICON,
    );
    let p = |x: f32, y: f32| (r.x + x * s, r.y + y * s);
    c.fill_path(
        &[
            vec![p(33.0, 68.0), p(35.5, 69.5), p(35.5, 76.0), p(33.0, 76.0)],
            vec![p(60.5, 69.5), p(63.0, 68.0), p(63.0, 76.0), p(60.5, 76.0)],
            vec![
                p(34.5, 76.0),
                p(61.5, 76.0),
                p(65.0, 79.5),
                p(61.5, 83.0),
                p(34.5, 83.0),
                p(31.0, 79.5),
            ],
        ],
        theme::BACK_TO_LIVE_ICON,
    );
}

fn dashed_rect(c: &mut dyn Canvas, r: Rect, dash: f32, width: f32, color: Color) {
    for &(a, b) in &[
        ((r.x, r.y), (r.right(), r.y)),
        ((r.right(), r.y), (r.right(), r.bottom())),
        ((r.right(), r.bottom()), (r.x, r.bottom())),
        ((r.x, r.bottom()), (r.x, r.y)),
    ] {
        let length = ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).sqrt();
        let mut at = 0.0;
        while at < length {
            let end = (at + dash).min(length);
            c.polyline(
                &[
                    (
                        a.0 + (b.0 - a.0) * at / length,
                        a.1 + (b.1 - a.1) * at / length,
                    ),
                    (
                        a.0 + (b.0 - a.0) * end / length,
                        a.1 + (b.1 - a.1) * end / length,
                    ),
                ],
                color,
                width,
            );
            at += dash * 3.0;
        }
    }
}

fn toggle_popup(current: Option<Popup>, next: Popup) -> Option<Popup> {
    if current == Some(next) {
        None
    } else {
        Some(next)
    }
}

/// Toolbar groups use the original flat border (Tag=False hides its shadow).
fn panel(c: &mut dyn Canvas, r: Rect, m: &Metrics) {
    c.fill_round_rect(r, m.radius, theme::PANEL);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canvas::Recorder;

    fn model() -> Model {
        let mut m = Model::new(Metrics::BASE);
        m.resize(1280.0, 760.0);
        m
    }

    fn center_of(m: &Model, id: &str) -> (f32, f32) {
        let l = m.layout();
        let (_, r) = l
            .items
            .iter()
            .find(|(i, _)| m.items[*i].id == id)
            .expect(id);
        (r.x + r.w / 2.0, r.y + r.h / 2.0)
    }

    fn click(m: &mut Model, (x, y): (f32, f32)) -> Option<Command> {
        m.pointer_down(x, y);
        let result = m.pointer_up(x, y);
        if let Some(transition) = m.panel_transition.as_mut() {
            transition.started = Instant::now() - PANEL_TRANSITION_DURATION;
            m.advance_panel_transition();
        }
        result
    }

    fn click_item(m: &mut Model, id: &str) -> Option<Command> {
        let point = center_of(m, id);
        click(m, point)
    }

    #[test]
    fn default_order_matches_old_app() {
        let m = model();
        let center: Vec<_> = m
            .items
            .iter()
            .filter(|i| i.group == Group::Center)
            .map(|i| i.label)
            .collect();
        assert_eq!(
            center,
            [
                "移动",
                "批注",
                "橡皮",
                "撤销",
                "拍照",
                "倒计时",
                "自动扫描",
                "展台灯",
                "画面调节",
                "设置"
            ]
        );
    }

    #[test]
    fn panels_do_not_overlap_and_fit() {
        for w in [1280.0, 1920.0, 3840.0] {
            let mut m = Model::new(Metrics::BASE);
            m.resize(w, 1080.0);
            let l = m.layout();
            assert_eq!(l.panels.len(), 4);
            for p in l.panels.windows(2) {
                assert!(p[0].right() <= p[1].x, "{p:?} at width {w}");
            }
            assert!(l.panels.last().unwrap().right() <= w);
        }
    }

    #[test]
    fn collapsed_right_toolbar_has_expand_compare_and_save_actions() {
        let mut m = model();
        let right: Vec<_> = m
            .items
            .iter()
            .filter(|item| item.group == Group::Right)
            .map(|item| item.command)
            .collect();
        assert_eq!(
            right,
            [Command::TogglePanel, Command::Compare, Command::ExportPhoto]
        );
        assert_eq!(click_item(&mut m, "compare-teaching"), None);
        assert_eq!(click_item(&mut m, "save-selected"), None);

        m.photo_rows = vec![(42, "lesson.jpg".into())];
        assert_eq!(
            click_item(&mut m, "compare-teaching"),
            Some(Command::Compare)
        );
        assert_eq!(
            click_item(&mut m, "compare-teaching"),
            Some(Command::ExitCompare)
        );
        m.selected_photo = Some(42);
        assert_eq!(
            click_item(&mut m, "save-selected"),
            Some(Command::ExportPhoto)
        );
    }

    #[test]
    fn mode_buttons_are_exclusive() {
        let mut m = model();
        assert_eq!(click_item(&mut m, "pen"), None);
        assert_eq!(m.mode, Mode::Pen);
        click_item(&mut m, "eraser");
        assert_eq!(m.mode, Mode::Eraser);
    }

    #[test]
    fn host_commands_are_returned() {
        let mut m = model();
        assert_eq!(click_item(&mut m, "minimize"), Some(Command::Minimize));
        assert_eq!(click_item(&mut m, "photo"), Some(Command::TakePhoto));
    }

    #[test]
    fn toolbar_commands_dismiss_open_forms() {
        let mut m = model();
        m.presenter = crate::camera::presenter("vid_1ff7&pid_0f51");
        for (item, command) in [
            ("photo", Command::TakePhoto),
            ("undo", Command::Undo),
            ("light", Command::Light),
            ("minimize", Command::Minimize),
        ] {
            click_item(&mut m, "adjust");
            assert!(m.layout().form.is_some());
            assert_eq!(click_item(&mut m, item), Some(command));
            assert_eq!(m.popup, None, "{item} 未收起画面调节");
        }
    }

    #[test]
    fn move_dismisses_tool_popups() {
        let mut m = model();
        for (item, popup) in [("pen", Popup::Pen), ("eraser", Popup::Eraser)] {
            click_item(&mut m, item);
            click_item(&mut m, item);
            assert_eq!(m.popup, Some(popup));
            click_item(&mut m, "move");
            assert_eq!((m.mode, m.popup), (Mode::Move, None));
        }
    }

    #[test]
    fn selecting_a_camera_dismisses_the_countdown_popup() {
        let mut m = model();
        m.cameras = vec![(0, "SC06".into()), (1, "USB Camera".into())];
        click_item(&mut m, "panel");
        let camera_tab = m.layout().side.unwrap().tabs[1].1;
        click(&mut m, center(camera_tab));
        click_item(&mut m, "countdown");
        assert_eq!(m.popup, Some(Popup::Countdown));
        let camera_row = m.layout().side.unwrap().rows[1];
        assert_eq!(
            click(&mut m, center(camera_row.1)),
            Some(Command::SelectCamera(1))
        );
        assert_eq!(m.popup, None);
    }

    #[test]
    fn reordering_signal_sources_during_a_click_does_not_select_another_camera() {
        let mut m = model();
        m.cameras = vec![(7, "SC06".into()), (11, "USB Camera".into())];
        click_item(&mut m, "panel");
        let camera_tab = m.layout().side.unwrap().tabs[1].1;
        click(&mut m, center(camera_tab));
        let (x, y) = center(m.layout().side.unwrap().rows[0].1);
        m.pointer_down(x, y);
        m.cameras.swap(0, 1);
        assert_eq!(m.pointer_up(x, y), None);
        assert_eq!(click(&mut m, (x, y)), Some(Command::SelectCamera(11)));
    }

    #[test]
    fn release_outside_cancels_click() {
        let mut m = model();
        let (x, y) = center_of(&m, "minimize");
        m.pointer_down(x, y);
        assert_eq!(m.pointer_up(640.0, 100.0), None);
    }

    #[test]
    fn menu_opens_and_exit_closes_it() {
        let mut m = model();
        click_item(&mut m, "menu");
        assert!(m.menu_open);
        let (panel, entries) = m.layout().menu.unwrap();
        assert!(panel.w > m.metrics.popup_w);
        assert!(entries.iter().all(|e| e.3.h > m.metrics.popup_item_h));
        let exit = entries.iter().find(|e| e.0 == Command::Exit).unwrap().3;
        assert_eq!(
            click(&mut m, (exit.x + 5.0, exit.y + 5.0)),
            Some(Command::Exit)
        );
        assert!(!m.menu_open);
    }

    #[test]
    fn settings_entries_request_the_separate_window() {
        let mut m = model();
        click_item(&mut m, "menu");
        let (_, entries) = m.layout().menu.unwrap();
        assert_eq!(entries[0].0, Command::AppSettings);
        assert_eq!(entries[0].1, "设置");
        assert_eq!(
            click(&mut m, centre(entries[0].3)),
            Some(Command::AppSettings)
        );
        assert!(!m.menu_open);
        assert!(m.layout().form.is_none());
        assert_eq!(click_item(&mut m, "settings"), Some(Command::Settings));
        assert!(m.layout().form.is_none());
    }

    #[test]
    fn press_outside_closes_menu() {
        let mut m = model();
        click_item(&mut m, "menu");
        assert!(m.pointer_down(640.0, 100.0));
        assert!(!m.menu_open);
    }

    #[test]
    fn panel_toggles_and_switches_tabs() {
        let mut m = model();
        click_item(&mut m, "panel");
        assert_eq!(m.panel, Some(Tab::Photos));
        let cams = m.layout().side.unwrap().tabs[1].1;
        click(&mut m, (cams.x + 5.0, cams.y + 5.0));
        assert_eq!(m.panel, Some(Tab::Cameras));
        click_item(&mut m, "panel");
        assert_eq!(m.panel, None);
    }

    #[test]
    fn sidebar_slides_over_a_board_and_toolbar_that_stay_put() {
        let mut m = model();
        let video = m.video_rect();
        let toolbar = |m: &Model| -> Vec<(usize, Rect)> {
            m.layout()
                .items
                .iter()
                .filter(|(i, _)| m.items[*i].group != Group::Right)
                .copied()
                .collect()
        };
        let before = toolbar(&m);
        let panel = center_of(&m, "panel");
        m.pointer_down(panel.0, panel.1);
        m.pointer_up(panel.0, panel.1);
        assert!(m.panel_transition_active());
        for fraction in [0.5, 1.0] {
            seek_panel(&mut m, fraction);
            assert_eq!(m.video_rect(), video);
            assert_eq!(toolbar(&m), before);
        }
        assert_eq!(m.panel, Some(Tab::Photos));
        assert!(!m.panel_transition_active());
    }

    #[test]
    fn tools_with_options_select_first_then_open_on_second_click_or_hold() {
        let mut m = model();
        assert_eq!(m.mode, Mode::Move);
        click_item(&mut m, "pen");
        assert_eq!((m.mode, m.popup), (Mode::Pen, None));
        click_item(&mut m, "pen");
        assert_eq!(m.popup, Some(Popup::Pen));
        click_item(&mut m, "pen");
        assert_eq!(m.popup, None);
        // Hold the eraser: it is selected and its menu opens without a release.
        let eraser = center_of(&m, "eraser");
        m.pointer_down(eraser.0, eraser.1);
        assert!(!m.long_press_tick());
        m.pressed_at = Some(Instant::now() - LONG_PRESS);
        assert!(m.long_press_tick());
        assert_eq!((m.mode, m.popup), (Mode::Eraser, Some(Popup::Eraser)));
        assert!(!m.long_press_tick());
        // Releasing after the hold leaves the menu open.
        assert_eq!(m.pointer_up(eraser.0, eraser.1), None);
        assert_eq!(m.popup, Some(Popup::Eraser));
        // Holding a plain button does nothing special.
        let photo = center_of(&m, "photo");
        m.pointer_down(photo.0, photo.1);
        m.pressed_at = Some(Instant::now() - LONG_PRESS);
        assert!(!m.long_press_tick());
        assert_eq!(m.take_command(), None);
    }

    #[test]
    fn holding_undo_clears_all_ink_and_three_undos_hint_it() {
        let mut m = model();
        click_item(&mut m, "pen");
        let undo = center_of(&m, "undo");
        m.pointer_down(undo.0, undo.1);
        m.pressed_at = Some(Instant::now() - LONG_PRESS);
        assert!(m.long_press_tick());
        assert_eq!(m.take_command(), Some(Command::ClearInk));
        assert_eq!(m.take_command(), None);
        // The release after the hold is not also an undo; the tool stays.
        assert_eq!(m.pointer_up(undo.0, undo.1), None);
        assert_eq!(m.mode, Mode::Pen);
        // SetUndoButtonClickCount: the third undo in a row shows the hint once.
        m.take_fresh_toast();
        assert_eq!(click_item(&mut m, "undo"), Some(Command::Undo));
        assert_eq!(click_item(&mut m, "undo"), Some(Command::Undo));
        assert!(m.toast.is_none());
        assert_eq!(click_item(&mut m, "undo"), Some(Command::Undo));
        assert_eq!(m.toast.as_deref(), Some("长按撤销清屏"));
        assert!(m.take_fresh_toast());
        assert!(!m.take_fresh_toast());
        // Another button in between starts the count again.
        m.clear_toast();
        click_item(&mut m, "undo");
        click_item(&mut m, "undo");
        click_item(&mut m, "move");
        click_item(&mut m, "undo");
        assert!(m.toast.is_none());
    }

    #[test]
    fn right_bar_is_as_tall_as_the_other_panels() {
        for (w, h) in [(1280.0, 760.0), (1920.0, 1080.0)] {
            let mut m = model();
            m.resize(w, h);
            let l = m.layout();
            let bar = l.panels[l.right_panel.unwrap()];
            for p in &l.panels {
                assert_eq!((p.y, p.h), (bar.y, bar.h));
            }
            let toggle = center_of(&m, "panel");
            let (_, r) = l
                .items
                .iter()
                .find(|(i, _)| m.items[*i].id == "panel")
                .unwrap();
            assert!(r.contains(toggle.0, toggle.1));
            // Opened, the sidebar's bottom row is this bar edge to edge, with the
            // tabs right on top of it.
            click_item(&mut m, "panel");
            let l = m.layout();
            let side = l.side.as_ref().unwrap();
            let bar = l.panels[l.right_panel.unwrap()];
            assert!(
                (bar.x - side.rect.x).abs() < 0.01,
                "{} {}",
                bar.x,
                side.rect.x
            );
            assert!((bar.right() - (w - m.metrics.side_margin)).abs() < 0.01);
            assert!((side.tabs[0].1.bottom() - bar.y).abs() < 0.01);
        }
    }

    #[test]
    fn wheel_target_follows_the_pointer() {
        let mut m = model();
        assert!(!m.over_sidebar(1270.0, 100.0));
        click_item(&mut m, "panel");
        let side = m.layout().side.unwrap().rect;
        assert!(m.over_sidebar(side.x + 5.0, 100.0));
        assert!(!m.over_sidebar(side.x - 5.0, 100.0));
    }

    /// Move the running sidebar transition to `fraction` of its duration.
    fn seek_panel(m: &mut Model, fraction: f32) {
        let transition = m.panel_transition.as_mut().expect("transition");
        transition.started = Instant::now() - transition.duration().mul_f32(fraction);
        m.advance_panel_transition();
    }

    fn press(m: &mut Model, (x, y): (f32, f32)) -> Option<Command> {
        m.pointer_down(x, y);
        m.pointer_up(x, y)
    }

    fn right_bar(m: &Model) -> Rect {
        let l = m.layout();
        l.panels[l.right_panel.unwrap()]
    }

    #[test]
    fn rapid_panel_presses_reverse_the_running_transition() {
        let mut m = model();
        let toggle = center_of(&m, "panel");
        press(&mut m, toggle);
        seek_panel(&mut m, 0.4);
        let opened_partly = m.panel_progress;
        assert!(opened_partly > 0.0 && opened_partly < 1.0);

        // Second press while opening: collapse from where it is.
        let toggle = center_of(&m, "panel");
        press(&mut m, toggle);
        seek_panel(&mut m, 0.3);
        assert!(m.panel_progress < opened_partly);
        assert!(!m.panel_opening());

        // Third press while collapsing used to repeat the collapse; it must re-open.
        let collapsing_at = m.panel_progress;
        let toggle = center_of(&m, "panel");
        press(&mut m, toggle);
        assert!(m.panel_opening());
        seek_panel(&mut m, 0.5);
        assert!(m.panel_progress > collapsing_at);
        seek_panel(&mut m, 1.0);
        assert_eq!(m.panel_progress, 1.0);
        assert_eq!(m.panel, Some(Tab::Photos));
        assert!(!m.panel_transition_active());
    }

    #[test]
    fn panel_reverses_from_elapsed_position_between_timer_ticks() {
        let mut m = model();
        let toggle = center_of(&m, "panel");
        press(&mut m, toggle);
        m.panel_transition.as_mut().unwrap().started -= Duration::from_millis(20);
        assert_eq!(m.panel_progress, 0.0);
        press(&mut m, toggle);

        let closing = m.panel_transition.as_ref().unwrap();
        assert!(closing.from > 0.2);
        assert_eq!(m.panel_progress, closing.from);
        assert_eq!(closing.to, 0.0);
        assert!(closing.duration() < PANEL_TRANSITION_DURATION);
        let deadline = closing.started + closing.duration();
        m.advance_panel_at(deadline);
        assert_eq!(m.panel_progress, 0.0);
        assert!(m.panel.is_none());
        assert!(!m.panel_transition_active());
    }

    #[test]
    fn right_bar_stays_fixed_and_visible_while_the_sidebar_opens() {
        let mut m = model();
        let item_rects = |m: &Model| -> Vec<Rect> {
            m.layout()
                .items
                .iter()
                .filter(|(i, _)| m.items[*i].group == Group::Right)
                .map(|(_, r)| *r)
                .collect()
        };
        let collapsed_bar = right_bar(&m);
        let collapsed_items = item_rects(&m);
        let toggle = center_of(&m, "panel");
        press(&mut m, toggle);
        for fraction in [0.1, 0.3, 0.5, 0.7, 0.9, 1.0] {
            seek_panel(&mut m, fraction);
            assert_eq!(right_bar(&m), collapsed_bar, "bar moved at {fraction}");
            assert_eq!(
                item_rects(&m),
                collapsed_items,
                "buttons moved at {fraction}"
            );
            let mut rec = Recorder::default();
            m.draw(&mut rec);
            for label in ["收起", "对比教学", "保存"] {
                assert!(
                    rec.ops
                        .iter()
                        .any(|o| o.starts_with(&format!("text {label}"))),
                    "{label} missing at {fraction}"
                );
            }
        }
        // Open: the sidebar's tabs end above the bar, which forms its bottom row.
        let side = m.layout().side.unwrap();
        assert!(collapsed_bar.y >= side.tabs[0].1.bottom() - 0.01);
        assert!(collapsed_bar.right() <= side.rect.right() + 0.01);
    }

    #[test]
    fn narrow_toolbar_buttons_fit_and_keep_their_hit_areas() {
        for (w, h, dpi, seewo) in [
            (1280, 720, 144, true),
            (1024, 768, 120, false),
            (640, 480, 192, true),
        ] {
            let mut m = Model::new(Metrics::for_window(dpi, w));
            m.resize(w as f32, h as f32);
            m.presenter = crate::camera::presenter("vid_1ff7&pid_0f51").filter(|_| seewo);
            let layout = m.layout();
            assert_eq!(
                layout.items.len(),
                m.items.iter().filter(|item| m.item_shown(item)).count()
            );
            for adjacent in layout.panels.windows(2) {
                assert!(adjacent[0].right() <= adjacent[1].x + 0.01);
            }
            for (i, r) in layout.items {
                assert!(r.x >= 0.0 && r.right() <= w as f32 && r.w > 0.0);
                assert_eq!(m.hit_test(r.x + 1.0, r.y + r.h / 2.0), Some(Hit::Item(i)));
            }
        }
    }

    #[test]
    fn right_bar_fits_inside_the_open_sidebar_at_every_size() {
        for dpi in [96, 120, 144, 192] {
            for (w, h) in [
                (1024, 768),
                (1280, 720),
                (1920, 1080),
                (2560, 1440),
                (3840, 2160),
            ] {
                let mut m = Model::new(Metrics::for_window(dpi, w));
                m.resize(w as f32, h as f32);
                let toggle = center_of(&m, "panel");
                click(&mut m, toggle);
                let bar = right_bar(&m);
                let side = m.layout().side.unwrap();
                assert!(
                    bar.x >= side.rect.x - 0.01 && bar.right() <= side.rect.right() + 0.01,
                    "bar {bar:?} overhangs sidebar {:?} at {w}x{h} dpi {dpi}",
                    side.rect
                );
                assert!(bar.y >= side.tabs[0].1.bottom() - 0.01);
                // Labels still fit their buttons.
                for (i, r) in m.layout().items {
                    if m.items[i].group == Group::Right
                        && m.items[i].command != Command::TogglePanel
                    {
                        let label = m.items[i].label.chars().count() as f32;
                        let needed = m.metrics.icon + label * m.metrics.label_size * 1.15;
                        assert!(
                            r.w >= needed,
                            "{} squeezed at {w}x{h} dpi {dpi}",
                            m.items[i].label
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn expanded_bottom_row_routes_to_the_right_bar_items() {
        let mut m = model();
        click_item(&mut m, "panel");
        // Only one 收起 button exists, inside the docked bar.
        let toggles = m
            .layout()
            .items
            .iter()
            .filter(|(i, _)| m.items[*i].command == Command::TogglePanel)
            .count();
        assert_eq!(toggles, 1);
        let save = center_of(&m, "save-selected");
        assert!(m.layout().side.unwrap().rect.contains(save.0, save.1));
        assert_eq!(m.hit_test(save.0, save.1), {
            let index = m.items.iter().position(|i| i.id == "save-selected");
            index.map(Hit::Item)
        });
        click_item(&mut m, "panel");
        assert_eq!(m.panel, None);
        assert_eq!(m.panel_progress, 0.0);
    }

    #[test]
    fn import_row_returns_import() {
        let mut m = model();
        click_item(&mut m, "panel");
        let (_, r) = *m
            .layout()
            .side
            .unwrap()
            .rows
            .iter()
            .find(|r| r.0 == Hit::Import)
            .unwrap();
        assert_eq!(click(&mut m, (r.x + 5.0, r.y + 5.0)), Some(Command::Import));
    }

    #[test]
    fn countdown_popup_returns_selected_delay() {
        let mut m = model();
        click_item(&mut m, "countdown");
        let (_, entries) = m.layout().popup.unwrap();
        let delay = entries
            .iter()
            .find(|e| e.0 == Command::Countdown(10))
            .unwrap()
            .3;
        assert_eq!(
            click(&mut m, (delay.x + 5.0, delay.y + 5.0)),
            Some(Command::Countdown(10))
        );
    }

    #[test]
    fn eraser_requires_long_swipe_and_returns_to_pen_after_clear() {
        let mut m = model();
        click_item(&mut m, "eraser");
        click_item(&mut m, "eraser");
        let (_, entries) = m.layout().popup.unwrap();
        let clear = entries.iter().find(|e| e.0 == Command::Clear).unwrap().3;
        m.pointer_down(clear.x + 5.0, clear.y + 10.0);
        m.pointer_move(clear.x + 100.0, clear.y + 10.0);
        assert_eq!(m.pointer_up(clear.x + 100.0, clear.y + 10.0), None);
        assert_eq!(m.mode, Mode::Eraser);

        m.pointer_down(clear.x + 5.0, clear.y + 10.0);
        m.pointer_move(clear.right() - 5.0, clear.y + 10.0);
        assert_eq!(
            m.pointer_up(clear.right() - 5.0, clear.y + 10.0),
            Some(Command::Clear)
        );
        assert_eq!(m.mode, Mode::Pen);
    }

    #[test]
    fn whiteboard_launch_controls_the_send_button() {
        let mut m = model();
        click_item(&mut m, "panel");
        assert!(
            !m.photo_context_commands()
                .contains(&Command::SendToWhiteboard)
        );
        m.from_whiteboard = true;
        let (_, send) = m
            .layout()
            .side
            .unwrap()
            .rows
            .into_iter()
            .find(|(hit, _)| *hit == Hit::Popup(Command::SendToWhiteboard))
            .unwrap();
        assert_eq!(
            click(&mut m, (send.x + send.w * 0.5, send.y + send.h * 0.5)),
            Some(Command::SendToWhiteboard)
        );
        m.from_whiteboard = false;
        assert!(
            !m.photo_context_commands()
                .contains(&Command::SendToWhiteboard)
        );
    }

    #[test]
    fn gallery_selects_metadata_id_and_exposes_actions() {
        let mut m = model();
        m.photo_rows = vec![(42, "lesson.jpg".into())];
        click_item(&mut m, "panel");
        let (_, photo_row) = *m
            .layout()
            .side
            .as_ref()
            .unwrap()
            .rows
            .iter()
            .find(|r| r.0 == Hit::Photo(42))
            .unwrap();
        assert_eq!(
            click(&mut m, (photo_row.x + 6.0, photo_row.y + 6.0)),
            Some(Command::Photo(42))
        );
        let commands: Vec<_> = m.layout().side.unwrap().rows.iter().map(|r| r.0).collect();
        assert!(!commands.contains(&Hit::Popup(Command::SendToWhiteboard)));
        assert!(commands.contains(&Hit::Popup(Command::DeletePhoto(42))));
        m.from_whiteboard = true;
        assert!(
            m.photo_context_commands()
                .contains(&Command::SendToWhiteboard)
        );
    }

    struct Timer;
    impl Extension for Timer {
        fn items(&self) -> Vec<Item> {
            vec![Item::new(
                "timer",
                "计时",
                Icon::About,
                Command::Custom("timer"),
                Group::Center,
                100.0,
            )]
        }
        fn on_command(&mut self, id: &'static str) -> Option<String> {
            Some(format!("clicked {id}"))
        }
    }

    #[test]
    fn extension_items_are_placed_and_routed() {
        let mut m = model();
        m.register(Box::new(Timer));
        let center: Vec<_> = m
            .items
            .iter()
            .filter(|i| i.group == Group::Center)
            .map(|i| i.id)
            .collect();
        assert_eq!(center[6], "timer"); // after 倒计时 (92), before 展台灯 (121)
        assert_eq!(click_item(&mut m, "timer"), None);
        assert_eq!(m.toast.as_deref(), Some("clicked timer"));
    }

    #[test]
    fn draw_stays_inside_window() {
        let mut m = model();
        m.cameras = vec![(0, "SC06".into())];
        click_item(&mut m, "panel");
        click_item(&mut m, "menu");
        m.show_toast("该功能暂未开放");
        let mut rec = Recorder::default();
        m.draw(&mut rec);
        assert!(rec.ops.iter().any(|o| o.starts_with("text 正在连接展台")));
        for &(x, y) in &rec.points {
            assert!(
                (-4.0..=1284.0).contains(&x) && (-4.0..=764.0).contains(&y),
                "({x}, {y})"
            );
        }
    }

    #[test]
    fn lamp_glyph_turns_orange_only_while_the_lamp_is_on() {
        let lamp = format!("{:08x}", theme::LIGHT_ON.0);
        let mut m = model();
        m.cameras = vec![(0, "SC06".into())];
        m.presenter = crate::camera::presenter("vid_1ff7&pid_0f51");
        let mut off = Recorder::default();
        m.draw(&mut off);
        assert!(!off.ops.iter().any(|o| o.ends_with(&lamp)));
        m.light_on = true;
        let mut on = Recorder::default();
        m.draw(&mut on);
        let orange: Vec<_> = on.ops.iter().filter(|o| o.ends_with(&lamp)).collect();
        assert!(!orange.is_empty());
        assert!(
            orange.iter().all(|o| o.starts_with("fill_path")),
            "{orange:?}"
        );
    }

    #[test]
    fn live_status_is_drawn_once_before_the_first_frame() {
        for connected in [true, false] {
            let mut m = model();
            let r = m.video_rect();
            let expected = if connected {
                m.cameras = vec![(0, "SC06".into())];
                m.connection_status = "已连接 SC06（1920 × 1080）".into();
                "text 已连接 SC06"
            } else {
                "text 正在查找展台设备"
            };
            // 模拟窗口先绘制直播格，再叠加工具栏的顺序。
            let mut rec = Recorder::default();
            m.draw_live_placeholder(&mut rec, r);
            m.draw_chrome(&mut rec, |_, _| {});
            let prompts: Vec<_> = rec
                .ops
                .iter()
                .filter(|op| {
                    op.starts_with("text 正在查找展台设备") || op.starts_with("text 已连接")
                })
                .collect();
            assert_eq!(prompts.len(), 1, "{prompts:?}");
            assert!(prompts[0].starts_with(expected));
        }
    }

    #[test]
    fn live_placeholder_follows_no_camera_promote() {
        let r = Rect::new(0.0, 0.0, 1280.0, 700.0);
        let mut m = model();
        let mut rec = Recorder::default();
        m.draw_live_placeholder(&mut rec, r);
        let glyph = format!("{:08x}", theme::NO_CAMERA_GLYPH.0);
        assert_eq!(rec.ops.iter().filter(|o| o.ends_with(&glyph)).count(), 2);
        assert!(
            rec.ops
                .iter()
                .any(|o| o.starts_with("text 正在查找展台设备..."))
        );
        assert!(!rec.ops.iter().any(|o| o.starts_with("text 查找不到")));
        // The hint row is reserved from the start, so showing it moves nothing.
        let before = rec.points.clone();
        m.no_camera_hint = true;
        let mut hinted = Recorder::default();
        m.draw_live_placeholder(&mut hinted, r);
        assert!(hinted.ops.iter().any(|o| o.starts_with("text 查找不到")));
        assert_eq!(hinted.points[..before.len()], before[..]);
        for &(x, y) in &hinted.points {
            assert!(r.inflate(0.5).contains(x, y), "({x}, {y})");
        }
        // With an SC06 attached the cell shows the link status instead.
        m.cameras = vec![(0, "SC06".into())];
        m.connection_status = "展台已断开，正在重连…".into();
        let mut status = Recorder::default();
        m.draw_live_placeholder(&mut status, r);
        assert_eq!(status.ops.len(), 1);
        assert!(status.ops[0].starts_with("text 展台已断开"));
    }

    fn photo_row(m: &Model, id: u64) -> Option<Rect> {
        m.layout()
            .side?
            .rows
            .iter()
            .find(|r| r.0 == Hit::Photo(id))
            .map(|r| r.1)
    }

    fn finish_panel(m: &mut Model) {
        if m.panel_transition.is_some() {
            seek_panel(m, 1.0);
        }
    }

    fn many_photos(m: &mut Model, n: u64) {
        m.photo_rows = (1..=n).map(|i| (i, format!("{i}.jpg"))).collect();
    }

    fn side_target(m: &Model, hit: Hit) -> (f32, f32) {
        let rows = m.layout().side.unwrap().rows;
        let r = rows
            .iter()
            .find(|(h, _)| *h == hit)
            .unwrap_or_else(|| panic!("找不到 {hit:?}，当前行 {rows:?}"))
            .1;
        let point = (r.x + r.w / 2., r.y + r.h / 2.);
        assert_eq!(m.hit_test(point.0, point.1), Some(hit));
        point
    }

    fn click_side(m: &mut Model, hit: Hit) -> Option<Command> {
        let point = side_target(m, hit);
        click(m, point)
    }

    #[test]
    fn pdf_toolbar_turns_pages_jumps_by_number_and_keeps_comparison() {
        let mut m = model();
        m.append_row((100, "课件.pdf".to_owned()));
        m.add_pdf(0, 100, 25);
        m.restore_pdf(0, 9);
        m.pdf_imported();
        finish_panel(&mut m);
        assert_eq!(
            click_side(&mut m, Hit::PdfCover(100)),
            Some(Command::Photo(108))
        );
        let pager = m
            .layout()
            .items
            .into_iter()
            .find(|(i, _)| m.items[*i].command == Command::Compare)
            .unwrap()
            .1;
        let [(_, prev), (_, jump), (_, next)] = m.page_buttons(pager);
        assert_eq!(click(&mut m, centre(next)), Some(Command::Photo(109)));
        assert_eq!(click(&mut m, centre(prev)), Some(Command::Photo(108)));
        assert_eq!(click(&mut m, centre(jump)), None);
        assert_eq!(m.pdf_keyboard(0x32), Some(None));
        assert_eq!(m.pdf_keyboard(0x39), Some(None));
        assert_eq!(m.pdf_keyboard(13), Some(None));
        assert_eq!(m.pdf_keyboard(8), Some(None));
        assert_eq!(m.pdf_keyboard(0x65), Some(None));
        assert_eq!(m.pdf_keyboard(13), Some(Some(Command::Photo(124))));
        assert_eq!(click(&mut m, centre(next)), None);
        assert_eq!(m.selected_photo, Some(124));
        assert_eq!(m.entity_row(125), None);
        assert_eq!(
            click_side(&mut m, Hit::Popup(Command::Compare)),
            Some(Command::Compare)
        );
    }

    #[test]
    fn pdf_cover_expands_in_reading_order_and_every_page_can_collapse() {
        for (w, h) in [(1024., 768.), (1280., 760.), (1920., 1080.), (3840., 2160.)] {
            let mut m = model();
            m.resize(w, h);
            m.photo_rows = vec![(10, "随堂练习.pdf".into())];
            m.add_pdf(0, 10, 3);
            m.pdf_imported();
            finish_panel(&mut m);
            assert_eq!(m.photo_count(), 1);
            assert_eq!(m.thumbnail_rects().len(), 1);
            for page in 10..13 {
                assert_eq!(click_side(&mut m, Hit::PdfCover(10)), None);
                assert_eq!(m.photo_count(), 3);
                let mut shown = m.thumbnail_rects();
                shown.sort_by(|a, b| a.1.y.total_cmp(&b.1.y));
                assert_eq!(
                    shown.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
                    [10, 11, 12]
                );
                assert_eq!(
                    click_side(&mut m, Hit::Photo(page)),
                    Some(Command::Photo(page))
                );
                let area = m.video_rect();
                assert!(area.right() <= m.layout().side.unwrap().rect.x);
                assert!(area.bottom() <= m.toolbar_top());
                assert_eq!(click_side(&mut m, Hit::CollapsePdf(page)), None);
                assert_eq!(m.video_rect(), area);
                assert_eq!(m.selected_photo, Some(page));
                assert_eq!(m.photo_count(), 1);
                let mut rec = Recorder::default();
                m.draw_thumbnail_overlays(&mut rec);
                assert!(rec.ops.iter().any(|s| s.starts_with("text PDF")));
                assert!(!rec.ops.iter().any(|s| s.contains("返回直播")));
            }
        }
    }

    #[test]
    fn pdf_long_document_only_requests_visible_pages_and_keeps_other_groups() {
        let mut m = model();
        m.photo_rows = vec![
            (1, "原图".into()),
            (10, "课件.pdf".into()),
            (50, "照片".into()),
            (60, "长文档.pdf".into()),
        ];
        m.add_pdf(1, 10, 2);
        m.add_pdf(3, 60, 10000);
        m.pdf_imported();
        finish_panel(&mut m);
        click_side(&mut m, Hit::PdfCover(10));
        m.scroll_to_end();
        click_side(&mut m, Hit::PdfCover(60));
        assert_eq!(m.photo_count(), 10004);
        assert!(photo_row(&m, 60).is_some());
        assert_eq!(m.thumbnail_rects().len(), m.photo_capacity());
        let (x, y) = side_target(&m, Hit::CollapsePdf(60));
        let h = photo_row(&m, 60).unwrap().h;
        assert!(m.touch_down(x, y));
        assert!(m.move_captured_pointer(x, y - h));
        assert_eq!(m.pointer_up(x, y - h), None);
        assert_eq!(m.photo_count(), 10004);
        assert!(m.selected_photo.is_none());
        m.scroll_into_view(m.photo_position(5420).unwrap());
        assert_eq!(
            click_side(&mut m, Hit::Photo(5420)),
            Some(Command::Photo(5420))
        );
        click_side(&mut m, Hit::CollapsePdf(5420));
        assert_eq!(m.photo_count(), 5);
        assert_eq!(m.photo_id(0), Some(1));
        assert_eq!(m.photo_id(1), Some(11));
        assert_eq!(m.photo_id(2), Some(10));
        assert_eq!(m.photo_id(3), Some(50));
        assert_eq!(m.photo_id(4), Some(60));
        click_side(&mut m, Hit::PdfCover(60));
        assert!(photo_row(&m, 5420).is_some());
        m.photo_rows.remove(1);
        m.sync_pdfs(std::iter::once((2, 60, 10000)));
        assert_eq!(m.photo_count(), 10002);
        assert_eq!(m.photo_id(m.photo_position(5420).unwrap()), Some(5420));
    }

    #[test]
    fn clicking_the_shown_photo_again_returns_to_live() {
        let mut m = model();
        m.photo_rows = vec![(42, "lesson.jpg".into())];
        click_item(&mut m, "panel");
        let r = photo_row(&m, 42).unwrap();
        let at = (r.x + r.w / 2.0, r.y + r.h / 2.0);
        assert_eq!(click(&mut m, at), Some(Command::Photo(42)));
        m.is_live = false;
        assert_eq!(click(&mut m, at), Some(Command::ReturnLive));
        assert_eq!(m.selected_photo, None);
        assert_eq!(click(&mut m, at), Some(Command::Photo(42)));
        // 4419 has no 返回直播 button; the thumbnail itself carries the hint.
        let hits: Vec<_> = m.layout().side.unwrap().rows.iter().map(|r| r.0).collect();
        assert!(!hits.contains(&Hit::Popup(Command::ReturnLive)));
        let mut rec = Recorder::default();
        m.draw_thumbnail_overlays(&mut rec);
        assert!(
            rec.ops
                .iter()
                .any(|o| o.starts_with("text 再次点击，返回直播"))
        );
        let thumb = m.photo_thumbnail_rect(photo_row(&m, 42).unwrap());
        for &(x, y) in &rec.points {
            assert!(
                thumb.inflate(0.5).contains(x, y),
                "({x}, {y}) outside {thumb:?}"
            );
        }
    }

    #[test]
    fn times_read_minutes_and_seconds_and_hours_once_there_are_any() {
        let t = |s: f64| format_time(Duration::from_secs_f64(s));
        assert_eq!(t(0.0), "00:00");
        assert_eq!(t(83.9), "01:23");
        assert_eq!(t(59.0 * 60.0 + 59.999), "59:59");
        assert_eq!(t(3600.0), "01:00:00");
        assert_eq!(t(2.0 * 3600.0 + 5.0 * 60.0 + 7.0), "02:05:07");
        assert!(time_text_width("01:23", 16.0) > time_text_width("1:23", 16.0));
    }

    #[test]
    fn a_video_thumbnail_shows_its_length_on_a_strip_at_the_bottom() {
        let mut m = model();
        m.photo_rows = vec![(42, "lesson.mp4".into()), (43, "a.jpg".into())];
        m.video_durations = [(42, Duration::from_secs(83))].into();
        click_item(&mut m, "panel");
        finish_panel(&mut m);
        let mut rec = Recorder::default();
        m.draw_thumbnail_overlays(&mut rec);
        assert_eq!(rec.ops.iter().filter(|o| o.starts_with("text ")).count(), 1);
        let text = rec
            .ops
            .iter()
            .position(|o| o == "text 01:23 ffffffff")
            .unwrap();
        assert_eq!(rec.ops[text - 2], "push_opacity 0.40");
        assert!(
            rec.ops[text - 1].starts_with("fill_rr") && rec.ops[text - 1].ends_with("ff000000")
        );
        assert_eq!(rec.ops[text + 1], "pop_opacity");
        // A fifth of the thumbnail, along its bottom, the text by the right edge.
        let thumb = m.photo_thumbnail_rect(photo_row(&m, 42).unwrap());
        let strip = (rec.points[0], rec.points[1]);
        assert_eq!(strip.0, (thumb.x, thumb.bottom() - thumb.h / 5.0));
        assert_eq!(strip.1, (thumb.right(), thumb.bottom()));
        // A 1280-pixel window: the 130-DIP thumbnails, 7 DIP from the edge.
        let sm = m.sidebar_metrics();
        assert_eq!(sm.thumb_h / sm.scale, 130.0);
        let text_right = rec.points[3].0;
        assert!((thumb.right() - text_right - 7.0 * sm.scale).abs() < 0.01);
    }

    #[test]
    fn the_camera_page_alone_keeps_the_photo_and_a_camera_click_returns_to_live() {
        let mut m = model();
        m.photo_rows = vec![(42, "lesson.jpg".into())];
        m.cameras = vec![(0, "SC06".into())];
        m.selected_photo = Some(42);
        click_item(&mut m, "panel");
        let tab = m.layout().side.unwrap().tabs[1].1;
        assert_eq!(click(&mut m, (tab.x + 5.0, tab.y + 5.0)), None);
        assert_eq!(m.selected_photo, Some(42));
        let row = m.layout().side.unwrap().rows[0];
        assert_eq!(row.0, Hit::Camera(0));
        assert_eq!(
            click(&mut m, (row.1.x + 5.0, row.1.y + 5.0)),
            Some(Command::SelectCamera(0))
        );
        assert_eq!(m.selected_photo, None);
    }

    #[test]
    fn taking_a_photo_off_live_opens_the_sidebar_at_the_shown_photo() {
        let mut m = model();
        many_photos(&mut m, 30);
        m.selected_photo = Some(27);
        m.is_live = false;
        click_item(&mut m, "countdown");
        finish_panel(&mut m);
        assert_eq!(m.toast.as_deref(), Some("返回直播画面即可拍照"));
        assert_eq!(m.popup, None);
        assert_eq!(m.panel, Some(Tab::Photos));
        assert!(photo_row(&m, 27).is_some());
        // A sidebar already open on another page stays there.
        let tab = m.layout().side.unwrap().tabs[1].1;
        click(&mut m, (tab.x + 5.0, tab.y + 5.0));
        m.remind_return_to_live();
        assert_eq!(m.panel, Some(Tab::Cameras));
        assert!(m.panel_transition.is_none());
    }

    #[test]
    fn a_capture_opens_the_photo_page_scrolls_to_the_end_and_flashes() {
        let mut m = model();
        many_photos(&mut m, 30);
        m.photo_captured(30);
        assert!(m.emphasis_active());
        finish_panel(&mut m);
        assert_eq!(m.panel, Some(Tab::Photos));
        assert!(photo_row(&m, 30).is_some());
        assert!(photo_row(&m, 1).is_none());
        let mut rec = Recorder::default();
        m.draw_thumbnail_overlays(&mut rec);
        assert!(rec.ops.iter().any(|o| o.starts_with("fill_rr")));
        assert!(!rec.ops.iter().any(|o| o.starts_with("text")));
        // Opacity rises 0.15 -> 1 in 1 s, falls back in the next, then stops.
        let at = |m: &mut Model, s: f32| {
            m.emphasis = Some((30, Instant::now() - Duration::from_secs_f32(s)));
            m.emphasis_opacity(30)
        };
        assert!((at(&mut m, 0.0).unwrap() - 0.15).abs() < 0.01);
        assert!((at(&mut m, 1.0).unwrap() - 1.0).abs() < 0.01);
        assert!(at(&mut m, 1.5).unwrap() < 1.0);
        assert_eq!(at(&mut m, 2.1), None);
        assert!(!m.emphasis_active());
        let mut rec = Recorder::default();
        m.draw_thumbnail_overlays(&mut rec);
        assert!(rec.ops.is_empty());
    }

    #[test]
    fn back_to_live_icon_matches_the_4419_sizes() {
        assert_eq!(back_to_live_icon_size(240.0), 116.0);
        assert_eq!(back_to_live_icon_size(150.0), 96.0);
        assert_eq!(back_to_live_icon_size(130.0), 73.0);
        assert!((back_to_live_icon_size(104.0) - 58.4).abs() < 0.01);
        let mut rec = Recorder::default();
        let r = Rect::new(10.0, 20.0, 96.0, 96.0);
        draw_back_to_live_icon(&mut rec, r);
        for &(x, y) in &rec.points {
            assert!(r.contains(x, y), "({x}, {y})");
        }
    }

    fn form_control(m: &Model, hit: Hit) -> Rect {
        m.layout()
            .form
            .expect("form")
            .controls
            .iter()
            .find(|c| c.hit == hit)
            .unwrap_or_else(|| panic!("{hit:?}"))
            .rect
    }

    fn centre(r: Rect) -> (f32, f32) {
        (r.x + r.w / 2.0, r.y + r.h / 2.0)
    }

    #[test]
    fn picture_adjust_is_the_4419_form_and_stays_open_while_adjusting() {
        let mut m = model();
        m.presenter = crate::camera::presenter("vid_1ff7&pid_0f51");
        click_item(&mut m, "adjust");
        let labels: Vec<_> = m
            .layout()
            .form
            .unwrap()
            .labels
            .iter()
            .map(|l| l.1)
            .collect();
        assert_eq!(
            labels,
            ["旋转", "缩放", "亮度", "情景模式", "画面锁定", "画面镜像"]
        );
        let plus = form_control(&m, Hit::Popup(Command::ZoomIn));
        assert_eq!(click(&mut m, centre(plus)), Some(Command::ZoomIn));
        assert_eq!(m.popup, Some(Popup::Adjust));
        // Radio groups: the checked choice ignores clicks, the other switches.
        let off = form_control(&m, Hit::Popup(Command::SetMirror(false)));
        assert_eq!(click(&mut m, centre(off)), None);
        let on = form_control(&m, Hit::Popup(Command::SetMirror(true)));
        assert_eq!(click(&mut m, centre(on)), Some(Command::SetMirror(true)));
        assert!(m.mirrored);
        let text = form_control(&m, Hit::Popup(Command::TextMode));
        assert_eq!(click(&mut m, centre(text)), Some(Command::TextMode));
        assert_eq!(m.picture, PictureKind::Text);
        // On a photo the camera rows stay visible but do nothing.
        m.is_live = false;
        let auto = form_control(&m, Hit::Popup(Command::AutoBrightness));
        assert_eq!(click(&mut m, centre(auto)), None);
        assert_eq!(m.popup, Some(Popup::Adjust));
        // Other cameras have no 情景模式.
        m.presenter = None;
        let labels: Vec<_> = m
            .layout()
            .form
            .unwrap()
            .labels
            .iter()
            .map(|l| l.1)
            .collect();
        assert!(!labels.contains(&"情景模式"));
        // A press outside closes the form.
        assert!(m.pointer_down(20.0, 20.0));
        assert_eq!(m.popup, None);
    }

    #[test]
    fn camera_settings_choices_track_the_active_device_and_resolution() {
        let mut m = model();
        m.cameras = vec![(0, "SC06".into()), (1, "USB Camera".into())];
        m.current_camera = Some(0);
        m.resolutions = vec![(1920, 1080), (1280, 720)];
        m.current_resolution = Some((1920, 1080));
        m.preferred_resolution = m.current_resolution;
        let cameras = m.combo_entries(ComboId::Camera);
        let resolutions = m.combo_entries(ComboId::Resolution);
        assert_eq!(cameras[1].0, Command::SelectCamera(1));
        assert_eq!(resolutions[1].0, Command::SetResolution(1280, 720));
        assert!(cameras[0].2 && !cameras[1].2);
        assert!(resolutions[0].2 && !resolutions[1].2);
    }

    #[test]
    fn forms_fit_the_window_at_every_size() {
        for dpi in [96, 120, 144, 192] {
            for (w, h) in [
                (1024, 768),
                (1280, 720),
                (1920, 1080),
                (2560, 1440),
                (3840, 2160),
            ] {
                let s = dpi as f32 / 96.0;
                let mut m = Model::new(Metrics::for_window(dpi, w));
                m.resize(w as f32, h as f32);
                m.presenter = crate::camera::presenter("vid_1ff7&pid_0f51");
                {
                    let item = "adjust";
                    click_item(&mut m, item);
                    let form = m.layout().form.expect(item);
                    let r = form.rect;
                    assert!(
                        r.x >= 0.0 && r.right() <= w as f32,
                        "{item} {dpi} {w}: {r:?}"
                    );
                    assert!(r.y >= 0.0, "{item} {dpi} {w}x{h}: {r:?}");
                    assert!(
                        r.bottom() <= m.layout().toolbar_top,
                        "{item} overlaps toolbar"
                    );
                    for c in &form.controls {
                        assert!(r.inflate(0.5).contains(c.rect.x, c.rect.y));
                        assert!(r.inflate(0.5).contains(c.rect.right(), c.rect.bottom()));
                    }
                    for l in &form.labels {
                        assert!(l.0.x >= r.x - 0.5, "{item} label {} at {dpi}/{w}", l.1);
                    }
                    let _ = s;
                    click_item(&mut m, item);
                }
            }
        }
    }

    #[test]
    fn lists_stack_from_the_bottom_and_camera_rows_are_double_height() {
        let mut m = model();
        many_photos(&mut m, 3);
        m.cameras = vec![(0, "SC06".into()), (1, "USB Camera".into())];
        click_item(&mut m, "panel");
        let (one, two, three) = (
            photo_row(&m, 1).unwrap(),
            photo_row(&m, 2).unwrap(),
            photo_row(&m, 3).unwrap(),
        );
        assert!(
            one.y > two.y && two.y > three.y,
            "{one:?} {two:?} {three:?}"
        );
        let import = m
            .layout()
            .side
            .unwrap()
            .rows
            .iter()
            .find(|r| r.0 == Hit::Import)
            .unwrap()
            .1;
        assert!(one.bottom() <= import.y && import.y - one.bottom() < 40.0);
        let tab = m.layout().side.unwrap().tabs[1].1;
        click(&mut m, (tab.x + 5.0, tab.y + 5.0));
        let side = m.layout().side.unwrap();
        let rows: Vec<_> = side.rows.iter().map(|r| r.1).collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].h, 2.0 * m.metrics.popup_item_h);
        assert!((rows[0].bottom() - side.body.bottom()).abs() < 0.01);
        assert!(rows[1].bottom() <= rows[0].y + 0.01);
    }

    #[test]
    fn photo_scrolling_never_empties_the_camera_page() {
        let mut m = model();
        many_photos(&mut m, 40);
        m.cameras = vec![(0, "SC06".into()), (1, "USB Camera".into())];
        click_item(&mut m, "panel");
        let tab = m.layout().side.unwrap().tabs[1].1;
        click(&mut m, (tab.x + 5.0, tab.y + 5.0));
        m.photo_captured(40);
        m.selected_photo = Some(3);
        m.is_live = false;
        m.remind_return_to_live();
        assert_eq!(m.panel, Some(Tab::Cameras));
        let hits: Vec<_> = m.layout().side.unwrap().rows.iter().map(|r| r.0).collect();
        assert_eq!(hits, [Hit::Camera(0), Hit::Camera(1)]);
        // Back on the photo page the newest photos are in view.
        let tab = m.layout().side.unwrap().tabs[0].1;
        click(&mut m, (tab.x + 5.0, tab.y + 5.0));
        assert!(photo_row(&m, 40).is_some());
    }

    #[test]
    fn sidebar_draws_only_visible_thumbnails_with_their_album_numbers() {
        let mut m = model();
        m.photo_rows = (1..=10_000)
            .map(|number| (number * 2, format!("照片 {number}")))
            .collect();
        click_item(&mut m, "panel");
        let capacity = m.photo_capacity();
        let first = m.photo_rows.len() - capacity + 1;
        let mut canvas = crate::canvas::Recorder::default();
        let mut thumbnails = Vec::new();
        m.draw_chrome(&mut canvas, |id, _| thumbnails.push(id));

        assert_eq!(
            thumbnails,
            (first..=10_000).map(|n| n as u64 * 2).collect::<Vec<_>>()
        );
        for number in [first, 10_000] {
            assert!(
                canvas
                    .ops
                    .iter()
                    .any(|op| op.starts_with(&format!("text {number} ")))
            );
        }
    }

    #[test]
    fn sidebar_scroll_limits_keep_the_last_page_full_after_delete_and_resize() {
        let mut m = model();
        many_photos(&mut m, 20);
        click_item(&mut m, "panel");
        let capacity = m.photo_capacity();
        assert!(capacity > 1 && capacity < 20);
        assert!(!m.scroll(120));
        assert_eq!(m.thumbnail_rects().len(), capacity);
        m.photo_rows.pop();
        m.clamp_sidebar_scroll();
        assert_eq!(m.thumbnail_rects().len(), capacity);
        assert!(photo_row(&m, 19).is_some());

        m.resize(1280.0, 1040.0);
        assert!(m.photo_capacity() > capacity);
        assert_eq!(m.thumbnail_rects().len(), m.photo_capacity());
        assert!(photo_row(&m, 19).is_some());

        m.cameras = vec![(0, "SC06".into()), (1, "USB Camera".into())];
        let tab = m.layout().side.unwrap().tabs[1].1;
        click(&mut m, (tab.x + 5.0, tab.y + 5.0));
        assert!(!m.scroll(120));
        let hits: Vec<_> = m.layout().side.unwrap().rows.iter().map(|r| r.0).collect();
        assert_eq!(hits, [Hit::Camera(0), Hit::Camera(1)]);
    }

    #[test]
    fn sidebar_touch_scrolls_without_selecting_and_tap_still_selects() {
        let mut m = model();
        many_photos(&mut m, 20);
        click_item(&mut m, "panel");
        let r = photo_row(&m, 20).unwrap();
        let x = r.x + r.w / 2.0;
        let y = r.y + r.h / 2.0;
        let offset = m.scroll_offset;
        assert!(m.touch_down(x, y));
        assert!(m.move_captured_pointer(x, y - r.h));
        assert_eq!(m.scroll_offset, offset - 1);
        assert!(photo_row(&m, 20).is_none());
        assert!(!m.move_captured_pointer(x, y - r.h));
        assert!(m.move_captured_pointer(x, y));
        assert_eq!(m.scroll_offset, offset);
        assert_eq!(m.pointer_up(x, y), None);

        assert!(m.touch_down(x, y));
        m.move_captured_pointer(x, y + 2.0);
        assert_eq!(m.pointer_up(x, y + 2.0), Some(Command::Photo(20)));
    }

    #[test]
    fn sidebar_touch_scrolls_camera_rows() {
        let mut m = model();
        m.cameras = (0..16).map(|i| (i, format!("展台 {i}"))).collect();
        click_item(&mut m, "panel");
        let tab = m.layout().side.unwrap().tabs[1].1;
        click(&mut m, (tab.x + 5.0, tab.y + 5.0));
        let r = m.layout().side.unwrap().rows[0].1;
        let x = r.x + r.w / 2.0;
        let y = r.y + r.h / 2.0;
        assert!(m.touch_down(x, y));
        assert!(m.move_captured_pointer(x, y + r.h));
        assert_eq!(m.layout().side.unwrap().rows[0].0, Hit::Camera(1));
        assert_eq!(m.pointer_up(x, y + r.h), None);
    }

    #[test]
    fn popups_and_forms_are_drawn_in_the_top_layer() {
        let mut m = model();
        click_item(&mut m, "adjust");
        m.show_toast("提示");
        let mut base = Recorder::default();
        m.draw_base(&mut base);
        let mut top = Recorder::default();
        m.draw_top(&mut top);
        assert!(!base.ops.iter().any(|o| o.starts_with("text 旋转")));
        assert!(!base.ops.iter().any(|o| o.starts_with("text 提示")));
        assert!(top.ops.iter().any(|o| o.starts_with("text 旋转")));
        assert!(top.ops.iter().any(|o| o.starts_with("text 提示")));
    }

    #[test]
    fn long_press_needs_the_pointer_on_the_button_and_cancels() {
        let mut m = model();
        let pen = center_of(&m, "pen");
        m.pointer_down(pen.0, pen.1);
        m.pointer_move(640.0, 200.0);
        m.pressed_at = Some(Instant::now() - LONG_PRESS);
        assert!(!m.long_press_tick());
        m.pointer_move(pen.0, pen.1);
        m.pointer_cancel();
        assert!(!m.long_press_tick());
        assert_eq!(m.popup, None);
    }

    #[test]
    fn a_checked_camera_setting_can_be_sent_again() {
        let mut m = model();
        m.presenter = crate::camera::presenter("vid_1ff7&pid_0f51");
        click_item(&mut m, "adjust");
        let image = form_control(&m, Hit::Popup(Command::ImageMode));
        assert_eq!(click(&mut m, centre(image)), Some(Command::ImageMode));
        let auto = form_control(&m, Hit::Popup(Command::AutoBrightness));
        assert_eq!(click(&mut m, centre(auto)), Some(Command::AutoBrightness));
    }

    #[test]
    fn four_k_menu_and_eraser_fit_their_labels() {
        for (w, h, dpi) in [(3840, 2160, 96), (4800, 2700, 144)] {
            let mut m = Model::new(Metrics::for_window(dpi, w));
            m.resize(w as f32, h as f32);
            click_item(&mut m, "menu");
            let (_, menu) = m.layout().menu.unwrap();
            click_item(&mut m, "menu");
            click_item(&mut m, "eraser");
            click_item(&mut m, "eraser");
            let (_, eraser) = m.layout().popup.unwrap();
            for (cmd, label, icon, r) in menu.into_iter().chain(eraser) {
                let mut rec = Recorder::default();
                m.row(&mut rec, Hit::Popup(cmd), r, icon, label, false);
                let points = &rec.points[rec.points.len() - 2..];
                let text_width = points[1].0 - points[0].0;
                assert!(
                    text_width >= m.metrics.label_size * 1.15 * label.chars().count() as f32,
                    "{label} at {w} / {dpi}"
                );
                assert!(r.h >= m.metrics.icon);
            }
        }
    }

    #[test]
    fn board_runs_under_the_toolbar_to_the_window_bottom() {
        for (w, h) in [(1280.0, 760.0), (1920.0, 1080.0)] {
            let mut m = Model::new(Metrics::BASE);
            m.resize(w, h);
            let v = m.video_rect();
            assert_eq!((v.x, v.y, v.w, v.h), (0.0, 0.0, w, h));
            assert!(m.toolbar_top() < v.bottom());
        }
    }

    fn open_palette(m: &mut Model) -> Palette {
        click_item(m, "pen");
        click_item(m, "pen");
        assert_eq!(m.popup, Some(Popup::Pen));
        m.layout().palette.expect("palette")
    }

    fn center(r: Rect) -> (f32, f32) {
        (r.x + r.w / 2.0, r.y + r.h / 2.0)
    }

    #[test]
    fn pen_palette_matches_color_popup() {
        let mut m = model();
        let p = open_palette(&mut m);
        // ColorPopup: 290 x 192 DIP, centred 16 px above the pen button.
        assert_eq!((p.rect.w, p.rect.h), (290.0, 192.0));
        let pen = center_of(&m, "pen");
        assert!((p.rect.x + p.rect.w / 2.0 - pen.0).abs() < 0.01);
        assert_eq!(p.rect.bottom(), m.toolbar_top() - m.metrics.bottom_margin);
        assert_eq!(p.widths.iter().map(|w| w.0).collect::<Vec<_>>(), [3, 6, 10]);
        assert_eq!(p.colors.len(), 12);
        assert_eq!(p.colors[0], (0xFFFF1000, p.colors[0].1));
        // The default pen is the first colour and the thinnest width.
        assert_eq!((m.pen_color, m.pen_width), (0xFFFF1000, 3));
        let rects = p
            .widths
            .iter()
            .map(|w| w.1)
            .chain(p.colors.iter().map(|c| c.1));
        for r in rects {
            assert!(r.x >= p.rect.x && r.right() <= p.rect.right());
            assert!(r.y >= p.title.bottom() && r.bottom() <= p.rect.bottom());
        }
    }

    #[test]
    fn palette_choices_keep_it_open_and_close_closes_it() {
        let mut m = model();
        let p = open_palette(&mut m);
        let (blue, cell) = p.colors[5];
        assert_eq!(click(&mut m, center(cell)), Some(Command::PenColor(blue)));
        let (thick, circle) = p.widths[2];
        assert_eq!(
            click(&mut m, center(circle)),
            Some(Command::PenWidth(thick))
        );
        assert_eq!((m.pen_color, m.pen_width, m.mode), (blue, 10, Mode::Pen));
        assert_eq!(m.popup, Some(Popup::Pen));
        // Between the cells is still the palette.
        let gap = (p.colors[0].1.right() + 1.0, p.colors[0].1.y + 5.0);
        assert_eq!(click(&mut m, gap), None);
        assert_eq!(m.popup, Some(Popup::Pen));
        assert_eq!(click(&mut m, center(p.close)), None);
        assert_eq!(m.popup, None);
        assert_eq!(m.mode, Mode::Pen);
    }

    #[test]
    fn palette_title_drags_it_and_a_reopen_places_it_again() {
        let mut m = model();
        let p = open_palette(&mut m);
        let (x, y) = (p.title.x + 40.0, p.title.y + 10.0);
        assert!(m.pointer_down(x, y));
        assert!(m.pointer_move(x - 100.0, y - 50.0));
        assert_eq!(m.pointer_up(x - 100.0, y - 50.0), None);
        let moved = m.layout().palette.unwrap().rect;
        assert_eq!((moved.x, moved.y), (p.rect.x - 100.0, p.rect.y - 50.0));
        // Hover after the drag no longer moves it.
        m.pointer_move(10.0, 10.0);
        assert_eq!(m.layout().palette.unwrap().rect, moved);
        // Dragged far away it stays inside the window.
        m.pointer_down(moved.x + 40.0, moved.y + 10.0);
        m.pointer_move(-5000.0, -5000.0);
        m.pointer_up(-5000.0, -5000.0);
        let clamped = m.layout().palette.unwrap().rect;
        assert_eq!((clamped.x, clamped.y), (0.0, 0.0));
        assert_eq!(m.popup, Some(Popup::Pen));
        click_item(&mut m, "pen");
        click_item(&mut m, "pen");
        assert_eq!(m.layout().palette.unwrap().rect, p.rect);
    }

    #[test]
    fn clear_swipe_fills_the_whole_eraser_box() {
        let mut m = model();
        click_item(&mut m, "eraser");
        click_item(&mut m, "eraser");
        let (rect, entries) = m.layout().popup.expect("eraser popup");
        let row = entries[0].3;
        let (x, y) = (row.x + 4.0, row.y + row.h / 2.0);
        m.pointer_down(x, y);
        m.pointer_move(x + rect.w * 0.4, y);
        let mut rec = Recorder::default();
        m.draw_top(&mut rec);
        let fill = format!(
            "fill_rr {:?} {:08x}",
            Rect::new(rect.x, rect.y, rect.w * m.clear_drag_progress, rect.h),
            theme::CLEAR_PROGRESS.0
        );
        let at = rec
            .ops
            .iter()
            .position(|o| *o == fill)
            .expect("progress fill");
        // Under the row's text.
        let text = rec.ops.iter().position(|o| o.starts_with("text 滑动清除"));
        assert!(text.is_some_and(|t| t > at), "{:?}", rec.ops);
    }

    #[test]
    fn opened_popups_fade_in() {
        let mut m = model();
        assert!(!m.popup_fade_active());
        click_item(&mut m, "menu");
        assert!(m.popup_fade_active());
        let mut rec = Recorder::default();
        m.draw_top(&mut rec);
        let push = rec.ops.iter().position(|o| o.starts_with("push_opacity"));
        let pop = rec.ops.iter().position(|o| o == "pop_opacity");
        assert!(
            push.is_some_and(|a| pop.is_some_and(|b| a < b)),
            "{:?}",
            rec.ops
        );
        // Half way through the fade the layer is half opaque.
        m.overlay_opened = Some(Instant::now() - POPUP_FADE / 2);
        assert!((m.popup_opacity() - 0.5).abs() < 0.1);
        // Done: drawn directly.
        m.overlay_opened = Some(Instant::now() - POPUP_FADE);
        assert!(!m.popup_fade_active());
        let mut rec = Recorder::default();
        m.draw_top(&mut rec);
        assert!(!rec.ops.iter().any(|o| o.contains("opacity")));
        // Closing does not fade; opening another popup fades again.
        click_item(&mut m, "menu");
        assert!(!m.menu_open);
        click_item(&mut m, "adjust");
        assert!(m.popup_fade_active());
        // Choices inside an open form do not restart it.
        m.overlay_opened = Some(Instant::now() - POPUP_FADE);
        let form = m.layout().form.unwrap();
        click(&mut m, (form.rect.x + 2.0, form.rect.y + 2.0));
        assert!(!m.popup_fade_active());
        // A long press that opens the 色板 fades it in too.
        let mut m = model();
        let pen = center_of(&m, "pen");
        m.pointer_down(pen.0, pen.1);
        m.pressed_at = Some(Instant::now() - LONG_PRESS);
        assert!(m.long_press_tick());
        assert!(m.popup_fade_active());
    }
}

#[cfg(test)]
#[path = "fuzz/ui.rs"]
mod fuzz;
