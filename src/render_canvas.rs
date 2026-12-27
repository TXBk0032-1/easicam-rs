//! Native drawing adapters used by the toolbar and image-coordinate ink layers.
use crate::canvas::{Align, Canvas, Color, Rect};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use windows::Win32::Foundation::{COLORREF, POINT, RECT, SIZE};
use windows::Win32::Graphics::Direct2D::{Common::*, *};
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Gdi::*;
use windows::core::{PCWSTR, w};
use windows_numerics::Vector2;

pub fn rect(r: Rect) -> D2D_RECT_F {
    D2D_RECT_F {
        left: r.x,
        top: r.y,
        right: r.right(),
        bottom: r.bottom(),
    }
}

pub type TextFormats = HashMap<(u32, Align), IDWriteTextFormat>;
pub(crate) type Brushes = Rc<RefCell<HashMap<u32, ID2D1SolidColorBrush>>>;

pub struct D2dCanvas<'a> {
    pub ctx: &'a ID2D1DeviceContext,
    pub write: &'a IDWriteFactory,
    pub formats: &'a mut TextFormats,
    pub(crate) brushes: Brushes,
}

fn rounded_rect(r: Rect, radius: f32) -> D2D1_ROUNDED_RECT {
    D2D1_ROUNDED_RECT {
        rect: rect(r),
        radiusX: radius,
        radiusY: radius,
    }
}

fn ellipse(x: f32, y: f32, rx: f32, ry: f32) -> D2D1_ELLIPSE {
    D2D1_ELLIPSE {
        point: Vector2 { X: x, Y: y },
        radiusX: rx,
        radiusY: ry,
    }
}

impl D2dCanvas<'_> {
    fn brush(&self, c: Color) -> Option<ID2D1SolidColorBrush> {
        if let Some(brush) = self.brushes.borrow().get(&c.0) {
            return Some(brush.clone());
        }
        unsafe {
            let brush = self
                .ctx
                .CreateSolidColorBrush(
                    &D2D1_COLOR_F {
                        r: c.r() as f32 / 255.0,
                        g: c.g() as f32 / 255.0,
                        b: c.b() as f32 / 255.0,
                        a: c.a() as f32 / 255.0,
                    },
                    None,
                )
                .ok()?;
            let mut brushes = self.brushes.borrow_mut();
            if brushes.len() >= 64 {
                brushes.clear();
            }
            brushes.insert(c.0, brush.clone());
            Some(brush)
        }
    }
}

impl D2dCanvas<'_> {
    fn fill_contours(&mut self, contours: &[Vec<(f32, f32)>], color: Color, mode: D2D1_FILL_MODE) {
        if let Some(geometry) = self.path_geometry(contours, mode) {
            self.fill_geometry(&geometry, color);
        }
    }

    pub(crate) fn path_geometry(
        &self,
        contours: &[Vec<(f32, f32)>],
        mode: D2D1_FILL_MODE,
    ) -> Option<ID2D1PathGeometry> {
        unsafe {
            let geometry = self
                .ctx
                .GetFactory()
                .and_then(|factory| factory.CreatePathGeometry())
                .ok()?;
            let sink = geometry.Open().ok()?;
            sink.SetFillMode(mode);
            for contour in contours.iter().filter(|contour| contour.len() >= 3) {
                sink.BeginFigure(
                    Vector2 {
                        X: contour[0].0,
                        Y: contour[0].1,
                    },
                    D2D1_FIGURE_BEGIN_FILLED,
                );
                let points: Vec<_> = contour[1..]
                    .iter()
                    .map(|&(x, y)| Vector2 { X: x, Y: y })
                    .collect();
                sink.AddLines(&points);
                sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            }
            sink.Close().ok()?;
            Some(geometry)
        }
    }

    pub(crate) fn fill_geometry(&self, geometry: &ID2D1Geometry, color: Color) {
        if let Some(brush) = self.brush(color) {
            unsafe { self.ctx.FillGeometry(geometry, &brush, None) };
        }
    }
}

