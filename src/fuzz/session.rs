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

/// A session after some random use: photos, cells, ink and undo steps.
fn used_session(rng: &mut Rng) -> Session {
    let mut s = Session::new();
    for _ in 0..rng.below(30) {
        match rng.below(9) {
            0 => s.set_source(random_source(rng)),
            1 | 2 => {
                let _ = s.add_comparison(random_source(rng));
            }
            3 => {
                let id = some_cell(rng, &s);
                let _ = s.enter_fullscreen(id);
            }
            4 => {
                let id = some_cell(rng, &s);
                let area = *rng.pick(&AREAS);
                let _ = s.apply_drop(id, area);
            }
            5 => {
                let (a, b) = (point(rng), point(rng));
                s.current_mut().erase(a, b, (1.5, 1.5), rng.chance(0.5));
            }
            6 => s.current_mut().clear(),
            _ => draw(rng, s.current_mut()),
        }
    }
    s
}

/// Pointers to every number in `v`.
fn numbers(v: &serde_json::Value, at: String, out: &mut Vec<String>) {
    match v {
        serde_json::Value::Number(_) => out.push(at),
        serde_json::Value::Array(a) => {
            for (i, x) in a.iter().enumerate() {
                numbers(x, format!("{at}/{i}"), out);
            }
        }
        serde_json::Value::Object(o) => {
            for (k, x) in o {
                numbers(
                    x,
                    format!("{at}/{}", k.replace('~', "~0").replace('/', "~1")),
                    out,
                );
            }
        }
        _ => {}
    }
}

/// Pointers to every array in `v`.
fn arrays(v: &serde_json::Value, at: String, out: &mut Vec<String>) {
    match v {
        serde_json::Value::Array(a) => {
            out.push(at.clone());
            for (i, x) in a.iter().enumerate() {
                arrays(x, format!("{at}/{i}"), out);
            }
        }
        serde_json::Value::Object(o) => {
            for (k, x) in o {
                arrays(
                    x,
                    format!("{at}/{}", k.replace('~', "~0").replace('/', "~1")),
                    out,
                );
            }
        }
        _ => {}
    }
}

/// Damage that leaves valid JSON of the right shape: a digit changed by a
/// disk error, an id from elsewhere in the file, an element lost or doubled.
fn damage_session(rng: &mut Rng, v: &mut serde_json::Value) {
    let mut ids = vec![];
    numbers(v, String::new(), &mut ids);
    let values: Vec<serde_json::Value> = ids.iter().filter_map(|p| v.pointer(p).cloned()).collect();
    for _ in 0..=rng.below(2) {
        if rng.chance(0.7) {
            let mut at = vec![];
            numbers(v, String::new(), &mut at);
            if at.is_empty() {
                continue;
            }
            let p = rng.pick(&at).clone();
            let with = match rng.below(4) {
                0 if !values.is_empty() => rng.pick(&values).clone(),
                1 => serde_json::json!(*rng.pick(&[0.0, -1.0, 0.5, 1e30, -1e30, 2.0, 255.0, 4.0])),
                2 => serde_json::json!(*rng.pick(&[0u64, 1, 2, 3, 7, 99, u64::MAX])),
                _ => {
                    let old = v.pointer(&p).and_then(|x| x.as_f64()).unwrap_or(0.0);
                    serde_json::json!(old + *rng.pick(&[1.0, -1.0, 10.0, 0.25]))
                }
            };
            *v.pointer_mut(&p).unwrap() = with;
        } else {
            let mut at = vec![];
            arrays(v, String::new(), &mut at);
            let p = rng.pick(&at).clone();
            let a = v.pointer_mut(&p).unwrap().as_array_mut().unwrap();
            if a.is_empty() {
                continue;
            }
            let i = rng.below(a.len());
            if rng.chance(0.5) {
                a.remove(i);
            } else {
                let x = a[i].clone();
                a.insert(i, x);
            }
        }
    }
}

/// Everything the window does with a session, in one go.
fn exercise(rng: &mut Rng, s: &mut Session) {
    let _ = s.current();
    let ids: Vec<u64> = s.cells().iter().map(Cell::id).collect();
    for step in 0..30 {
        match rng.below(12) {
            0 => draw(rng, s.current_mut()),
            1 => {
                let (a, b) = (point(rng), point(rng));
                s.current_mut().erase(a, b, (2.0, 2.0), rng.chance(0.5));
            }
            2 => {
                s.current_mut().undo();
            }
            3 => {
                let id = *rng.pick(&ids.iter().chain([&1, &2]).copied().collect::<Vec<_>>());
                if let Some(i) = s.instance_mut(id) {
                    draw(rng, i);
                    i.undo();
                }
            }
            4 => {
                let _ = s.add_comparison(random_source(rng));
            }
            5 => {
                let id = some_cell(rng, s);
                s.remove_cell(id);
            }
            6 => {
                let id = some_cell(rng, s);
                let area = *rng.pick(&AREAS);
                let _ = s.apply_drop(id, area);
            }
            7 => {
                if !s.exit_fullscreen() {
                    let id = some_cell(rng, s);
                    let _ = s.enter_fullscreen(id);
                }
            }
            8 => s.forget_photo(rng.below(5) as u64 + 100),
            9 => s.set_source(random_source(rng)),
            10 => {
                s.enter_compare();
                let id = some_cell(rng, s);
                s.select_cell(id);
            }
            _ => s.exit_compare(),
        }
        let i = s.current();
        let _ = i.visible_strokes().count();
        let _ = (
            step,
            i.transform
                .image_to_screen(800.0, 600.0, 1000.0, 500.0, Point::default()),
        );
    }
}

