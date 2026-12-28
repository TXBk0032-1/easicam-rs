//! Fuzz and fault tests for the store: damaged state files, odd source
//! files and names, and the environments photos live in.
//!
//! Tests marked `#[ignore]` reproduce known defects (see the reason); they
//! pass once the defect is fixed. `cargo test --release --lib -- --ignored`
//! runs them.

use super::*;
use crate::test_rng::{Rng, iterations, seeds};
use std::panic::{AssertUnwindSafe, catch_unwind};

fn scratch(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("easicam-fuzz-{tag}-{}", unique_id()));
    fs::create_dir_all(&root).unwrap();
    root
}

fn settings_in(root: &Path) -> Settings {
    Settings {
        photo_dir: root.join("photos"),
        ..Settings::default()
    }
}

fn tiny_frame(shade: u8) -> Pixels {
    Pixels {
        data: vec![shade; 2 * 2 * 4],
        width: 2,
        height: 2,
    }
}

/// A damage applied to one state file, with its name in the report.
type Damage = (&'static str, fn(&[u8]) -> Vec<u8>);

const STATE_FILES: [&str; 4] = [
    "settings.json",
    "managed-photos.json",
    "session.json",
    "recovery.json",
];

fn files_of(files: &[(&str, Vec<u8>)], name: &str) -> Vec<u8> {
    files.iter().find(|(n, _)| *n == name).unwrap().1.clone()
}

/// A store with settings, three photos and recovery data, and the bytes of
/// its state files as the store wrote them.
fn template() -> (PathBuf, Vec<(&'static str, Vec<u8>)>) {
    let root = scratch("template");
    let store = Store::at(root.join("config"), settings_in(&root)).unwrap();
    store.save_settings(store.settings()).unwrap();
    for shade in [10, 120, 240] {
        store.save_photo(tiny_frame(shade), 0, false).unwrap();
    }
    store
        .save_recovery(&serde_json::json!({
            "session": {"strokes": [[1.5, 2.0], [3.0, 4.0]], "zoom": 1.0},
            "photos": store.list_photos(),
        }))
        .unwrap();
    let files = STATE_FILES
        .map(|name| (name, fs::read(root.join("config").join(name)).unwrap()))
        .to_vec();
    (root, files)
}

/// One random damage of the kinds a power cut, a disk error, an editor or a
/// hand edit leave behind.
fn damage(rng: &mut Rng, bytes: &[u8]) -> Vec<u8> {
    let mut b = bytes.to_vec();
    match rng.below(9) {
        0 => b.truncate(rng.below(b.len() + 1)),
        1 => {
            for _ in 0..=rng.below(4) {
                if !b.is_empty() {
                    let i = rng.below(b.len());
                    b[i] = rng.next_u64() as u8;
                }
            }
        }
        2 => {
            let at = rng.below(b.len() + 1);
            let n = rng.below(8) + 1;
            let extra = rng.bytes(n);
            b.splice(at..at, extra);
        }
        3 => {
            let n = rng.below(64);
            b = rng.bytes(n);
        }
        4 => b.iter_mut().for_each(|x| *x = 0),
        5 => {
            b.splice(0..0, [0xEF, 0xBB, 0xBF]);
        }
        6 | 7 => {
            // A number swapped for an extreme value or another type.
            let starts: Vec<usize> = (0..b.len())
                .filter(|&i| b[i].is_ascii_digit() && (i == 0 || !b[i - 1].is_ascii_digit()))
                .collect();
            if !starts.is_empty() {
                let start = *rng.pick(&starts);
                let end = (start..b.len())
                    .find(|&i| !b[i].is_ascii_digit())
                    .unwrap_or(b.len());
                let with = *rng.pick(&[
                    "18446744073709551615",
                    "4294967295",
                    "4294967296",
                    "-1",
                    "1e308",
                    "0",
                    "null",
                    "\"x\"",
                    "[]",
                    "{}",
                    "99999999999999999999999",
                ]);
                b.splice(start..end, with.bytes());
            }
        }
        _ => {
            if !b.is_empty() {
                let from = rng.below(b.len());
                let to = from + rng.below(b.len() - from);
                let copy = b[from..to].to_vec();
                let at = rng.below(b.len() + 1);
                b.splice(at..at, copy);
            }
        }
    }
    b
}

/// Whatever the state files hold, opening the store and reading from it
/// fails or succeeds, but never panics. (The session end is left out: see
/// `huge_retention_does_not_panic_when_the_session_ends`.)
#[test]
fn damaged_state_files_never_panic() {
    let (template, files) = template();
    for seed in seeds(iterations(400)) {
        let mut rng = Rng::new(seed);
        let case = scratch("case");
        let config = case.join("config");
        fs::create_dir_all(&config).unwrap();
        for (name, bytes) in &files {
            // settings.json is always written: without one the store probes
            // the real default photo folders.
            if *name != "settings.json" && rng.chance(0.1) {
                continue;
            }
            let bytes = if rng.chance(0.5) {
                damage(&mut rng, bytes)
            } else {
                bytes.clone()
            };
            fs::write(config.join(name), bytes).unwrap();
        }
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let settings = startup_settings(&config).ok()?;
            let store = Store::at(&config, settings).ok()?;
            let photos = store.list_photos();
            let _ = store.load_recovery_record::<serde_json::Value>();
            if let Some(p) = photos.first() {
                let _ = Store::load_thumbnail(&p.path, 16, 16);
            }
            let _ = store.settings();
            Some(photos.len())
        }));
        assert!(outcome.is_ok(), "seed {seed}: the store panicked");
        let _ = fs::remove_dir_all(case);
    }
    let _ = fs::remove_dir_all(template);
}

