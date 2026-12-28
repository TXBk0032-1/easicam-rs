//! PDF 在相册中占一个实体位置。只有展开时才把它映射为逐页的可见行。
use super::*;
use crate::canvas::Align;

#[derive(Clone, Copy)]
pub(super) struct Stack {
    pub row: usize,
    pub id: u64,
    pub pages: u32,
    pub expanded: bool,
    before: usize,
    resume: u32,
}

impl Stack {
    pub fn contains(self, id: u64) -> bool {
        id.checked_sub(self.id)
            .is_some_and(|n| n < u64::from(self.pages))
    }

    pub fn extra(self) -> usize {
        if self.expanded {
            self.pages as usize - 1
        } else {
            0
        }
    }
}

impl Model {
    #[cfg(any(windows, test))]
    pub(crate) fn add_pdf(&mut self, row: usize, id: u64, pages: u32) {
        if self.photo_index.is_empty() && row != 0 {
            self.photo_index = self
                .photo_rows
                .iter()
                .enumerate()
                .map(|(i, p)| (p.0, i))
                .collect();
        }
        self.photo_index.insert(id, row);
        self.pdf_stacks.push(Stack {
            before: self.pdf_extra(),
            resume: 1,
            row,
            id,
            pages: pages.max(1),
            expanded: false,
        });
    }

    #[cfg(any(windows, test))]
    pub(crate) fn sync_pdfs(&mut self, docs: impl Iterator<Item = (usize, u64, u32)>) {
        self.photo_index = self
            .photo_rows
            .iter()
            .enumerate()
            .map(|(i, p)| (p.0, i))
            .collect();
        let old: BTreeMap<_, _> = self.pdf_stacks.drain(..).map(|s| (s.id, s)).collect();
        for (row, id, pages) in docs {
            self.add_pdf(row, id, pages);
            if let Some(prev) = old.get(&id) {
                let stack = self.pdf_stacks.last_mut().unwrap();
                stack.expanded = prev.expanded;
                stack.resume = prev.resume.min(stack.pages);
            }
        }
    }

    #[cfg(any(windows, test))]
    pub(crate) fn pdf_imported(&mut self) {
        let now = Instant::now();
        self.advance_panel_at(now);
        self.transition_panel(now, Tab::Photos, 1.);
        self.scroll_to_end();
    }

    #[cfg(windows)]
    pub(crate) fn is_pdf_page(&self, id: u64) -> bool {
        self.pdf_for(id).is_some()
    }

