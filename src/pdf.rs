//! 使用 Windows 自带的 PDF 渲染器。所有调用都在后台线程上执行。
use crate::storage::Pixels;
use std::io;
use std::path::Path;

/// 页面仍按矢量原稿渲染，缩略图和教学画面使用不同的目标尺寸。
pub(crate) const PAGE_SIDE: u32 = 2560;

pub(crate) fn inspect(path: &Path) -> io::Result<(u32, u32, u32)> {
    native::with_page(path, 0, |count, page| {
        let (w, h) = page.dimensions(PAGE_SIDE, PAGE_SIDE)?;
        Ok((count, w, h))
    })
}

pub(crate) fn render(path: &Path, index: u32, w: u32, h: u32) -> io::Result<Pixels> {
    native::with_page(path, index, |_, page| page.pixels(w, h))
}

pub(crate) fn png(path: &Path, index: u32) -> io::Result<Vec<u8>> {
    use image::ImageEncoder;
    let mut pixels = render(path, index, PAGE_SIDE, PAGE_SIDE)?;
    for pixel in pixels.data.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(
            &pixels.data,
            pixels.width,
            pixels.height,
            image::ExtendedColorType::Rgba8,
        )
        .map_err(io::Error::other)?;
    Ok(bytes)
}

/// 两个方向和颜色都不同的页面，验证页码、尺寸与颜色通道。
#[cfg(all(test, not(target_vendor = "win7")))]
pub(crate) fn fixture(path: &Path) {
    use std::fmt::Write;
    let mut pdf = "%PDF-1.4\n".to_owned();
    let mut offsets = vec![];
    let stream = |paint: &str| format!("<< /Length {} >>\nstream\n{paint}\nendstream", paint.len());
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R 5 0 R] /Count 2 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 400] /Resources << >> /Contents 4 0 R >>"
            .to_owned(),
        stream("1 0 0 rg 0 0 200 400 re f"),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 200] /Resources << >> /Contents 6 0 R >>"
            .to_owned(),
        stream("0 0 1 rg 0 0 400 200 re f"),
    ];
    for (i, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        writeln!(pdf, "{} 0 obj\n{object}\nendobj", i + 1).unwrap();
    }
    let xref = pdf.len();
    pdf.push_str("xref\n0 7\n0000000000 65535 f \n");
    for offset in offsets {
        writeln!(pdf, "{offset:010} 00000 n ").unwrap();
    }
    writeln!(
        pdf,
        "trailer\n<< /Size 7 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF"
    )
    .unwrap();
    std::fs::write(path, pdf).unwrap();
}

#[cfg(all(test, not(target_vendor = "win7")))]
#[test]
fn pdf_renders_mixed_orientations_and_exports_the_requested_page() {
    let path = std::env::temp_dir().join(format!("课件-{}.PDF", std::process::id()));
    fixture(&path);
    assert_eq!(inspect(&path).unwrap(), (2, PAGE_SIDE / 2, PAGE_SIDE));
    let first = render(&path, 0, 120, 80).unwrap();
    assert_eq!((first.width, first.height), (40, 80));
    assert_eq!(&first.data[400..404], &[0, 0, 255, 255]);
    let second = render(&path, 1, 120, 80).unwrap();
    assert_eq!((second.width, second.height), (120, 60));
    assert_eq!(&second.data[400..404], &[255, 0, 0, 255]);
    assert!(render(&path, 2, 120, 80).is_err());
    let png = png(&path, 1).unwrap();
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    std::fs::remove_file(path).unwrap();
}

