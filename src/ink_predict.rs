//! Pen tip prediction: a short extension of the stroke being drawn, so the
//! frame that reaches the screen a frame or two later shows the tip about where
//! the pen is by then. Never stored with the ink.
//!
//! Follows Chromium's `ui/base/prediction` KalmanPredictor: one constant-
//! acceleration Kalman filter per axis (state position, velocity, acceleration),
//! trusted after four samples and reset after a gap of more than 20 ms. Time is
//! the device's own sample time in milliseconds, never the arrival time: mouse
//! and pointer history deliver several samples at once.
//!
//! When the pen stops or slows sharply, the filter's acceleration swings the
//! guess back over the ink and then on past where the pen is: wrong ink for a
//! few samples. So the pen's last move bounds the guess: it goes no further
//! than that move would at the same pace (with some room to speed up), and
//! nowhere well off its way; a pen that stopped has none.
//!
//! A pen moving very slowly gets no guess either: the guess would be a pixel
//! or so, mostly the filter's noise, and careful slow drawing shows it as a
//! wobbling tip. Its speed is the way it went over the last 40 ms or so, not
//! the filter's, which jumps whenever the pace changes; and the guess comes
//! back only once the pen is clearly faster again, so a pen near that speed
//! does not flicker.

/// One axis: state (position, velocity, acceleration) in px, px/ms, px/ms².
#[derive(Clone, Debug)]
struct Axis {
    x: [f64; 3],
    p: [[f64; 3]; 3],
}

/// KalmanFilter kSigmaProcess / kSigmaMeasurement.
const SIGMA_PROCESS: f64 = 0.01;
const SIGMA_MEASUREMENT: f64 = 1.0;

impl Axis {
    fn new(z: f64) -> Self {
        Self {
            x: [z, 0.0, 0.0],
            p: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        }
    }

    fn update(&mut self, z: f64, dt: f64) {
        // Predict: x = F x, P = F P Fᵀ + Q, Q = σ q qᵀ with q = (dt²/2, dt, 1).
        let f = [[1.0, dt, 0.5 * dt * dt], [0.0, 1.0, dt], [0.0, 0.0, 1.0]];
        let q = [0.5 * dt * dt, dt, 1.0];
        let mut x = [0.0; 3];
        for (i, xi) in x.iter_mut().enumerate() {
            *xi = (0..3).map(|k| f[i][k] * self.x[k]).sum();
        }
        let mut fp = [[0.0; 3]; 3];
        for i in 0..3 {
            for j in 0..3 {
                fp[i][j] = (0..3).map(|k| f[i][k] * self.p[k][j]).sum();
            }
        }
        let mut p = [[0.0; 3]; 3];
        for i in 0..3 {
            for j in 0..3 {
                p[i][j] =
                    (0..3).map(|k| fp[i][k] * f[j][k]).sum::<f64>() + SIGMA_PROCESS * q[i] * q[j];
            }
        }
        // Update with the measured position (H = (1, 0, 0)).
        let s = p[0][0] + SIGMA_MEASUREMENT;
        let k = [p[0][0] / s, p[1][0] / s, p[2][0] / s];
        let y = z - x[0];
        for i in 0..3 {
            x[i] += k[i] * y;
        }
        let row0 = p[0];
        for i in 0..3 {
            for j in 0..3 {
                p[i][j] -= k[i] * row0[j];
            }
        }
        self.x = x;
        self.p = p;
    }
}

/// Samples before the filter is trusted (KalmanPredictor kStableIterNum).
const STABLE: u32 = 4;
/// A longer gap starts a new trajectory (InputPredictor kMaxTimeDelta).
const MAX_GAP_MS: f64 = 20.0;
/// The guess goes at most this much faster than the pen's last move ...
const SPEEDUP: f32 = 1.5;
/// ... and no more than 60 degrees off its way (the cosine). Curves turn far
/// less from one sample to the next.
const OFF_WAY: f32 = 0.5;
/// A guess shorter than this (pixels) is none.
const SHORTEST: f32 = 0.5;
/// A pen slowed below the slowest speed gets a guess again only once it goes
/// this many times as fast.
const SPEED_BACK: f64 = 1.5;
/// The pen's speed is how far it went over at least this long.
const SPEED_SPAN_MS: f64 = 40.0;