/// A power cut while a state file is replaced can leave it empty or full of
/// zeros (the data is not flushed before the rename), and an editor may add
/// a BOM. The store should then start from defaults (or an empty registry)
/// rather than refuse to open: `Store::read_settings` failing stopped the
/// resident process before any window (the launcher showed nothing), and
/// `Store::open` failing showed “无法打开照片存储” and exited, until the user
/// found and deleted the file by hand. The damaged file is kept aside, and a
/// damaged session marker still offers recovery.
#[test]
fn damaged_state_files_fall_back_instead_of_blocking_startup() {
    let (template, files) = template();
    let damages: [Damage; 4] = [
        ("空文件", |_| vec![]),
        ("全零", |b| vec![0; b.len()]),
        ("截断一半", |b| b[..b.len() / 2].to_vec()),
        ("UTF-8 BOM", |b| [&[0xEF, 0xBB, 0xBF][..], b].concat()),
    ];
    let mut refused = vec![];
    for (damaged, _) in files.iter().filter(|(n, _)| *n != "recovery.json") {
        for (label, apply) in damages {
            let case = scratch("fallback");
            let config = case.join("config");
            fs::create_dir_all(&config).unwrap();
            for (name, bytes) in &files {
                let bytes = if name == damaged {
                    apply(bytes)
                } else {
                    bytes.clone()
                };
                fs::write(config.join(name), bytes).unwrap();
            }
            match startup_settings(&config).and_then(|s| Store::at(&config, s)) {
                Err(e) => refused.push(format!("{damaged}（{label}）：{e}")),
                Ok(store) => {
                    // The damaged file is kept for a look, not lost.
                    let kept = fs::read_dir(&config).unwrap().flatten().any(|e| {
                        let name = e.file_name().to_string_lossy().into_owned();
                        name.starts_with(&format!("{damaged}.damaged-"))
                            && fs::read(e.path()).unwrap() == apply(&files_of(&files, damaged))
                    });
                    if !kept {
                        refused.push(format!("{damaged}（{label}）：损坏的文件没有留存"));
                    }
                    if *damaged == "session.json" && !store.state.lock().unwrap().recovery_available
                    {
                        refused.push(format!("{damaged}（{label}）：不再提供恢复"));
                    }
                }
            }
            let _ = fs::remove_dir_all(case);
        }
    }
    let _ = fs::remove_dir_all(template);
    assert!(refused.is_empty(), "存储拒绝打开：\n{}", refused.join("\n"));
}

/// A large `retention_days` from a hand-edited or damaged settings.json once
/// made `today - days` overflow the date range, which panicked inside
/// `finish_session` (on the worker, at every window close) while the state
/// lock was held, and the poisoned lock then made every later
/// `Store::settings()` panic, on the UI thread too.
#[test]
fn huge_retention_does_not_panic_when_the_session_ends() {
    let root = scratch("retention");
    let settings = Settings {
        retention_days: Some(u32::MAX),
        ..settings_in(&root)
    };
    let store = Store::at(root.join("config"), settings).unwrap();
    store.save_photo(tiny_frame(1), 0, false).unwrap();
    let ended = catch_unwind(AssertUnwindSafe(|| store.finish_session()));
    let settings = catch_unwind(AssertUnwindSafe(|| store.settings()));
    let _ = fs::remove_dir_all(root);
    assert!(ended.is_ok(), "finish_session panicked");
    assert!(
        settings.is_ok(),
        "settings() panicked: the lock is poisoned"
    );
}

