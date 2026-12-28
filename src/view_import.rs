//! 自绘导入窗口。沿用主线程的消息循环，让展台在选择文件期间继续接收直播帧。
use super::window_style::{self as style, Scroll, client_rect, repaint};
use super::{Frame, frame_of};
use crate::canvas::Rect;
use crate::storage::Store;
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::mem::size_of;
use std::ops::Range;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{EM_SCROLLCARET, EM_SETSEL, WM_MOUSELEAVE};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, Result, w};

#[path = "import_picker/loader.rs"]
mod loader;
#[path = "import_picker/paint.rs"]
mod paint;
#[path = "import_picker/places.rs"]
mod places;
use loader::{Entry, Filter, Kind, Listing, Loader, Location, Reply, Task};

pub(super) const MESSAGE: u32 = WM_APP + 14;
const CLASS: PCWSTR = w!("EasiCamImport");
// 按 4419 的 ImportExplorer 和 EasiCameraExplorer 以 96 DPI 为基准布局。
const HEADER: i32 = 48;
const RAIL: i32 = 215;
const FOOTER: i32 = 65;
const TOP: i32 = 97;
const CARD: i32 = 145;
const MIN_WIDTH: i32 = 780;
const MIN_HEIGHT: i32 = 420;
const DELETE_FILES: u32 = WM_APP + 15;
const HOLD_MS: u32 = 450;
const BACK_DEBOUNCE: Duration = Duration::from_millis(100);
const SCROLL_TIMER: usize = usize::MAX - 1;
const SCROLL_PAUSE_MS: u32 = 110;