#[derive(Clone, Debug, Default)]
pub struct Predictor {
    axes: Option<(Axis, Axis)>,
    /// The last sample, and the one before it in the same trajectory.
    last: Option<(f64, f32, f32)>,
    before: Option<(f64, f32, f32)>,
    samples: u32,
    /// The samples of the last [`SPEED_SPAN_MS`], and the one before them.
    recent: VecDeque<(f64, f32, f32)>,
    /// The pen went too slowly to guess, and has not yet sped up again.
    slow: Cell<bool>,
}

impl Predictor {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// A sample at device time `t_ms`. Out-of-order or repeated times are
    /// dropped; a long gap restarts the filter.
    pub fn push(&mut self, t_ms: f64, x: f32, y: f32) {
        if let Some((t, ..)) = self.last {
            let dt = t_ms - t;
            // A long gap, or a clock that wrapped: start a new trajectory.
            if !(-MAX_GAP_MS..=MAX_GAP_MS).contains(&dt) {
                self.reset();
            } else if dt <= 0.0 {
                return;
            }
        }
        match (&mut self.axes, self.last) {
            (Some((ax, ay)), Some((t, ..))) => {
                let dt = t_ms - t;
                ax.update(x as f64, dt);
                ay.update(y as f64, dt);
            }
            _ => self.axes = Some((Axis::new(x as f64), Axis::new(y as f64))),
        }
        self.before = self.last;
        self.last = Some((t_ms, x, y));
        self.samples += 1;
        self.recent.push_back((t_ms, x, y));
        while self
            .recent
            .get(1)
            .is_some_and(|&(t, ..)| t <= t_ms - SPEED_SPAN_MS)
        {
            self.recent.pop_front();
        }
    }

    /// Pixels a millisecond over the last [`SPEED_SPAN_MS`] or so.
    fn speed(&self) -> f64 {
        match (self.recent.front(), self.recent.back()) {
            (Some(&(t0, x0, y0)), Some(&(t1, x1, y1))) if t1 > t0 => {
                ((x1 - x0) as f64).hypot((y1 - y0) as f64) / (t1 - t0)
            }
            _ => 0.0,
        }
    }

    /// Where the tip will be `ahead_ms` after the last sample, at most `max_px`
    /// from it. None until the filter is stable, nor when the pen's last move
    /// says it turned or stopped, nor while it goes slower than `slowest`
    /// pixels a millisecond (see the module).
    pub fn predict(&self, ahead_ms: f64, max_px: f32, slowest: f64) -> Option<(f32, f32)> {
        let ((ax, ay), (lt, lx, ly)) = (self.axes.as_ref()?, self.last?);
        if self.samples < STABLE {
            return None;
        }
        let speed = self.speed();
        let gate = if self.slow.get() {
            slowest * SPEED_BACK
        } else {
            slowest
        };
        self.slow.set(speed < gate);
        if self.slow.get() {
            return None;
        }
        let step = |a: &Axis| a.x[1] * ahead_ms + 0.5 * a.x[2] * ahead_ms * ahead_ms;
        let (dx, dy) = (step(ax) as f32, step(ay) as f32);
        let len = (dx * dx + dy * dy).sqrt();
        if !len.is_finite() {
            return None;
        }
        let mut limit = max_px;
        if let Some((bt, bx, by)) = self.before {
            let (mx, my) = (lx - bx, ly - by);
            let moved = (mx * mx + my * my).sqrt();
            if dx * mx + dy * my < OFF_WAY * len * moved {
                return None;
            }
            limit = limit.min(moved * (ahead_ms / (lt - bt)) as f32 * SPEEDUP);
        }
        if len.min(limit) < SHORTEST {
            return None;
        }
        let k = if len > limit { limit / len } else { 1.0 };
        Some((lx + dx * k, ly + dy * k))
    }

