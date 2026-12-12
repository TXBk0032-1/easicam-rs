//! Fuzz tests for the toolbar, sidebar, menus and forms: random clicks,
//! drags, scrolls and window sizes (tiny ones too), with the data the
//! window feeds in changing between them; every frame is drawn.

use super::*;
use crate::canvas::Recorder;
use crate::test_rng::{Rng, iterations, seeds};

fn some_point(rng: &mut Rng, m: &Model) -> (f32, f32) {
    let (w, h) = m.size;
    let l = m.layout();
    // Mostly on something that can be clicked.
    if !l.items.is_empty() && rng.chance(0.6) {
        let (_, r) = *rng.pick(&l.items);
        return (
            r.x + r.w * rng.f32_in(0.0, 1.0),
            r.y + r.h * rng.f32_in(0.0, 1.0),
        );
    }
    if rng.chance(0.05) {
        return (
            *rng.pick(&[-1.0, 0.0, w, w + 5.0, f32::MAX]),
            rng.f32_in(-10.0, h + 10.0),
        );
    }
    (rng.f32_in(0.0, w.max(1.0)), rng.f32_in(0.0, h.max(1.0)))
}

fn finite(r: &Rect) -> bool {
    r.x.is_finite() && r.y.is_finite() && r.w.is_finite() && r.h.is_finite()
}

/// Any sequence of input and data changes neither panics nor draws a
/// point that is not a number, and the layout stays finite.
///
/// Seed 1 found a form (调节 or 设置) open in a window narrower than the
/// form and its margins: placing it clamped between a margin and a smaller
/// maximum, which panicked.
#[test]
fn random_input_never_breaks_the_model() {
    for seed in seeds(iterations(600)) {
        let mut rng = Rng::new(seed);
        let dpi = *rng.pick(&[96, 120, 144, 192, 288]);
        let width = *rng.pick(&[640, 1024, 1280, 1920, 3840]);
        let mut m = Model::new(crate::theme::Metrics::for_window(dpi, width));
        m.resize(width as f32, width as f32 * 9.0 / 16.0);
        let mut log = vec![];
        for step in 0..120 {
            let op = rng.below(20);
            match op {
                0..=5 => {
                    let (x, y) = some_point(&mut rng, &m);
                    m.pointer_down(x, y);
                    if rng.chance(0.5) {
                        let (dx, dy) = (rng.f32_in(-300.0, 300.0), rng.f32_in(-300.0, 300.0));
                        m.pointer_move(x + dx, y + dy);
                    }
                    let (ux, uy) = if rng.chance(0.8) {
                        (x, y)
                    } else {
                        some_point(&mut rng, &m)
                    };
                    let command = m.pointer_up(ux, uy);
                    log.push(format!("click {x:.0},{y:.0} -> {command:?}"));
                }
                6 => {
                    let (x, y) = some_point(&mut rng, &m);
                    m.pointer_move(x, y);
                    log.push("move".into());
                }
                7 => {
                    m.scroll(*rng.pick(&[-1000, -120, -1, 1, 120, 1000, i32::MIN, i32::MAX]));
                    log.push("scroll".into());
                }
                8 => {
                    let (w, h) = *rng.pick(&[
                        (0.0, 0.0),
                        (1.0, 1.0),
                        (120.0, 80.0),
                        (800.0, 600.0),
                        (1920.0, 1080.0),
                        (7680.0, 4320.0),
                        (300.0, 2000.0),
                    ]);
                    m.resize(w, h);
                    log.push(format!("resize {w}x{h}"));
                }
                9 => {
                    let n = rng.below(40);
                    m.photo_rows = (0..n as u64)
                        .map(|i| (i + 1, format!("照片 {i}")))
                        .collect();
                    m.selected_photo = (n > 0 && rng.chance(0.5)).then(|| rng.below(n + 2) as u64);
                    if n > 0 && rng.chance(0.5) {
                        m.photo_captured(rng.below(n) as u64 + 1);
                    }
                    log.push(format!("{n} photos"));
                }
                10 => {
                    m.compare = rng.chance(0.5);
                    m.is_live = rng.chance(0.5);
                    m.fullscreen = rng.chance(0.3);
                    m.add_enabled = rng.chance(0.5);
                    m.can_add_live = rng.chance(0.5);
                    m.presenter =
                        crate::camera::presenter("vid_1ff7&pid_0f51").filter(|_| rng.chance(0.5));
                    m.frozen = rng.chance(0.2);
                    m.no_camera_hint = rng.chance(0.2);
                    log.push("flags".into());
                }
                11 => {
                    m.resolutions = (0..rng.below(12))
                        .map(|_| (rng.below(5000) as u32, rng.below(5000) as u32))
                        .collect();
                    m.current_resolution =
                        m.resolutions.first().copied().filter(|_| rng.chance(0.7));
                    m.retention_days = rng.next_u64() as u16;
                    m.pen_width = rng.next_u64() as u8;
                    m.pen_color = rng.next_u64() as u32;
                    m.storage_path = "D:\\展台照片\\".repeat(rng.below(20));
                    log.push("settings".into());
                }
                12 => {
                    m.show_toast("提示".repeat(rng.below(50)));
                    log.push("toast".into());
                }
                13 => {
                    m.reset_transient();
                    log.push("reset".into());
                }
                14 => {
                    m.pointer_cancel();
                    log.push("cancel".into());
                }
                15 => {
                    m.pointer_leave();
                    log.push("leave".into());
                }
                16 => {
                    // A long press: hold, then the timer ticks.
                    let (x, y) = some_point(&mut rng, &m);
                    m.pointer_down(x, y);
                    if let Some(at) = m.pressed_at.as_mut() {
                        *at -= LONG_PRESS + Duration::from_millis(1);
                    }
                    m.long_press_tick();
                    let _ = m.pointer_up(x, y);
                    log.push("hold".into());
                }
                17 => {
                    m.remind_return_to_live();
                    m.scroll_to_end();
                    log.push("remind".into());
                }
                _ => {
                    if let Some(t) = m.panel_transition.as_mut() {
                        t.started -= PANEL_TRANSITION_DURATION;
                    }
                    m.advance_panel_transition();
                    log.push("settle".into());
                }
            }
            while m.take_command().is_some() {}
            let at = || {
                format!(
                    "seed {seed} step {step}: {}",
                    log[log.len().saturating_sub(12)..].join("; ")
                )
            };
            let l = m.layout();
            assert!(l.toolbar_top.is_finite(), "{}", at());
            assert!(
                l.items.iter().all(|(_, r)| finite(r)),
                "{}: item rect",
                at()
            );
            let mut c = Recorder::default();
            m.draw(&mut c);
            m.draw_thumbnail_overlays(&mut c);
            m.draw_live_placeholder(&mut c, m.video_rect());
            assert!(
                c.points.iter().all(|p| p.0.is_finite() && p.1.is_finite()),
                "{}: drew a point that is not a number",
                at()
            );
            let _ = (
                m.thumbnail_rects(),
                m.popup_fade_active(),
                m.emphasis_active(),
            );
            let _ = m.over_sidebar(1.0, 1.0);
        }
    }
}
