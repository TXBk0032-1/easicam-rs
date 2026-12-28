//! 固定导航、文件网格和确认栏。绘制与命中测试使用同一个布局。
use super::super::gdi_thumbnail;
use super::{Drag, Filter, HEADER, Hit, Kind, Menu, RAIL, Window};
use crate::canvas::{Align, Canvas, Color, Rect};
use crate::icons::Icon;
use crate::render_canvas::GdiCanvas;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::GetFocus;

#[path = "buffer.rs"]
mod buffer;
pub(super) use buffer::Buffer;
#[path = "layers.rs"]
mod layers;
pub(super) use layers::Layers;

const LINE: Color = Color(0xFFEEEEEE);
const WHITE: Color = Color(0xFFFFFFFF);
const TEXT: Color = Color(0xFF666666);
const DIM: Color = Color(0xFF999999);
const ICON: Color = Color(0xFF9FA1AA);
const SELECTED: Color = Color(0xFFCCE9FB);
const HIGHLIGHT: Color = Color(0xFFD4EEFF);
const ACCENT: Color = Color(0xFF33A9F3);
const CHECKED_TEXT: Color = Color(0xFF247FB6);
const HOVER: Color = Color(0xFFF0F0F0);

pub(super) fn buffered(w: &mut Window, target: HDC) {
    let (width, height) = (w.layout.width, w.layout.height);
    if width <= 0 || height <= 0 {
        return;
    }
    let smooth = w.preview.is_none()
        && !w.scrolling
        && !w.sizing
        && w.layout.dpi <= 120
        && width <= 1600
        && height <= 1000
        && !matches!(w.drag, Some(Drag::Pan { .. } | Drag::Thumb(_)));
    let mut buffer = std::mem::take(&mut w.buffer);
    let mut layers = std::mem::take(&mut w.layers);
    if buffer.render(target, width, height, smooth, |dc| {
        draw(w, dc, target, &mut layers, if smooth { 2 } else { 1 })
    }) {
        w.buffer = buffer;
    } else {
        // 资源不足或目标设备不兼容时直接绘制，下一帧重新建缓冲。
        drop(buffer);
        draw(w, target, target, &mut layers, 1);
    }
    w.layers = layers;
}

fn folder(c: &mut GdiCanvas, r: Rect, color: Color) {
    let p = |x: f32, y: f32| (r.x + x * r.w, r.y + y * r.h);
    c.fill_path(
        &[vec![
            p(0., 0.19),
            p(0.07, 0.12),
            p(0.4, 0.12),
            p(0.52, 0.25),
            p(0.95, 0.25),
            p(1., 0.32),
            p(1., 0.87),
            p(0.96, 0.91),
            p(0.04, 0.91),
            p(0., 0.87),
        ]],
        color,
    );
    c.fill_round_rect(
        Rect::new(r.x + r.w * 0.07, r.y + r.h * 0.33, r.w * 0.86, r.h * 0.32),
        r.w * 0.04,
        WHITE,
    );
    c.fill_round_rect(
        Rect::new(r.x, r.y + r.h * 0.4, r.w, r.h * 0.52),
        r.w * 0.065,
        Color(0xFFFFCB60),
    );
}