    #[cfg(windows)]
    pub(crate) fn image_status(&self, id: u64, failed: bool) -> &'static str {
        // 播放按钮和底部提示已说明视频状态，避免提示文字叠在播放按钮上。
        if self.video_durations.contains_key(&id) {
            return "";
        }
        match (self.is_pdf_page(id), failed) {
            (true, true) => "无法显示 PDF 页面",
            (true, false) => "正在读取 PDF 页面…",
            (false, true) => "无法显示照片",
            (false, false) => "正在读取照片…",
        }
    }

    // 只索引实体文件。一个 PDF 的页码使用连续 ID，无须为每页建立一条记录。
    #[cfg(any(windows, test))]
    pub(crate) fn append_row(&mut self, row: (u64, String)) {
        self.photo_index.insert(row.0, self.photo_rows.len());
        self.photo_rows.push(row);
    }

    pub(crate) fn entity_row(&self, id: u64) -> Option<usize> {
        if let Some((&base, &row)) = self.photo_index.range(..=id).next_back() {
            if base == id {
                return Some(row);
            }
            return self.stack_at(row).filter(|s| s.contains(id)).map(|s| s.row);
        }
        // 仅在调用方直接提供了尚未登记的显示行时使用。
        self.photo_index
            .is_empty()
            .then(|| self.photo_rows.iter().position(|p| p.0 == id))
            .flatten()
    }

    fn stack_at(&self, row: usize) -> Option<Stack> {
        self.pdf_stacks
            .binary_search_by_key(&row, |s| s.row)
            .ok()
            .map(|i| self.pdf_stacks[i])
    }

    pub(super) fn pdf_for(&self, id: u64) -> Option<Stack> {
        if self.pdf_stacks.is_empty() {
            return None;
        }
        self.stack_at(self.entity_row(id)?)
    }

    pub(super) fn pdf_extra(&self) -> usize {
        self.pdf_stacks.last().map_or(0, |s| s.before + s.extra())
    }

    fn preceding_stack(&self, index: usize) -> Option<Stack> {
        let n = self
            .pdf_stacks
            .partition_point(|s| s.row + s.before <= index);
        n.checked_sub(1).map(|i| self.pdf_stacks[i])
    }

    pub(super) fn physical_row(&self, index: usize) -> usize {
        self.preceding_stack(index).map_or(index, |s| {
            (index - s.before).saturating_sub(s.extra()).max(s.row)
        })
    }

    pub(super) fn visible_photo(&self, index: usize) -> Option<u64> {
        if let Some(s) = self.preceding_stack(index) {
            let offset = index - s.before - s.row;
            if offset <= s.extra() {
                return s.id.checked_add((s.extra() - offset) as u64);
            }
            return self
                .photo_rows
                .get(index - s.before - s.extra())
                .map(|p| p.0);
        }
        self.photo_rows.get(index).map(|p| p.0)
    }

    pub(super) fn photo_position(&self, id: u64) -> Option<usize> {
        let row = self.entity_row(id)?;
        let n = self.pdf_stacks.partition_point(|s| s.row < row);
        if let Some(stack) = self.pdf_stacks.get(n).filter(|s| s.row == row) {
            let offset = if stack.expanded {
                stack.extra() - (id - stack.id) as usize
            } else {
                0
            };
            return Some(row + stack.before + offset);
        }
        Some(
            row + self
                .pdf_stacks
                .get(n)
                .map_or_else(|| self.pdf_extra(), |s| s.before),
        )
    }

    #[cfg(any(windows, test))]
    pub(crate) fn restore_pdf(&mut self, row: usize, page: u32) {
        if let Ok(i) = self.pdf_stacks.binary_search_by_key(&row, |s| s.row) {
            let s = &mut self.pdf_stacks[i];
            s.resume = page.clamp(1, s.pages);
        }
    }

    pub(super) fn toggle_pdf(&mut self, id: u64, expand: bool) -> Option<Command> {
        let row = self.entity_row(id)?;
        let i = self.pdf_stacks.binary_search_by_key(&row, |s| s.row).ok()?;
        self.pdf_stacks[i].expanded = expand;
        let stack = self.pdf_stacks[i];
        let mut extra = stack.before + stack.extra();
        for next in &mut self.pdf_stacks[i + 1..] {
            next.before = extra;
            extra += next.extra();
        }
        let current = self
            .selected_photo
            .filter(|&selected| stack.contains(selected));
        let target = current.unwrap_or_else(|| stack.id + u64::from(stack.resume - 1));
        if let Some(index) = self.photo_position(target) {
            self.scroll_into_view(index);
        }
        self.hover = None;
        if expand && current.is_none() && stack.resume > 1 && !self.compare {
            return self.run(Command::Photo(target));
        }
        None
    }
    pub(super) fn pdf_layout(&self, row: Rect, stack: Stack) -> PageLayout {
        let sm = self.sidebar_metrics();
        let rect = self.photo_thumbnail_rect(row);
        let font = (sm.font * 0.92).max(12. * sm.scale);
        let bar_h = (font * 2.).max(26. * sm.scale);
        let shift = if stack.expanded { 0. } else { font * 0.86 };
        let card = Rect::new(rect.x, rect.y + shift, rect.w - shift, rect.h - shift);
        let bar = Rect::new(card.x, card.bottom() - bar_h, card.w, bar_h);
        let action_w = if !stack.expanded && stack.pages >= 1000 {
            6.7 * font
        } else {
            5.4 * font
        };
        let action = Rect::new(bar.right() - action_w, bar.y, action_w, bar.h);
        let thumb = Rect::new(card.x, card.y, card.w, card.h - bar_h).inflate(-2. * sm.scale);
        PageLayout {
            card,
            bar,
            action,
            thumb,
            font,
            shift,
        }
    }

    pub(super) fn draw_pdf(&self, c: &mut dyn Canvas, row: Rect, id: u64, stack: Stack) {
        let sm = self.sidebar_metrics();
        let PageLayout {
            card,
            bar,
            action,
            font,
            shift,
            ..
        } = self.pdf_layout(row, stack);
        let line = sm.scale;
        let radius = 3. * line;
        let active = if stack.expanded {
            self.selected_photo == Some(id)
        } else {
            self.selected_photo
                .is_some_and(|selected| stack.contains(selected))
        };
        let hot = matches!(self.hover, Some(Hit::PdfCover(p) | Hit::Photo(p) | Hit::CollapsePdf(p)) if p == id);
        if !stack.expanded || id == stack.id {
            c.text(
                &(stack.row + 1).to_string(),
                Rect::new(row.x + 6. * line, card.y, sm.index_w, card.h),
                sm.font,
                theme::SIDEBAR_TAB,
            );
        }
        if !stack.expanded {
            for (k, color) in [(1., Color(0xFFD1DFEA)), (0.5, Color(0xFFECF2F8))] {
                let sheet = Rect::new(card.x + k * shift, card.y - k * shift, card.w, card.h);
                c.fill_round_rect(sheet, radius, color);
                c.stroke_round_rect(sheet, radius, Color(0xFFA2B7C9), line);
            }
        }
        c.fill_round_rect(card, radius, Color(0xFFFFFFFF));
        c.fill_round_rect(
            bar,
            radius,
            if active || hot {
                Color(0xFFE6F5FF)
            } else {
                Color(0xFFF0F5FA)
            },
        );
        let label = Rect::new(
            bar.x + font * 0.52,
            bar.y,
            bar.w - action.w - font * 0.65,
            bar.h,
        );
        let (caption, button) = if stack.expanded {
            (
                format!("第 {} / {} 页", id - stack.id + 1, stack.pages),
                "收起".to_owned(),
            )
        } else {
            let name = &self.photo_rows[stack.row].1;
            let title = std::path::Path::new(name)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or(name);
            (
                short_title(title, label.w / font),
                format!("{} 页", stack.pages),
            )
        };
        c.text_in(&caption, label, font, Color(0xFF34495C), Align::Left);
        if stack.expanded && self.hover == Some(Hit::CollapsePdf(id)) {
            c.fill_round_rect(action.inflate(-2. * line), radius, Color(0xFFCDEAFF));
        }
        let accent = Color(0xFF1377B8);
        let x = action.right() - font * 0.9;
        let y = action.y + action.h * 0.5;
        let d = font * 0.28;
        let dy = if stack.expanded { -d } else { d };
        c.polyline(
            &[
                (x - d, y - dy * 0.5),
                (x, y + dy * 0.5),
                (x + d, y - dy * 0.5),
            ],
            accent,
            1.6 * line,
        );
        c.text_in(
            &button,
            Rect::new(action.x, action.y, action.w - 1.7 * font, action.h),
            font,
            accent,
            Align::Right,
        );
        let border = if active || hot {
            theme::SIDEBAR_SELECTED
        } else {
            Color(0xFFBECFDE)
        };
        c.stroke_round_rect(
            card,
            radius,
            border,
            if active || hot { 2. * line } else { line },
        );
    }
}