/// Recovery data was written whatever its size but read only up to 16 MiB,
/// the state files' limit: a long day of ink (and the undo steps that keep
/// whole boards) saved fine every 500 ms and was then thrown away after the
/// crash it was for.
#[test]
fn recovery_that_was_saved_can_be_loaded_after_a_crash() {
    let root = scratch("recovery");
    let store = Store::at(root.join("config"), settings_in(&root)).unwrap();
    let payload = "x".repeat(MAX_STATE_BYTES as usize + 1);
    store.save_recovery(&payload).unwrap();
    drop(store);
    // The process died: the marker still says unclean.
    let reopened = Store::at(root.join("config"), settings_in(&root)).unwrap();
    let loaded = reopened.load_recovery::<String>();
    let _ = fs::remove_dir_all(root);
    assert_eq!(
        loaded
            .map(|p| p.map(|s| s.len()))
            .map_err(|e| e.to_string()),
        Ok(Some(payload.len()))
    );
}

/// A photo folder reached through a junction or symbolic link (or files
/// that are reparse points, as OneDrive's are) is refused by
/// `validated_managed_path`. Deleting then drops the photo from the
/// registry and the list and reports success, but leaves the file; the
/// retention cleanup likewise forgets old photos without deleting them.
#[cfg(windows)]
#[test]
fn photos_behind_a_junction_are_deleted_or_the_delete_fails() {
    let root = scratch("junction");
    let real = root.join("real");
    fs::create_dir_all(&real).unwrap();
    let link = root.join("link");
    let made = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&link)
        .arg(&real)
        .output()
        .unwrap();
    assert!(made.status.success(), "mklink /J failed: {made:?}");
    let settings = Settings {
        photo_dir: link.clone(),
        ..settings_in(&root)
    };
    let store = Store::at(root.join("config"), settings).unwrap();
    let mut problems = vec![];

    let photo = store.save_photo(tiny_frame(1), 0, false).unwrap();
    let deleted = store.delete_photo(photo.id);
    if deleted.is_ok() && photo.path.exists() {
        problems.push(format!("delete_photo 返回 {deleted:?}，文件仍在"));
    }

    let old = store.save_photo(tiny_frame(2), 0, false).unwrap();
    {
        let mut state = store.state.lock().unwrap();
        let today = ZonedDateTime::now().date() + jiff::Span::new().days(400);
        let _ = cleanup_expired(Arc::make_mut(&mut state.registry), Some(180), today);
        let registered = state.registry.photos.iter().any(|p| p.id == old.id);
        if !registered && old.path.exists() {
            problems.push("保留期清理把照片从登记中去掉了，文件却仍在".into());
        }
    }
    let _ = fs::remove_dir(&link);
    let _ = fs::remove_dir_all(root);
    assert!(problems.is_empty(), "{}", problems.join("；"));
}

/// Pictures imported through “所有文件” were decoded by their name, not
/// their content: a JPEG named .jpe or .jfif failed to import, and one with
/// no or another extension was stored as `.img`, which Explorer, the export
/// dialog and EasiNote do not know as a picture. A PNG named .jpg failed too.
#[test]
fn imported_photos_keep_a_picture_extension() {
    let root = scratch("extension");
    let store = Store::at(root.join("config"), settings_in(&root)).unwrap();
    let mut jpeg = std::io::Cursor::new(Vec::new());
    image::RgbImage::from_pixel(3, 2, image::Rgb([1, 2, 3]))
        .write_to(&mut jpeg, ImageFormat::Jpeg)
        .unwrap();
    let mut wrong = vec![];
    for name in [
        "scan.jfif",
        "phone.jpe",
        "noextension",
        "photo.JPG",
        "x.tif",
    ] {
        let source = root.join(name);
        fs::write(&source, jpeg.get_ref()).unwrap();
        let photo = store.import_photo(&source).unwrap();
        let ext = photo
            .path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_owned();
        // Every one of them holds a JPEG.
        if ext != "jpg" {
            wrong.push(format!("{name} → .{ext}"));
        }
    }
    let _ = fs::remove_dir_all(root);
    assert!(wrong.is_empty(), "{}", wrong.join("，"));
}