fn location(c: &mut dyn Canvas, r: Rect, i: usize, active: bool, usb: bool, s: f32) {
    let x = 36. * s;
    let y = r.y + r.h * 0.5;
    let color = if !active {
        ICON
    } else if i == 0 {
        Color(0xFFF59851)
    } else {
        Color(0xFF348BDC)
    };
    let shape = |a: f32, b: f32, w: f32, h: f32| Rect::new(x + a * s, y + b * s, w * s, h * s);
    match i {
        0 => {
            c.fill_ellipse(x, y, 9.5 * s, 9.5 * s, color);
            c.polyline(
                &[(x, y - 5. * s), (x, y), (x + 4. * s, y + 3. * s)],
                WHITE,
                1.6 * s,
            );
        }
        1 => {
            c.fill_round_rect(shape(-8.5, -8., 17., 11.5), 1.4 * s, color);
            c.fill_round_rect(shape(-10., 5., 20., 2.8), s, color);
        }
        _ if usb => {
            c.stroke_round_rect(shape(-4., -10., 8., 6.), s, color, 1.5 * s);
            c.fill_round_rect(shape(-6., -4., 12., 14.), 2. * s, color);
            c.fill_round_rect(shape(-2., 5., 4., 1.5), 0., WHITE);
        }
        _ => {
            c.fill_path(
                &[vec![
                    (x - 7. * s, y - 9. * s),
                    (x + 7. * s, y - 9. * s),
                    (x + 9. * s, y + 2. * s),
                    (x - 9. * s, y + 2. * s),
                ]],
                color,
            );
            c.fill_round_rect(shape(-9., 3., 18., 6.), 1.5 * s, color);
            c.fill_round_rect(shape(3., 5., 3., 1.), 0., WHITE);
        }
    }
}

fn active_place(w: &Window) -> Option<usize> {
    if w.album() {
        Some(0)
    } else {
        w.places
            .iter()
            .position(|p| w.browser.location.path.starts_with(&p.path))
    }
}
fn rail(w: &Window, c: &mut dyn Canvas, s: f32) {
    let l = &w.layout;
    let x = RAIL as f32 * s;
    let top = HEADER as f32 * s;
    let bottom = l.height as f32;
    let active = active_place(w);
    c.fill_round_rect(Rect::new(0., top, x, bottom - top), 0., Color(0xFFF7F8FA));
    let divider = w.places.iter().skip(2).take_while(|v| v.removable).count() + 2;
    for (i, p) in w.places.iter().enumerate() {
        let r = w.place_rect(i);
        if i == divider {
            let y = r.y - 7.5 * s;
            c.polyline(&[(18. * s, y), (x - 18. * s, y)], LINE, 1.);
        }
        if r.bottom() < top || r.y > bottom {
            continue;
        }
        let hot = w.hover == Hit::Place(i);
        let selected = active == Some(i);
        if hot || selected {
            c.fill_round_rect(r, 0., if selected { SELECTED } else { HIGHLIGHT });
        }
        location(c, r, i, selected || hot, p.removable, s);
        c.text_in(
            &p.name.replace('&', "&&"),
            Rect::new(60. * s, r.y, x - 65. * s, r.h),
            16. * s,
            TEXT,
            Align::Left,
        );
    }

    c.polyline(&[(x, top), (x, bottom)], LINE, 1.);
}

fn navigation(w: &Window, c: &mut GdiCanvas, s: f32) {
    let l = &w.layout;
    let (x, y) = ((RAIL + 21) as f32 * s, 72. * s);
    let color = if !w.can_back() {
        Color(0xFFCCCCCC)
    } else if w.hover == Hit::Back {
        ACCENT
    } else {
        Color(0xFF808080)
    };
    c.fill_path(
        &[vec![
            (x - 8. * s, y),
            (x - 1.5 * s, y - 6.5 * s),
            (x - 1.5 * s, y - 3. * s),
            (x + 8. * s, y - 3. * s),
            (x + 8. * s, y + 3. * s),
            (x - 1.5 * s, y + 3. * s),
            (x - 1.5 * s, y + 6.5 * s),
        ]],
        color,
    );
    c.polyline(
        &[(x + 20. * s, y - 8. * s), (x + 20. * s, y + 8. * s)],
        Color(0xFFDDDDDD),
        s,
    );
    if unsafe { GetFocus() } == w.address {
        c.stroke_round_rect(l.address, 2. * s, ACCENT, s);
    } else {
        for (i, crumb) in w.crumbs.iter().enumerate() {
            let r = crumb.rect;
            if i > 0 {
                c.text(
                    "\\",
                    Rect::new(r.x - 22. * s, r.y, 22. * s, r.h),
                    16. * s,
                    DIM,
                );
            }
            c.text_in(
                &crumb.name.replace('&', "&&"),
                r,
                16. * s,
                if w.hover == Hit::Crumb(i) {
                    Color(0xFF2F9BDE)
                } else {
                    TEXT
                },
                Align::Left,
            );
        }
    }
    let line = 97. * s - 1.;
    c.polyline(
        &[
            ((RAIL + 12) as f32 * s, line),
            (l.width as f32 - 12. * s, line),
        ],
        LINE,
        1.,
    );
}

