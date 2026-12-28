//! 固定栏独立保留像素。只在内容改变时用主窗口同款 Canvas 重画。
//! Direct2D 无法创建或提交时，按完全相同的坐标回退到 GDI。
use super::buffer::Buffer;
use super::{Filter, HEADER, Hit, RAIL, Window};
use crate::canvas::Canvas;
use crate::render_canvas::{D2dCanvas, GdiCanvas, TextFormats};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct2D::{Common::*, *};
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::*;
use windows::core::{Interface, Result};
use windows_numerics::Matrix3x2;

struct Direct {
    target: ID2D1DCRenderTarget,
    ctx: ID2D1DeviceContext,
    write: IDWriteFactory,
    formats: TextFormats,
}

impl Direct {
    fn new() -> Result<Self> {
        unsafe {
            let factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let target = factory.CreateDCRenderTarget(&D2D1_RENDER_TARGET_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_IGNORE,
                },
                dpiX: 96.,
                dpiY: 96.,
                ..Default::default()
            })?;
            Ok(Self {
                ctx: target.cast()?,
                target,
                write: DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?,
                formats: TextFormats::default(),
            })
        }
    }

    fn draw(
        &mut self,
        dc: HDC,
        bounds: RECT,
        scale: i32,
        draw: impl Fn(&mut dyn Canvas),
    ) -> Result<()> {
        let size = RECT {
            left: 0,
            top: 0,
            right: (bounds.right - bounds.left) * scale,
            bottom: (bounds.bottom - bounds.top) * scale,
        };
        unsafe {
            self.target.BindDC(dc, &size)?;
            self.ctx.BeginDraw();
            self.ctx.SetTransform(&Matrix3x2 {
                M11: scale as f32,
                M22: scale as f32,
                M31: (-bounds.left * scale) as f32,
                M32: (-bounds.top * scale) as f32,
                ..Default::default()
            });
            self.ctx.Clear(Some(&D2D1_COLOR_F {
                r: 1.,
                g: 1.,
                b: 1.,
                a: 1.,
            }));
            draw(&mut D2dCanvas {
                ctx: &self.ctx,
                write: &self.write,
                formats: &mut self.formats,
                brushes: Default::default(),
            });
            self.ctx.EndDraw(None, None)
        }
    }
}

#[derive(PartialEq, Eq)]
enum Content {
    Header(bool),
    Rail(Option<usize>, Option<usize>, i32),
    Footer(Hit, Filter, bool, bool, usize, usize, usize),
}

#[derive(Default)]
struct Layer {
    cache: Buffer,
    key: Option<(RECT, i32, i32, Content)>,
}

impl Layer {
    fn paint(
        &mut self,
        direct: &mut Option<Direct>,
        dc: HDC,
        bounds: RECT,
        key: (i32, i32, Content),
        draw: impl Fn(&mut dyn Canvas),
    ) {
        let (dpi, scale, content) = key;
        let key = (bounds, dpi, scale, content);
        unsafe {
            if !RectVisible(dc, &bounds).as_bool() {
                return;
            }
            let width = bounds.right - bounds.left;
            let height = bounds.bottom - bounds.top;
            if width <= 0 || height <= 0 {
                return;
            }
            if self.key.as_ref() != Some(&key) {
                self.key = None;
                if self.cache.prepare(dc, width, height, scale == 2) {
                    let src = self.cache.dc;
                    let rendered = direct
                        .as_mut()
                        .is_some_and(|d| d.draw(src, bounds, scale, &draw).is_ok());
                    if !rendered {
                        *direct = None;
                        let state = SaveDC(src);
                        if state != 0 {
                            let _ = PatBlt(src, 0, 0, width * scale, height * scale, WHITENESS);
                            SetMapMode(src, MM_ANISOTROPIC);
                            let _ = SetWindowExtEx(src, 1, 1, None);
                            let _ = SetViewportExtEx(src, scale, scale, None);
                            let _ = SetWindowOrgEx(src, bounds.left, bounds.top, None);
                            draw(&mut GdiCanvas(src));
                            let _ = RestoreDC(src, state);
                            self.key = Some(key);
                        }
                    } else {
                        self.key = Some(key);
                    }
                }
            }
            // 源 DC 使用物理像素，目标 DC 可能为两倍映射，两个区域的物理尺寸相同。
            if self.key.is_some()
                && StretchBlt(
                    dc,
                    bounds.left,
                    bounds.top,
                    width,
                    height,
                    Some(self.cache.dc),
                    0,
                    0,
                    width * scale,
                    height * scale,
                    SRCCOPY,
                )
                .as_bool()
            {
                return;
            }
            let state = SaveDC(dc);
            if state != 0 {
                IntersectClipRect(dc, bounds.left, bounds.top, bounds.right, bounds.bottom);
                draw(&mut GdiCanvas(dc));
                let _ = RestoreDC(dc, state);
            }
        }
    }
}