/// Unicode and long names, a path past MAX_PATH, a read-only source, and
/// the same file chosen twice all import as byte-identical copies.
#[test]
fn odd_source_names_import_as_exact_copies() {
    let root = scratch("names");
    let store = Store::at(root.join("config"), settings_in(&root)).unwrap();
    let deep = (0..6).fold(root.join("src"), |p, i| {
        p.join(format!("{i}-{}", "长".repeat(30)))
    });
    fs::create_dir_all(&deep).unwrap();
    let mut sources = vec![];
    for name in [
        "黑板 板书 ①.png",
        "emoji-😀-🎓.png",
        ".hidden.png",
        "a b  c.png",
        "ＦＵＬＬＷＩＤＴＨ.PNG",
        &format!("{}.png", "名".repeat(if cfg!(windows) { 120 } else { 80 })),
    ] {
        let path = deep.join(name);
        image::RgbaImage::from_pixel(3, 2, image::Rgba([9, 8, 7, 255]))
            .save_with_format(&path, ImageFormat::Png)
            .unwrap();
        sources.push(path);
    }
    assert!(sources.iter().any(|p| p.as_os_str().len() > 260));
    let read_only = sources[0].clone();
    let mut permissions = fs::metadata(&read_only).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&read_only, permissions).unwrap();
    sources.push(read_only.clone());

    let results: Vec<_> = store.import_photos(&sources).collect();
    for (source, result) in &results {
        let photo = result
            .as_ref()
            .unwrap_or_else(|e| panic!("{}: {e}", source.display()));
        assert_eq!(fs::read(source).unwrap(), fs::read(&photo.path).unwrap());
    }
    let ids: std::collections::BTreeSet<_> = store.list_photos().iter().map(|p| p.id).collect();
    assert_eq!(ids.len(), sources.len(), "every import is its own photo");

    let mut permissions = fs::metadata(&read_only).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    fs::set_permissions(&read_only, permissions).unwrap();
    let _ = fs::remove_dir_all(root);
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// A PNG that claims `width` by `height` and holds no picture data.
fn png_claiming(width: u32, height: u32) -> Vec<u8> {
    let mut ihdr = b"IHDR".to_vec();
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend_from_slice(&13u32.to_be_bytes());
    png.extend_from_slice(&ihdr);
    png.extend_from_slice(&crc32(&ihdr).to_be_bytes());
    png.extend_from_slice(&0u32.to_be_bytes());
    png.extend_from_slice(b"IEND");
    png.extend_from_slice(&crc32(b"IEND").to_be_bytes());
    png
}

/// Damaged, truncated and lying pictures fail to import, quickly, and leave
/// neither a registry entry nor a stray file behind; whatever imports
/// decodes again.
#[test]
fn damaged_pictures_fail_cleanly() {
    let root = scratch("pictures");
    let store = Store::at(root.join("config"), settings_in(&root)).unwrap();
    let mut valid = vec![];
    for format in [ImageFormat::Png, ImageFormat::Jpeg, ImageFormat::Bmp] {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::RgbImage::from_fn(17, 9, |x, y| image::Rgb([x as u8 * 13, y as u8 * 25, 7]))
            .write_to(&mut bytes, format)
            .unwrap();
        valid.push(bytes.into_inner());
    }
    let mut cases: Vec<Vec<u8>> = vec![
        vec![],
        png_claiming(0, 0),
        png_claiming(1, 0),
        png_claiming(200_000, 200_000),
        png_claiming(u32::MAX, 1),
        png_claiming(10_001, 10_000),
        png_claiming(10_000, 10_000),
    ];
    let mut rng = Rng::new(0x5EED);
    for seed in seeds(iterations(300)) {
        let mut rng_case = Rng::new(seed);
        let base = rng_case.pick(&valid).clone();
        cases.push(damage(&mut rng_case, &base));
    }
    cases.push(rng.bytes(4096));

    let photo_dir = settings_in(&root).photo_dir;
    for (n, bytes) in cases.iter().enumerate() {
        let source = root.join(format!("case-{n}.png"));
        fs::write(&source, bytes).unwrap();
        let before = store.list_photos().len();
        let started = Instant::now();
        let result = catch_unwind(AssertUnwindSafe(|| store.import_photo(&source)));
        let elapsed = started.elapsed();
        let result = result.unwrap_or_else(|_| panic!("case {n} panicked"));
        assert!(
            elapsed < Duration::from_secs(2),
            "case {n} took {elapsed:?}"
        );
        match result {
            Ok(photo) => {
                assert_eq!(store.list_photos().len(), before + 1);
                Store::load_pixels(&photo.path).unwrap();
            }
            Err(_) => assert_eq!(store.list_photos().len(), before, "case {n}"),
        }
        let _ = fs::remove_file(&source);
    }
    let strays: Vec<_> = walk(&photo_dir)
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "tmp"))
        .collect();
    assert!(strays.is_empty(), "temporary files left: {strays:?}");
    let _ = fs::remove_dir_all(root);
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}