pub(super) fn active_option(w: &Window, menu: Menu) -> usize {
    match menu {
        Menu::Types => Filter::CHOICES
            .iter()
            .position(|(f, _)| *f == w.browser.filter)
            .unwrap_or(2),
        Menu::Sort => usize::from(w.browser.by_source),
    }
}

fn footer(w: &Window, c: &mut dyn Canvas, s: f32) {
    let l = &w.layout;
    let count = w.browser.selection_count();
    let visible_count = w.browser.selected.len();
    let y = l.view.bottom();
    let mut menu_end = 0.;
    c.polyline(&[(RAIL as f32 * s, y), (l.width as f32, y)], LINE, 1.);
    for &(hit, r) in &l.controls {
        let hot = w.hover == hit;
        let mid = r.y + r.h * 0.5;
        match hit {
            Hit::All => {
                let check = Rect::new(r.x + 6. * s, mid - 7. * s, 14. * s, 14. * s);
                if visible_count > 0 && visible_count == w.browser.file_count {
                    c.fill_round_rect(check, s, ACCENT);
                    let x = check.x;
                    c.polyline(
                        &[
                            (x + 2. * s, mid),
                            (x + 6. * s, mid + 4. * s),
                            (x + 12. * s, mid - 4. * s),
                        ],
                        WHITE,
                        1.6 * s,
                    );
                } else {
                    c.stroke_round_rect(check, s, if hot { ACCENT } else { Color(0xFFDDDDDD) }, s);
                }
                c.text_in(
                    "全选",
                    Rect::new(r.x + 26. * s, r.y, 35. * s, r.h),
                    14. * s,
                    TEXT,
                    Align::Left,
                );
            }
            Hit::Menu(menu) => {
                if menu == Menu::Sort && !w.album() {
                    continue;
                }
                menu_end = r.right();
                let label = if menu == Menu::Sort {
                    "排序"
                } else {
                    "类型"
                };
                let value = menu.options()[active_option(w, menu)];
                let color = TEXT;
                c.text_in(
                    &format!("{label}：{value}"),
                    Rect::new(r.x + 5. * s, r.y, 82. * s, r.h),
                    14. * s,
                    color,
                    Align::Left,
                );
                let x = r.x + 92. * s;
                c.fill_path(
                    &[vec![
                        (x - 4. * s, mid - 2. * s),
                        (x + 4. * s, mid - 2. * s),
                        (x, mid + 2. * s),
                    ]],
                    color,
                );
            }
            Hit::Delete => {
                let hidden = count.saturating_sub(visible_count);
                let room = r.x - menu_end - 12. * s;
                if hidden > 0 && room >= (58. + hidden.ilog10() as f32 * 8.) * s {
                    c.text(
                        &format!("另选 {hidden} 项"),
                        Rect::new(menu_end + 6. * s, r.y, room, r.h),
                        13. * s,
                        CHECKED_TEXT,
                    );
                }
                if visible_count > 0 && hot {
                    c.fill_round_rect(r, 3. * s, HOVER);
                }
                c.stroke_round_rect(
                    r,
                    3. * s,
                    if visible_count > 0 {
                        Color(0xFFDDDDDD)
                    } else {
                        Color(0xFFF8F8F8)
                    },
                    s,
                );
                c.text(
                    "删除",
                    r,
                    16. * s,
                    if visible_count > 0 {
                        TEXT
                    } else {
                        Color(0xFFDDDDDD)
                    },
                );
            }
            Hit::Accept => {
                let fill = if count == 0 {
                    Color(0xFF99D5F9)
                } else if hot {
                    Color(0xFF0096E0)
                } else {
                    ACCENT
                };
                c.fill_round_rect(r, 3. * s, fill);
                c.text(&format!("导入 ({count})"), r, 16. * s, WHITE);
            }
            _ => {}
        }
    }
}