thread_local! {
    static WINDOW: RefCell<Option<Window>> = const {RefCell::new(None)};
    static ACCEPTED: RefCell<Option<Vec<PathBuf>>> = const {RefCell::new(None)};
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Menu {
    Types,
    Sort,
}

impl Menu {
    fn options(self) -> &'static [&'static str] {
        match self {
            Self::Types if cfg!(target_vendor = "win7") => &["图片", "视频", "全部"],
            Self::Types => &["图片", "视频", "全部", "PDF"],
            Self::Sort => &["时间", "来源"],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hit {
    Place(usize),
    Menu(Menu),
    Option(usize),
    Back,
    Crumb(usize),
    Address,
    Item(usize),
    EmptyGrid,
    All,
    Delete,
    ConfirmDelete,
    CancelDelete,
    Accept,
    Close,
    Track,
    Blank,
    Dismiss,
}

struct Group {
    name: String,
    start: usize,
    top: i32,
}

struct Layout {
    groups: Vec<Group>,
    dpi: i32,
    width: i32,
    height: i32,
    cols: usize,
    pitch: i32,
    step: i32,
    view: Rect,
    address: Rect,
    controls: Vec<(Hit, Rect)>,
}

impl Layout {
    // 低分辨率投影仪配合高系统缩放时，底栏的按钮也要完整落在窗内。
    fn fit_dpi(width: i32, height: i32, dpi: i32) -> i32 {
        dpi.min(width * 96 / MIN_WIDTH)
            .min(height * 96 / MIN_HEIGHT)
            .max(48)
    }

    fn confirmation(&self) -> (Rect, Rect, Rect) {
        let s = self.dpi as f32 / 96.;
        let x = (self.width as f32 - 463. * s) / 2.;
        let y = (self.height as f32 - 289. * s) / 2.;
        let r = |a: f32, b: f32, w: f32, h: f32| Rect::new(x + a * s, y + b * s, w * s, h * s);
        (
            r(0., 0., 463., 289.),
            r(231., 229., 232., 60.),
            r(0., 229., 231., 60.),
        )
    }

    fn new(width: i32, height: i32, dpi: i32) -> Self {
        let dpi = Self::fit_dpi(width, height, dpi);
        let px = |v: i32| (v * dpi + 48) / 96;
        let r = |x: i32, y: i32, w: i32, h: i32| Rect::new(x as f32, y as f32, w as f32, h as f32);
        let footer = height - px(FOOTER);
        let y = footer + px(15);
        let x = px(RAIL + 1);
        let address = r(
            px(RAIL + 52),
            px(HEADER + 5),
            (width - px(RAIL + 68)).max(1),
            px(38),
        );
        let view = r(
            x,
            px(TOP),
            (width - x - px(12)).max(1),
            (footer - px(TOP)).max(1),
        );
        let pitch = px(107);
        let cols = (view.w as i32 / pitch).max(1) as usize;
        let controls = vec![
            (Hit::Close, r(width - px(54), px(1), px(48), px(46))),
            (Hit::Back, r(x, px(HEADER), px(40), px(48))),
            (Hit::Address, address),
            (Hit::All, r(px(233), y, px(62), px(36))),
            (Hit::Menu(Menu::Types), r(px(309), y, px(104), px(36))),
            (Hit::Menu(Menu::Sort), r(px(431), y, px(100), px(36))),
            (Hit::Delete, r(width - px(230), y, px(100), px(36))),
            (Hit::Accept, r(width - px(117), y, px(100), px(36))),
            (
                Hit::Track,
                r(width - px(12), px(TOP), px(12), view.h as i32),
            ),
        ];
        Self {
            groups: vec![],
            dpi,
            width,
            height,
            cols,
            pitch,
            step: px(CARD),
            view,
            address,
            controls,
        }
    }

    fn px(&self, v: i32) -> i32 {
        (v * self.dpi + 48) / 96
    }

    fn menu(&self, menu: Menu) -> Rect {
        let x = match menu {
            Menu::Types => 361,
            Menu::Sort => 483,
        };
        let h = self.px(menu.options().len() as i32 * 32);
        Rect::new(
            self.px(x) as f32,
            (self.height - self.px(47) - h) as f32,
            self.px(100) as f32,
            h as f32,
        )
    }

    fn rows_height(&self, len: usize) -> i32 {
        (len.div_ceil(self.cols).min(i32::MAX as usize) as i32).saturating_mul(self.step)
    }

    fn area(&self, len: usize, offset: i32) -> Scroll {
        let height = if let Some(g) = self.groups.last() {
            g.top + self.px(36) + self.rows_height(len - g.start)
        } else {
            self.rows_height(len)
        };
        Scroll::new(self.view.h as i32, height, offset, self.px(36))
    }

    fn visible(&self, len: usize, offset: i32) -> Range<usize> {
        // 每组独立换行。二分查找视口上下边缘，滚动时不遍历整本相册。
        let before = |y: i32, round_up: bool| {
            let n = self.groups.partition_point(|g| g.top <= y);
            let (start, dy) = if n == 0 {
                (0, y)
            } else {
                let g = &self.groups[n - 1];
                (g.start, (y - g.top - self.px(36)).max(0))
            };
            let end = self.groups.get(n).map_or(len, |g| g.start);
            let rows = if round_up {
                (dy as usize).div_ceil(self.step as usize)
            } else {
                dy as usize / self.step as usize
            };
            (start + rows * self.cols).min(end)
        };
        before(offset, false)..before(offset + self.view.h as i32, true)
    }

    fn item(&self, pos: usize, offset: i32) -> Rect {
        let n = self.groups.partition_point(|g| g.start <= pos);
        let (index, top) = if n == 0 {
            (pos, 0)
        } else {
            let g = &self.groups[n - 1];
            (pos - g.start, g.top + self.px(36))
        };
        let gap = self.px(2) as f32;
        Rect::new(
            self.view.x + (index % self.cols) as f32 * self.pitch as f32 + gap,
            self.view.y
                + (index / self.cols) as f32 * self.step as f32
                + (top - offset) as f32
                + gap,
            self.pitch as f32 - 2. * gap,
            self.step as f32 - 2. * gap,
        )
    }
}

#[derive(Default)]
struct Browser {
    location: Location,
    history: Vec<Location>,
    entries: Vec<Entry>,
    filter: Filter,
    by_source: bool,
    file_count: usize,
    // visible 和 selected 都指向排好序的 entries。focus、anchor 使用筛选后的序号。
    visible: Vec<usize>,
    selected: BTreeSet<usize>,
    // 当前相册内的勾选按真实路径保留。类型筛选暂时隐藏的勾选不参与导入。
    other_pages: BTreeSet<PathBuf>,
    filtered_out: BTreeSet<PathBuf>,
    batch_members: Vec<(PathBuf, jiff::Timestamp)>,
    batch_counts: HashMap<jiff::Timestamp, usize>,
    folder_counts: HashMap<PathBuf, usize>,
    focus: Option<usize>,
    anchor: Option<usize>,
}

impl Browser {
    fn filter(&mut self, filter: Filter) {
        let keep = self.take_paths();
        self.filter = filter;
        self.visible.clear();
        self.visible.extend(
            self.entries
                .iter()
                .enumerate()
                .filter_map(|(i, e)| filter.allows(e.kind).then_some(i)),
        );
        self.file_count = self
            .visible
            .iter()
            .filter(|&&i| !self.entries[i].kind.is_folder())
            .count();
        self.restore(keep);
        self.focus = None;
        self.anchor = None;
    }

    fn set(&mut self, folder: Listing) {
        self.location = folder.location;
        self.entries = folder.entries;
        self.batch_members = folder.batch_members;
        self.clear_selection();
        self.filter(if folder.target.is_some() {
            Filter::All
        } else {
            self.filter
        });
        if let Some(i) = folder.target {
            self.toggle(i, false);
        }
    }

    fn toggle(&mut self, pos: usize, range: bool) {
        let Some(&index) = self.visible.get(pos) else {
            return;
        };
        if self.entries[index].kind.is_folder() {
            return;
        }
        self.focus = Some(pos);
        if range && let Some(anchor) = self.anchor {
            for &id in &self.visible[anchor.min(pos)..=anchor.max(pos)] {
                if !self.entries[id].kind.is_folder() {
                    self.selected.insert(id);
                }
            }
        } else {
            self.anchor = Some(pos);
            if !self.selected.insert(index) {
                self.selected.remove(&index);
            }
        }
    }

    fn all(&mut self) {
        if self.selected.len() == self.file_count {
            self.selected.clear();
        } else {
            self.selected.extend(
                self.visible
                    .iter()
                    .copied()
                    .filter(|&i| !self.entries[i].kind.is_folder()),
            );
        }
        self.anchor = None;
    }

    fn current_paths(&self) -> Vec<PathBuf> {
        self.selected
            .iter()
            .map(|&id| self.entries[id].path.clone())
            .collect()
    }

    fn selection_count(&self) -> usize {
        self.selected.len() + self.other_pages.len()
    }

    fn paths(&self) -> Vec<PathBuf> {
        let mut paths = self.current_paths();
        paths.extend(self.other_pages.iter().cloned());
        paths
    }

    fn take_paths(&mut self) -> BTreeSet<PathBuf> {
        let mut paths = std::mem::take(&mut self.other_pages);
        paths.append(&mut self.filtered_out);
        paths.extend(self.current_paths());
        self.clear_selection();
        paths
    }

    fn clear_selection(&mut self) {
        self.selected.clear();
        self.other_pages.clear();
        self.filtered_out.clear();
        self.batch_counts.clear();
        self.folder_counts.clear();
    }

    fn restore(&mut self, mut paths: BTreeSet<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        for (id, entry) in self.entries.iter().enumerate() {
            if !entry.kind.is_folder()
                && let Some(path) = paths.take(&entry.path)
            {
                if self.filter.allows(entry.kind) {
                    self.selected.insert(id);
                } else {
                    self.filtered_out.insert(path);
                }
                if paths.is_empty() {
                    return;
                }
            }
        }
        // 日期下的组封面也指向图片，但不能当作普通文件直接勾选或删除。
        for (path, start) in &self.batch_members {
            if let Some(path) = paths.take(path) {
                if self.filter.allows(media_kind(&path)) {
                    *self.batch_counts.entry(*start).or_default() += 1;
                    self.other_pages.insert(path);
                } else {
                    self.filtered_out.insert(path);
                }
                if paths.is_empty() {
                    return;
                }
            }
        }
        for path in paths {
            if path.parent() == Some(self.location.path.as_path()) {
                // 当前目录刚刷新，已不存在的文件不能继续计入勾选。
                continue;
            }
            if !self.filter.allows(media_kind(&path)) {
                self.filtered_out.insert(path);
                continue;
            }
            if let Some(parent) = path.parent() {
                *self.folder_counts.entry(parent.to_owned()).or_default() += 1;
            }
            self.other_pages.insert(path);
        }
    }

    fn batch_selected(&self, start: jiff::Timestamp) -> usize {
        self.batch_counts.get(&start).copied().unwrap_or(0)
    }

    fn folder_selected(&self, path: &Path) -> usize {
        self.folder_counts.get(path).copied().unwrap_or(0)
    }
}

fn media_kind(path: &Path) -> Kind {
    if crate::storage::is_pdf_path(path) {
        Kind::Pdf
    } else if crate::storage::is_video_path(path) {
        Kind::Video
    } else {
        Kind::Image
    }
}

#[derive(Clone, Copy)]
enum Drag {
    Thumb(i32),
    Press {
        hit: Hit,
        double: bool,
        since: u32,
        x: i32,
        y: i32,
        offset: i32,
    },
    Pan {
        y: i32,
        offset: i32,
    },
}

struct Preview {
    index: usize,
    frame: Option<Frame>,
    loading: bool,
}

struct Window {
    hwnd: HWND,
    owner: HWND,
    address: HWND,
    font: HFONT,
    places: Vec<places::Place>,
    crumbs: Vec<places::Crumb>,
    place_offset: i32,
    menu: Option<Menu>,
    confirming: bool,
    pending_delete: Option<Vec<PathBuf>>,
    layout: Layout,
    browser: Browser,
    positions: HashMap<Location, i32>,
    restore_selection: BTreeSet<PathBuf>,
    loader: Loader,
    loading: bool,
    error: Option<String>,
    preview_range: Option<Range<usize>>,
    cache: HashMap<usize, Option<Frame>>,
    offset: i32,
    hover: Hit,
    drag: Option<Drag>,
    hold_timer: usize,
    preview: Option<Preview>,
    last_back: Option<Instant>,
    buffer: paint::Buffer,
    layers: paint::Layers,
    scrolling: bool,
    sizing: bool,
}

impl Window {
    fn layout(&mut self) {
        let r = client_rect(self.hwnd);
        if r.right <= 0 || r.bottom <= 0 {
            return;
        }
        let old_dpi = self.layout.dpi;
        let mut next = Layout::new(
            r.right,
            r.bottom,
            crate::win_compat::window_dpi(self.hwnd) as i32,
        );
        let refresh = self.font.is_invalid() || old_dpi != next.dpi;
        let regroup = refresh || self.layout.cols != next.cols;
        let width_changed = refresh || self.layout.width != next.width;
        if !regroup {
            next.groups = std::mem::take(&mut self.layout.groups);
        }
        self.layout = next;
        if regroup {
            self.regroup();
        }
        if width_changed {
            self.update_path();
        } else {
            self.place_offset = self.place_offset.min(self.place_limit());
        }
        let l = &self.layout;
        unsafe {
            if refresh {
                let font = CreateFontW(
                    -l.px(15),
                    0,
                    0,
                    0,
                    400,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    CLEARTYPE_QUALITY,
                    0,
                    w!("Microsoft YaHei UI"),
                );
                if !font.is_invalid() {
                    SendMessageW(
                        self.address,
                        WM_SETFONT,
                        Some(WPARAM(font.0 as usize)),
                        Some(LPARAM(1)),
                    );
                    if !self.font.is_invalid() {
                        let _ = DeleteObject(self.font.into());
                    }
                    self.font = font;
                }
            }
            if width_changed {
                let rect = l.address;
                let _ = MoveWindow(
                    self.address,
                    rect.x as i32 + l.px(10),
                    rect.y as i32 + l.px(8),
                    (rect.w as i32 - l.px(20)).max(1),
                    l.px(23),
                    false,
                );
                let _ = InvalidateRect(Some(self.address), None, true);
            }
        }
        self.scroll(self.offset);
    }

    fn update_path(&mut self) {
        self.crumbs = places::crumbs(&self.places, &self.browser.location, &self.layout);
        self.place_offset = self.place_offset.min(self.place_limit());
    }

    fn album(&self) -> bool {
        self.browser.location.path.starts_with(&self.places[0].path)
    }

    fn regroup(&mut self) {
        self.layout.groups.clear();
        if !self.browser.by_source || !self.album() {
            return;
        }
        let b = &self.browser;
        let mut start = 0;
        let mut top = 0;
        for ids in b
            .visible
            .chunk_by(|a, b_id| b.entries[*a].source() == b.entries[*b_id].source())
        {
            let name = b.entries[ids[0]].source().to_owned();
            self.layout.groups.push(Group { start, top, name });
            start += ids.len();
            top += self.layout.px(36) + self.layout.rows_height(ids.len());
        }
    }

    fn place_rect(&self, index: usize) -> Rect {
        let divider = if index >= 2 && !self.places[index].removable {
            15
        } else {
            0
        };
        let l = &self.layout;
        Rect::new(
            1.,
            (l.px(HEADER + index as i32 * 48 + divider) - self.place_offset) as f32,
            (l.px(RAIL) - 1) as f32,
            l.px(48) as f32,
        )
    }

    fn place_limit(&self) -> i32 {
        (self.layout.px(HEADER + 48 * self.places.len() as i32 + 16) - self.layout.height).max(0)
    }

    fn can_back(&self) -> bool {
        let path = &self.browser.location.path;
        path != &self.places[1].path && path.parent().is_some()
    }

    fn set_address(&self) {
        let text = if self.browser.location.path.as_os_str().is_empty() {
            HSTRING::from("此电脑")
        } else {
            HSTRING::from(self.browser.location.path.as_os_str())
        };
        unsafe {
            let _ = SetWindowTextW(self.address, &text);
            SendMessageW(
                self.address,
                EM_SETSEL,
                Some(WPARAM(text.len())),
                Some(LPARAM(text.len() as isize)),
            );
            SendMessageW(self.address, EM_SCROLLCARET, None, None);
        }
    }

    fn navigate(&mut self, location: impl Into<Location>, remember: bool) {
        let mut location = location.into();
        // 地址栏可以输入 ..\..\其他目录。先整理路径，再判断能否沿用相册勾选和来源视图。
        if !location.path.as_os_str().is_empty()
            && let Ok(path) = std::path::absolute(&location.path)
        {
            location.path = path;
        }
        if self.browser.location.batch.is_some()
            && location.batch.is_none()
            && self.browser.location.path == location.path
        {
            // 从一组照片返回日期时，面包屑、返回按钮和历史都回到时间文件夹。
            self.browser.by_source = false;
        }
        self.end_press();
        self.preview = None;
        if !self.loading && !self.browser.entries.is_empty() {
            if self.offset > 0 {
                self.positions
                    .insert(self.browser.location.clone(), self.offset);
            } else {
                self.positions.remove(&self.browser.location);
            }
        }
        let mut anchors = Vec::new();
        if self.browser.location == location && location.batch.is_some() {
            let b = &self.browser;
            if let Some(focus) = b.focus {
                anchors.push(b.entries[b.visible[focus]].path.clone());
            }
            anchors.extend(b.current_paths());
            anchors.extend(b.entries.iter().map(|e| e.path.clone()));
        }
        let same_album = self.album() && location.path.starts_with(&self.places[0].path);
        if self.browser.location != location && !same_album {
            self.restore_selection.clear();
        } else if !self.loading && self.error.is_none() {
            self.restore_selection = self.browser.take_paths();
        }
        if remember && self.browser.location != location {
            self.browser.history.push(self.browser.location.clone());
        }
        self.browser.set(Listing {
            location,
            entries: vec![],
            target: None,
            batch_members: vec![],
        });
        self.cache.clear();
        self.layout.groups.clear();
        self.preview_range = None;
        self.offset = 0;
        self.hover = Hit::Blank;
        self.menu = None;
        self.update_path();
        self.error = None;
        self.set_address();
        self.loading = self.loader.request(Task::Read {
            location: self.browser.location.clone(),
            by_source: self.browser.by_source && self.album(),
            anchors,
        });
        if !self.loading {
            self.error = Some("无法启动文件读取任务".into());
        }
        repaint(self.hwnd);
    }

    fn go(&mut self) {
        let text = unsafe {
            let mut s = vec![0; GetWindowTextLengthW(self.address).max(0) as usize + 1];
            let len = GetWindowTextW(self.address, &mut s).max(0) as usize;
            String::from_utf16_lossy(&s[..len])
        };
        let value = text.trim().trim_matches('"');
        let path = if value.is_empty() || value == "此电脑" {
            PathBuf::new()
        } else {
            self.browser.location.path.join(value)
        };
        self.navigate(path, true);
        unsafe {
            let _ = SetFocus(Some(self.hwnd));
        }
    }

    fn results(&mut self) {
        let mut dirty = false;
        while let Some(reply) = self.loader.take() {
            match reply {
                Reply::Drives(drives) => {
                    dirty = true;
                    self.layers.drives_changed();
                    self.places.truncate(2);
                    self.places.extend(drives);
                    self.update_path();
                }
                Reply::Folder(result) => {
                    dirty = true;
                    self.loading = false;
                    match result {
                        Ok(listing) => {
                            if self.browser.location.batch.is_some()
                                && listing.location.batch.is_none()
                                && !listing.batch_members.is_empty()
                            {
                                self.browser.by_source = false;
                            }
                            if listing.target.is_some() {
                                self.restore_selection.clear();
                            }
                            self.browser.set(listing);
                            self.set_address();
                            self.update_path();
                            self.browser
                                .restore(std::mem::take(&mut self.restore_selection));
                            self.regroup();
                            if self.browser.focus.is_some() {
                                self.reveal();
                            } else {
                                self.scroll(
                                    self.positions
                                        .get(&self.browser.location)
                                        .copied()
                                        .unwrap_or(0),
                                );
                            }
                        }
                        Err(err) => self.error = Some(format!("无法打开该位置，{err}")),
                    }
                }
                Reply::Preview(i, pixels) => {
                    let Ok(pos) = self.browser.visible.binary_search(&i) else {
                        continue;
                    };
                    let Some(range) = &self.preview_range else {
                        continue;
                    };
                    if pos < range.start.saturating_sub(self.layout.cols)
                        || pos >= range.end + self.layout.cols
                    {
                        continue;
                    }
                    if range.contains(&pos) {
                        if let Some(preview) = &self.preview {
                            dirty |= preview.index == i && preview.frame.is_none();
                        } else {
                            self.invalidate_hit(Hit::Item(pos));
                        }
                    }
                    self.cache.insert(i, pixels.map(frame_of));
                }
                Reply::Enlarged(pixels) => {
                    if let Some(preview) = &mut self.preview {
                        preview.frame = pixels.map(frame_of);
                        preview.loading = false;
                        dirty = true;
                    }
                }
            }
        }
        if dirty {
            repaint(self.hwnd);
        }
    }

    fn invalidate_rect(&self, r: Rect) {
        let bounds = RECT {
            left: r.x.floor() as i32,
            top: r.y.floor() as i32,
            right: r.right().ceil() as i32,
            bottom: r.bottom().ceil() as i32,
        };
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), Some(&bounds), false);
        }
    }

    fn invalidate_hit(&self, hit: Hit) {
        let l = &self.layout;
        let r = match hit {
            Hit::Blank | Hit::EmptyGrid | Hit::Dismiss => return,
            Hit::Item(i) if i < self.browser.visible.len() => l.item(i, self.offset),
            Hit::Place(i) if i < self.places.len() => self.place_rect(i),
            Hit::Crumb(i) if i < self.crumbs.len() => self.crumbs[i].rect,
            Hit::Option(_) if self.menu.is_some() => l.menu(self.menu.unwrap()),
            Hit::ConfirmDelete | Hit::CancelDelete => l.confirmation().0,
            _ => {
                let Some((_, r)) = l.controls.iter().find(|(h, _)| *h == hit) else {
                    return;
                };
                *r
            }
        };
        self.invalidate_rect(r.inflate(l.px(3) as f32));
    }

    fn change_hover(&mut self, hit: Hit) {
        if hit != self.hover {
            self.invalidate_hit(self.hover);
            self.hover = hit;
            self.invalidate_hit(hit);
        }
    }

    fn invalidate_grid(&self) {
        let l = &self.layout;
        self.invalidate_rect(Rect::new(
            l.view.x,
            l.view.y,
            l.width as f32 - l.view.x,
            l.view.h,
        ));
    }

    fn area(&self) -> Scroll {
        self.layout.area(self.browser.visible.len(), self.offset)
    }

    fn scroll(&mut self, to: i32) {
        self.offset = self.layout.area(self.browser.visible.len(), to).offset;
        self.previews();
        repaint(self.hwnd);
    }

    fn scroll_input(&mut self, to: i32) {
        let next = to.clamp(0, self.area().limit());
        if next == self.offset {
            return;
        }
        self.scrolling =
            unsafe { SetTimer(Some(self.hwnd), SCROLL_TIMER, SCROLL_PAUSE_MS, None) != 0 };
        self.offset = next;
        self.previews();
        self.invalidate_grid();
    }

    fn previews(&mut self) {
        if self.sizing || self.loading || self.error.is_some() || self.preview.is_some() {
            return;
        }
        let b = &self.browser;
        let range = self.layout.visible(b.visible.len(), self.offset);
        if self.preview_range.as_ref() == Some(&range) {
            return;
        }
        self.preview_range = Some(range.clone());
        // 视口上下各保留一行，已失败的缩略图也缓存，避免反复读取损坏文件。
        let start = range.start.saturating_sub(self.layout.cols);
        let end = (range.end + self.layout.cols).min(b.visible.len());
        let ids = &b.visible[start..end];
        self.cache.retain(|id, _| ids.binary_search(id).is_ok());
        let items = range
            .clone()
            .chain(range.end..end)
            .chain(start..range.start)
            .filter_map(|pos| {
                let i = b.visible[pos];
                let entry = &b.entries[i];
                (!self.cache.contains_key(&i)).then(|| {
                    let (path, kind) = entry.preview(b.filter);
                    (i, path, kind)
                })
            })
            .collect();
        self.loader.request(Task::Previews(items));
    }

    fn reveal(&mut self) {
        let Some(focus) = self.browser.focus else {
            self.scroll(0);
            return;
        };
        let r = self.layout.item(focus, self.offset);
        let view = self.layout.view;
        let dy = (r.y - view.y).min(0.) + (r.bottom() - view.bottom()).max(0.);
        self.scroll(self.offset + dy as i32);
    }

    fn hit(&self, x: i32, y: i32) -> Hit {
        let l = &self.layout;
        let (x, y) = (x as f32, y as f32);
        if self.confirming {
            let (panel, cancel, confirm) = l.confirmation();
            let cross = Rect::new(
                panel.right() - l.px(54) as f32,
                panel.y,
                l.px(48) as f32,
                l.px(48) as f32,
            );
            return if cancel.contains(x, y) || cross.contains(x, y) {
                Hit::CancelDelete
            } else if confirm.contains(x, y) {
                Hit::ConfirmDelete
            } else {
                Hit::Blank
            };
        }
        if let Some(menu) = self.menu {
            let r = l.menu(menu);
            if r.contains(x, y) {
                return Hit::Option(((y - r.y) * menu.options().len() as f32 / r.h) as usize);
            }
            return Hit::Dismiss;
        }
        if x < l.px(RAIL) as f32 && y >= l.px(HEADER) as f32 {
            for i in 0..self.places.len() {
                if self.place_rect(i).contains(x, y) {
                    return Hit::Place(i);
                }
            }
        }
        for (i, c) in self.crumbs.iter().enumerate() {
            if c.rect.contains(x, y) {
                return Hit::Crumb(i);
            }
        }
        if l.view.contains(x, y) {
            if let Some(pos) = l
                .visible(self.browser.visible.len(), self.offset)
                .find(|&pos| l.item(pos, self.offset).contains(x, y))
            {
                return Hit::Item(pos);
            }
            return Hit::EmptyGrid;
        }
        l.controls
            .iter()
            .find(|(h, r)| r.contains(x, y) && (*h != Hit::Menu(Menu::Sort) || self.album()))
            .map_or(Hit::Blank, |(h, _)| *h)
    }

    fn accept_back(&mut self, now: Instant) -> bool {
        if self
            .last_back
            .is_some_and(|previous| now.saturating_duration_since(previous) < BACK_DEBOUNCE)
        {
            return false;
        }
        self.last_back = Some(now);
        true
    }

    fn activate(&mut self, hit: Hit, shift: bool) {
        match hit {
            Hit::Place(i) => {
                if let Some(place) = self.places.get(i) {
                    self.navigate(place.path.clone(), true);
                }
            }
            Hit::Crumb(i) => {
                if let Some(c) = self.crumbs.get(i) {
                    if c.path != self.browser.location.path || i + 1 < self.crumbs.len() {
                        self.navigate(c.path.clone(), true);
                    } else {
                        self.focus_address();
                    }
                }
            }
            Hit::Menu(Menu::Sort) if !self.album() => {}
            Hit::Menu(m) => self.menu = Some(m),
            Hit::Dismiss => self.menu = None,
            Hit::Option(i) => {
                match self.menu.take() {
                    Some(Menu::Types) => {
                        if let Some(&(filter, _)) = Filter::CHOICES.get(i) {
                            if self.browser.filter != filter {
                                self.cache.retain(|&id, _| {
                                    let entry = &self.browser.entries[id];
                                    entry.video_cover.is_none() && entry.pdf_cover.is_none()
                                });
                            }
                            self.browser.filter(filter);
                        }
                    }
                    Some(Menu::Sort) => {
                        if self.browser.by_source != (i == 1) {
                            self.browser.by_source = i == 1;
                            self.navigate(self.browser.location.clone(), false);
                        }
                        repaint(self.hwnd);
                        return;
                    }
                    None => return,
                }
                self.regroup();
                self.preview_range = None;
                self.scroll(0);
            }
            Hit::Back if self.can_back() && self.accept_back(Instant::now()) => {
                if self.browser.location.batch.is_some() {
                    self.navigate(self.browser.location.path.clone(), true);
                } else if let Some(parent) = self.browser.location.path.parent() {
                    self.navigate(parent.to_owned(), true);
                }
            }
            Hit::Address => self.focus_address(),
            Hit::Delete if !self.browser.selected.is_empty() => self.confirming = true,
            Hit::CancelDelete => {
                self.confirming = false;
                self.pending_delete = None;
            }
            Hit::ConfirmDelete if self.confirming && self.pending_delete.is_none() => unsafe {
                self.pending_delete = Some(self.browser.current_paths());
                let _ = PostMessageW(Some(self.hwnd), DELETE_FILES, WPARAM(0), LPARAM(0));
            },
            Hit::EmptyGrid => {
                self.browser.selected.clear();
                self.browser.focus = None;
                self.browser.anchor = None;
            }
            Hit::Item(pos) => {
                let old = self.browser.focus;
                if let Some(&id) = self.browser.visible.get(pos) {
                    let entry = &self.browser.entries[id];
                    if entry.kind.is_folder() {
                        self.browser.focus = Some(pos);
                        self.browser.anchor = None;
                    } else {
                        self.browser.toggle(pos, shift);
                    }
                    if !shift {
                        if let Some(previous) = old {
                            self.invalidate_hit(Hit::Item(previous));
                        }
                        self.invalidate_hit(hit);
                        let l = &self.layout;
                        self.invalidate_rect(Rect::new(
                            l.view.x,
                            l.view.bottom(),
                            l.width as f32 - l.view.x,
                            l.height as f32 - l.view.bottom(),
                        ));
                        return;
                    }
                }
            }
            Hit::All => self.browser.all(),
            Hit::Close => unsafe {
                let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            },
            Hit::Accept if self.browser.selection_count() != 0 => {
                ACCEPTED.with(|slot| *slot.borrow_mut() = Some(self.browser.paths()));
                unsafe {
                    let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                    let _ = PostMessageW(Some(self.owner), MESSAGE, WPARAM(0), LPARAM(0));
                }
            }
            _ => {}
        }
        repaint(self.hwnd);
    }

    fn open_item(&mut self, pos: usize) {
        let Some(&id) = self.browser.visible.get(pos) else {
            return;
        };
        let entry = &self.browser.entries[id];
        if matches!(entry.kind, Kind::Batch { .. }) {
            self.navigate(
                Location {
                    path: self.browser.location.path.clone(),
                    batch: Some(entry.time),
                },
                true,
            );
        } else if entry.kind == Kind::Folder {
            self.navigate(entry.path.clone(), true);
        } else {
            self.browser.clear_selection();
            self.browser.selected.insert(id);
            self.activate(Hit::Accept, false);
        }
    }
}

