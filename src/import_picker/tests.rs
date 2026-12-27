use super::*;
use std::time::{Duration, Instant};

#[test]
fn import_filters_keep_folders_and_skip_unsupported_files() {
    let entries = [
        ("文件夹", Kind::Folder),
        ("01.MP4", Kind::Video),
        ("2.bmp", Kind::Image),
        ("10.png", Kind::Image),
    ]
    .map(|(name, kind)| Entry {
        path: name.into(),
        name: name.into(),
        kind,
        modified: 0,
    });
    let mut b = Browser::default();
    b.set(Listing {
        path: PathBuf::new(),
        entries: entries.into(),
        target: None,
    });
    b.toggle(3, false);
    b.toggle(1, true);
    assert_eq!(b.paths(), ["01.MP4", "2.bmp", "10.png"].map(PathBuf::from));
    b.filter(Filter::Images);
    assert_eq!(b.visible, [0, 2, 3]);
    assert_eq!(b.paths(), ["2.bmp", "10.png"].map(PathBuf::from));
    b.filter(Filter::Videos);
    assert_eq!(b.visible, [0, 1]);
    assert!(b.paths().is_empty());
    b.all();
    assert_eq!(b.paths(), [PathBuf::from("01.MP4")]);
    b.all();
    assert!(b.paths().is_empty());
}

#[test]
fn grid_and_fixed_controls_fit_at_multiple_dpi() {
    for dpi in [96, 120, 144, 192] {
        let projector = Layout::new(1024, 768, dpi);
        let button = |hit| {
            projector
                .controls
                .iter()
                .find(|(k, _)| *k == hit)
                .unwrap()
                .1
        };
        assert!(button(Hit::Menu(Menu::Sort)).right() < button(Hit::Delete).x);
        for (width, height) in [(780, 420), (905, 589), (1500, 880)] {
            let l = Layout::new(width * dpi / 96, height * dpi / 96, dpi);
            if width == 905 {
                assert_eq!(l.cols, 6);
            }
            let area = l.area(517, i32::MAX);
            let last = l.item(516, area.offset);
            assert!(last.bottom() <= l.view.bottom() && last.y >= l.view.y);
            assert!(l.visible(517, area.offset).contains(&516));
            for (i, (_, r)) in l.controls.iter().enumerate() {
                assert!(r.w > 0. && r.h > 0. && r.x >= 0. && r.right() <= l.width as f32 + 1.);
                assert!(r.y >= 0. && r.bottom() <= l.height as f32);
                for (_, other) in &l.controls[i + 1..] {
                    assert!(
                        r.right() <= other.x
                            || r.bottom() <= other.y
                            || other.right() <= r.x
                            || other.bottom() <= r.y,
                        "{r:?} 与 {other:?} 重叠"
                    );
                }
            }
        }
    }
}