fn decorations(w: &Window, c: &mut GdiCanvas, s: f32) {
    let l = &w.layout;
    if let Some(&(_, r)) = l.controls.iter().find(|(hit, _)| *hit == Hit::Track) {
        let hot = w.hover == Hit::Track;

        let area = w.area();
        if area.limit() > 0 {
            let (y, h) = area.thumb();
            c.fill_round_rect(
                Rect::new(r.x + 2. * s, r.y + y as f32, 7. * s, h as f32),
                3. * s,
                if hot || matches!(w.drag, Some(Drag::Thumb(_))) {
                    DIM
                } else {
                    Color(0xFFCCCCCC)
                },
            );
        }
    }
    if let Some(menu) = w.menu {
        let r = l.menu(menu);
        c.fill_round_rect(r, 0., WHITE);
        c.stroke_round_rect(r.inflate(1.), 0., Color(0xFFD3D3D3), 1.);
        for (i, name) in menu.options().iter().enumerate() {
            let row = Rect::new(r.x, r.y + i as f32 * 32. * s, r.w, 32. * s);
            let selected = i == active_option(w, menu);
            if selected || w.hover == Hit::Option(i) {
                c.fill_round_rect(row, 0., if selected { ACCENT } else { HOVER });
            }
            c.text_in(
                name,
                Rect::new(row.x + 22. * s, row.y, row.w - 24. * s, row.h),
                14. * s,
                if selected { WHITE } else { TEXT },
                Align::Left,
            );
        }
    }
}