impl Canvas for D2dCanvas<'_> {
    fn fill_path(&mut self, contours: &[Vec<(f32, f32)>], color: Color) {
        self.fill_contours(contours, color, D2D1_FILL_MODE_ALTERNATE);
    }
    fn fill_union(&mut self, contours: &[Vec<(f32, f32)>], color: Color) {
        self.fill_contours(contours, color, D2D1_FILL_MODE_WINDING);
    }
    fn fill_round_rect(&mut self, r: Rect, radius: f32, c: Color) {
        if let Some(b) = self.brush(c) {
            unsafe {
                self.ctx.FillRoundedRectangle(&rounded_rect(r, radius), &b);
            }
        }
    }
    fn stroke_round_rect(&mut self, r: Rect, radius: f32, c: Color, width: f32) {
        if let Some(b) = self.brush(c) {
            unsafe {
                self.ctx
                    .DrawRoundedRectangle(&rounded_rect(r, radius), &b, width, None);
            }
        }
    }
    fn fill_ellipse(&mut self, cx: f32, cy: f32, rx: f32, ry: f32, c: Color) {
        if let Some(b) = self.brush(c) {
            unsafe { self.ctx.FillEllipse(&ellipse(cx, cy, rx, ry), &b) }
        }
    }
    fn stroke_ellipse(&mut self, cx: f32, cy: f32, rx: f32, ry: f32, c: Color, width: f32) {
        if let Some(b) = self.brush(c) {
            unsafe {
                self.ctx
                    .DrawEllipse(&ellipse(cx, cy, rx, ry), &b, width, None)
            }
        }
    }
    fn polyline(&mut self, pts: &[(f32, f32)], c: Color, width: f32) {
        if let Some(b) = self.brush(c) {
            unsafe {
                for p in pts.windows(2) {
                    self.ctx.DrawLine(
                        Vector2 {
                            X: p[0].0,
                            Y: p[0].1,
                        },
                        Vector2 {
                            X: p[1].0,
                            Y: p[1].1,
                        },
                        &b,
                        width,
                        None,
                    );
                }
                for &(x, y) in pts {
                    self.ctx
                        .FillEllipse(&ellipse(x, y, width / 2., width / 2.), &b);
                }
            }
        }
    }
    fn text(&mut self, s: &str, r: Rect, size: f32, c: Color) {
        self.text_in(s, r, size, c, Align::Center);
    }
    fn text_in(&mut self, s: &str, r: Rect, size: f32, c: Color, align: Align) {
        let key = ((size * 10.0).round() as u32, align);
        if !self.formats.contains_key(&key) {
            if self.formats.len() >= 128 {
                self.formats.clear();
            }
            unsafe {
                if let Ok(f) = self.write.CreateTextFormat(
                    w!("Microsoft YaHei UI"),
                    None,
                    DWRITE_FONT_WEIGHT_NORMAL,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    w!("zh-CN"),
                ) {
                    let _ = f.SetTextAlignment(match align {
                        Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
                        Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
                        Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
                    });
                    let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
                    let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
                    self.formats.insert(key, f);
                }
            }
        }
        if let (Some(f), Some(b)) = (self.formats.get(&key), self.brush(c)) {
            unsafe {
                self.ctx.DrawText(
                    &s.encode_utf16().collect::<Vec<_>>(),
                    f,
                    &rect(r),
                    &b,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            }
        }
    }
    fn stroke_path(&mut self, pts: &[(f32, f32)], c: Color, width: f32) {
        if pts.len() < 2 {
            if let Some(&(x, y)) = pts.first() {
                self.fill_ellipse(x, y, width / 2.0, width / 2.0, c);
            }
            return;
        }
        let Some(brush) = self.brush(c) else {
            return;
        };
        unsafe {
            let Ok(factory) = self.ctx.GetFactory() else {
                return;
            };
            let round = D2D1_STROKE_STYLE_PROPERTIES {
                startCap: D2D1_CAP_STYLE_ROUND,
                endCap: D2D1_CAP_STYLE_ROUND,
                dashCap: D2D1_CAP_STYLE_ROUND,
                lineJoin: D2D1_LINE_JOIN_ROUND,
                miterLimit: 10.0,
                dashStyle: D2D1_DASH_STYLE_SOLID,
                dashOffset: 0.0,
            };
            let (Ok(style), Ok(geometry)) = (
                factory.CreateStrokeStyle(&round, None),
                factory.CreatePathGeometry(),
            ) else {
                return;
            };
            let Ok(sink) = geometry.Open() else {
                return;
            };
            sink.BeginFigure(
                Vector2 {
                    X: pts[0].0,
                    Y: pts[0].1,
                },
                D2D1_FIGURE_BEGIN_HOLLOW,
            );
            let rest: Vec<_> = pts[1..]
                .iter()
                .map(|&(x, y)| Vector2 { X: x, Y: y })
                .collect();
            sink.AddLines(&rest);
            sink.EndFigure(D2D1_FIGURE_END_OPEN);
            if sink.Close().is_ok() {
                self.ctx.DrawGeometry(&geometry, &brush, width, &style);
            }
        }
    }
    fn push_opacity(&mut self, opacity: f32) {
        let params = D2D1_LAYER_PARAMETERS1 {
            contentBounds: D2D_RECT_F {
                left: -f32::MAX,
                top: -f32::MAX,
                right: f32::MAX,
                bottom: f32::MAX,
            },
            geometricMask: std::mem::ManuallyDrop::new(None),
            maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
            maskTransform: windows_numerics::Matrix3x2::identity(),
            opacity: opacity.clamp(0.0, 1.0),
            opacityBrush: std::mem::ManuallyDrop::new(None),
            layerOptions: D2D1_LAYER_OPTIONS1_NONE,
        };
        unsafe { self.ctx.PushLayer(&params, None::<&ID2D1Layer>) }
    }
    fn pop_opacity(&mut self) {
        unsafe { self.ctx.PopLayer() }
    }
}