#[cfg(not(target_vendor = "win7"))]
mod native {
    use super::*;
    use windows::Data::Pdf::{PdfDocument, PdfPage};
    use windows::Storage::Streams::IRandomAccessStream;
    use windows::Win32::Foundation::{HMODULE, POINT};
    use windows::Win32::Graphics::Direct2D::Common::{D2D_COLOR_F, D2D_RECT_F};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::{Common::*, IDXGIDevice, IDXGISurface};
    use windows::Win32::System::WinRT::CreateRandomAccessStreamOnFile;
    use windows::Win32::System::WinRT::Pdf::{PDF_RENDER_PARAMS, PdfCreateRenderer};
    use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
    use windows::core::HSTRING;
    use windows::core::Interface;

    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { RoUninitialize() }
        }
    }

    pub(super) struct Page(PdfPage);
    impl Drop for Page {
        fn drop(&mut self) {
            let _ = self.0.Close();
        }
    }

    pub(super) fn with_page<T>(
        path: &Path,
        index: u32,
        read: impl FnOnce(u32, &Page) -> io::Result<T>,
    ) -> io::Result<T> {
        unsafe { RoInitialize(RO_INIT_MULTITHREADED) }?;
        let _apartment = Apartment;
        let path = std::path::absolute(path)?;
        // 直接打开只读的桌面文件流，处理便携版、中文目录和管理员账户的本地文件。
        let file: IRandomAccessStream =
            unsafe { CreateRandomAccessStreamOnFile(&HSTRING::from(path.as_os_str()), 0) }
                .map_err(|e| io::Error::other(format!("无法读取 PDF 文件：{e}")))?;
        let doc = PdfDocument::LoadFromStreamAsync(&file)
            .map_err(|e| io::Error::other(format!("无法启动系统 PDF 阅读器：{e}")))?
            .join()
            .map_err(|e| {
                crate::diagnostic!("打开 PDF 失败：{e}");
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "PDF 无法打开，请检查文件是否损坏或需要密码",
                )
            })?;
        let count = doc.PageCount()?;
        if index >= count {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "PDF 中没有这一页",
            ));
        }
        let page = Page(doc.GetPage(index)?);
        read(count, &page)
    }

    impl Page {
        pub(super) fn dimensions(&self, w: u32, h: u32) -> io::Result<(u32, u32)> {
            let size = self.0.Size()?;
            let (x, y) = (size.Width, size.Height);
            if !(x.is_finite() && y.is_finite() && x > 0. && y > 0. && w > 0 && h > 0) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "PDF 页面尺寸无效",
                ));
            }
            let ratio = (w as f64 / x as f64).min(h as f64 / y as f64);
            Ok((
                ((x as f64 * ratio).round() as u32).clamp(1, w),
                ((y as f64 * ratio).round() as u32).clamp(1, h),
            ))
        }

        pub(super) fn pixels(&self, w: u32, h: u32) -> io::Result<Pixels> {
            let (width, height) = self.dimensions(w, h)?;
            let size = self.0.Size()?;
            let params = PDF_RENDER_PARAMS {
                SourceRect: D2D_RECT_F {
                    left: 0.,
                    top: 0.,
                    right: size.Width,
                    bottom: size.Height,
                },
                DestinationWidth: width,
                DestinationHeight: height,
                BackgroundColor: D2D_COLOR_F {
                    r: 1.,
                    g: 1.,
                    b: 1.,
                    a: 1.,
                },
                IgnoreHighContrast: true,
            };
            // 系统流式渲染器会将 D3D 设备保留到 DLL 卸载，退出时可能触发
            // DXGI_ERROR_INVALID_CALL。让渲染器和设备都在当前页的工作线程上释放。
            unsafe {
                let mut device = None;
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_WARP,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    None,
                )?;
                let device = device.ok_or_else(|| io::Error::other("无法创建 PDF 绘图设备"))?;
                let context = device.GetImmediateContext()?;
                let renderer = PdfCreateRenderer(&device.cast::<IDXGIDevice>()?)?;
                let texture = |desc: D3D11_TEXTURE2D_DESC| -> io::Result<ID3D11Texture2D> {
                    let mut result = None;
                    device.CreateTexture2D(&desc, None, Some(&mut result))?;
                    result.ok_or_else(|| io::Error::other("无法创建 PDF 绘图表面"))
                };
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
                    ..Default::default()
                };
                let target = texture(desc)?;
                renderer.RenderPageToSurface(
                    &self.0,
                    &target.cast::<IDXGISurface>()?,
                    POINT::default(),
                    Some(&params),
                )?;
                let read = texture(D3D11_TEXTURE2D_DESC {
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    ..desc
                })?;
                context.CopyResource(&read, &target);
                let row = width as usize * 4;
                let mut data = Vec::with_capacity(row * height as usize);
                let mut map = D3D11_MAPPED_SUBRESOURCE::default();
                context.Map(&read, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
                // 映射的行尾可能有填充，应用内统一使用紧凑 BGRA。
                for y in 0..height as usize {
                    data.extend_from_slice(std::slice::from_raw_parts(
                        map.pData.cast::<u8>().add(y * map.RowPitch as usize),
                        row,
                    ));
                }
                context.Unmap(&read, 0);
                Ok(Pixels {
                    data,
                    width,
                    height,
                })
            }
        }
    }
}

// 兼容版不链接 WinRT，旧系统仍可正常使用图片和视频功能。
#[cfg(target_vendor = "win7")]
mod native {
    use super::*;
    pub(super) struct Page;
    fn unavailable() -> io::Error {
        io::Error::new(io::ErrorKind::Unsupported, "Windows 7 兼容版不支持 PDF")
    }
    pub(super) fn with_page<T>(
        _: &Path,
        _: u32,
        _: impl FnOnce(u32, &Page) -> io::Result<T>,
    ) -> io::Result<T> {
        Err(unavailable())
    }
    impl Page {
        pub(super) fn dimensions(&self, _: u32, _: u32) -> io::Result<(u32, u32)> {
            Err(unavailable())
        }
        pub(super) fn pixels(&self, _: u32, _: u32) -> io::Result<Pixels> {
            Err(unavailable())
        }
    }
}