use std::time::{Duration, Instant};

/// A day folder inside the photo folder that is a junction to somewhere
/// else: what it points at is never deleted, neither by deleting the photo
/// (which fails) nor by the retention cleanup (which keeps the entry).
#[cfg(windows)]
#[test]
fn a_junction_below_the_photo_folder_is_never_followed() {
    let root = scratch("escape");
    let outside = root.join("outside");
    fs::create_dir_all(&outside).unwrap();
    let victim = outside.join("victim.jpg");
    fs::write(&victim, b"not a photo of ours").unwrap();
    let settings = settings_in(&root);
    fs::create_dir_all(&settings.photo_dir).unwrap();
    let day = "2020-01-01";
    let made = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(settings.photo_dir.join(day))
        .arg(&outside)
        .output()
        .unwrap();
    assert!(made.status.success(), "mklink /J failed: {made:?}");
    let store = Store::at(root.join("config"), settings.clone()).unwrap();
    let entry = ManagedPhoto {
        id: 7,
        photo_root: settings.photo_dir.clone(),
        relative_path: Path::new(day).join("victim.jpg"),
        created: ZonedDateTime::now() - jiff::Span::new().days(400),
        width: 1,
        height: 1,
        duration_ms: None,
        pdf: None,
        inferred: false,
        retention_start: None,
    };
    Arc::make_mut(&mut store.state.lock().unwrap().registry)
        .photos
        .push(entry);
    let deleted = store.delete_photo(7);
    let still = victim.exists();
    {
        let mut state = store.state.lock().unwrap();
        let _ = cleanup_expired(
            Arc::make_mut(&mut state.registry),
            Some(180),
            ZonedDateTime::now().date(),
        );
        assert!(
            state.registry.photos.iter().any(|p| p.id == 7),
            "cleanup forgot a photo it did not delete"
        );
    }
    let after_cleanup = victim.exists();
    let _ = fs::remove_dir(settings.photo_dir.join(day));
    let _ = fs::remove_dir_all(root);
    assert!(deleted.is_err(), "delete_photo returned {deleted:?}");
    assert!(
        still && after_cleanup,
        "a file outside the photo folder was deleted"
    );
}

/// What the sidebar shows of a photo, with the day it counts as taken on.
fn listed(store: &Store) -> Vec<(u64, PathBuf, u32, u32, Date)> {
    store
        .list_photos()
        .into_iter()
        .map(|p| (p.id, p.path, p.width, p.height, p.created.date()))
        .collect()
}

/// managed-photos.json damaged (F-01 sets it aside and starts empty): the
/// photos were all still in their folder, but the sidebar lost every one of
/// them until someone put the registry back by hand. Now the photo folder is
/// scanned and its photos registered again, with their ids, sizes and the
/// day they were taken (the retention cleanup goes by it).
#[test]
fn a_damaged_photo_registry_is_rebuilt_from_the_photo_folder() {
    let root = scratch("rebuild");
    let settings = settings_in(&root);
    let config = root.join("config");
    let store = Store::at(&config, settings.clone()).unwrap();
    store.save_photo(tiny_frame(1), 0, false).unwrap();
    store
        .save_photo(
            Pixels {
                data: vec![200; 3 * 2 * 4],
                width: 3,
                height: 2,
            },
            1,
            false,
        )
        .unwrap();
    let source = root.join("source.png");
    RgbaImage::from_pixel(5, 4, image::Rgba([1, 2, 3, 255]))
        .save(&source)
        .unwrap();
    store.import_photo(&source).unwrap();
    drop(store);
    // A photo from long ago, whose file was copied in since.
    let old_day = Date::new(2020, 1, 1).unwrap();
    let old = settings.photo_dir.join("2020-01-01").join("42.jpg");
    fs::create_dir_all(old.parent().unwrap()).unwrap();
    image::RgbImage::from_pixel(7, 6, image::Rgb([9, 9, 9]))
        .save_with_format(&old, ImageFormat::Jpeg)
        .unwrap();
    let store = Store::at(&config, settings.clone()).unwrap();
    let mut want = listed(&store);
    drop(store);
    assert_eq!(want.len(), 3, "the old photo is not registered yet");
    want.insert(0, (42, old.clone(), 7, 6, old_day));
    // Neither someone else's file nor a half-written one is a photo of ours.
    let today = want[1].1.parent().unwrap().to_owned();
    fs::write(today.join("notes.txt"), b"x").unwrap();
    fs::write(today.join(".7.jpg.8.tmp"), b"partial").unwrap();
    fs::write(today.join("9.jpg"), b"not a picture").unwrap();

    fs::write(config.join("managed-photos.json"), [0u8; 64]).unwrap();
    let rebuilt = Store::at(&config, settings.clone()).unwrap();
    let got = listed(&rebuilt);
    rebuilt.finish_session().unwrap();
    assert!(old.exists(), "仅通过编号推断归属的照片不能自动删除");
    drop(rebuilt);
    // And the rebuilt registry is the one kept from now on.
    let reopened = listed(&Store::at(&config, settings).unwrap());
    let _ = fs::remove_dir_all(root);
    assert_eq!(got, want);
    assert_eq!(reopened, want);
}

