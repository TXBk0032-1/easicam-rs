//! Fuzz tests for contacts on the pictures: random fingers, pens and mice
//! landing, moving and lifting on several pictures with every tool, with
//! undo, clearing and pictures going away in between.

use super::*;
use crate::session::Source;
use crate::test_rng::{Rng, iterations, seeds};
use std::collections::BTreeSet;

fn settings(rng: &mut Rng) -> Settings {
    Settings {
        tool: *rng.pick(&[Tool::Pen, Tool::Eraser, Tool::Move]),
        color: 0xFF00_0000 | rng.below(1 << 24) as u32,
        width: *rng.pick(&[0.0, 1.0, 4.0, 40.0]),
        ink_pressure: *rng.pick(&[0, 50, 100]),
        eraser: (rng.f32_in(1.0, 80.0), rng.f32_in(1.0, 80.0)),
        palm_boost: *rng.pick(&[1.0, 1.2]),
        dip: *rng.pick(&[1.0, 1.5, 2.0]),
        palm: rng.chance(0.8).then_some((48.0, 52.0)),
    }
}

/// The pictures on screen: the single view, or the cells of a comparison.
fn regions(s: &Session) -> Vec<Region> {
    let board = Rect::new(0.0, 0.0, 1600.0, 900.0);
    let cells = s.cells();
    if !s.comparison_active || cells.is_empty() {
        return vec![Region {
            id: s.current().id,
            rect: board,
            image: (1920.0, 1080.0),
        }];
    }
    cells
        .iter()
        .map(|c| Region {
            id: c.id(),
            rect: Rect::new(
                board.w * c.area.x,
                board.h * c.area.y,
                board.w * c.area.w,
                board.h * c.area.h,
            ),
            image: (1280.0, 960.0),
        })
        .collect()
}

fn sample(rng: &mut Rng, r: &Region, time: f64) -> Sample {
    let contact = match rng.below(5) {
        0 => None,
        1 => Some((rng.f32_in(60.0, 200.0), rng.f32_in(60.0, 200.0))),
        _ => Some((rng.f32_in(1.0, 20.0), rng.f32_in(1.0, 20.0))),
    };
    Sample {
        point: Point {
            x: r.rect.x + rng.f32_in(-20.0, r.rect.w + 20.0),
            y: r.rect.y + rng.f32_in(-20.0, r.rect.h + 20.0),
        },
        time,
        pressure: rng.chance(0.4).then(|| rng.f32_in(0.0, 1.0)),
        contact,
        eraser: rng.chance(0.1),
    }
}

fn instances(s: &Session) -> Vec<&crate::session::Instance> {
    let mut ids: Vec<u64> = s.cells().iter().map(|c| c.id()).collect();
    ids.push(s.current().id);
    ids.extend(1..s.cells().iter().map(|c| c.id()).max().unwrap_or(1) + 8);
    let set: BTreeSet<u64> = ids.into_iter().collect();
    set.into_iter().filter_map(|id| s.instance(id)).collect()
}

/// Strokes being drawn belong to contacts that are drawing them on that
/// picture, gestures to pictures that have gesture contacts, and every view
/// stays a view.
fn check(t: &Touches, s: &Session, at: &dyn Fn() -> String) {
    for i in instances(s) {
        for (pointer, stroke) in i.pending() {
            let c = t.contacts.get(&pointer);
            assert!(
                c.is_some_and(|c| c.role == Role::Ink && c.region.id == i.id),
                "{}: picture {} draws for pointer {pointer}, which is {:?}",
                at(),
                i.id,
                c.map(|c| (c.role, c.region.id))
            );
            assert!(
                stroke
                    .points
                    .iter()
                    .all(|p| p.x.is_finite() && p.y.is_finite()),
                "{}",
                at()
            );
            assert!(stroke.width.is_finite() && stroke.width > 0.0, "{}", at());
        }
        let v = i.transform;
        assert!(
            (MIN_ZOOM..=MAX_ZOOM).contains(&v.zoom) && v.pan_x.is_finite() && v.pan_y.is_finite(),
            "{}: picture {} {v:?}",
            at(),
            i.id
        );
        for stroke in &i.strokes {
            assert!(
                stroke
                    .points
                    .iter()
                    .all(|p| p.x.is_finite() && p.y.is_finite()),
                "{}",
                at()
            );
        }
    }
    let moving: BTreeSet<u64> = t
        .contacts
        .values()
        .filter(|c| c.role == Role::Gesture)
        .map(|c| c.region.id)
        .collect();
    let gestures: BTreeSet<u64> = t.gestures.keys().copied().collect();
    assert_eq!(gestures, moving, "{}: gestures", at());
}