pub(super) struct PageLayout {
    card: Rect,
    bar: Rect,
    pub action: Rect,
    pub thumb: Rect,
    font: f32,
    shift: f32,
}

pub(super) fn draw_badge(c: &mut dyn Canvas, thumb: Rect, sm: &SidebarMetrics) {
    let font = (sm.font * 0.8).max(11. * sm.scale);
    let tag = Rect::new(
        thumb.x + 0.3 * font,
        thumb.y + 0.3 * font,
        2.85 * font,
        1.5 * font,
    );
    c.fill_round_rect(tag, 2.5 * sm.scale, Color(0xFFCF4144));
    c.text("PDF", tag, font, Color(0xFFFFFFFF));
}

fn short_title(title: &str, limit: f32) -> String {
    let mut width = 0.;
    for (pos, ch) in title.char_indices() {
        width += if ch.is_ascii() { 0.62 } else { 1. };
        if width > limit - 0.9 {
            return format!("{}…", &title[..pos]);
        }
    }
    title.to_owned()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Key {
    Previous,
    Next,
    Jump,
    Digit(u32),
    Delete,
    Go,
    Close,
}

impl Model {
    pub(super) fn active_pdf(&self) -> Option<(Stack, u32)> {
        if self.compare || self.scan.is_some() {
            return None;
        }
        let id = self.selected_photo?;
        let stack = self.pdf_for(id)?;
        Some((stack, (id - stack.id) as u32 + 1))
    }

    pub(super) fn page_buttons(&self, r: Rect) -> [(Key, Rect); 3] {
        let w = r.w * 0.27;
        [
            (Key::Previous, Rect::new(r.x, r.y, w, r.h)),
            (Key::Jump, Rect::new(r.x + w, r.y, r.w - 2. * w, r.h)),
            (Key::Next, Rect::new(r.right() - w, r.y, w, r.h)),
        ]
    }

    pub(super) fn draw_page_buttons(&self, c: &mut dyn Canvas, rect: Rect, page: u32, pages: u32) {
        for (key, r) in self.page_buttons(rect) {
            let enabled = match key {
                Key::Previous => page > 1,
                Key::Next => page < pages,
                _ => true,
            };
            if enabled {
                self.highlight(c, Hit::PdfKey(key), r, false);
            }
            let ink = if enabled {
                theme::ICON
            } else {
                theme::DISABLED
            };
            if key == Key::Jump {
                let label = format!("{page}/{pages}");
                let font = (self.metrics.label_size * 1.18).min(r.w / (0.6 * label.len() as f32));
                if font >= 10. * self.sidebar_metrics().scale {
                    c.text(&label, r, font, ink);
                } else {
                    let mut half = r;
                    half.h /= 2.;
                    let font = (self.metrics.label_size * 1.1)
                        .min(r.w / (0.65 * pages.to_string().len() as f32 + 0.6));
                    c.text(&page.to_string(), half, font, ink);
                    half.y += half.h;
                    c.text(&format!("/{pages}"), half, font, ink);
                }
            } else {
                let x = r.x + r.w * 0.5;
                let y = r.y + r.h * 0.5;
                let d = r.w.min(r.h) * 0.18;
                let a = if key == Key::Previous {
                    d * 0.58
                } else {
                    -d * 0.58
                };
                c.polyline(
                    &[(x + a, y - d), (x - a, y), (x + a, y + d)],
                    ink,
                    (d * 0.4).max(1.),
                );
            }
        }
    }

    fn jump_layout(&self) -> (Rect, [(Key, Rect); 12]) {
        let m = self.metrics;
        let top = (self.size.1 - m.item_h - 2. * m.bottom_margin).max(1.);
        let unit = (self.sidebar_metrics().scale * 54.)
            .min(top / 5.6)
            .min(self.size.0 / 4.8);
        let width = unit * 4.6;
        let height = unit * 5.5;
        let rect = Rect::new(
            (self.size.0 - width - m.side_margin).max(0.),
            top - height,
            width,
            height,
        );
        let keys = std::array::from_fn(|i| {
            let key = match i {
                9 => Key::Delete,
                10 => Key::Digit(0),
                11 => Key::Go,
                n => Key::Digit(n as u32 + 1),
            };
            (
                key,
                Rect::new(
                    rect.x + unit * (0.2 + (i % 3) as f32 * 1.4),
                    rect.y + unit * (1.3 + (i / 3) as f32),
                    unit * 1.4,
                    unit,
                ),
            )
        });
        (rect, keys)
    }

    pub(super) fn jump_hit(&self, x: f32, y: f32) -> Hit {
        let (rect, keys) = self.jump_layout();
        if let Some((key, _)) = keys.into_iter().find(|(_, r)| r.contains(x, y)) {
            return Hit::PdfKey(key);
        }
        if rect.contains(x, y) {
            Hit::Absorb
        } else {
            Hit::PdfKey(Key::Close)
        }
    }

    pub(super) fn draw_keypad(&self, c: &mut dyn Canvas, number: u32, pages: u32, page: u32) {
        let (rect, keys) = self.jump_layout();
        panel(c, rect, &self.metrics);
        let unit = keys[0].1.h;
        let title = if number == 0 {
            format!("跳转页码    {page} / {pages}")
        } else {
            format!("第 {number} 页    共 {pages} 页")
        };
        let font = (unit * 0.34).min(rect.w / (title.chars().count() as f32 * 0.83));
        c.text(
            &title,
            Rect::new(rect.x, rect.y, rect.w, 1.3 * unit),
            font,
            if number > pages {
                Color(0xFFB63232)
            } else {
                theme::ICON
            },
        );
        for (key, r) in keys {
            let (text, accent) = match key {
                Key::Digit(n) => (n.to_string(), false),
                Key::Delete => ("退格".into(), false),
                Key::Go => ("跳转".into(), (1..=pages).contains(&number)),
                _ => unreachable!(),
            };
            let bg = if accent {
                theme::ACCENT
            } else if self.pressed == Some(Hit::PdfKey(key)) {
                Color(0xFFB7DFFF)
            } else {
                Color(0xFFF6F6F6)
            };
            c.fill_round_rect(r.inflate(-unit * 0.055), self.metrics.radius, bg);
            c.text(
                &text,
                r,
                unit * 0.36,
                if accent {
                    theme::CHECKED
                } else if key == Key::Go {
                    theme::DISABLED
                } else {
                    theme::ICON
                },
            );
        }
    }

    pub(super) fn pdf_press(&mut self, key: Key) -> Option<Command> {
        let (stack, page) = self.active_pdf()?;
        self.menu_open = false;
        self.popup = None;
        let target = match key {
            Key::Previous => page.checked_sub(1),
            Key::Next => page.checked_add(1),
            Key::Jump => {
                self.pdf_jump = Some(0);
                None
            }
            Key::Close => {
                self.pdf_jump = None;
                None
            }
            Key::Digit(n) => {
                let num = self.pdf_jump?;
                if num < 10u32.saturating_pow(stack.pages.ilog10()) {
                    self.pdf_jump = num
                        .checked_mul(10)
                        .and_then(|v| v.checked_add(n))
                        .or(Some(num));
                }
                None
            }
            Key::Delete => {
                self.pdf_jump = Some(self.pdf_jump? / 10);
                None
            }
            Key::Go => self.pdf_jump,
        }?;
        if !(1..=stack.pages).contains(&target) {
            return None;
        }
        self.pdf_jump = None;
        self.run(Command::Photo(stack.id + u64::from(target - 1)))
    }

    #[cfg(any(windows, test))]
    pub(crate) fn pdf_keyboard(&mut self, code: usize) -> Option<Option<Command>> {
        self.pdf_jump?;
        self.active_pdf()?;
        let key = match code {
            0x30..=0x39 => Key::Digit(code as u32 - 0x30),
            0x60..=0x69 => Key::Digit(code as u32 - 0x60),
            8 => Key::Delete,
            13 => Key::Go,
            27 => Key::Close,
            _ => return None,
        };
        Some(self.pdf_press(key))
    }
}