/// The layout invariants, every instance with an id of its own (ink goes to
/// the picture it was drawn on) and the photo shown present.
fn sound(s: &Session, seed: u64) {
    check(s, seed, 0, "load");
    let mut ids: Vec<u64> = [s.live.id]
        .into_iter()
        .chain(s.photos.values().map(|i| i.id))
        .chain(s.cells.iter().map(Cell::id))
        .collect();
    assert!(
        ids.iter().all(|&id| id < s.next_id),
        "seed {seed}: next id {} taken",
        s.next_id
    );
    ids.sort();
    let n = ids.len();
    ids.dedup();
    assert_eq!(ids.len(), n, "seed {seed}: two pictures share an id");
    if let Source::Photo(id) = s.current_source {
        assert!(
            s.photos.contains_key(&id),
            "seed {seed}: photo {id} shown but missing"
        );
    }
    for (key, i) in &s.photos {
        assert_eq!(
            i.source,
            Source::Photo(*key),
            "seed {seed}: photo filed wrongly"
        );
    }
    for i in s
        .cells
        .iter()
        .map(|c| &c.instance)
        .chain([&s.live])
        .chain(s.photos.values())
    {
        let t = i.transform;
        assert!(
            (MIN_ZOOM..=MAX_ZOOM).contains(&t.zoom) && t.pan_x.is_finite() && t.pan_y.is_finite(),
            "seed {seed}: {t:?}"
        );
        for stroke in &i.strokes {
            assert!(
                stroke.width.is_finite() && stroke.width > 0.0,
                "seed {seed}"
            );
            assert!(
                stroke
                    .points
                    .iter()
                    .all(|p| p.x.is_finite() && p.y.is_finite()),
                "seed {seed}: a point off the board"
            );
        }
    }
}

/// A recovery file that is valid JSON of the right shape but holds values
/// the program never writes (a flipped digit, an id from elsewhere, a lost
/// or doubled entry) loads as a sound session that the window can then use
/// without a panic: the photo shown is there, the cells keep the layout
/// rules, and every picture keeps an id of its own.
#[test]
fn damaged_recovered_sessions_do_not_panic() {
    let mut panics = vec![];
    for seed in seeds(iterations(3000)) {
        let mut rng = Rng::new(seed);
        let s = used_session(&mut rng);
        let mut v = serde_json::to_value(&s).unwrap();
        damage_session(&mut rng, &mut v);
        let Ok(mut loaded) = serde_json::from_value::<Session>(v) else {
            continue;
        };
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            sound(&loaded, seed);
            exercise(&mut rng, &mut loaded);
            sound(&loaded, seed);
        }));
        std::panic::set_hook(hook);
        if let Err(e) = outcome {
            let message = e
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| e.downcast_ref::<String>().cloned())
                .unwrap_or_default();
            panics.push(format!("seed {seed}: {message}"));
        }
    }
    assert!(
        panics.is_empty(),
        "{} sessions broken, e.g.\n{}",
        panics.len(),
        panics[..panics.len().min(8)].join("\n")
    );
}

/// 以逐笔精确裁剪为参照，覆盖缓存经过分割、撤销、外部编辑和文件恢复的过程。
#[test]
fn cached_eraser_agrees_with_exact_cuts() {
    for seed in seeds(iterations(150)) {
        let mut rng = Rng::new(seed);
        let mut i = Instance::new(1, Source::Live);
        for _ in 0..24 {
            draw(&mut rng, &mut i);
        }
        for step in 0..24 {
            match rng.below(8) {
                0 => {
                    i.undo();
                }
                1 => i = serde_json::from_slice(&serde_json::to_vec(&i).unwrap()).unwrap(),
                2 if !i.strokes.is_empty() => {
                    let at = rng.below(i.strokes.len());
                    let s = &mut i.strokes[at];
                    s.width = rng.f32_in(0.1, 25.0);
                    let k = rng.below(s.points.len());
                    s.points[k] = point(&mut rng);
                }
                _ => draw(&mut rng, &mut i),
            }
            let (a, b) = (point(&mut rng), point(&mut rng));
            let half = (rng.f32_in(0.0, 3.0), rng.f32_in(0.0, 3.0));
            let mut swept = Swept::new(a, b, half);
            // 参照路径跳过整笔和线段两层粗筛，逐段走半平面裁剪。
            swept.bounds = None;
            let tolerance = *rng.pick(&[0.01, 0.25, 4.0]);
            let mut expected = Vec::new();
            let mut hits = 0;
            for stroke in &i.strokes {
                if let Some(pieces) = cut(stroke, &swept, tolerance) {
                    hits += 1;
                    expected.extend(pieces);
                } else {
                    expected.push(stroke.clone());
                }
            }
            assert_eq!(
                i.erase_box(a, b, half, None, rng.chance(0.5), tolerance),
                hits,
                "seed {seed} step {step}"
            );
            // 精确参照和实际裁剪会分别分配新片段 ID，只比较内容和顺序。
            for (wanted, actual) in expected.iter_mut().zip(&i.strokes) {
                wanted.id = actual.id;
            }
            assert_eq!(i.strokes, expected, "seed {seed} step {step}");
            assert!(
                i.strokes
                    .bounds
                    .iter()
                    .copied()
                    .eq(i.strokes.iter().map(Stroke::bounds))
            );
        }
    }
}
