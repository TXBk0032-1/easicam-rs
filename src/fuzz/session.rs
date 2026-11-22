//! Fuzz tests for the session: random command sequences against the
//! layout invariants, ink edits against an undo model, and the view
//! transform's round trip.

use super::*;
use crate::test_rng::{Rng, iterations, seeds};

const AREAS: [Area; 7] = [
    Area::FULL,
    Area::LEFT,
    Area::RIGHT,
    Area::TOP_LEFT,
    Area::TOP_RIGHT,
    Area::BOTTOM_LEFT,
    Area::BOTTOM_RIGHT,
];

fn random_source(rng: &mut Rng) -> Source {
    if rng.chance(0.3) {
        Source::Live
    } else {
        Source::Photo(rng.below(5) as u64 + 100)
    }
}

/// Some cell id, now and then one that is not there.
fn some_cell(rng: &mut Rng, s: &Session) -> u64 {
    if s.cells.is_empty() || rng.chance(0.1) {
        rng.below(40) as u64
    } else {
        rng.pick(&s.cells).id()
    }
}

fn point(rng: &mut Rng) -> Point {
    Point {
        x: rng.below(12) as f32 * 2.5,
        y: rng.below(8) as f32 * 2.5,
    }
}

fn draw(rng: &mut Rng, i: &mut Instance) {
    let pressure = rng.chance(0.3).then(|| rng.f32_in(0.0, 1.0));
    i.pen_begin(
        9,
        point(rng),
        0xFF00_0000 | rng.below(255) as u32,
        2.0,
        pressure,
    );
    for _ in 0..rng.below(6) {
        let pressure = rng.chance(0.5).then(|| rng.f32_in(0.0, 1.0));
        i.pen_append(9, point(rng), pressure);
    }
    if rng.chance(0.9) {
        i.pen_end(9);
    } else {
        i.cancel_stroke(9);
    }
}

fn check(s: &Session, seed: u64, step: usize, op: &str) {
    let at = || format!("seed {seed} step {step} after {op}");
    assert!(s.cells.len() <= 4, "{}: {} cells", at(), s.cells.len());
    assert!(
        s.cells
            .iter()
            .filter(|c| c.instance.source == Source::Live)
            .count()
            <= 1,
        "{}: two live cells",
        at()
    );
    let mut ids: Vec<u64> = s.cells.iter().map(Cell::id).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), s.cells.len(), "{}: duplicate cell ids", at());
    if s.comparison_active {
        assert!(!s.cells.is_empty(), "{}: comparing without cells", at());
    }
    if let Some(active) = s.active_cell
        && !s.cells.is_empty()
    {
        assert!(
            s.cells.iter().any(|c| c.id() == active),
            "{}: active cell {active} is gone",
            at()
        );
    }
    match &s.fullscreen {
        Some((id, areas)) => {
            assert!(
                s.cells.iter().any(|c| c.id() == *id),
                "{}: full-screen cell {id} is gone",
                at()
            );
            assert!(
                areas
                    .iter()
                    .all(|(cell, _)| s.cells.iter().any(|c| c.id() == *cell)),
                "{}: saved layout keeps a removed cell",
                at()
            );
        }
        None => {
            for (i, a) in s.cells.iter().enumerate() {
                assert!(a.area.valid(), "{}: invalid area {:?}", at(), a.area);
                for b in &s.cells[i + 1..] {
                    assert!(
                        !a.area.overlaps(b.area),
                        "{}: cells {} {:?} and {} {:?} overlap",
                        at(),
                        a.id(),
                        a.area,
                        b.id(),
                        b.area
                    );
                }
            }
        }
    }
    // Neither may panic.
    let _ = s.current();
    let mut copy = s.clone();
    let _ = copy.current_mut();
    // What recovery saves comes back as it was.
    let saved = serde_json::to_value(s).unwrap();
    let back: Session = serde_json::from_value(saved.clone()).unwrap();
    assert_eq!(serde_json::to_value(&back).unwrap(), saved, "{}", at());
}

/// Any sequence of session commands keeps the layout sound: at most four
/// cells, one live, none overlapping outside full screen, the active and
/// full-screen cells present, and the state saves and loads unchanged.
#[test]
fn random_session_commands_keep_the_layout_sound() {
    for seed in seeds(iterations(2000)) {
        let mut rng = Rng::new(seed);
        let mut s = Session::new();
        for step in 0..60 {
            let op = match rng.below(15) {
                0 => {
                    s.set_source(random_source(&mut rng));
                    "set_source"
                }
                1 | 2 => {
                    let _ = s.add_comparison(random_source(&mut rng));
                    "add_comparison"
                }
                3 => {
                    s.enter_compare();
                    "enter_compare"
                }
                4 => {
                    s.exit_compare();
                    "exit_compare"
                }
                5 => {
                    let id = some_cell(&mut rng, &s);
                    s.select_cell(id);
                    "select_cell"
                }
                6 => {
                    s.forget_photo(rng.below(5) as u64 + 100);
                    "forget_photo"
                }
                7 => {
                    let id = some_cell(&mut rng, &s);
                    s.remove_cell(id);
                    "remove_cell"
                }
                8 => {
                    let id = some_cell(&mut rng, &s);
                    let _ = s.enter_fullscreen(id);
                    "enter_fullscreen"
                }
                9 => {
                    s.exit_fullscreen();
                    "exit_fullscreen"
                }
                10 | 11 => {
                    let id = some_cell(&mut rng, &s);
                    let area = *rng.pick(&AREAS);
                    let _ = s.apply_drop(id, area);
                    "apply_drop"
                }
                12 => {
                    draw(&mut rng, s.current_mut());
                    "draw"
                }
                13 => {
                    let (a, b) = (point(&mut rng), point(&mut rng));
                    let more = rng.chance(0.5);
                    s.current_mut().erase(a, b, (1.5, 1.5), more);
                    "erase"
                }
                _ => {
                    s.current_mut().undo();
                    "undo"
                }
            };
            check(&s, seed, step, op);
        }
    }
}