use crate::session::{MAX_ZOOM, MIN_ZOOM};

/// Any order of contacts and board commands keeps contacts, strokes and
/// gestures in step, and ending every contact leaves nothing being drawn.
///
/// Seed 59 found a finger that had just started writing when a palm came
/// down beside it (pen mode, within `TOGETHER_MS`): the finger was turned
/// into a gesture contact and its ink dropped, but the palm became an
/// eraser, so no gesture was started and the finger did nothing more.
#[test]
fn random_contacts_keep_strokes_and_gestures_in_step() {
    for seed in seeds(iterations(3000)) {
        let mut rng = Rng::new(seed);
        let mut s = Session::new();
        if rng.chance(0.5) {
            for _ in 0..=rng.below(3) {
                let source = if rng.chance(0.3) {
                    Source::Live
                } else {
                    Source::Photo(rng.below(4) as u64 + 100)
                };
                let _ = s.add_comparison(source);
            }
        }
        let mut t = Touches::default();
        let mut set = settings(&mut rng);
        let mut time = rng.f32_in(0.0, 1e6) as f64;
        let mut log: Vec<String> = vec![];
        for step in 0..80 {
            time += *rng.pick(&[0.0, 1.0, 8.0, 50.0, 140.0, 400.0]);
            let pictures = regions(&s);
            let id = rng.below(6) as u32;
            let op = rng.below(14);
            match op {
                0..=3 => {
                    let r = *rng.pick(&pictures);
                    let device =
                        *rng.pick(&[Device::Touch, Device::Touch, Device::Pen, Device::Mouse]);
                    let sm = sample(&mut rng, &r, time);
                    log.push(format!("down {id} {device:?} on {}", r.id));
                    t.down(&mut s, &set, r, id, device, sm);
                }
                4..=8 => {
                    let r = t.contacts.get(&id).map(|c| c.region).unwrap_or(pictures[0]);
                    let sm = sample(&mut rng, &r, time);
                    log.push(format!("move {id}"));
                    t.moved(&mut s, &set, id, sm);
                }
                9 | 10 => {
                    let canceled = rng.chance(0.2);
                    log.push(format!("up {id} {canceled}"));
                    if canceled {
                        t.forget(&mut s, id);
                    } else {
                        let r = t.contacts.get(&id).map(|c| c.region).unwrap_or(pictures[0]);
                        t.finish(&mut s, &set, id, sample(&mut rng, &r, time));
                    }
                }
                11 => {
                    log.push("undo".into());
                    s.current_mut().undo();
                }
                12 => {
                    log.push("tool".into());
                    set = settings(&mut rng);
                }
                _ => match rng.below(4) {
                    0 => {
                        log.push("clear".into());
                        let picture = s.current().id;
                        t.clear_ink(&mut s, picture);
                    }
                    1 => {
                        // 画面移除后，它的触点停止。
                        if let Some(cell) = s.cells().first().map(|c| c.id()) {
                            log.push(format!("remove {cell}"));
                            s.remove_cell(cell);
                            let regions_after_removal = regions(&s);
                            t.settle_changed_regions(&mut s, &regions_after_removal);
                        }
                    }
                    2 => {
                        log.push("tips".into());
                        for (_, p) in t.tips(16.0, Duration::from_millis(50), 40.0, 0.0) {
                            assert!(p.x.is_finite() && p.y.is_finite());
                        }
                    }
                    _ => {
                        log.push("cancel".into());
                        t.cancel(&mut s);
                    }
                },
            }
            let at = || format!("seed {seed} step {step}: {log:?}");
            check(&t, &s, &at);
            let _ = (t.only(), t.erasers(), t.moving().count());
        }
        t.cancel(&mut s);
        assert!(t.is_empty() && t.gestures.is_empty(), "seed {seed}");
        for i in instances(&s) {
            assert_eq!(
                i.pending().count(),
                0,
                "seed {seed}: still drawing after cancel"
            );
        }
    }
}

