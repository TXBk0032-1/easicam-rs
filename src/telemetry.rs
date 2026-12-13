//! 独立的内存遥测原型。目前只有测试引用此文件。
//! 仅接受预定义事件和耗时，不接收图像、笔迹、路径、设备标识或自由文本。
//! 调用方决定统计周期。模块本身不读时钟、不启动线程、不做任何 I/O。

use serde::Serialize;
use std::time::Duration;

/// 每次操作只计一次结果。耗时只保留所属区间，不保留单次样本。
pub enum Event {
    FirstFrame(Duration),
    StreamLost,
    Reconnected,
    FocusTimedOut,
    PhotoSaved(Duration),
    PhotoFailed,
    WhiteboardSent,
    WhiteboardFailed,
}

#[derive(Default, Serialize)]
pub struct Snapshot {
    first_frame: Latency,
    stream_lost: u64,
    reconnected: u64,
    focus_timed_out: u64,
    photo_saved: Latency,
    photo_failed: u64,
    whiteboard_sent: u64,
    whiteboard_failed: u64,
}

/// 各区间互斥，右端点包含在内。直接比较 Duration，避免毫秒截断。
#[derive(Default, Serialize)]
struct Latency {
    up_to_100ms: u64,
    over_100_to_500ms: u64,
    over_500_to_1000ms: u64,
    over_1000_to_3000ms: u64,
    over_3000ms: u64,
}

impl Latency {
    fn bucket(&mut self, elapsed: Duration) -> &mut u64 {
        if elapsed <= Duration::from_millis(100) {
            &mut self.up_to_100ms
        } else if elapsed <= Duration::from_millis(500) {
            &mut self.over_100_to_500ms
        } else if elapsed <= Duration::from_secs(1) {
            &mut self.over_500_to_1000ms
        } else if elapsed <= Duration::from_secs(3) {
            &mut self.over_1000_to_3000ms
        } else {
            &mut self.over_3000ms
        }
    }
}

/// 默认关闭。每个实例独立，内存占用不随事件数增长。
#[derive(Default)]
pub struct Telemetry {
    enabled: bool,
    pending: Option<Snapshot>,
}

impl Telemetry {
    /// 关闭时立即丢弃尚未取出的统计，重新开启从空白开始。
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.pending = None;
        }
    }

    pub fn record(&mut self, event: Event) {
        if !self.enabled {
            return;
        }
        let stats = self.pending.get_or_insert_with(Snapshot::default);
        let count = match event {
            Event::FirstFrame(t) => stats.first_frame.bucket(t),
            Event::StreamLost => &mut stats.stream_lost,
            Event::Reconnected => &mut stats.reconnected,
            Event::FocusTimedOut => &mut stats.focus_timed_out,
            Event::PhotoSaved(t) => stats.photo_saved.bucket(t),
            Event::PhotoFailed => &mut stats.photo_failed,
            Event::WhiteboardSent => &mut stats.whiteboard_sent,
            Event::WhiteboardFailed => &mut stats.whiteboard_failed,
        };
        *count = count.saturating_add(1);
    }

    /// 取走当前统计并开始下一周期。空周期不生成快照。
    pub fn take_snapshot(&mut self) -> Option<Snapshot> {
        self.pending.take()
    }
}