type Ink = Vec<(Vec<Point>, Vec<f32>, u32, f32)>;

fn ink(i: &Instance) -> Ink {
    i.strokes
        .iter()
        .map(|s| (s.points.clone(), s.pressure.clone(), s.color, s.width))
        .collect()
}

/// Ink edits against a model of what undo must give back: every step taken
/// returns the board exactly as it was before the step, where a sweep of the
/// eraser (`more`) is one step however many cuts it made.
#[test]
fn undo_returns_every_ink_step_exactly() {
    for seed in seeds(iterations(3000)) {
        let mut rng = Rng::new(seed);
        let mut i = Instance::new(1, Source::Live);
        // (step is an eraser cut, board before it)
        let mut steps: Vec<(bool, Ink)> = vec![];
        let mut log = vec![];
        for _ in 0..40 {
            let before = ink(&i);
            let push = |steps: &mut Vec<(bool, Ink)>, cut: bool, board: Ink| {
                if steps.len() >= UNDO_LIMIT {
                    steps.remove(0);
                }
                steps.push((cut, board));
            };
            match rng.below(10) {
                0..=3 => {
                    log.push("draw");
                    let had = i.history.len();
                    draw(&mut rng, &mut i);
                    if i.strokes.len() != before.len() || i.history.len() != had {
                        push(&mut steps, false, before);
                    }
                }
                4 => {
                    log.push("clear");
                    if !before.is_empty() {
                        push(&mut steps, false, before.clone());
                    }
                    i.clear();
                }
                5..=7 => {
                    let (a, b) = (point(&mut rng), point(&mut rng));
                    let half = (rng.f32_in(0.0, 4.0), rng.f32_in(0.0, 4.0));
                    let more = rng.chance(0.6);
                    log.push(if more { "erase+" } else { "erase" });
                    let merges = more && steps.last().is_some_and(|(cut, _)| *cut);
                    if i.erase(a, b, half, more) > 0 && !merges {
                        push(&mut steps, true, before);
                    }
                }
                _ => {
                    log.push("undo");
                    let undone = i.undo();
                    match steps.pop() {
                        Some((_, board)) => {
                            assert!(undone, "seed {seed}: undo refused, {log:?}");
                            assert_eq!(ink(&i), board, "seed {seed}: {log:?}");
                        }
                        None => assert!(!undone, "seed {seed}: undo with nothing to undo"),
                    }
                }
            }
            assert_eq!(
                i.history.len(),
                steps.len(),
                "seed {seed}: undo steps {log:?}"
            );
        }
    }
}

/// `screen_to_image` undoes `image_to_screen` for every transform the view
/// can reach, also on tiny and odd-shaped windows and pictures.
#[test]
fn view_transform_round_trips() {
    for seed in seeds(iterations(20000)) {
        let mut rng = Rng::new(seed);
        let mut t = ViewTransform {
            quarter_turns: rng.below(8) as u8,
            mirror: rng.chance(0.5),
            pan_x: rng.f32_in(-5000.0, 5000.0),
            pan_y: rng.f32_in(-5000.0, 5000.0),
            ..Default::default()
        };
        t.set_zoom(rng.f32_in(0.0, 20.0));
        let (iw, ih) = (rng.f32_in(1.0, 8000.0), rng.f32_in(1.0, 8000.0));
        let (sw, sh) = (rng.f32_in(1.0, 8000.0), rng.f32_in(1.0, 8000.0));
        let p = Point {
            x: rng.f32_in(-iw, 2.0 * iw),
            y: rng.f32_in(-ih, 2.0 * ih),
        };
        let screen = t.image_to_screen(iw, ih, sw, sh, p);
        let back = t.screen_to_image(iw, ih, sw, sh, screen);
        // f32 rounding of the screen point, seen through the scale.
        let (rw, rh) = if t.quarter_turns.is_multiple_of(2) {
            (iw, ih)
        } else {
            (ih, iw)
        };
        let scale = (sw / rw).min(sh / rh) * t.zoom;
        let magnitude = screen.x.abs() + screen.y.abs() + sw + sh;
        let tolerance = 8.0 * f32::EPSILON * magnitude / scale + 1e-4 * (iw + ih);
        assert!(
            (back.x - p.x).abs() <= tolerance && (back.y - p.y).abs() <= tolerance,
            "seed {seed}: {p:?} -> {screen:?} -> {back:?} with {t:?}"
        );
    }
}
