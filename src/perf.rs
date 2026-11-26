//! Rolling timings of the live picture's stages, written to the diagnostic log every
//! [`PERIOD`] while frames flow, so a slow stage on a real machine shows up in the
//! log without a debugger.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

/// How often a meter reports.
pub const PERIOD: Duration = Duration::from_secs(10);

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
                });
                self.stages.last_mut().unwrap()
            }
        };
        stage.count += 1;
        stage.total += took;
        stage.max = stage.max.max(took);
    }

    /// One `label` event with no duration of its own.
    pub fn count(&mut self, label: &'static str) {
        self.add(label, Duration::ZERO);
    }

    /// Start over, for when frames stop and start again (a pause is not a slow frame).
    pub fn restart(&mut self) {
        self.since = Instant::now();
        self.stages.clear();
    }

    /// Write the report to the diagnostic log once a period has passed.
    pub fn tick(&mut self) {
        if self.enabled
            && let Some(line) = self.report_at(Instant::now())
        {
            crate::diagnostic!("{line}");
        }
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
            if !s.total.is_zero() {
                let _ = write!(
                    line,
                    " avg {:.1} ms max {:.1} ms",
                    ms(s.total) / s.count as f64,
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
            "perf capture over 10.0s: read 20.0/s avg 50.0 ms max 60.0 ms; dropped 0.1/s"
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
            "perf ui over 10.0s: upload 0.1/s avg 7.0 ms max 7.0 ms"
        );
    }

    #[test]
    fn nothing_measured_reports_nothing() {
        let t0 = Instant::now();
        let mut m = Meter::starting("ui", t0);
        assert_eq!(m.report_at(t0 + Duration::from_secs(10)), None);
    }
}
