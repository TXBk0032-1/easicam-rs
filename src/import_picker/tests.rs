use super::*;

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
        time: jiff::Timestamp::UNIX_EPOCH,
        video_cover: None,
        pdf_cover: None,
    });
    let mut b = Browser::default();
    b.set(Listing {
        location: Location::default(),
        entries: entries.into(),
        target: None,
        batch_members: vec![],
    });
    b.toggle(3, false);
    b.toggle(1, true);
    assert_eq!(b.paths(), ["01.MP4", "2.bmp", "10.png"].map(PathBuf::from));
    b.filter(Filter::Images);
    assert_eq!(b.visible, [0, 2, 3]);
    assert_eq!(b.paths(), ["2.bmp", "10.png"].map(PathBuf::from));
    b.filter(Filter::Videos);
    assert_eq!(b.visible, [0, 1]);
    assert_eq!(b.paths(), [PathBuf::from("01.MP4")]);
    b.all();
    assert!(b.paths().is_empty());
    b.filter(Filter::All);
    assert_eq!(b.paths(), ["2.bmp", "10.png"].map(PathBuf::from));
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
            assert_eq!(l.height - l.view.bottom() as i32, l.px(FOOTER));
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

// 同一桌面上的模拟长按会争夺鼠标捕获，串行运行拥有原生窗口的场景。
static PICKER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
struct TestOwner(HWND, PathBuf, std::sync::MutexGuard<'static, ()>);
impl Drop for TestOwner {
    fn drop(&mut self) {
        let _held = &self.2;
        close();
        unsafe {
            let _ = DestroyWindow(self.0);
        }
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

#[track_caller]
fn wait_for(hwnd: HWND, ready: impl Fn(&Window) -> bool) {
    let start = Instant::now();
    loop {
        unsafe {
            let mut msg = MSG::default();
            for id in [loader::READY, WM_TIMER] {
                while PeekMessageW(&mut msg, Some(hwnd), id, id, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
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
            Hit::Crumb(i) => w.crumbs[i].rect,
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

fn double_click(hwnd: HWND, pos: usize) {
    let p = at(hwnd, Hit::Item(pos), true);
    unsafe {
        SendMessageW(hwnd, WM_LBUTTONDBLCLK, None, Some(p));
        SendMessageW(hwnd, WM_LBUTTONUP, None, Some(p));
    }
}

fn test_owner() -> Result<TestOwner> {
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
    Ok(TestOwner(
        owner,
        root,
        PICKER_LOCK.lock().unwrap_or_else(|e| e.into_inner()),
    ))
}

#[cfg(not(target_vendor = "win7"))]
#[test]
fn pdf_picker_filters_enlarges_and_returns_the_original_path() -> Result<()> {
    let test = test_owner()?;
    let (owner, root) = (test.0, &test.1);
    let folder = root.join("课堂");
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("第一课.PDF");
    crate::pdf::fixture(&path);
    image::RgbaImage::new(16, 16)
        .save(folder.join("照片.png"))
        .unwrap();
    let store = Store::at(
        root.join("config"),
        crate::storage::Settings {
            photo_dir: folder.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    let hwnd = create(owner, folder.clone(), store)?;
    with_window(|w| w.navigate(folder, false));
    wait_for(hwnd, |w| !w.loading && w.cache.len() == 2);
    at(hwnd, Hit::Menu(Menu::Types), true);
    at(hwnd, Hit::Option(3), true);
    with_window(|w| {
        assert_eq!(w.browser.visible.len(), 1);
        let index = w.browser.visible[0];
        assert_eq!(w.browser.entries[index].kind, Kind::Pdf);
        assert!(w.cache[&index].is_some());
    });
    let p = at(hwnd, Hit::Item(0), false);
    unsafe {
        SendMessageW(hwnd, WM_LBUTTONDOWN, None, Some(p));
    }
    wait_for(hwnd, |w| {
        w.preview.as_ref().is_some_and(|preview| !preview.loading)
    });
    with_window(|w| {
        let preview = w.preview.as_ref().unwrap().frame.as_ref().unwrap();
        assert!(preview.height.abs_diff(preview.width * 2) <= 1);
        assert!(preview.height > 160);
    });
    unsafe {
        SendMessageW(hwnd, WM_LBUTTONUP, None, Some(p));
    }
    with_window(|w| assert!(w.browser.paths().is_empty()));
    double_click(hwnd, 0);
    unsafe {
        let mut close = MSG::default();
        assert!(PeekMessageW(&mut close, Some(hwnd), WM_CLOSE, WM_CLOSE, PM_REMOVE).as_bool());
        DispatchMessageW(&close);
    }
    assert_eq!(take_selection().unwrap(), [path]);
    Ok(())
}

#[test]
fn hidden_picker_loads_previews_navigates_and_returns_only_confirmed_files() -> Result<()> {
    let test = test_owner()?;
    let (owner, root) = (test.0, &test.1);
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
    let store = Store::at(
        root.join("config"),
        crate::storage::Settings {
            photo_dir: photos.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    let hwnd = create(owner, root.join("相册"), store.clone())?;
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
    // 每次改变客户区尺寸后立即检查，不依赖后续鼠标消息修正布局。
    let original = client_rect(hwnd);
    unsafe {
        SendMessageW(hwnd, WM_ENTERSIZEMOVE, None, None);
        for delta in [1, 47, 118, 39, 0] {
            let (width, height) = (original.right + delta, original.bottom + delta);
            SetWindowPos(
                hwnd,
                None,
                0,
                0,
                width,
                height,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
            with_window(|w| {
                let l = &w.layout;
                assert!(w.sizing);
                assert_eq!((l.width, l.height), (width, height));
                assert_eq!(height - l.view.bottom() as i32, l.px(FOOTER));
                let accept = l
                    .controls
                    .iter()
                    .find(|(hit, _)| *hit == Hit::Accept)
                    .unwrap()
                    .1;
                assert_eq!(accept.y as i32, height - l.px(FOOTER) + l.px(15));
            })
            .unwrap();
        }
        SendMessageW(hwnd, WM_EXITSIZEMOVE, None, None);
    }
    assert_eq!(with_window(|w| w.sizing), Some(false));
    snapshot(hwnd, "import-start.png");
    double_click(hwnd, 0);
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
    let hwnd = create(owner, photos.clone(), store.clone())?;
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
        w.press(x, y, false);
        w.pointer(x + 10, y + 1);
        w.pointer(x + 10, y - 72);
        w.release(x + 10, y - 72);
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
    let hwnd = create(owner, photos, store)?;
    with_window(|w| w.navigate(videos, false));
    wait_for(hwnd, |w| !w.loading && w.browser.file_count == 1);
    double_click(hwnd, 0);
    assert_eq!(take_selection().unwrap(), [movie]);
    Ok(())
}

#[test]
fn album_batches_and_hold_preview_keep_files_and_selection_intact() -> Result<()> {
    let test = test_owner()?;
    let album = test.1.join("相册");
    let day = album.join("2026-12-26");
    std::fs::create_dir_all(&day).unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/images");
    let zone = jiff::tz::TimeZone::system();
    let time = |h, m| {
        jiff::civil::date(2026, 12, 26)
            .at(h, m, 0, 0)
            .to_zoned_datetime(zone.clone())
            .unwrap()
            .timestamp()
    };
    assert_eq!(loader::time_label(time(0, 5), &zone), "上午 12:05");
    assert_eq!(loader::time_label(time(12, 0), &zone), "下午 12:00");
    // 常规测试只需要比 240×160 缩略图大的照片。生成截图时保留完整课堂示例。
    let sample = test.1.join("预览样本.png");
    let screenshots = std::env::var_os("EASICAM_IMPORT_SHOTS").is_some();
    if !screenshots {
        image::RgbImage::from_pixel(480, 270, image::Rgb([80, 150, 220]))
            .save(&sample)
            .unwrap();
    }
    for (i, (hour, minute, source)) in [
        (9, 15, "photos.png"),
        (9, 21, "adjust.png"),
        (9, 30, "live.png"),
        (9, 40, "compare.png"),
        (11, 59, "pen.png"),
        (12, 1, "photos.png"),
        (14, 30, "live.png"),
        (14, 33, "pen.png"),
    ]
    .into_iter()
    .enumerate()
    {
        let path = day.join(format!("课堂练习{}.png", i + 1));
        if screenshots {
            std::fs::copy(fixtures.join(source), &path).unwrap();
        } else {
            std::fs::copy(&sample, &path).unwrap();
        }
        let modified =
            std::time::UNIX_EPOCH + Duration::from_secs(time(hour, minute).as_second() as u64);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }
    let store = Store::at(
        test.1.join("config"),
        crate::storage::Settings {
            photo_dir: album.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    let hwnd = create(test.0, album, store.clone())?;
    at(hwnd, Hit::Place(0), true);
    wait_for(hwnd, |w| !w.loading && w.browser.visible.len() == 1);
    double_click(hwnd, 0);
    wait_for(hwnd, |w| !w.loading && w.cache.len() == 4);
    with_window(|w| {
        let names: Vec<_> = w.browser.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["下午 2:30", "上午 11:59", "上午 9:40", "上午 9:15"]);
        assert_eq!(
            w.browser.entries[3].kind,
            Kind::Batch {
                images: 3,
                videos: 0,
                pdfs: 0
            }
        );
        assert_eq!(w.browser.file_count, 0);
        w.browser.all();
        assert!(w.browser.paths().is_empty());
    });
    snapshot(hwnd, "album-times.png");
    double_click(hwnd, 0);
    wait_for(hwnd, |w| !w.loading && w.cache.len() == 2);
    with_window(|w| {
        assert_eq!(w.browser.location.path, day);
        assert_eq!(w.browser.location.batch, Some(time(14, 30)));
        assert_eq!(
            w.crumbs.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            ["展台相册", "2026-12-26", "下午 2:30"]
        );
    });
    at(hwnd, Hit::Item(1), true);
    let p = at(hwnd, Hit::Item(0), false);
    unsafe {
        SendMessageW(hwnd, WM_LBUTTONDOWN, None, Some(p));
    }
    wait_for(hwnd, |w| w.preview.as_ref().is_some_and(|v| !v.loading));
    with_window(|w| {
        let preview = w.preview.as_ref().unwrap();
        assert!(
            preview.frame.as_ref().unwrap().width > w.cache[&preview.index].as_ref().unwrap().width
        );
    });
    snapshot(hwnd, "album-preview.png");
    unsafe {
        SendMessageW(hwnd, WM_LBUTTONUP, None, Some(p));
    }
    with_window(|w| {
        assert!(w.preview.is_none());
        let (x, y) = style::point(p);
        w.press(x, y, false);
        let old = w.hold_timer;
        w.pointer(x, y - 20);
        w.long_press(old);
        assert!(w.preview.is_none());
        w.release(x, y);
        w.press(x, y, false);
        w.long_press(old);
        assert!(w.preview.is_none());
        w.long_press(w.hold_timer);
        assert!(w.preview.is_some());
        assert!(w.key(VK_ESCAPE, false));
        assert!(w.preview.is_none());
        assert_eq!(w.browser.paths(), [day.join("课堂练习7.png")]);
    });
    snapshot(hwnd, "album-files.png");
    let selected = at(hwnd, Hit::Item(1), false);
    with_window(|w| {
        // 即使松手比低优先级的 WM_TIMER 先到，长按也不会切换勾选或变成双击。
        for (param, double) in [(p, false), (selected, true)] {
            let (x, y) = style::point(param);
            w.press(x, y, double);
            let Some(Drag::Press { since, .. }) = &mut w.drag else {
                panic!("没有记录按下事件");
            };
            *since = u32::MAX - 200;
            w.release_at(x, y, 249);
            assert!(w.preview.is_none());
            assert_eq!(w.browser.paths(), [day.join("课堂练习7.png")]);
            assert!(take_selection().is_none());
        }
    });
    unsafe {
        SendMessageW(hwnd, WM_LBUTTONDBLCLK, None, Some(selected));
    }
    with_window(|w| {
        w.long_press(w.hold_timer);
        assert!(w.preview.is_some());
    });
    unsafe {
        SendMessageW(hwnd, WM_LBUTTONUP, None, Some(selected));
    }
    assert!(take_selection().is_none());
    at(hwnd, Hit::Crumb(1), true);
    wait_for(hwnd, |w| !w.loading && w.cache.len() == 4);
    with_window(|w| {
        assert_eq!(w.browser.selection_count(), 1);
        assert!(w.browser.selected.is_empty());
        assert_eq!(w.browser.batch_selected(time(14, 30)), 1);
    });
    at(hwnd, Hit::Delete, true);
    with_window(|w| assert!(!w.confirming));
    double_click(hwnd, 3);
    wait_for(hwnd, |w| !w.loading && w.cache.len() == 3);
    at(hwnd, Hit::Item(0), true);
    with_window(|w| {
        assert_eq!(w.browser.current_paths(), [day.join("课堂练习3.png")]);
        assert_eq!(w.browser.paths().len(), 2);
    });
    at(hwnd, Hit::Delete, true);
    with_window(|w| assert!(w.confirming));
    at(hwnd, Hit::CancelDelete, true);
    with_window(|w| {
        w.activate(Hit::EmptyGrid, false);
        assert_eq!(w.browser.paths(), [day.join("课堂练习7.png")]);
    });
    at(hwnd, Hit::Item(0), true);
    at(hwnd, Hit::Crumb(1), true);
    wait_for(hwnd, |w| !w.loading && w.browser.visible.len() == 4);
    at(hwnd, Hit::Menu(Menu::Sort), true);
    at(hwnd, Hit::Option(1), true);
    wait_for(hwnd, |w| !w.loading && w.browser.visible.len() == 8);
    with_window(|w| {
        assert_eq!(w.browser.selected.len(), 2);
        assert!(w.browser.other_pages.is_empty());
    });
    at(hwnd, Hit::Menu(Menu::Sort), true);
    at(hwnd, Hit::Option(0), true);
    wait_for(hwnd, |w| !w.loading && w.cache.len() == 4);
    with_window(|w| {
        assert_eq!(w.browser.selection_count(), 2);
        assert_eq!(w.browser.batch_selected(time(14, 30)), 1);
        assert_eq!(w.browser.batch_selected(time(9, 15)), 1);
    });
    snapshot(hwnd, "album-selected.png");
    double_click(hwnd, 3);
    wait_for(hwnd, |w| !w.loading && w.browser.file_count == 3);
    let moved = day.join("课堂练习3.png");
    let aside = test.1.join("移动的照片.png");
    std::fs::rename(&moved, &aside).unwrap();
    with_window(|w| assert!(w.key(VK_F5, false)));
    wait_for(hwnd, |w| !w.loading && w.browser.file_count == 2);
    with_window(|w| assert_eq!(w.browser.paths(), [day.join("课堂练习7.png")]));
    std::fs::rename(aside, moved).unwrap();
    with_window(|w| w.navigate(day.join("课堂练习2.png"), true));
    wait_for(hwnd, |w| !w.loading);
    with_window(|w| {
        assert_eq!(w.browser.location.batch, Some(time(9, 15)));
        assert_eq!(w.browser.paths(), [day.join("课堂练习2.png")]);
        let now = Instant::now();
        assert!(w.accept_back(now));
        assert!(!w.accept_back(now + Duration::from_millis(99)));
        assert!(w.accept_back(now + Duration::from_millis(100)));
        w.last_back = None;
    });
    let back = at(hwnd, Hit::Back, true);
    wait_for(hwnd, |w| !w.loading && w.browser.visible.len() == 4);
    with_window(|w| w.last_back = Some(Instant::now() - BACK_DEBOUNCE));
    unsafe {
        SendMessageW(hwnd, WM_LBUTTONDBLCLK, None, Some(back));
        SendMessageW(hwnd, WM_LBUTTONUP, None, Some(back));
    }
    wait_for(hwnd, |w| !w.loading && w.browser.visible.len() == 1);
    with_window(|w| {
        assert_eq!(w.browser.folder_selected(&day), 1);
        assert_eq!(w.browser.paths(), [day.join("课堂练习2.png")]);
    });
    assert_eq!(std::fs::read_dir(&day).unwrap().count(), 8);
    // 已登记的实拍图片不因后续编辑而移到另一组。
    let saved = store
        .save_photo(
            crate::storage::Pixels {
                width: 8,
                height: 8,
                data: vec![255; 8 * 8 * 4],
            },
            0,
            false,
        )
        .unwrap();
    std::fs::File::options()
        .write(true)
        .open(&saved.path)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    with_window(|w| w.navigate(saved.path.clone(), true));
    wait_for(hwnd, |w| !w.loading);
    with_window(|w| {
        let selected = *w.browser.selected.first().unwrap();
        assert_eq!(w.browser.entries[selected].time, saved.created.timestamp());
        assert_eq!(w.browser.paths(), [saved.path]);
    });
    let outside = test.1.join("其他目录");
    std::fs::create_dir_all(&outside).unwrap();
    let external = outside.join("单独导入.png");
    std::fs::copy(day.join("课堂练习1.png"), &external).unwrap();
    with_window(|w| {
        unsafe { SetWindowTextW(w.address, w!("..\\..\\其他目录")).unwrap() };
        assert!(w.key(VK_RETURN, true));
    });
    wait_for(hwnd, |w| !w.loading && w.browser.file_count == 1);
    with_window(|w| {
        assert_eq!(w.browser.location.path, outside);
        assert_eq!(w.browser.selection_count(), 0);
    });
    at(hwnd, Hit::Item(0), true);
    at(hwnd, Hit::Accept, true);
    assert_eq!(take_selection().unwrap(), [external]);
    Ok(())
}