pub struct GdiCanvas(pub HDC);
fn rgb(c: Color) -> COLORREF {
    COLORREF(c.r() as u32 | (c.g() as u32) << 8 | (c.b() as u32) << 16)
}
impl GdiCanvas {
    fn shape(&self, c: Color, width: Option<f32>, f: impl FnOnce(HDC)) {
        unsafe {
            let c = if c.a() < 255 {
                c.over(crate::theme::PANEL.over(Color(0xFF1B1B1B)))
            } else {
                c
            };
            // 填充只创建画刷，描边只创建画笔。另一项使用系统空对象，不能释放。
            let (owned, empty) = match width {
                Some(w) => (
                    HGDIOBJ(CreatePen(PS_SOLID, w.round().max(1.) as i32, rgb(c)).0),
                    NULL_BRUSH,
                ),
                None => (HGDIOBJ(CreateSolidBrush(rgb(c)).0), NULL_PEN),
            };
            if owned.is_invalid() {
                return;
            }
            let previous = SelectObject(self.0, owned);
            let other = SelectObject(self.0, GetStockObject(empty));
            if !previous.is_invalid() && !other.is_invalid() {
                f(self.0);
            }
            if !other.is_invalid() {
                SelectObject(self.0, other);
            }
            if !previous.is_invalid() {
                SelectObject(self.0, previous);
            }
            let _ = DeleteObject(owned);
        }
    }

    fn rounded_rect(&self, r: Rect, rad: f32, c: Color, width: Option<f32>) {
        self.shape(c, width, |h| unsafe {
            let diameter = (rad * 2.) as i32;
            let _ = RoundRect(
                h,
                r.x as i32,
                r.y as i32,
                r.right() as i32,
                r.bottom() as i32,
                diameter,
                diameter,
            );
        });
    }

    fn ellipse(&self, x: f32, y: f32, rx: f32, ry: f32, c: Color, width: Option<f32>) {
        self.shape(c, width, |h| unsafe {
            let _ = Ellipse(
                h,
                (x - rx) as i32,
                (y - ry) as i32,
                (x + rx) as i32,
                (y + ry) as i32,
            );
        });
    }

    fn fill_contours(
        &mut self,
        contours: &[Vec<(f32, f32)>],
        color: Color,
        mode: CREATE_POLYGON_RGN_MODE,
    ) {
        self.shape(color, None, |hdc| unsafe {
            let previous = SetPolyFillMode(hdc, mode);
            if BeginPath(hdc).as_bool() {
                for contour in contours.iter().filter(|contour| contour.len() >= 3) {
                    let _ = MoveToEx(
                        hdc,
                        contour[0].0.round() as i32,
                        contour[0].1.round() as i32,
                        None,
                    );
                    for &(x, y) in &contour[1..] {
                        let _ = LineTo(hdc, x.round() as i32, y.round() as i32);
                    }
                    let _ = CloseFigure(hdc);
                }
                let _ = EndPath(hdc);
                let _ = FillPath(hdc);
            }
            SetPolyFillMode(hdc, CREATE_POLYGON_RGN_MODE(previous));
        });
    }
}