fn header(w: &Window, c: &mut dyn Canvas, s: f32) {
    let width = w.layout.width as f32;
    c.fill_round_rect(
        Rect::new(0., 0., width + 1., HEADER as f32 * s + 1.),
        0.,
        Color(0xFFEEEEEE),
    );
    c.text_in(
        "选择文件导入",
        Rect::new(25. * s, 0., 240. * s, 48. * s),
        16. * s,
        TEXT,
        Align::Left,
    );
    let cx = width - 30. * s;
    let cy = 24. * s;
    let cross = if w.hover == Hit::Close {
        Color(0xFFCC5252)
    } else {
        Color(0xFF808080)
    };
    for sign in [-1., 1.] {
        c.polyline(
            &[
                (cx - 5.8 * s, cy - 5.8 * s * sign),
                (cx + 5.8 * s, cy + 5.8 * s * sign),
            ],
            cross,
            2.5 * s,
        );
    }
}
fn draw(w: &Window, dc: HDC, target: HDC, layers: &mut Layers, scale: i32) {
    let l = &w.layout;
    let mut c = GdiCanvas(dc);
    let s = l.dpi as f32 / 96.;
    unsafe {
        FillRect(
            dc,
            &RECT {
                left: 0,
                top: 0,
                right: l.width,
                bottom: l.height,
            },
            HBRUSH(GetStockObject(WHITE_BRUSH).0),
        );
    }
    layers.paint(w, dc, scale);
    if unsafe {
        RectVisible(
            dc,
            &RECT {
                left: l.px(RAIL + 1),
                top: l.px(HEADER),
                right: l.width,
                bottom: l.view.y as i32,
            },
        )
    }
    .as_bool()
    {
        navigation(w, &mut c, s);
    }
    let b = &w.browser;
    if b.visible.is_empty() {
        let message = if w.loading {
            "正在读取文件…"
        } else if let Some(e) = &w.error {
            e.as_str()
        } else {
            "此文件夹为空"
        };
        c.text(message, l.view.inflate(-12. * s), 20. * s, DIM);
    } else {
        unsafe {
            let state = SaveDC(dc);
            IntersectClipRect(
                dc,
                l.view.x as i32,
                l.view.y as i32,
                l.view.right() as i32,
                l.view.bottom() as i32,
            );
            SetStretchBltMode(dc, if w.sizing { COLORONCOLOR } else { HALFTONE });
            let _ = SetBrushOrgEx(dc, 0, 0, None);
            let first = l.groups.partition_point(|g| g.top + l.px(36) <= w.offset);
            for g in &l.groups[first..] {
                let y = l.view.y + (g.top - w.offset) as f32;
                if y >= l.view.bottom() {
                    break;
                }
                let rect = Rect::new(
                    l.view.x + 14. * s,
                    y + 3. * s,
                    if g.name == "其他" {
                        32. * s
                    } else {
                        126. * s
                    },
                    32. * s,
                );
                c.text_in(&g.name, rect, 14. * s, TEXT, Align::Left);
                if g.start != 0 {
                    c.polyline(
                        &[
                            (rect.right() + 10. * s, y + 20. * s),
                            (l.view.right() - 12. * s, y + 20. * s),
                        ],
                        LINE,
                        s,
                    );
                }
            }
            for pos in l.visible(b.visible.len(), w.offset) {
                let r = l.item(pos, w.offset).inflate(3. * s);
                // 多处局部更新可能同时到达。使用原目标 DC 的真实区域，跳过
                // 上一项、当前项和底栏之间未失效的缩略图。
                if RectVisible(
                    target,
                    &RECT {
                        left: r.x.floor() as i32,
                        top: r.y.floor() as i32,
                        right: r.right().ceil() as i32,
                        bottom: r.bottom().ceil() as i32,
                    },
                )
                .as_bool()
                {
                    tile(w, &mut c, pos, s);
                }
            }
            let _ = RestoreDC(dc, state);
        }
    }
    if let Some(preview) = &w.preview {
        enlarged(w, preview, &mut c, s);
    } else {
        decorations(w, &mut c, s);
        if w.confirming {
            confirm(w, &mut c, s);
        }
    }
}

fn enlarged(w: &Window, preview: &super::Preview, c: &mut GdiCanvas, s: f32) {
    dim_background(w, c, 197);
    let width = w.layout.width as f32;
    let height = w.layout.height as f32;
    let bounds = Rect::new(24. * s, 20. * s, width - 48. * s, height - 76. * s);
    if let Some(frame) = preview
        .frame
        .as_ref()
        .or_else(|| w.cache.get(&preview.index)?.as_ref())
    {
        let rect = super::super::fit_rect(frame.width, frame.height, bounds);
        c.fill_round_rect(rect.inflate(2. * s), 2. * s, WHITE);
        unsafe {
            SetStretchBltMode(c.0, HALFTONE);
            let _ = SetBrushOrgEx(c.0, 0, 0, None);
            gdi_thumbnail(c.0, frame, bounds);
        }
    } else {
        c.text(
            if preview.loading {
                "正在加载预览…"
            } else {
                "无法预览"
            },
            bounds,
            18. * s,
            WHITE,
        );
    }
    let name = w.browser.entries[preview.index].name.replace('&', "&&");
    c.text(
        &name,
        Rect::new(20. * s, bounds.bottom() + 4. * s, width - 40. * s, 26. * s),
        15. * s,
        WHITE,
    );
    c.text(
        "松开结束预览",
        Rect::new(0., height - 28. * s, width, 20. * s),
        12. * s,
        Color(0xFFDDDDDD),
    );
}

