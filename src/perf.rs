//! Rolling timings of the live picture's stages, written to the diagnostic log every
//! [`PERIOD`] while frames flow, so a slow stage on a real machine shows up in the
//! log without a debugger.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

/// How often a meter reports.
pub const PERIOD: Duration = Duration::from_secs(10);
// 1 ms 一档，最后一档保留超过 255 ms 的样本。空间与样本数无关。
const BINS: usize = 257;

/// Timings of named stages since the last report.
pub struct Meter {
    name: &'static str,
    enabled: bool,
    since: Instant,
    stages: Vec<Stage>,
}

struct Stage {
    label: &'static str,
    count: u32,
    total: Duration,
    max: Duration,
    bins: Option<Box<[u32; BINS]>>,
}

impl Stage {
    fn percentile(&self, p: u64) -> f64 {
        let target = (u64::from(self.count) * p).div_ceil(100);
        let mut seen = 0;
        for (i, &count) in self.bins.as_ref().unwrap().iter().enumerate() {
            seen += u64::from(count);
            if seen >= target {
                return if i == BINS - 1 {
                    self.max.as_secs_f64() * 1000.0
                } else {
                    (i as f64).min(self.max.as_secs_f64() * 1000.0)
                };
            }
        }
        self.max.as_secs_f64() * 1000.0
    }
}

impl Meter {
    pub fn new(name: &'static str) -> Self {
        Self {
            enabled: false,
            ..Self::starting(name, Instant::now())
        }
    }

    fn starting(name: &'static str, since: Instant) -> Self {
        Self {
            name,
            enabled: true,
            since,
            stages: Vec::new(),
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled != enabled {
            self.enabled = enabled;
            self.restart();
        }
    }

    pub fn start_timing(&self) -> Option<Instant> {
        self.enabled.then(Instant::now)
    }

    /// One run of `label` that took `took`.
    pub fn add(&mut self, label: &'static str, took: Duration) {
        self.sample(label, Some(took));
    }

    fn sample(&mut self, label: &'static str, duration: Option<Duration>) {
        if !self.enabled {
            return;
        }
        let stage = match self.stages.iter().position(|s| s.label == label) {
            Some(i) => &mut self.stages[i],
            None => {
                self.stages.push(Stage {
                    label,
                    count: 0,
                    total: Duration::ZERO,
                    max: Duration::ZERO,
                    bins: None,
                });
                self.stages.last_mut().unwrap()
            }
        };
        stage.count += 1;
        if let Some(took) = duration {
            stage.total += took;
            stage.max = stage.max.max(took);
            let bin = took.as_nanos().div_ceil(1_000_000).min((BINS - 1) as u128) as usize;
            stage.bins.get_or_insert_with(|| Box::new([0; BINS]))[bin] += 1;
        }
    }

    /// One `label` event with no duration of its own.
    pub fn count(&mut self, label: &'static str) {
        self.sample(label, None);
    }

    /// Start over, for when frames stop and start again (a pause is not a slow frame).
    pub fn restart(&mut self) {
        self.since = Instant::now();
        self.stages.clear();
    }

    /// 到达报告周期后取出摘要，调用方可在后台写盘。
    pub fn take_report(&mut self) -> Option<String> {
        self.enabled
            .then(|| self.report_at(Instant::now()))
            .flatten()
    }

    /// The report once [`PERIOD`] has passed since the last one, then start over.
    /// A meter left idle for several periods starts over without reporting: rates
    /// over a pause would only look slow.
    fn report_at(&mut self, now: Instant) -> Option<String> {
        let span = now.saturating_duration_since(self.since);
        if span < PERIOD {
            return None;
        }
        let line = (span < PERIOD * 3 && !self.stages.is_empty()).then(|| self.format(span));
        self.since = now;
        self.stages.clear();
        line
    }

    fn format(&self, span: Duration) -> String {
        let secs = span.as_secs_f64();
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        let mut line = format!("perf {} over {secs:.1}s:", self.name);
        for (i, s) in self.stages.iter().enumerate() {
            let sep = if i == 0 { " " } else { "; " };
            let _ = write!(line, "{sep}{} {:.1}/s", s.label, s.count as f64 / secs);
            if s.bins.is_some() {
                let _ = write!(
                    line,
                    " avg {:.1} ms p95 {:.1} ms p99 {:.1} ms max {:.1} ms",
                    ms(s.total) / s.count as f64,
                    s.percentile(95),
                    s.percentile(99),
                    ms(s.max)
                );
            }
        }
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_only_while_enabled_and_resets_when_toggled() {
        let mut meter = Meter::new("capture");
        meter.count("off");
        assert!(meter.start_timing().is_none());
        assert!(meter.stages.is_empty());
        meter.set_enabled(true);
        meter.count("on");
        assert!(meter.start_timing().is_some());
        assert_eq!(meter.stages.len(), 1);
        meter.set_enabled(false);
        assert!(meter.stages.is_empty());
    }

    #[test]
    fn reports_rates_and_times_after_a_period() {
        let t0 = Instant::now();
        let mut m = Meter::starting("capture", t0);
        for i in 0..200 {
            m.add("read", Duration::from_millis(40 + (i % 2) * 20));
        }
        m.count("dropped");
        assert_eq!(m.report_at(t0 + Duration::from_secs(9)), None);
        let line = m.report_at(t0 + Duration::from_secs(10)).unwrap();
        assert_eq!(
            line,
            "perf capture over 10.0s: read 20.0/s avg 50.0 ms p95 60.0 ms p99 60.0 ms max 60.0 ms; dropped 0.1/s"
        );
        // Counting starts again after a report.
        m.count("dropped");
        let line = m.report_at(t0 + Duration::from_secs(20)).unwrap();
        assert_eq!(line, "perf capture over 10.0s: dropped 0.1/s");
    }

    #[test]
    fn a_long_pause_starts_over_without_a_report() {
        let t0 = Instant::now();
        let mut m = Meter::starting("ui", t0);
        m.add("upload", Duration::from_millis(5));
        assert_eq!(m.report_at(t0 + Duration::from_secs(60)), None);
        m.add("upload", Duration::from_millis(7));
        let line = m.report_at(t0 + Duration::from_secs(70)).unwrap();
        assert_eq!(
            line,
            "perf ui over 10.0s: upload 0.1/s avg 7.0 ms p95 7.0 ms p99 7.0 ms max 7.0 ms"
        );
    }

    #[test]
    fn reports_tail_without_storing_every_sample() {
        let t0 = Instant::now();
        let mut m = Meter::starting("ui", t0);
        for _ in 0..98 {
            m.add("paint", Duration::from_millis(6));
        }
        m.add("paint", Duration::from_millis(61));
        m.add("paint", Duration::from_millis(320));
        let line = m.report_at(t0 + PERIOD).unwrap();
        assert!(line.contains("p95 6.0 ms p99 61.0 ms max 320.0 ms"));
    }

    #[test]
    fn nothing_measured_reports_nothing() {
        let t0 = Instant::now();
        let mut m = Meter::starting("ui", t0);
        assert_eq!(m.report_at(t0 + Duration::from_secs(10)), None);
    }
}