/// Zooming about any points by any factor keeps the view inside its range
/// and, while the range allows, keeps the point under the fingers.
#[test]
fn zoom_about_keeps_the_point_under_the_fingers() {
    for seed in seeds(iterations(20000)) {
        let mut rng = Rng::new(seed);
        let mut v = ViewTransform::default();
        v.set_zoom(rng.f32_in(MIN_ZOOM, MAX_ZOOM));
        let rect = Rect::new(rng.f32_in(0.0, 800.0), rng.f32_in(0.0, 400.0), 800.0, 450.0);
        let (iw, ih) = (1920.0, 1080.0);
        let from = Point {
            x: rng.f32_in(0.0, 1600.0),
            y: rng.f32_in(0.0, 900.0),
        };
        let factor = *rng.pick(&[0.0, 1e-6, 0.5, 1.0, 1.1, 3.0, 1e6, f32::NAN, f32::INFINITY]);
        let local = |p: Point| Point {
            x: p.x - rect.x,
            y: p.y - rect.y,
        };
        let under = v.screen_to_image(iw, ih, rect.w, rect.h, local(from));
        let before = v.zoom;
        zoom_about(&mut v, rect, from, from, factor);
        assert!(
            (MIN_ZOOM..=MAX_ZOOM).contains(&v.zoom) && v.pan_x.is_finite() && v.pan_y.is_finite(),
            "seed {seed}: factor {factor} -> {v:?}"
        );
        if factor.is_finite() && (before * factor - v.zoom).abs() < 1e-3 {
            let after = v.screen_to_image(iw, ih, rect.w, rect.h, local(from));
            assert!(
                (after.x - under.x).abs() < 0.05 && (after.y - under.y).abs() < 0.05,
                "seed {seed}: {under:?} moved to {after:?}"
            );
        }
    }
}

/// A palm landing beside a finger that has just started writing erases,
/// and the finger keeps writing its stroke.
#[test]
fn a_palm_beside_a_writing_finger_leaves_it_writing() {
    let mut s = Session::new();
    let region = Region {
        id: s.current().id,
        rect: Rect::new(0.0, 0.0, 1000.0, 500.0),
        image: (1000.0, 500.0),
    };
    let pen = Settings {
        tool: Tool::Pen,
        color: 0xFF00_0000,
        width: 4.0,
        ink_pressure: 100,
        eraser: (40.0, 60.0),
        palm_boost: 1.0,
        dip: 1.0,
        palm: Some((48.0, 52.0)),
    };
    let at = |x: f32, time: f64, contact: Option<(f32, f32)>| Sample {
        point: Point { x, y: 100.0 },
        time,
        contact,
        ..Default::default()
    };
    let mut t = Touches::default();
    t.down(
        &mut s,
        &pen,
        region,
        1,
        Device::Touch,
        at(100.0, 0.0, Some((8.0, 8.0))),
    );
    t.moved(&mut s, &pen, 1, at(105.0, 10.0, Some((8.0, 8.0))));
    t.down(
        &mut s,
        &pen,
        region,
        2,
        Device::Touch,
        at(600.0, 40.0, Some((120.0, 140.0))),
    );
    assert_eq!(t.role(1), Some(Role::Ink));
    assert!(matches!(t.role(2), Some(Role::Erase(_))));
    t.moved(&mut s, &pen, 1, at(130.0, 60.0, Some((8.0, 8.0))));
    t.up(&mut s, 1, false);
    assert_eq!(s.current().strokes.len(), 1);
    assert_eq!(s.current().strokes[0].points.len(), 3);
}
