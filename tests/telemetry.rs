//! 仅在集成测试中编译遥测原型，避免将它引入应用。
#[path = "../src/telemetry.rs"]
mod telemetry;

use serde_json::{json, to_value};
use std::time::Duration;
use telemetry::{Event, Telemetry};

#[test]
fn disabled_by_default_and_discards_pending_counts_on_disable() {
    let mut stats = Telemetry::default();
    stats.record(Event::StreamLost);
    stats.set_enabled(true);
    assert!(stats.take_snapshot().is_none());

    stats.record(Event::PhotoFailed);
    stats.set_enabled(false);
    stats.record(Event::Reconnected);
    stats.set_enabled(true);
    assert!(stats.take_snapshot().is_none());
}

#[test]
fn snapshot_contains_only_aggregate_counts_and_drains_once() {
    let mut stats = Telemetry::default();
    stats.set_enabled(true);
    stats.record(Event::FirstFrame(Duration::from_millis(300)));
    stats.record(Event::StreamLost);
    stats.set_enabled(true);
    stats.record(Event::StreamLost);
    stats.record(Event::Reconnected);
    stats.record(Event::FocusTimedOut);
    stats.record(Event::PhotoSaved(Duration::from_secs(2)));
    stats.record(Event::PhotoFailed);
    stats.record(Event::WhiteboardSent);
    stats.record(Event::WhiteboardFailed);
    stats.record(Event::WhiteboardFailed);
    let snapshot = stats.take_snapshot().unwrap();
    assert!(stats.take_snapshot().is_none());
    assert_eq!(
        to_value(snapshot).unwrap(),
        json!({
            "first_frame": {
                "up_to_100ms": 0, "over_100_to_500ms": 1, "over_500_to_1000ms": 0,
                "over_1000_to_3000ms": 0, "over_3000ms": 0
            },
            "stream_lost": 2, "reconnected": 1, "focus_timed_out": 1,
            "photo_saved": {
                "up_to_100ms": 0, "over_100_to_500ms": 0, "over_500_to_1000ms": 0,
                "over_1000_to_3000ms": 1, "over_3000ms": 0
            },
            "photo_failed": 1, "whiteboard_sent": 1, "whiteboard_failed": 2
        })
    );

    stats.record(Event::Reconnected);
    let next = to_value(stats.take_snapshot().unwrap()).unwrap();
    assert_eq!(next["reconnected"], 1);
    assert_eq!(next["stream_lost"], 0);
}

#[test]
fn exact_limits_and_submillisecond_overruns_use_different_buckets() {
    let mut stats = Telemetry::default();
    stats.set_enabled(true);
    for limit in [100, 500, 1000, 3000] {
        let t = Duration::from_millis(limit);
        stats.record(Event::FirstFrame(t));
        stats.record(Event::PhotoSaved(t + Duration::from_nanos(1)));
    }
    stats.record(Event::FirstFrame(Duration::ZERO));
    stats.record(Event::PhotoSaved(Duration::MAX));
    let snapshot = to_value(stats.take_snapshot().unwrap()).unwrap();
    assert_eq!(
        snapshot["first_frame"],
        json!({
            "up_to_100ms": 2, "over_100_to_500ms": 1, "over_500_to_1000ms": 1,
            "over_1000_to_3000ms": 1, "over_3000ms": 0
        })
    );
    assert_eq!(
        snapshot["photo_saved"],
        json!({
            "up_to_100ms": 0, "over_100_to_500ms": 1, "over_500_to_1000ms": 1,
            "over_1000_to_3000ms": 1, "over_3000ms": 2
        })
    );
}