impl Window {
    fn end_press(&mut self) -> Option<Drag> {
        let drag = self.drag.take();
        if matches!(
            drag,
            Some(Drag::Press {
                hit: Hit::Item(_),
                ..
            })
        ) && self.hold_timer != 0
        {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), self.hold_timer);
            }
        }
        drag
    }

    fn cancel_press(&mut self) -> Option<Drag> {
        let drag = self.end_press();
        if self.preview.take().is_some() {
            self.loader.cancel_enlarge();
            self.previews();
            repaint(self.hwnd);
        } else if matches!(drag, Some(Drag::Pan { .. } | Drag::Thumb(_))) {
            self.invalidate_grid();
        }
        drag
    }

    fn long_press(&mut self, timer: usize) {
        if timer == 0 || timer != self.hold_timer {
            return;
        }
        let Some(Drag::Press {
            hit: Hit::Item(pos),
            ..
        }) = self.drag
        else {
            return;
        };
        let Some(&index) = self.browser.visible.get(pos) else {
            return;
        };
        if !self.browser.entries[index].kind.can_enlarge() {
            return;
        }
        self.end_press();
        // 先显示已有缩略图，后台按窗口大小重新解码，避免在界面线程读取原图。
        let loading = self.loader.request(Task::Enlarge {
            path: self.browser.entries[index].path.clone(),
            width: self.layout.width.clamp(1, 2560) as u32,
            height: self.layout.height.clamp(1, 2560) as u32,
        });
        self.preview = Some(Preview {
            index,
            frame: None,
            loading,
        });
        repaint(self.hwnd);
    }

    fn press(&mut self, x: i32, y: i32, double: bool) {
        self.cancel_press();
        let hit = self.hit(x, y);
        if double
            && hit != Hit::Back
            && !matches!(hit, Hit::Item(pos) if self.browser.focus == Some(pos))
        {
            return;
        }
        self.change_hover(hit);
        if hit == Hit::Track {
            self.invalidate_hit(hit);
            let area = self.area();
            let (top, size) = area.thumb();
            let y = y - self.layout.view.y as i32;
            if (top..top + size).contains(&y) {
                self.drag = Some(Drag::Thumb(y - top));
            } else {
                self.scroll_input(self.offset + if y < top { -area.view } else { area.view });
            }
        } else {
            if let Hit::Item(pos) = hit
                && self.browser.entries[self.browser.visible[pos]]
                    .kind
                    .can_enlarge()
            {
                // 每次使用不同的 ID，队列中残留的 WM_TIMER 不会提前触发下一次长按。
                self.hold_timer = (self.hold_timer + 1) % SCROLL_TIMER;
                self.hold_timer = self.hold_timer.max(1);
                unsafe {
                    SetTimer(Some(self.hwnd), self.hold_timer, HOLD_MS, None);
                }
            }
            self.drag = Some(Drag::Press {
                hit,
                double,
                since: unsafe { GetMessageTime() as u32 },
                x,
                y,
                offset: self.offset,
            });
        }
    }

    fn pointer(&mut self, x: i32, y: i32) {
        if self.preview.is_some() {
            return;
        }
        let hit = self.hit(x, y);
        self.change_hover(hit);
        match self.drag {
            Some(Drag::Thumb(grab)) => {
                self.scroll_input(self.area().offset_at(y - self.layout.view.y as i32 - grab));
            }
            Some(Drag::Press {
                hit: Hit::Item(_) | Hit::EmptyGrid,
                y: start,
                offset,
                ..
            }) if y.abs_diff(start) > self.layout.px(6) as u32 => {
                self.end_press();
                self.drag = Some(Drag::Pan { y: start, offset });
                self.scroll_input(offset + start - y);
            }
            Some(Drag::Press {
                hit: Hit::Item(pos),
                x: start,
                y: top,
                offset,
                ..
            }) if hit != Hit::Item(pos) || x.abs_diff(start) > self.layout.px(8) as u32 => {
                self.end_press();
                self.drag = Some(Drag::Pan { y: top, offset });
            }
            Some(Drag::Pan { y: start, offset }) => self.scroll_input(offset + start - y),
            _ => {}
        }
    }

    fn release(&mut self, x: i32, y: i32) {
        let released = unsafe { GetMessageTime() as u32 };
        self.release_at(x, y, released);
    }

    fn release_at(&mut self, x: i32, y: i32, released: u32) {
        if let Some(Drag::Press {
            hit, double, since, ..
        }) = self.cancel_press()
            && self.hit(x, y) == hit
        {
            // WM_TIMER 的优先级低，松手消息可能先到。按事件本身的时间防止长按被当成双击导入。
            if let Hit::Item(pos) = hit
                && self.browser.entries[self.browser.visible[pos]]
                    .kind
                    .can_enlarge()
                && released.wrapping_sub(since) >= HOLD_MS
            {
                return;
            }
            // 第二次按下也可能是长按，等松手再决定是否双击导入。
            if double && let Hit::Item(pos) = hit {
                self.open_item(pos);
            } else {
                self.activate(hit, pressed(VK_SHIFT));
            }
        }
    }

    fn key(&mut self, key: VIRTUAL_KEY, edit: bool) -> bool {
        if self.preview.is_some() {
            if key == VK_ESCAPE {
                self.cancel_press();
            }
            return true;
        }
        self.end_press();
        if self.confirming {
            if key == VK_ESCAPE || key == VK_RETURN {
                self.activate(Hit::CancelDelete, false);
            }
            return true;
        }
        if let Some(m) = self.menu {
            let n = m.options().len();
            let current = match self.hover {
                Hit::Option(i) => i,
                _ => paint::active_option(self, m),
            };
            match key {
                VK_UP => self.hover = Hit::Option((current + n - 1) % n),
                VK_DOWN => self.hover = Hit::Option((current + 1) % n),
                VK_RETURN | VK_SPACE => self.activate(Hit::Option(current), false),
                VK_ESCAPE | VK_TAB => self.activate(Hit::Dismiss, false),
                _ => return true,
            }
            repaint(self.hwnd);
            return true;
        }
        let ctrl = pressed(VK_CONTROL);
        let shift = pressed(VK_SHIFT);
        match key {
            VK_ESCAPE if edit => {
                self.set_address();
                unsafe {
                    let _ = SetFocus(Some(self.hwnd));
                }
            }
            VK_ESCAPE => self.activate(Hit::Close, false),
            VK_RETURN if edit => self.go(),
            VK_TAB if edit => unsafe {
                let _ = SetFocus(Some(self.hwnd));
            },
            VK_TAB | VK_F4 => self.focus_address(),
            VK_L if ctrl => self.focus_address(),
            _ if edit => return false,
            VK_BACK => self.activate(Hit::Back, false),
            VK_DELETE => self.activate(Hit::Delete, false),
            VK_F5 => {
                self.loader.refresh_drives();
                self.navigate(self.browser.location.clone(), false);
            }
            VK_A if ctrl && shift => {
                self.restore_selection.clear();
                self.browser.clear_selection();
                self.browser.anchor = None;
                self.browser.focus = None;
                repaint(self.hwnd);
            }
            VK_A if ctrl => {
                self.browser.selected.clear();
                self.activate(Hit::All, false);
            }
            VK_RETURN => {
                if let Some(pos) = self.browser.focus
                    && self.browser.entries[self.browser.visible[pos]]
                        .kind
                        .is_folder()
                {
                    self.open_item(pos);
                } else if self.browser.selection_count() != 0 {
                    self.activate(Hit::Accept, false);
                } else if let Some(pos) = self.browser.focus {
                    self.open_item(pos);
                }
            }
            VK_SPACE => {
                if let Some(pos) = self.browser.focus {
                    self.activate(Hit::Item(pos), shift);
                }
            }
            VK_PRIOR | VK_NEXT => {
                let step = self.area().view;
                self.scroll_input(self.offset + if key == VK_NEXT { step } else { -step });
            }
            VK_HOME | VK_END | VK_LEFT | VK_RIGHT | VK_UP | VK_DOWN => {
                let len = self.browser.visible.len();
                if len == 0 {
                    return true;
                }
                let pos = match (key, self.browser.focus) {
                    (VK_END, _) => len - 1,
                    (VK_HOME, _) | (_, None) => 0,
                    (VK_LEFT, Some(i)) => i.saturating_sub(1),
                    (VK_RIGHT, Some(i)) => i + 1,
                    (VK_UP, Some(i)) => i.saturating_sub(self.layout.cols),
                    (_, Some(i)) => i + self.layout.cols,
                }
                .min(len - 1);
                self.browser.focus = Some(pos);
                if shift {
                    self.browser.toggle(pos, true);
                }
                self.reveal();
            }
            _ => return false,
        }
        true
    }

    fn focus_address(&self) {
        self.set_address();
        unsafe {
            let _ = ShowWindow(self.address, SW_SHOW);
            let _ = SetFocus(Some(self.address));
            SendMessageW(self.address, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        if !self.font.is_invalid() {
            unsafe {
                let _ = DeleteObject(self.font.into());
            }
        }
    }
}

fn pressed(key: VIRTUAL_KEY) -> bool {
    unsafe { GetKeyState(i32::from(key.0)) < 0 }
}

// Shell 文件操作可能进入嵌套消息循环，调用前先释放窗口状态的借用。
fn confirm_delete(hwnd: HWND) {
    use windows::Win32::UI::Shell::{
        FO_DELETE, FOF_ALLOWUNDO, FOF_NO_CONNECTED_ELEMENTS, FOF_WANTNUKEWARNING, SHFILEOPSTRUCTW,
        SHFileOperationW,
    };
    let Some(files) = with_window(|w| {
        if w.hwnd != hwnd || !w.confirming {
            return None;
        }
        w.confirming = false;
        w.pending_delete.take()
    })
    .flatten() else {
        return;
    };
    if files.is_empty() {
        return;
    }
    let mut names = Vec::new();
    for file in &files {
        if !file.is_absolute() || !file.is_file() {
            unsafe {
                MessageBoxW(
                    Some(hwnd),
                    w!("选中的文件已变更，请刷新后重试。"),
                    w!("删除文件"),
                    MB_ICONWARNING,
                );
            }
            return;
        }
        names.extend(file.as_os_str().encode_wide());
        names.push(0);
    }
    names.push(0);
    let mut op = SHFILEOPSTRUCTW {
        hwnd,
        wFunc: FO_DELETE,
        pFrom: PCWSTR(names.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NO_CONNECTED_ELEMENTS | FOF_WANTNUKEWARNING).0 as u16,
        ..Default::default()
    };
    let code = unsafe { SHFileOperationW(&mut op) };
    if code != 0 && !op.fAnyOperationsAborted.as_bool() {
        crate::diagnostic!("删除选中的导入文件失败，Shell 错误 {code}");
        unsafe {
            MessageBoxW(
                Some(hwnd),
                w!("部分文件无法删除。"),
                w!("删除文件"),
                MB_ICONWARNING,
            );
        }
    }
    let removed = Store::confirmed_removals(files);
    if !removed.is_empty() {
        with_window(|w| {
            if w.hwnd == hwnd {
                w.browser
                    .selected
                    .retain(|&i| !removed.contains(&w.browser.entries[i].path));
            }
        });
        super::with_ui(|ui| ui.forget_missing_photos(&removed));
    }
    with_window(|w| {
        if w.hwnd == hwnd {
            w.navigate(w.browser.location.clone(), false);
        }
    });
}

fn with_window<T>(f: impl FnOnce(&mut Window) -> T) -> Option<T> {
    WINDOW.with(|slot| slot.try_borrow_mut().ok()?.as_mut().map(f))
}

pub(super) fn handle() -> Option<HWND> {
    with_window(|w| w.hwnd)
}

pub(super) fn take_selection() -> Option<Vec<PathBuf>> {
    ACCEPTED.with(|slot| slot.borrow_mut().take())
}

pub(super) fn close() {
    take_selection();
    if let Some(hwnd) = handle() {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}

pub(super) fn translate(msg: &MSG) -> bool {
    if msg.message != WM_KEYDOWN && msg.message != WM_SYSKEYDOWN {
        return false;
    }
    with_window(|w| {
        if msg.hwnd != w.hwnd && msg.hwnd != w.address {
            return false;
        }
        let key = VIRTUAL_KEY(msg.wParam.0 as u16);
        if msg.message == WM_SYSKEYDOWN {
            if key == VK_LEFT && !w.confirming && w.menu.is_none() {
                if !w.browser.history.is_empty()
                    && w.accept_back(Instant::now())
                    && let Some(path) = w.browser.history.pop()
                {
                    w.navigate(path, false);
                }
                return true;
            }
            return false;
        }
        w.key(key, msg.hwnd == w.address)
    })
    .unwrap_or(false)
}

pub(super) fn show(owner: HWND, album: PathBuf, store: Store) -> Result<()> {
    let hwnd = if let Some(hwnd) = handle() {
        hwnd
    } else {
        let hwnd = create(owner, album, store)?;
        with_window(|w| w.navigate(w.places[1].path.clone(), false));
        unsafe {
            let _ = EnableWindow(owner, false);
        }
        hwnd
    };
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
    }
    Ok(())
}

fn create(owner: HWND, album: PathBuf, store: Store) -> Result<HWND> {
    let instance: HINSTANCE = unsafe { GetModuleHandleW(None)? }.into();
    let dpi = crate::win_compat::window_dpi(owner) as i32;
    let mut r = RECT::default();
    unsafe {
        GetWindowRect(owner, &mut r)?;
        let class = WNDCLASSW {
            hInstance: instance,
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hIcon: super::app_icon(instance, SM_CXICON),
            lpfnWndProc: Some(wndproc),
            style: CS_DBLCLKS | CS_DROPSHADOW,
            ..Default::default()
        };
        RegisterClassW(&class);
        let dpi = Layout::fit_dpi(r.right - r.left, r.bottom - r.top, dpi);
        let width = (905 * dpi / 96).min(r.right - r.left);
        let height = (589 * dpi / 96).min(r.bottom - r.top);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            w!("选择文件导入"),
            WS_POPUP | WS_SYSMENU | WS_THICKFRAME | WS_CLIPCHILDREN,
            r.left + (r.right - r.left - width) / 2,
            r.top + (r.bottom - r.top - height) / 2,
            width,
            height,
            Some(owner),
            None,
            Some(instance),
            None,
        )?;
        use windows::Win32::Graphics::Dwm::*;
        let corner = DWMWCP_ROUNDSMALL;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const corner).cast(),
            size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
        let init = || -> Result<Window> {
            let address = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("EDIT"),
                w!(""),
                WS_CHILD | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                0,
                0,
                1,
                1,
                Some(hwnd),
                None,
                Some(instance),
                None,
            )?;
            let loader = Loader::new(hwnd, album.clone(), store)
                .map_err(|_| windows::core::Error::from_thread())?;
            loader.refresh_drives();
            Ok(Window {
                hwnd,
                owner,
                address,
                loader,
                places: places::roots(album),
                crumbs: vec![],
                place_offset: 0,
                menu: None,
                confirming: false,
                pending_delete: None,
                font: HFONT::default(),
                layout: Layout::new(width, height, dpi),
                browser: Browser::default(),
                positions: HashMap::new(),
                restore_selection: BTreeSet::new(),
                loading: false,
                error: None,
                preview_range: None,
                cache: HashMap::new(),
                offset: 0,
                hover: Hit::Blank,
                drag: None,
                hold_timer: 0,
                preview: None,
                last_back: None,
                buffer: paint::Buffer::default(),
                layers: paint::Layers::default(),
                scrolling: false,
                sizing: false,
            })
        };
        let mut window = match init() {
            Ok(w) => w,
            Err(e) => {
                let _ = DestroyWindow(hwnd);
                return Err(e);
            }
        };
        window.layout();
        WINDOW.with(|s| *s.borrow_mut() = Some(window));
        Ok(hwnd)
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_NCCALCSIZE => return LRESULT(if wp.0 != 0 { WVR_REDRAW as isize } else { 0 }),
            WM_NCHITTEST => {
                let dpi = with_window(|w| w.layout.dpi).unwrap_or(96);
                return style::hit_test(hwnd, lp, HEADER, 54, dpi);
            }
            WM_GETMINMAXINFO if lp.0 != 0 => {
                let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                let mut bounds = MONITORINFO {
                    cbSize: size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                let mut dpi = crate::win_compat::window_dpi(hwnd) as i32;
                if GetMonitorInfoW(monitor, &mut bounds).as_bool() {
                    let r = bounds.rcMonitor;
                    dpi = Layout::fit_dpi(r.right - r.left, r.bottom - r.top, dpi);
                }
                let info = &mut *(lp.0 as *mut MINMAXINFO);
                info.ptMinTrackSize.x = (MIN_WIDTH * dpi + 95) / 96;
                info.ptMinTrackSize.y = (MIN_HEIGHT * dpi + 95) / 96;
            }
            WM_ERASEBKGND => return LRESULT(1),
            WM_PAINT => style::paint(hwnd, |dc| {
                with_window(|w| paint::buffered(w, dc));
            }),
            WM_PRINTCLIENT if wp.0 != 0 => {
                with_window(|w| paint::buffered(w, HDC(wp.0 as *mut _)));
            }
            WM_CTLCOLOREDIT => {
                let dc = HDC(wp.0 as *mut _);
                SetTextColor(dc, style::rgb(style::INK));
                SetBkColor(dc, style::rgb(style::WHITE));
                return LRESULT(GetStockObject(WHITE_BRUSH).0 as isize);
            }
            WM_COMMAND => {
                let child = HWND(lp.0 as *mut _);
                if (wp.0 >> 16) as u32 == EN_KILLFOCUS && lp.0 != 0 && GetParent(child) == Ok(hwnd)
                {
                    let _ = ShowWindow(child, SW_HIDE);
                }
                repaint(hwnd);
            }
            WM_ENTERSIZEMOVE => {
                with_window(|w| w.sizing = true);
            }
            WM_SIZE => {
                with_window(Window::layout);
                // 同步提交新尺寸，避免系统先显示截断的旧底栏。WM_PAINT 会再次借用窗口。
                let _ = UpdateWindow(hwnd);
            }
            WM_EXITSIZEMOVE => {
                with_window(|w| {
                    w.sizing = false;
                    w.previews();
                    repaint(hwnd);
                });
            }
            WM_DPICHANGED if lp.0 != 0 => {
                let r = &*(lp.0 as *const RECT);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                with_window(Window::layout);
            }
            WM_DEVICECHANGE => {
                with_window(|w| w.loader.refresh_drives());
            }
            DELETE_FILES => confirm_delete(hwnd),
            loader::READY => {
                with_window(Window::results);
            }
            WM_TIMER if wp.0 == SCROLL_TIMER => {
                let _ = KillTimer(Some(hwnd), SCROLL_TIMER);
                with_window(|w| {
                    w.scrolling = false;
                    w.invalidate_grid();
                });
            }
            WM_TIMER => {
                with_window(|w| w.long_press(wp.0));
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                let _ = SetFocus(Some(hwnd));
                let (x, y) = style::point(lp);
                SetCapture(hwnd);
                with_window(|w| w.press(x, y, msg == WM_LBUTTONDBLCLK));
            }
            WM_LBUTTONUP => {
                let (x, y) = style::point(lp);
                with_window(|w| w.release(x, y));
                if GetCapture() == hwnd {
                    let _ = ReleaseCapture();
                }
            }
            WM_CAPTURECHANGED | WM_CANCELMODE | WM_KILLFOCUS => {
                with_window(Window::cancel_press);
                return DefWindowProcW(hwnd, msg, wp, lp);
            }
            WM_MOUSEMOVE => {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    ..Default::default()
                };
                let _ = TrackMouseEvent(&mut track);
                let (x, y) = style::point(lp);
                with_window(|w| w.pointer(x, y));
            }
            WM_MOUSELEAVE => {
                with_window(|w| w.change_hover(Hit::Blank));
            }
            WM_MOUSEWHEEL => {
                let delta = (wp.0 >> 16) as i16 as i32;
                let (x, y) = style::point(lp);
                let mut point = windows::Win32::Foundation::POINT { x, y };
                let _ = ScreenToClient(hwnd, &mut point);
                with_window(|w| {
                    if w.confirming || w.menu.is_some() || w.preview.is_some() {
                        return;
                    }
                    w.end_press();
                    if point.x < w.layout.px(RAIL) && w.place_limit() > 0 {
                        w.place_offset = (w.place_offset - delta * w.layout.px(48) / 120)
                            .clamp(0, w.place_limit());
                        w.invalidate_rect(Rect::new(
                            0.,
                            w.layout.px(HEADER) as f32,
                            w.layout.view.x,
                            w.layout.height as f32,
                        ));
                    } else {
                        w.scroll_input(w.offset - delta * w.layout.px(90) / 120);
                    }
                });
            }
            super::WM_TABLET_QUERYSYSTEMGESTURESTATUS => {
                return LRESULT(super::TABLET_GESTURES_OFF);
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
            }
            WM_DESTROY => {
                if let Some(owner) = with_window(|w| w.owner) {
                    let _ = EnableWindow(owner, true);
                    if IsWindowVisible(owner).as_bool() {
                        let _ = SetActiveWindow(owner);
                    }
                }
            }
            WM_NCDESTROY => {
                WINDOW.with(|s| {
                    s.borrow_mut().take();
                });
                return DefWindowProcW(hwnd, msg, wp, lp);
            }
            _ => return DefWindowProcW(hwnd, msg, wp, lp),
        }
        LRESULT(0)
    }
}

#[cfg(test)]
#[path = "import_picker/tests.rs"]
mod tests;