/// The registry is damaged while the photo folder (a removable drive) is not
/// plugged in: the rebuild finds nothing, and must not save that empty result,
/// or the photos are never registered again once the drive is back.
#[test]
fn a_damaged_photo_registry_is_rebuilt_once_the_photo_folder_is_back() {
    let root = scratch("rebuild-unplugged");
    let settings = settings_in(&root);
    let config = root.join("config");
    let store = Store::at(&config, settings.clone()).unwrap();
    store.save_photo(tiny_frame(1), 0, false).unwrap();
    let want = listed(&store);
    drop(store);
    assert_eq!(want.len(), 1);
    let away = root.join("photos-away");
    fs::rename(&settings.photo_dir, &away).unwrap();
    fs::write(config.join("managed-photos.json"), [0u8; 64]).unwrap();
    let unplugged = Store::at(&config, settings.clone()).unwrap();
    assert!(listed(&unplugged).is_empty());
    unplugged.finish_session().unwrap();
    let mut elsewhere = settings.clone();
    elsewhere.photo_dir = root.join("new-photos");
    unplugged.save_settings(elsewhere.clone()).unwrap();
    let new = unplugged.save_photo(tiny_frame(2), 0, false).unwrap();
    drop(unplugged);
    fs::rename(&away, &settings.photo_dir).unwrap();
    let back = Store::at(&config, elsewhere).unwrap();
    let got = listed(&back);
    drop(back);
    let _ = fs::remove_dir_all(root);
    assert_eq!(got.len(), 2);
    assert!(got.contains(&want[0]));
    assert!(got.iter().any(|photo| photo.0 == new.id));
}

/// The photo folder on a removable drive that is not plugged in when the
/// day's cleanup runs: its expired photos were taken for gone and dropped
/// from the registry, so once the drive was back their files were never
/// cleaned up. They stay registered until the folder is there again.
#[test]
fn expired_photos_on_a_missing_photo_folder_are_cleaned_up_once_it_is_back() {
    let root = scratch("unplugged");
    let settings = settings_in(&root);
    let store = Store::at(root.join("config"), settings.clone()).unwrap();
    let old = store.save_photo(tiny_frame(1), 0, false).unwrap();
    let later = ZonedDateTime::now().date() + jiff::Span::new().days(400);
    let unplugged = root.join("unplugged");
    fs::rename(&settings.photo_dir, &unplugged).unwrap();
    let kept = {
        let mut state = store.state.lock().unwrap();
        let cleaned = cleanup_expired(Arc::make_mut(&mut state.registry), Some(180), later);
        cleaned.is_ok() && state.registry.photos.iter().any(|p| p.id == old.id)
    };
    let refused = store.delete_photo(old.id).is_err();
    fs::rename(&unplugged, &settings.photo_dir).unwrap();
    let (removed, forgotten) = {
        let mut state = store.state.lock().unwrap();
        let cleaned = cleanup_expired(Arc::make_mut(&mut state.registry), Some(180), later);
        (
            cleaned.is_ok() && !old.path.exists(),
            state.registry.photos.iter().all(|p| p.id != old.id),
        )
    };
    let _ = fs::remove_dir_all(root);
    assert!(kept, "the cleanup forgot a photo on a missing folder");
    assert!(
        refused,
        "deleting a photo on a missing folder reported success"
    );
    assert!(
        removed && forgotten,
        "the photo was not cleaned up once back"
    );
}
