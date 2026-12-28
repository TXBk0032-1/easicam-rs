//! Windows PDF 页面、纹理和文档缓存，所有 COM 对象都在使用它们的线程上释放。
use super::*;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Mutex, mpsc};
use std::time::{Duration, SystemTime};
use windows::Data::Pdf::{PdfDocument, PdfPage};
use windows::Storage::Streams::{
    IRandomAccessStream, InMemoryRandomAccessStream, RandomAccessStream,
};
use windows::Win32::Foundation::{HMODULE, POINT};
use windows::Win32::Graphics::Direct2D::Common::{D2D_COLOR_F, D2D_RECT_F};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::{Common::*, IDXGIDevice, IDXGISurface};
use windows::Win32::System::WinRT::CreateRandomAccessStreamOnFile;
use windows::Win32::System::WinRT::Pdf::{
    IPdfRendererNative, PDF_RENDER_PARAMS, PdfCreateRenderer,
};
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
    let doc = open_document(&path, None)?;
    read_page(&doc, index, read)
}

fn open_document(path: &Path, snapshot: Option<u64>) -> io::Result<PdfDocument> {
    // 直接打开只读的桌面文件流，处理便携版、中文目录和管理员账户的本地文件。
    let file: IRandomAccessStream =
        unsafe { CreateRandomAccessStreamOnFile(&HSTRING::from(path.as_os_str()), 0) }
            .map_err(|e| io::Error::other(format!("无法读取 PDF 文件：{e}")))?;
    let source = if let Some(bytes) = snapshot {
        // 缓存文档仅保留内存流。原件可立即被移动、覆盖或删除。
        let memory = InMemoryRandomAccessStream::new()?;
        let copied = RandomAccessStream::CopySizeAsync(
            &file.GetInputStreamAt(0)?,
            &memory.GetOutputStreamAt(0)?,
            bytes,
        )?
        .join()?;
        if copied != bytes || file.Size()? != bytes {
            return Err(io::Error::other("读取期间 PDF 已更改"));
        }
        memory.Seek(0)?;
        memory.cast::<IRandomAccessStream>()?
    } else {
        file
    };
    let doc = PdfDocument::LoadFromStreamAsync(&source)
        .map_err(|e| io::Error::other(format!("无法启动系统 PDF 阅读器：{e}")))?
        .join()
        .map_err(|e| {
            crate::diagnostic!("打开 PDF 失败：{e}");
            io::Error::new(
                io::ErrorKind::InvalidData,
                "PDF 无法打开，请检查文件是否损坏或需要密码",
            )
        })?;
    Ok(doc)
}

fn read_page<T>(
    doc: &PdfDocument,
    index: u32,
    read: impl FnOnce(u32, &Page) -> io::Result<T>,
) -> io::Result<T> {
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

    fn params(&self, w: u32, h: u32) -> io::Result<PDF_RENDER_PARAMS> {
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
        Ok(params)
    }
}

struct Surfaces {
    width: u32,
    height: u32,
    target: ID3D11Texture2D,
    read: ID3D11Texture2D,
}

impl Surfaces {
    fn new(device: &ID3D11Device, width: u32, height: u32) -> io::Result<Self> {
        unsafe {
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
            let read = texture(D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..desc
            })?;
            Ok(Self {
                width,
                height,
                target,
                read,
            })
        }
    }
}

struct Renderer {
    surfaces: [Option<Surfaces>; 2],
    renderer: IPdfRendererNative,
    context: ID3D11DeviceContext,
    device: ID3D11Device,
}

impl Renderer {
    fn new() -> io::Result<Self> {
        // 系统流式渲染器会将 D3D 设备保留到 DLL 卸载，退出时可能触发
        // DXGI_ERROR_INVALID_CALL。由工作线程显式创建并在关闭 COM 之前释放。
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
            Ok(Self {
                surfaces: Default::default(),
                renderer,
                context,
                device,
            })
        }
    }

    fn draw(&mut self, page: &Page, params: PDF_RENDER_PARAMS) -> io::Result<Pixels> {
        let (width, height) = (params.DestinationWidth, params.DestinationHeight);
        let slot = &mut self.surfaces[usize::from(width.max(height) > 512)];
        // 缩略图和高清页交替请求时各自保留一对同尺寸纹理。
        if slot
            .as_ref()
            .is_none_or(|s| (s.width, s.height) != (width, height))
        {
            *slot = None;
            *slot = Some(Surfaces::new(&self.device, width, height)?);
        }
        let Surfaces { target, read, .. } = slot.as_ref().unwrap();
        let context = &self.context;
        let renderer = &self.renderer;
        unsafe {
            renderer.RenderPageToSurface(
                &page.0,
                &target.cast::<IDXGISurface>()?,
                POINT::default(),
                Some(&params),
            )?;
            context.CopyResource(read, target);
            let row = width as usize * 4;
            let mut data = Vec::with_capacity(row * height as usize);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            context.Map(read, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            // 映射的行尾可能有填充，应用内统一使用紧凑 BGRA。
            for y in 0..height as usize {
                data.extend_from_slice(std::slice::from_raw_parts(
                    map.pData.cast::<u8>().add(y * map.RowPitch as usize),
                    row,
                ));
            }
            context.Unmap(read, 0);
            Ok(Pixels {
                data,
                width,
                height,
            })
        }
    }
}