struct TestOwner(HWND, PathBuf);
impl Drop for TestOwner {
    fn drop(&mut self) {
        close();
        unsafe {
            let _ = DestroyWindow(self.0);
        }
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

fn wait_for(hwnd: HWND, ready: impl Fn(&Window) -> bool) {
    let start = Instant::now();
    loop {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(
                &mut msg,
                Some(hwnd),
                loader::READY,
                loader::READY,
                PM_REMOVE,
            )
            .as_bool()
            {
                DispatchMessageW(&msg);
            }
        }
        if with_window(|w| ready(w)).unwrap() {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "导入任务超时");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn at(hwnd: HWND, hit: Hit, click: bool) -> LPARAM {
    let param = with_window(|w| {
        let r = match hit {
            Hit::Item(i) => w.layout.item(i, w.offset),
            Hit::Place(i) => w.place_rect(i),
            Hit::CancelDelete => w.layout.confirmation().1,
            Hit::Option(i) => {
                let r = w.layout.menu(w.menu.unwrap());
                let height = w.layout.px(32) as f32;
                Rect::new(r.x, r.y + i as f32 * height, r.w, height)
            }
            h => w.layout.controls.iter().find(|(k, _)| *k == h).unwrap().1,
        };
        let (x, y) = ((r.x + r.w / 2.) as i32, (r.y + r.h / 2.) as i32);
        assert_eq!(w.hit(x, y), hit);
        LPARAM((y as isize) << 16 | x as isize)
    })
    .unwrap();
    if click {
        unsafe {
            SendMessageW(hwnd, WM_LBUTTONDOWN, None, Some(param));
            SendMessageW(hwnd, WM_LBUTTONUP, None, Some(param));
        }
    }
    param
}

fn snapshot(hwnd: HWND, name: &str) {
    if let Some(dir) = std::env::var_os("EASICAM_IMPORT_SHOTS") {
        std::fs::create_dir_all(&dir).unwrap();
        style::snapshot(hwnd, &PathBuf::from(dir).join(name));
    }
}

#[test]
fn hidden_picker_loads_previews_navigates_and_returns_only_confirmed_files() -> Result<()> {
    let root = std::env::temp_dir().join(format!(
        "easicam-import-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let owner = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!(""),
            WS_POPUP,
            0,
            0,
            1920,
            1440,
            None,
            None,
            None,
            None,
        )?
    };
    let _test = TestOwner(owner, root.clone());
    let photos = root.join("课堂素材");
    std::fs::create_dir_all(photos.join("第一单元")).unwrap();
    std::fs::create_dir_all(photos.join("练习册")).unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/images");
    let modified = std::time::SystemTime::now();
    for (source, name) in [
        ("adjust.png", "课堂10.png"),
        ("live.png", "课堂2.PNG"),
        ("photos.png", "课堂1.png"),
        ("pen.png", "课堂3_Reading & Writing.png"),
        ("compare.png", "课堂4.png"),
    ] {
        let path = photos.join(name);
        std::fs::copy(fixtures.join(source), &path).unwrap();
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }
    std::fs::write(photos.join("不导入.mp3"), []).unwrap();
    std::fs::write(photos.join("不导入.txt"), []).unwrap();
    let hwnd = create(owner, root.join("相册"))?;
    unsafe {
        let _ = EnableWindow(owner, false);
    }
    with_window(|w| {
        w.places[1].path = photos.clone();
        w.navigate(root.join("并不存在"), false);
        w.navigate(photos.clone(), false);
    });
    wait_for(hwnd, |w| !w.loading && w.cache.len() == 7);
    with_window(|w| {
        assert!((2..7).all(|id| w.cache[&id].is_some()));
        assert_eq!(w.browser.visible.len(), 7);
        assert_eq!(w.browser.entries[3].name, "课堂2.PNG");
        assert_eq!(w.browser.entries[6].name, "课堂10.png");
    });
    snapshot(hwnd, "import-start.png");
    at(hwnd, Hit::Item(0), true);
    let folder = at(hwnd, Hit::Item(0), false);
    unsafe {
        SendMessageW(hwnd, WM_LBUTTONDBLCLK, None, Some(folder));
    }
    wait_for(hwnd, |w| !w.loading && w.browser.entries.is_empty());
    with_window(|w| assert!(w.cache.is_empty() && w.error.is_none()));
    at(hwnd, Hit::Back, true);
    wait_for(hwnd, |w| !w.loading && w.cache.len() == 7);
    at(hwnd, Hit::Menu(Menu::Types), true);
    snapshot(hwnd, "import-types.png");
    at(hwnd, Hit::Option(1), true);
    with_window(|w| assert_eq!(w.browser.visible.len(), 2));
    at(hwnd, Hit::Menu(Menu::Types), true);
    at(hwnd, Hit::Option(2), true);
    wait_for(hwnd, |w| w.cache.len() == 7);
    at(hwnd, Hit::Item(6), true);
    at(hwnd, Hit::Item(3), true);
    snapshot(hwnd, "import.png");
    let paths = [photos.join("课堂2.PNG"), photos.join("课堂10.png")];
    with_window(|w| assert_eq!(w.browser.paths(), paths));
    at(hwnd, Hit::Delete, true);
    snapshot(hwnd, "import-delete.png");
    at(hwnd, Hit::CancelDelete, true);
    with_window(|w| assert!(!w.confirming && w.pending_delete.is_none()));
    assert!(paths.iter().all(|p| p.is_file()));
    at(hwnd, Hit::Accept, true);
    unsafe {
        let mut close_msg = MSG::default();
        assert!(PeekMessageW(&mut close_msg, Some(hwnd), WM_CLOSE, WM_CLOSE, PM_REMOVE).as_bool());
        DispatchMessageW(&close_msg);
        assert!(IsWindowEnabled(owner).as_bool());
    }
    assert!(handle().is_none());
    assert_eq!(take_selection().unwrap(), paths);
    std::fs::copy(&paths[0], photos.join("第一单元/作业_ABCDEF123456.png")).unwrap();
    let hwnd = create(owner, photos.clone())?;
    with_window(|w| {
        unsafe {
            SetWindowTextW(w.address, &HSTRING::from(paths[0].as_os_str())).unwrap();
        }
        assert!(w.key(VK_RETURN, true));
    });
    wait_for(hwnd, |w| !w.loading && w.cache.len() == 7);
    with_window(|w| assert_eq!(w.browser.paths(), [photos.join("课堂2.PNG")]));
    at(hwnd, Hit::Menu(Menu::Sort), true);
    at(hwnd, Hit::Option(1), true);
    wait_for(hwnd, |w| !w.loading && w.cache.len() == 6);
    with_window(|w| {
        assert!(w.browser.by_source && w.browser.paths() == [photos.join("课堂2.PNG")]);
        assert_eq!(w.layout.groups.len(), 2);
        assert_eq!(w.layout.groups[0].name, "ABCDEF123456");
        assert_eq!(w.layout.groups[1].start, 1);
        assert_eq!(w.browser.file_count, 6);
    });
    snapshot(hwnd, "import-source.png");
    unsafe {
        SetWindowPos(
            hwnd,
            None,
            0,
            0,
            780,
            420,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        )?;
    }
    snapshot(hwnd, "import-compact.png");
    with_window(|w| {
        w.scroll(0);
        let (x, y) = (w.layout.view.x as i32 + 20, w.layout.view.y as i32 + 80);
        w.press(x, y);
        w.pointer(x, y - 72);
        w.release(x, y - 72);
        assert!(w.offset > 0);
        assert_eq!(w.browser.selected.len(), 1);
    });
    let saved = with_window(|w| w.offset).unwrap();
    let videos = root.join("课堂录像");
    std::fs::create_dir_all(&videos).unwrap();
    let movie = videos.join("演示.avi");
    crate::video::fixture::write_avi(&movie, 64, 48, 10, 30);
    with_window(|w| w.navigate(videos.clone(), true));
    wait_for(hwnd, |w| !w.loading && w.cache.len() == 1);
    with_window(|w| {
        assert_eq!(w.browser.entries[0].kind, Kind::Video);
        assert!(w.cache[&0].is_some());
        assert!(w.layout.groups.is_empty());
    });
    assert!(translate(&MSG {
        hwnd,
        message: WM_SYSKEYDOWN,
        wParam: WPARAM(VK_LEFT.0 as usize),
        ..Default::default()
    }));
    wait_for(hwnd, |w| !w.loading && w.browser.file_count == 6);
    with_window(|w| assert_eq!(w.offset, saved));
    assert!(translate(&MSG {
        hwnd,
        message: WM_KEYDOWN,
        wParam: WPARAM(VK_ESCAPE.0 as usize),
        ..Default::default()
    }));
    unsafe {
        let mut msg = MSG::default();
        assert!(PeekMessageW(&mut msg, Some(hwnd), WM_CLOSE, WM_CLOSE, PM_REMOVE).as_bool());
        DispatchMessageW(&msg);
    }
    assert!(handle().is_none() && take_selection().is_none());
    let hwnd = create(owner, photos)?;
    with_window(|w| w.navigate(videos, false));
    wait_for(hwnd, |w| !w.loading && w.browser.file_count == 1);
    let item = at(hwnd, Hit::Item(0), true);
    unsafe {
        SendMessageW(hwnd, WM_LBUTTONDBLCLK, None, Some(item));
    }
    assert_eq!(take_selection().unwrap(), [movie]);
    Ok(())
}
