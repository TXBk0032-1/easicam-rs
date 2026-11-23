//! Fuzz tests for presenter identification and format choice: random device
//! strings and the format lists a camera might report.

use super::*;
use crate::test_rng::{Rng, iterations, seeds};

fn random_format(rng: &mut Rng) -> Format {
    let sizes = [
        (0, 0),
        (640, 480),
        (1280, 720),
        (1920, 1080),
        (2592, 1944),
        (3264, 2448),
        (3840, 2160),
        (4208, 3120),
        (u32::MAX, u32::MAX),
    ];
    let (width, height) = *rng.pick(&sizes);
    let (fps_num, fps_den) = *rng.pick(&[
        (30, 1),
        (25, 1),
        (15, 1),
        (5, 1),
        (30000, 1001),
        (60, 1),
        (0, 0),
        (30, 0),
        (u32::MAX, 1),
        (1, u32::MAX),
    ]);
    Format {
        subtype: *rng.pick(&[Subtype::Mjpeg, Subtype::Yuy2, Subtype::Other]),
        width,
        height,
        fps_num,
        fps_den,
    }
}

/// Any list: the choice is an index into it, never a format of another
/// subtype, and there is one whenever something can be streamed.
#[test]
fn choice_is_always_a_streamable_format() {
    for seed in seeds(iterations(20000)) {
        let mut rng = Rng::new(seed);
        let formats: Vec<Format> = (0..rng.below(10))
            .map(|_| random_format(&mut rng))
            .collect();
        let resolution = rng
            .chance(0.5)
            .then(|| (rng.below(5000) as u32, rng.below(5000) as u32))
            .or_else(|| {
                rng.chance(0.5).then(|| {
                    let f = random_format(&mut rng);
                    (f.width, f.height)
                })
            });
        let high = rng.chance(0.5);
        let any = formats
            .iter()
            .any(|f| f.subtype != Subtype::Other && f.width > 0 && f.height > 0);
        for choice in [
            choose_format(&formats),
            choose_format_with_settings(&formats, resolution, high),
        ] {
            if any {
                assert!(choice.is_some(), "seed {seed}: {formats:?}");
            }
            if let Some(i) = choice {
                assert!(i < formats.len());
                assert_ne!(formats[i].subtype, Subtype::Other, "seed {seed}");
            }
        }
    }
}

/// A format that reports no size cannot be opened (the decoder refuses a
/// 0x0 output), so it is never chosen while one with a size exists.
#[test]
fn a_format_without_a_size_is_not_chosen_over_one_with() {
    let f = [
        Format {
            subtype: Subtype::Mjpeg,
            width: 0,
            height: 0,
            fps_num: 30,
            fps_den: 1,
        },
        Format {
            subtype: Subtype::Yuy2,
            width: 640,
            height: 480,
            fps_num: 30,
            fps_den: 1,
        },
    ];
    assert_eq!(choose_format(&f), Some(1));
    assert_eq!(choose_format_with_settings(&f, None, false), Some(1));
}

/// With the high-frame-rate preference off, a remembered size that the
/// camera offers at several rates got whichever came last in the list:
/// with the usual fastest-first order, the slowest. The choice does not
/// depend on the order Media Foundation lists them in.
#[test]
fn choice_does_not_depend_on_the_order_formats_are_listed() {
    let mut rng = Rng::new(11);
    let mut mismatches = vec![];
    for seed in seeds(iterations(2000)) {
        let mut r = Rng::new(seed);
        let mut formats: Vec<Format> = (0..r.below(8) + 1).map(|_| random_format(&mut r)).collect();
        formats.retain(|f| f.width > 0 && f.fps_den > 0);
        let resolution = formats.first().map(|f| (f.width, f.height));
        let high = r.chance(0.5);
        let picked =
            |list: &[Format]| choose_format_with_settings(list, resolution, high).map(|i| list[i]);
        let before = picked(&formats);
        // Shuffle.
        for i in (1..formats.len()).rev() {
            let j = rng.below(i + 1);
            formats.swap(i, j);
        }
        let after = picked(&formats);
        let key = |f: Option<Format>| f.map(|f| (f.subtype, f.width, f.height, f.millifps()));
        if key(before) != key(after) {
            mismatches.push(format!("seed {seed} high {high}: {before:?} vs {after:?}"));
        }
    }
    assert!(
        mismatches.is_empty(),
        "{}",
        mismatches[..mismatches.len().min(5)].join("\n")
    );
}

/// Device strings of any shape, including non-ASCII ones cut in the
/// middle of the ids: parsing never panics, and only a Seewo vendor id with
/// a listed product id is a presenter.
#[test]
fn any_device_string_parses_safely() {
    let pieces = [
        "vid_", "VID_", "pid_", "PID_", "1ff7", "1FF7", "0f51", "0F8D", "0520", "&", "#", "\\",
        "展台", "é", "😀", "+1f7", "zzzz", "0", "mi_00", "{guid}",
    ];
    for seed in seeds(iterations(20000)) {
        let mut rng = Rng::new(seed);
        let s: String = (0..rng.below(12)).map(|_| *rng.pick(&pieces)).collect();
        let ids = usb_ids(&s);
        // Only four hex digits make an id, so the string spells it out.
        if let Some((vid, pid)) = ids {
            let l = s.to_ascii_lowercase();
            assert!(
                l.contains(&format!("vid_{vid:04x}")) && l.contains(&format!("pid_{pid:04x}")),
                "seed {seed}: {s} read as {vid:04x}:{pid:04x}"
            );
        }
        if let Some(model) = presenter_model(&s) {
            let (vid, pid) = ids.unwrap();
            assert_eq!(vid, SEEWO_VID, "seed {seed}: {s}");
            assert!(
                PRESENTER_PIDS.contains(&(pid, model)),
                "seed {seed}: {s} as {model}"
            );
        }
        assert_eq!(usb_ids(&s.to_ascii_uppercase()), ids, "seed {seed}: {s}");
        assert!(!same_link("", &s));
    }
    for (vid, pid) in [
        (0u16, 0u16),
        (0x1FF7, 0x0F51),
        (0xFFFF, 0xFFFF),
        (0x046D, 0x0F8D),
    ] {
        let s = format!(r"\\?\usb#vid_{vid:04x}&pid_{pid:04x}&mi_00#7&1#{{x}}");
        assert_eq!(usb_ids(&s), Some((vid, pid)));
    }
}