// 每份快照最多 16 MiB，较大文件只在请求期间打开，避免缓存锁住原件。
const SNAPSHOT_LIMIT: u64 = 16 * 1024 * 1024;
const PAGE_BUDGET: usize = 48 * 1024 * 1024;

#[derive(PartialEq, Clone)]
struct FileKey {
    path: PathBuf,
    len: u64,
    modified: SystemTime,
    created: Option<SystemTime>,
}

impl FileKey {
    fn read(path: &Path) -> io::Result<Self> {
        let path = std::path::absolute(path)?;
        let meta = path.metadata()?;
        Ok(Self {
            path,
            len: meta.len(),
            modified: meta.modified()?,
            created: meta.created().ok(),
        })
    }
}

#[derive(PartialEq)]
struct PageKey {
    file: FileKey,
    index: u32,
    w: u32,
    h: u32,
}

#[derive(Default)]
struct Cache {
    pages: VecDeque<(PageKey, Pixels)>,
    docs: VecDeque<(FileKey, PdfDocument)>,
    renderer: Option<Renderer>,
}

impl Cache {
    fn render(&mut self, key: PageKey) -> io::Result<Pixels> {
        if let Some(i) = self.pages.iter().position(|(k, _)| *k == key) {
            let entry = self.pages.remove(i).unwrap();
            self.pages.push_front(entry);
            return Ok(self.pages[0].1.clone());
        }
        let file = &key.file;
        let doc = if let Some(i) = self.docs.iter().position(|(k, _)| k == file) {
            let entry = self.docs.remove(i).unwrap();
            self.docs.push_front(entry);
            self.docs[0].1.clone()
        } else {
            self.docs.retain(|(k, _)| k.path != file.path);
            self.pages
                .retain(|(k, _)| k.file.path != file.path || k.file == *file);
            let snapshot = (file.len <= SNAPSHOT_LIMIT).then_some(file.len);
            let doc = open_document(&file.path, snapshot)?;
            if snapshot.is_some() {
                self.docs.push_front((file.clone(), doc.clone()));
                self.docs.truncate(2);
            }
            doc
        };
        let pixels = read_page(&doc, key.index, |_, page| {
            let params = page.params(key.w, key.h)?;
            if self.renderer.is_none() {
                self.renderer = Some(Renderer::new()?);
            }
            let result = self.renderer.as_mut().unwrap().draw(page, params);
            if result.is_err() {
                self.renderer = None;
            }
            result
        })?;
        if pixels.data.len() <= PAGE_BUDGET {
            let mut bytes =
                pixels.data.len() + self.pages.iter().map(|(_, p)| p.data.len()).sum::<usize>();
            while bytes > PAGE_BUDGET || self.pages.len() >= 96 {
                bytes -= self.pages.pop_back().unwrap().1.data.len();
            }
            self.pages.push_front((key, pixels.clone()));
        }
        Ok(pixels)
    }
}

// 窗口只持有租约，COM 对象不跨线程，也不会留到 DLL 卸载时才释放。
enum Task {
    Render(PageKey, mpsc::Sender<io::Result<Pixels>>),
    Trim,
}

struct Worker {
    sender: mpsc::Sender<Task>,
    thread: std::thread::JoinHandle<()>,
}