    /// Device time of the last sample.
    pub fn last_time(&self) -> Option<f64> {
        self.last.map(|(t, ..)| t)
    }
}

use std::cell::Cell;
use std::collections::VecDeque;

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic noise in [-a, a].
    struct Noise(u64, f32);
    impl Noise {
        fn next(&mut self) -> f32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 33) as f32 / (1u64 << 31) as f32 * 2.0 - 1.0) * self.1
        }
    }

    type Path = fn(f64) -> (f32, f32);

    /// Mean distance from the drawn tip to the true pen position `ahead` ms
    /// later: with no prediction, and with prediction capped at `max`.
    fn evaluate(path: Path, rate_ms: f64, ahead: f64, max: f32) -> (f32, f32) {
        let mut p = Predictor::default();
        let mut noise = Noise(7, 0.4);
        let (mut base, mut pred, mut n) = (0.0, 0.0, 0);
        let mut t = 0.0;
        while t < 600.0 {
            let (x, y) = path(t);
            let (mx, my) = (x + noise.next(), y + noise.next());
            p.push(t, mx, my);
            let (fx, fy) = path(t + ahead);
            if let Some((px, py)) = p.predict(ahead, max, 0.0) {
                base += ((fx - mx).powi(2) + (fy - my).powi(2)).sqrt();
                pred += ((fx - px).powi(2) + (fy - py).powi(2)).sqrt();
                n += 1;
            }
            t += rate_ms;
        }
        (base / n as f32, pred / n as f32)
    }

    // 2000 px/s ≈ a quick teacher's stroke on a 1080p board.
    fn line(t: f64) -> (f32, f32) {
        ((t * 2.0) as f32, 300.0)
    }
    fn circle(t: f64) -> (f32, f32) {
        let a = t * 2.0 / 120.0;
        (
            (500.0 + 120.0 * a.cos()) as f32,
            (500.0 + 120.0 * a.sin()) as f32,
        )
    }
    fn zigzag(t: f64) -> (f32, f32) {
        // Sharp turns every 100 ms.
        let leg = (t / 100.0).floor();
        let f = t / 100.0 - leg;
        let y = if leg as i64 % 2 == 0 { f } else { 1.0 - f } * 200.0;
        ((t * 1.0) as f32, y as f32)
    }
    fn stop(t: f64) -> (f32, f32) {
        ((t.min(300.0) * 2.0) as f32, 300.0)
    }

    #[test]
    fn prediction_brings_the_tip_closer_on_curves_and_lines() {
        for (name, path) in [
            ("line", line as Path),
            ("circle", circle),
            ("zigzag", zigzag),
        ] {
            for rate in [8.0, 4.0] {
                let (base, pred) = evaluate(path, rate, 16.0, 24.0);
                assert!(pred < base, "{name} @{rate} ms: {pred} vs {base}");
            }
        }
    }

    #[test]
    fn the_cap_and_a_stopped_pen_bound_the_overshoot() {
        let mut p = Predictor::default();
        for i in 0..20 {
            p.push(i as f64 * 8.0, i as f32 * 16.0, 0.0);
        }
        let (x, _) = p.predict(16.0, 5.0, 0.0).unwrap();
        assert!((x - (19.0 * 16.0 + 5.0)).abs() < 0.01, "{x}");
        // A long pause starts over: nothing to predict from one sample.
        p.push(400.0, 0.0, 0.0);
        assert!(p.predict(16.0, 5.0, 0.0).is_none());
        // Repeated time stamps are ignored.
        let before = p.last_time();
        p.push(400.0, 9.0, 9.0);
        assert_eq!(p.last_time(), before);
    }

    #[test]
    fn a_slow_pen_gets_no_guess_until_it_clearly_speeds_up() {
        // Rightwards at `pace` px/ms, a sample every 8 ms, each off by up to
        // 0.3 px; counting the samples the speed lets a guess through.
        let mut p = Predictor::default();
        let mut noise = Noise(3, 0.3);
        let (mut t, mut x) = (0.0, 0.0);
        let mut go = |p: &mut Predictor, pace: f32, samples: usize| {
            let mut guesses = 0;
            for _ in 0..samples {
                t += 8.0;
                x += pace * 8.0;
                p.push(t, x + noise.next(), noise.next());
                // Other guards may drop a guess of the noisy pen too.
                let guess = p.predict(12.0, 18.0, 0.08);
                assert!(guess.is_none() || !p.slow.get());
                guesses += (p.samples >= STABLE && !p.slow.get()) as usize;
            }
            guesses
        };
        assert_eq!(go(&mut p, 0.05, 40), 0, "slow tracing");
        // Faster, but not clearly faster than the slowest: still none.
        assert_eq!(go(&mut p, 0.1, 40), 0, "just above the slowest");
        assert!(go(&mut p, 0.3, 40) > 30, "clearly faster");
        // Slowing to just above the slowest keeps the guess.
        assert_eq!(go(&mut p, 0.1, 40), 40, "slowing a little");
        assert!(go(&mut p, 0.05, 40) < 30, "slow again");
    }

    #[test]
    fn a_turn_or_a_stop_drops_the_guess_at_once() {
        // 1250 px/s to the right, a sample every 8 ms.
        let mut p = Predictor::default();
        for i in 0..=30 {
            p.push(i as f64 * 8.0, i as f32 * 10.0, 0.0);
        }
        let (x, y) = p.predict(12.0, 18.0, 0.0).unwrap();
        assert!(x > 314.0 && y.abs() < 0.1, "runs on ahead: {x}");
        // Staying put: no guess, sample after sample (the filter alone guesses
        // back, then on past where the pen is).
        let mut q = p.clone();
        for k in 0..4 {
            q.push(248.0 + 8.0 * k as f64, 300.0, 0.0);
            assert_eq!(q.predict(12.0, 18.0, 0.0), None, "still, sample {k}");
        }
        // Turning back or down, the guess goes the new way at once.
        for (x, y) in [(290.0, 0.0), (300.0, 10.0)] {
            let mut q = p.clone();
            q.push(248.0, x, y);
            let (gx, gy) = q.predict(12.0, 18.0, 0.0).unwrap();
            assert!(
                gx <= 300.0 && (gy - y) * y >= 0.0,
                "to ({x}, {y}): ({gx}, {gy})"
            );
        }
        // Slowing down to 2 px a sample: the guess goes at most 1.5 times that
        // pace, where the filter runs on further.
        let mut q = p.clone();
        for k in 1..=3 {
            let x = 300.0 + 2.0 * k as f32;
            q.push(240.0 + 8.0 * k as f64, x, 0.0);
            let guess = q.predict(12.0, 18.0, 0.0);
            assert!(
                guess.is_none_or(|(g, _)| g <= x + 2.0 * 1.5 * 1.5 + 1e-3),
                "{guess:?}"
            );
        }
        // A curve keeps its guess.
        let mut c = Predictor::default();
        for i in 0..40 {
            let (x, y) = circle(i as f64 * 8.0);
            c.push(i as f64 * 8.0, x, y);
            if i >= STABLE as usize {
                assert!(c.predict(12.0, 18.0, 0.0).is_some(), "sample {i}");
            }
        }
    }

    /// Table for tuning: cargo test --release --lib ink_predict -- --ignored --nocapture
    #[test]
    #[ignore]
    fn tuning_table() {
        for (name, path) in [
            ("line", line as Path),
            ("circle", circle),
            ("zigzag", zigzag),
            ("stop", stop),
        ] {
            for rate in [8.0, 4.0] {
                for ahead in [8.0, 12.0, 16.0, 24.0] {
                    for max in [5.0, 12.0, 24.0, 48.0] {
                        let (base, pred) = evaluate(path, rate, ahead, max);
                        println!(
                            "{name:7} rate {rate:>2} ms ahead {ahead:>2} ms max {max:>2}: no prediction {base:6.1} px, predicted {pred:6.1} px"
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "fuzz/ink_predict.rs"]
mod fuzz;