impl Canvas for GdiCanvas {
    fn fill_path(&mut self, contours: &[Vec<(f32, f32)>], color: Color) {
        self.fill_contours(contours, color, ALTERNATE);
    }
    fn fill_union(&mut self, contours: &[Vec<(f32, f32)>], color: Color) {
        self.fill_contours(contours, color, WINDING);
    }
    fn fill_round_rect(&mut self, r: Rect, rad: f32, c: Color) {
        self.rounded_rect(r, rad, c, None);
    }
    fn stroke_round_rect(&mut self, r: Rect, rad: f32, c: Color, w: f32) {
        self.rounded_rect(r, rad, c, Some(w));
    }
    fn fill_ellipse(&mut self, x: f32, y: f32, rx: f32, ry: f32, c: Color) {
        self.ellipse(x, y, rx, ry, c, None);
    }
    fn stroke_ellipse(&mut self, x: f32, y: f32, rx: f32, ry: f32, c: Color, w: f32) {
        self.ellipse(x, y, rx, ry, c, Some(w));
    }
    fn polyline(&mut self, p: &[(f32, f32)], c: Color, w: f32) {
        self.shape(c, Some(w), |h| unsafe {
            let _ = Polyline(
                h,
                &p.iter()
                    .map(|&(x, y)| POINT {
                        x: x as i32,
                        y: y as i32,
                    })
                    .collect::<Vec<_>>(),
            );
        });
        for &(x, y) in p {
            self.fill_ellipse(x, y, w / 2.0, w / 2.0, c);
        }
    }
    fn text(&mut self, s: &str, r: Rect, size: f32, c: Color) {
        self.text_in(s, r, size, c, Align::Center);
    }
    fn text_in(&mut self, s: &str, r: Rect, size: f32, c: Color, align: Align) {
        // 空编辑框没有可绘制的字符。空 Vec 的指针不能用作 Win32 字符串地址。
        if s.is_empty() || r.w <= 0. || r.h <= 0. {
            return;
        }
        let alignment = match align {
            Align::Left => DT_LEFT,
            Align::Center => DT_CENTER,
            Align::Right => DT_RIGHT,
        };
        self.draw_label(s, r, size, c, alignment, false);
    }
}

impl GdiCanvas {
    /// 以实际选入的字体测量文件名。第一行完整换行，第二行才允许省略。
    pub(crate) fn two_line_label(&self, s: &str, line: Rect, size: f32, c: Color) {
        if !s.is_empty() && line.w > 0. && line.h > 0. {
            self.draw_label(s, line, size, c, DT_CENTER | DT_NOPREFIX, true);
        }
    }

    fn draw_label(
        &self,
        s: &str,
        r: Rect,
        size: f32,
        c: Color,
        alignment: DRAW_TEXT_FORMAT,
        wrap: bool,
    ) {
        let mut text = s.encode_utf16().collect::<Vec<_>>();
        unsafe {
            let font = CreateFontW(
                -(size.round() as i32),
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
            let old = SelectObject(self.0, HGDIOBJ(font.0));
            let bg = SetBkMode(self.0, TRANSPARENT);
            let color = SetTextColor(self.0, rgb(c));
            let mut rc = RECT {
                left: r.x as i32,
                top: r.y as i32,
                right: r.right() as i32,
                bottom: r.bottom() as i32,
            };
            let flags = alignment | DT_VCENTER | DT_SINGLELINE;
            let mut rest = text.as_mut_slice();
            if wrap {
                let mut fit = 0;
                if GetTextExtentExPointW(
                    self.0,
                    PCWSTR(rest.as_ptr()),
                    rest.len() as i32,
                    rc.right - rc.left,
                    Some(&mut fit),
                    None,
                    &mut SIZE::default(),
                )
                .as_bool()
                    && fit > 0
                    && (fit as usize) < rest.len()
                {
                    let mut cut = fit as usize;
                    // UTF-16 的代理对不能被拆到两行。
                    if (0xdc00..=0xdfff).contains(&rest[cut]) {
                        cut -= 1;
                    }
                    if cut > 0 {
                        let (first, second) = rest.split_at_mut(cut);
                        DrawTextW(self.0, first, &mut rc, flags);
                        rest = second;
                        rc.top = rc.bottom;
                        rc.bottom = (r.bottom() + r.h) as i32;
                    }
                }
            }
            DrawTextW(self.0, rest, &mut rc, flags | DT_END_ELLIPSIS);
            SetTextColor(self.0, color);
            SetBkMode(self.0, BACKGROUND_MODE(bg as u32));
            SelectObject(self.0, old);
            let _ = DeleteObject(HGDIOBJ(font.0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gdi_fill_and_stroke_restore_original_pen_and_brush() {
        unsafe {
            let dc = CreateCompatibleDC(None);
            assert!(!dc.is_invalid());
            let current = || {
                (
                    GetCurrentObject(dc, OBJ_PEN),
                    GetCurrentObject(dc, OBJ_BRUSH),
                )
            };
            let original = current();
            let canvas = GdiCanvas(dc);
            for width in [None, Some(2.), None] {
                canvas.shape(Color(0xff123456), width, |_| {
                    let (pen, brush) = current();
                    assert_eq!(pen == GetStockObject(NULL_PEN), width.is_none());
                    assert_eq!(brush == GetStockObject(NULL_BRUSH), width.is_some());
                });
                assert_eq!(current(), original);
            }
            assert!(DeleteDC(dc).as_bool());
        }
    }
}
