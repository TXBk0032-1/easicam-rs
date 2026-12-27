//! PDF 在相册中占一个实体位置。只有展开时才把它映射为逐页的可见行。
use super::*;
use crate::canvas::Align;

#[derive(Clone, Copy)]
pub(super) struct Stack {
    pub row: usize,
    pub id: u64,
    pub pages: u32,
    pub expanded: bool,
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
        self.pdf_stacks.push(Stack {
            row,
            id,
            pages: pages.max(1),
            expanded: false,
        });
    }

    #[cfg(any(windows, test))]
    pub(crate) fn sync_pdfs(&mut self, docs: impl Iterator<Item = (usize, u64, u32)>) {
        let opened: std::collections::BTreeSet<_> = self
            .pdf_stacks
            .iter()
            .filter(|s| s.expanded)
            .map(|s| s.id)
            .collect();
        self.pdf_stacks = docs
            .map(|(row, id, pages)| Stack {
                row,
                id,
                pages: pages.max(1),
                expanded: opened.contains(&id),
            })
            .collect();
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

    pub(super) fn pdf_for(&self, id: u64) -> Option<Stack> {
        self.pdf_stacks
            .iter()
            .copied()
            .find(|stack| stack.contains(id))
    }

    /// 相册从下往上排列，文档内反向映射，让第一页在上、末页在下。
    pub(super) fn visible_photo(&self, mut index: usize) -> Option<u64> {
        for stack in &self.pdf_stacks {
            if index < stack.row {
                break;
            }
            let extra = stack.extra();
            if index - stack.row <= extra {
                return stack.id.checked_add((extra - (index - stack.row)) as u64);
            }
            index -= extra;
        }
        self.photo_rows.get(index).map(|(id, _)| *id)
    }

    pub(super) fn photo_position(&self, id: u64) -> Option<usize> {
        let mut extra = 0;
        for stack in &self.pdf_stacks {
            if stack.contains(id) {
                let offset = if stack.expanded {
                    stack.extra() - (id - stack.id) as usize
                } else {
                    0
                };
                return Some(stack.row + extra + offset);
            }
            extra += stack.extra();
        }
        let row = self.photo_rows.iter().position(|(p, _)| *p == id)?;
        Some(
            row + self
                .pdf_stacks
                .iter()
                .take_while(|s| s.row < row)
                .map(|s| s.extra())
                .sum::<usize>(),
        )
    }

    pub(super) fn toggle_pdf(&mut self, id: u64, expand: bool) {
        let Some(stack) = self.pdf_stacks.iter_mut().find(|s| s.contains(id)) else {
            return;
        };
        stack.expanded = expand;
        let target = self
            .selected_photo
            .filter(|&selected| stack.contains(selected))
            .unwrap_or(stack.id);
        if let Some(index) = self.photo_position(target) {
            self.scroll_into_view(index);
        }
        self.hover = None;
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