fn dim_background(w: &Window, c: &mut GdiCanvas, opacity: u8) {
    unsafe {
        // 黑色的兼容位图拉伸到客户区，作为弹层遮罩。
        let dim = CreateCompatibleDC(Some(c.0));
        if !dim.is_invalid() {
            let bitmap = CreateCompatibleBitmap(c.0, 1, 1);
            if !bitmap.is_invalid() {
                let old = SelectObject(dim, bitmap.into());
                if !old.is_invalid() {
                    let _ = PatBlt(dim, 0, 0, 1, 1, BLACKNESS);
                    let blend = BLENDFUNCTION {
                        BlendOp: AC_SRC_OVER as u8,
                        SourceConstantAlpha: opacity,
                        ..Default::default()
                    };
                    let _ = AlphaBlend(
                        c.0,
                        0,
                        0,
                        w.layout.width,
                        w.layout.height,
                        dim,
                        0,
                        0,
                        1,
                        1,
                        blend,
                    );
                    SelectObject(dim, old);
                }
                let _ = DeleteObject(bitmap.into());
            }
            let _ = DeleteDC(dim);
        }
    }
}

fn confirm(w: &Window, c: &mut GdiCanvas, s: f32) {
    let (panel, cancel, delete) = w.layout.confirmation();
    dim_background(w, c, 75);
    c.fill_round_rect(panel, 4. * s, LINE);
    c.fill_round_rect(
        Rect::new(panel.x, panel.y + 48. * s, panel.w, panel.h - 48. * s),
        3. * s,
        WHITE,
    );
    c.text_in(
        "提示",
        Rect::new(panel.x + 25. * s, panel.y, 120. * s, 48. * s),
        16. * s,
        TEXT,
        Align::Left,
    );
    let (cx, cy) = (panel.right() - 30. * s, panel.y + 24. * s);
    for sign in [-1., 1.] {
        c.polyline(
            &[
                (cx - 6. * s, cy - 6. * s * sign),
                (cx + 6. * s, cy + 6. * s * sign),
            ],
            Color(0xFF808080),
            2.5 * s,
        );
    }
    let msg = format!(
        "确定从磁盘删除本页选中的 {} 个文件吗？",
        w.browser.selected.len()
    );
    c.text(
        &msg,
        Rect::new(panel.x, panel.y + 48. * s, panel.w, 181. * s),
        20. * s,
        TEXT,
    );
    for (hit, rect, label) in [
        (Hit::ConfirmDelete, delete, "是"),
        (Hit::CancelDelete, cancel, "否"),
    ] {
        if w.hover == hit {
            c.fill_round_rect(rect, 0., HOVER);
        }
        c.text(label, rect, 20. * s, TEXT);
    }
    c.polyline(&[(panel.x, delete.y), (panel.right(), delete.y)], LINE, s);
    c.polyline(
        &[(cancel.x, cancel.y), (cancel.x, cancel.bottom())],
        LINE,
        s,
    );
}