impl Worker {
    fn start() -> io::Result<Self> {
        let (sender, receiver) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("pdf-render".into())
            .spawn(move || {
                let apartment = unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.map(|_| Apartment);
                let mut cache = Cache::default();
                loop {
                    let first = match receiver.recv_timeout(Duration::from_secs(45)) {
                        Ok(first) => first,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            cache = Cache::default();
                            continue;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    // 每个调用方只会阻塞等待一项结果。对同一批积压任务，先处理主画面，
                    // 再处理缩略图，后续请求留到下一批，避免缩略图一直得不到处理。
                    let mut jobs = vec![first];
                    jobs.extend(receiver.try_iter());
                    for group in jobs.split_mut(|job| matches!(job, Task::Trim)) {
                        group.sort_by_key(
                            |job| matches!(job,Task::Render(k,_) if k.w.max(k.h)<=512),
                        );
                    }
                    for job in jobs {
                        match job {
                            Task::Trim => cache = Cache::default(),
                            Task::Render(key, reply) => {
                                let result = match &apartment {
                                    Ok(_) => cache.render(key),
                                    Err(e) => Err(io::Error::other(e.to_string())),
                                };
                                let _ = reply.send(result);
                            }
                        }
                    }
                }
            })?;
        Ok(Self { sender, thread })
    }
}

struct Pool {
    clients: usize,
    worker: Option<Worker>,
}
static POOL: Mutex<Pool> = Mutex::new(Pool {
    clients: 0,
    worker: None,
});

pub(crate) struct CacheGuard(());

pub(crate) fn cache() -> CacheGuard {
    POOL.lock().unwrap().clients += 1;
    CacheGuard(())
}

pub(crate) fn trim() {
    if let Some(w) = &POOL.lock().unwrap().worker {
        let _ = w.sender.send(Task::Trim);
    }
}

impl Drop for CacheGuard {
    fn drop(&mut self) {
        let mut pool = POOL.lock().unwrap();
        pool.clients -= 1;
        if pool.clients == 0
            && let Some(worker) = pool.worker.take()
        {
            drop(pool);
            drop(worker.sender);
            let _ = worker.thread.join();
        }
    }
}

pub(super) fn render(path: &Path, index: u32, w: u32, h: u32) -> io::Result<Pixels> {
    let key = PageKey {
        file: FileKey::read(path)?,
        index,
        w,
        h,
    };
    let mut pool = POOL.lock().unwrap();
    if pool.clients == 0 {
        drop(pool);
        return with_page(path, index, |_, page| {
            Renderer::new()?.draw(page, page.params(w, h)?)
        });
    }
    if pool.worker.is_none() {
        pool.worker = Some(Worker::start()?);
    }
    let (tx, rx) = mpsc::channel();
    let disconnected = || io::Error::other("PDF 渲染线程已退出");
    pool.worker
        .as_ref()
        .unwrap()
        .sender
        .send(Task::Render(key, tx))
        .map_err(|_| disconnected())?;
    drop(pool);
    rx.recv().map_err(|_| disconnected())?
}

#[test]
fn cached_pdf_reuses_resources_without_pinning_sources() {
    let path = std::env::temp_dir().join(format!("cached-{}.pdf", std::process::id()));
    fixture(&path);
    let _guard = cache();
    let first = render(&path, 0, 120, 80).unwrap();
    assert_eq!(render(&path, 0, 120, 80).unwrap(), first);
    assert_eq!(
        &render(&path, 1, 120, 80).unwrap().data[..4],
        &[255, 0, 0, 255]
    );
    std::fs::remove_file(&path).unwrap();
    assert!(render(&path, 0, 120, 80).is_err());
    std::fs::write(&path, b"broken").unwrap();
    assert!(render(&path, 0, 120, 80).is_err());
    trim();
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn cached_document_and_same_size_textures_survive_between_pages() {
    let path = std::env::temp_dir().join(format!("textures-{}.pdf", std::process::id()));
    fixture(&path);
    unsafe { RoInitialize(RO_INIT_MULTITHREADED).unwrap() };
    let _apartment = Apartment;
    let mut cache = Cache::default();
    let file = FileKey::read(&path).unwrap();
    let key = |w, h| PageKey {
        file: file.clone(),
        index: 0,
        w,
        h,
    };
    cache.render(key(120, 80)).unwrap();
    let doc = cache.docs[0].1.clone();
    let gpu = cache.renderer.as_ref().unwrap();
    let retained = gpu.surfaces[0].as_ref().unwrap().target.clone();
    let device = gpu.device.clone();
    cache.render(key(640, 800)).unwrap();
    cache.render(key(80, 80)).unwrap();
    assert_eq!(cache.docs[0].1, doc);
    let gpu = cache.renderer.as_ref().unwrap();
    assert_eq!(device, gpu.device);
    assert_eq!(gpu.surfaces[0].as_ref().unwrap().target, retained);
    assert!(gpu.surfaces[1].is_some());
    std::fs::remove_file(path).unwrap();
}