#[derive(Default)]
pub struct Layers {
    direct: std::cell::OnceCell<Option<Direct>>,
    header: Layer,
    rail: Layer,
    footer: Layer,
}

impl Layers {
    pub fn drives_changed(&mut self) {
        self.rail.key = None;
    }

    pub(super) fn paint(&mut self, w: &Window, dc: HDC, scale: i32) {
        let l = &w.layout;
        let s = l.dpi as f32 / 96.;
        let top = l.px(HEADER);
        let left = l.px(RAIL + 1);
        let footer = l.view.bottom() as i32;
        self.direct.get_or_init(|| Direct::new().ok());
        let direct = self.direct.get_mut().unwrap();
        self.header.paint(
            direct,
            dc,
            RECT {
                left: 0,
                top: 0,
                right: l.width,
                bottom: top,
            },
            (l.dpi, scale, Content::Header(w.hover == Hit::Close)),
            |c| super::header(w, c, s),
        );
        let active = super::active_place(w);
        let hot = if let Hit::Place(i) = w.hover {
            Some(i)
        } else {
            None
        };
        self.rail.paint(
            direct,
            dc,
            RECT {
                left: 0,
                top,
                right: left,
                bottom: l.height,
            },
            (l.dpi, scale, Content::Rail(active, hot, w.place_offset)),
            |c| super::rail(w, c, s),
        );
        if w.preview.is_none() {
            let b = &w.browser;
            let hot = match w.hover {
                Hit::All | Hit::Delete | Hit::Accept => w.hover,
                _ => Hit::Blank,
            };
            self.footer.paint(
                direct,
                dc,
                RECT {
                    left,
                    top: footer,
                    right: l.width,
                    bottom: l.height,
                },
                (
                    l.dpi,
                    scale,
                    Content::Footer(
                        hot,
                        b.filter,
                        b.by_source,
                        w.album(),
                        b.selection_count(),
                        b.selected.len(),
                        b.file_count,
                    ),
                ),
                |c| super::footer(w, c, s),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cached_bar_reuses_pixels_and_can_fall_back() {
        let mut target = Buffer::default();
        unsafe {
            let screen = GetDC(None);
            let ready = target.prepare(screen, 120, 60, false);
            ReleaseDC(None, screen);
            assert!(ready);
        }
        let bounds = RECT {
            left: 10,
            top: 30,
            right: 110,
            bottom: 60,
        };
        let mut direct = Direct::new().ok();
        for _ in 0..2 {
            let mut layer = Layer::default();
            let draws = std::cell::Cell::new(0);
            for hot in [false, false, true] {
                layer.paint(
                    &mut direct,
                    target.dc,
                    bounds,
                    (96, 1, Content::Header(hot)),
                    |c| {
                        draws.set(draws.get() + 1);
                        c.fill_round_rect(
                            crate::canvas::Rect::new(10., 30., 100., 30.),
                            0.,
                            crate::canvas::Color(0xff0077ff),
                        );
                    },
                );
                assert_eq!(unsafe { GetPixel(target.dc, 85, 51).0 }, 0xff7700);
            }
            assert_eq!(draws.get(), 2);
            eprintln!("Direct2D cache active: {}", direct.is_some());
            direct = None;
        }
    }
}