fn tile(w: &Window, c: &mut GdiCanvas, pos: usize, s: f32) {
    let b = &w.browser;
    let index = b.visible[pos];
    let entry = &b.entries[index];
    let r = w.layout.item(pos, w.offset);
    let cx = r.x + r.w / 2. + s;
    let photo = Rect::new(cx - 48. * s, r.y + 4. * s, 96. * s, 96. * s);
    let selected = b.selected.contains(&index);
    let hot = w.hover == Hit::Item(pos);
    if selected || (entry.kind.is_folder() && b.focus == Some(pos)) {
        c.fill_round_rect(r, 0., SELECTED);
    } else if hot || b.focus == Some(pos) {
        c.stroke_round_rect(r, 0., HIGHLIGHT, 2. * s);
    }
    let label = Rect::new(cx - 48. * s, photo.bottom() + 6. * s, 96. * s, 16. * s);
    if let Kind::Batch {
        images,
        videos,
        pdfs,
    } = entry.kind
    {
        folder(
            c,
            Rect::new(cx - 42. * s, photo.y + 5. * s, 84. * s, 82. * s),
            Color(0xFFF9BA22),
        );
        if let Some(Some(frame)) = w.cache.get(&index) {
            let bounds = Rect::new(cx - 29. * s, photo.bottom() - 51. * s, 65. * s, 45. * s);
            let image = super::super::fit_rect(frame.width, frame.height, bounds);
            c.fill_round_rect(image.inflate(3. * s), 2. * s, WHITE);
            c.stroke_round_rect(image.inflate(3. * s), 2. * s, Color(0xFFE4E4E4), s);
            unsafe {
                gdi_thumbnail(c.0, frame, bounds);
            }
        }
        c.text(&entry.name, label, 13. * s, TEXT);
        let count = b.filter.count(images, videos, pdfs);
        let unit = if (videos == 0 && pdfs == 0) || b.filter == Filter::Images {
            "张"
        } else {
            "项"
        };
        let checked = b.batch_selected(entry.time);
        let caption = if checked == 0 {
            format!("{count} {unit}")
        } else if count >= 100 || checked >= 100 {
            format!("已选 {checked}/{count}")
        } else {
            format!("{count} {unit} · 已选 {checked}")
        };
        c.text(
            &caption,
            Rect::new(label.x, label.bottom(), label.w, label.h),
            12. * s,
            if checked == 0 { DIM } else { CHECKED_TEXT },
        );
        return;
    }
    let mut preview = photo;
    if let Some(Some(frame)) = w.cache.get(&index) {
        // 4419 的缩略图底部对齐，不放大小图。
        let scale = (photo.w / frame.width as f32)
            .min(photo.h / frame.height as f32)
            .min(s);
        let (width, height) = (
            (frame.width as f32 * scale).round(),
            (frame.height as f32 * scale).round(),
        );
        preview = Rect::new(cx - width / 2., photo.bottom() - height, width, height);
        unsafe {
            gdi_thumbnail(c.0, frame, preview);
        }
    } else if entry.kind == Kind::Folder {
        folder(
            c,
            Rect::new(cx - 42. * s, photo.y + 5. * s, 84. * s, 82. * s),
            Color(0xFFF9BA22),
        );
    } else {
        let text = if w.cache.contains_key(&index) {
            "无法预览"
        } else {
            "…"
        };
        c.text(text, photo, 13. * s, DIM);
    }
    if entry.kind == Kind::Pdf {
        let tag = Rect::new(
            photo.right() - 33. * s,
            photo.bottom() - 18. * s,
            33. * s,
            18. * s,
        );
        c.fill_round_rect(tag, 3. * s, Color(0xFFCD4043));
        c.text("PDF", tag, 12. * s, WHITE);
    }
    if entry.kind == Kind::Video {
        let cy = preview.y + preview.h / 2.;
        let play = Rect::new(cx - 14. * s, cy - 14. * s, 28. * s, 28. * s);
        c.fill_ellipse(cx, cy, 14. * s, 14. * s, Color(0xFF555555));
        Icon::MediaPlay.draw(c, play.inflate(-5. * s), WHITE, TEXT, s);
    }
    if entry.kind != Kind::Folder {
        let x = photo.x + 2. * s;
        let y = photo.y + 2. * s;
        let mark = Rect::new(x, y, 16. * s, 16. * s);
        c.fill_round_rect(
            mark,
            2. * s,
            if selected {
                Color(0xFF464646)
            } else {
                Color(0xFF949CA1)
            },
        );
        c.fill_round_rect(mark.inflate(-s), s, WHITE);
        if selected {
            c.polyline(
                &[
                    (x + 5. * s, y + 9. * s),
                    (x + 7. * s, y + 11. * s),
                    (x + 12. * s, y + 6. * s),
                ],
                Color(0xFF3BAAF0),
                2. * s,
            );
        }
    } else {
        let checked = b.folder_selected(&entry.path);
        if checked > 0 {
            c.text(&entry.name.replace('&', "&&"), label, 12. * s, TEXT);
            c.text(
                &format!("已选 {checked} 项"),
                Rect::new(label.x, label.bottom(), label.w, label.h),
                12. * s,
                CHECKED_TEXT,
            );
            return;
        }
    }
    c.two_line_label(&entry.name, label, 12. * s, TEXT);
}
