//! 使用 Windows 自带的 PDF 渲染器。所有调用都在后台线程上执行。
use crate::storage::Pixels;
use std::io;
use std::path::Path;

/// 页面仍按矢量原稿渲染，缩略图和教学画面使用不同的目标尺寸。
pub(crate) const PAGE_SIDE: u32 = 2560;

#[cfg(not(target_vendor = "win7"))]
pub(crate) use native::{CacheGuard, cache, trim};

#[cfg(target_vendor = "win7")]
pub(crate) struct CacheGuard;
#[cfg(target_vendor = "win7")]
pub(crate) fn cache() -> CacheGuard {
    CacheGuard
}
#[cfg(target_vendor = "win7")]
pub(crate) fn trim() {}
pub(crate) fn inspect(path: &Path) -> io::Result<(u32, u32, u32)> {
    native::with_page(path, 0, |count, page| {
        let (w, h) = page.dimensions(PAGE_SIDE, PAGE_SIDE)?;
        Ok((count, w, h))
    })
}

pub(crate) fn render(path: &Path, index: u32, w: u32, h: u32) -> io::Result<Pixels> {
    native::render(path, index, w, h)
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
#[path = "pdf/native.rs"]
mod native;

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
    }
    pub(super) fn render(_: &Path, _: u32, _: u32, _: u32) -> io::Result<Pixels> {
        Err(unavailable())
    }
}
