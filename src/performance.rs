use std::fmt;
use std::time::{Duration, Instant};

const WINDOW_CAPACITY: usize = 1000;

#[derive(Debug, Default, Clone, Copy)]
pub struct TimingSummary {
    #[cfg_attr(not(test), allow(dead_code))]
    pub count: usize,
    pub avg_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
}

#[derive(Debug)]
struct RollingTimingWindow {
    samples_ms: Vec<f64>,
    cursor: usize,
}

impl RollingTimingWindow {
    fn new() -> Self {
        Self {
            samples_ms: Vec::with_capacity(WINDOW_CAPACITY),
            cursor: 0,
        }
    }

    fn record(&mut self, duration: Duration) {
        let ms = duration.as_secs_f64() * 1000.0;
        if self.samples_ms.len() < WINDOW_CAPACITY {
            self.samples_ms.push(ms);
        } else {
            self.samples_ms[self.cursor] = ms;
            self.cursor = (self.cursor + 1) % WINDOW_CAPACITY;
        }
    }

    fn clear(&mut self) {
        self.samples_ms.clear();
        self.cursor = 0;
    }

    fn summary(&self) -> TimingSummary {
        let count = self.samples_ms.len();
        if count == 0 {
            return TimingSummary::default();
        }
        let mut sorted = self.samples_ms.clone();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let sum: f64 = sorted.iter().sum();
        let avg_ms = sum / count as f64;
        let p95_index = ((count as f64 * 0.95).ceil() as usize)
            .saturating_sub(1)
            .min(count - 1);
        let p95_ms = sorted[p95_index];
        let max_ms = sorted[count - 1];
        TimingSummary {
            count,
            avg_ms,
            p95_ms,
            max_ms,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PerformanceSnapshot {
    pub tick: TimingSummary,
    pub render: TimingSummary,
    pub gui: TimingSummary,
    pub render_calls: u64,
    pub render_hz: f64,
}

impl fmt::Display for PerformanceSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "tick_avg={:.2}ms tick_p95={:.2}ms tick_max={:.2}ms render_calls={} render_hz={:.1} render_avg={:.2}ms render_p95={:.2}ms render_max={:.2}ms gui_avg={:.2}ms gui_p95={:.2}ms gui_max={:.2}ms",
            self.tick.avg_ms,
            self.tick.p95_ms,
            self.tick.max_ms,
            self.render_calls,
            self.render_hz,
            self.render.avg_ms,
            self.render.p95_ms,
            self.render.max_ms,
            self.gui.avg_ms,
            self.gui.p95_ms,
            self.gui.max_ms,
        )
    }
}

/// Tracks 1000-slot rolling latency windows for `tick`, `render`, and `gui`
/// phases along with effective render frequency (`render_hz`).
#[derive(Debug)]
pub struct PerformanceTracker {
    window_start: Instant,
    tick: RollingTimingWindow,
    render: RollingTimingWindow,
    gui: RollingTimingWindow,
    render_calls_in_window: u64,
}

impl PerformanceTracker {
    pub fn new(now: Instant) -> Self {
        Self {
            window_start: now,
            tick: RollingTimingWindow::new(),
            render: RollingTimingWindow::new(),
            gui: RollingTimingWindow::new(),
            render_calls_in_window: 0,
        }
    }

    pub fn record_tick(&mut self, duration: Duration) {
        self.tick.record(duration);
    }

    pub fn record_render(&mut self, duration: Duration) {
        self.render.record(duration);
        self.render_calls_in_window = self.render_calls_in_window.saturating_add(1);
    }

    pub fn record_gui(&mut self, duration: Duration) {
        self.gui.record(duration);
    }

    pub fn snapshot_and_reset_window(&mut self, now: Instant) -> PerformanceSnapshot {
        let elapsed_secs = now.duration_since(self.window_start).as_secs_f64();
        let render_hz = if elapsed_secs > 0.0 {
            self.render_calls_in_window as f64 / elapsed_secs
        } else {
            0.0
        };
        let snapshot = PerformanceSnapshot {
            tick: self.tick.summary(),
            render: self.render.summary(),
            gui: self.gui.summary(),
            render_calls: self.render_calls_in_window,
            render_hz,
        };
        self.window_start = now;
        self.tick.clear();
        self.render.clear();
        self.gui.clear();
        self.render_calls_in_window = 0;
        snapshot
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolling_window_computes_avg_p95_max_and_caps_at_1000() {
        let mut win = RollingTimingWindow::new();
        for i in 1..=100 {
            win.record(Duration::from_millis(i));
        }
        let s = win.summary();
        assert_eq!(s.count, 100);
        assert!((s.avg_ms - 50.5).abs() < 0.01);
        assert!((s.p95_ms - 95.0).abs() < 0.01);
        assert!((s.max_ms - 100.0).abs() < 0.01);

        for _ in 0..1200 {
            win.record(Duration::from_millis(2));
        }
        let s2 = win.summary();
        assert_eq!(s2.count, WINDOW_CAPACITY);
        assert!((s2.avg_ms - 2.0).abs() < 0.01);
        assert!((s2.max_ms - 2.0).abs() < 0.01);
    }

    #[test]
    fn snapshot_resets_window_and_computes_render_hz() {
        let t0 = Instant::now();
        let mut tracker = PerformanceTracker::new(t0);
        for _ in 0..30 {
            tracker.record_render(Duration::from_millis(4));
        }
        let snap = tracker.snapshot_and_reset_window(t0 + Duration::from_secs(1));
        assert_eq!(snap.render_calls, 30);
        assert!((snap.render_hz - 30.0).abs() < 0.5);
        assert!((snap.render.avg_ms - 4.0).abs() < 0.01);

        let snap2 = tracker.snapshot_and_reset_window(t0 + Duration::from_secs(2));
        assert_eq!(snap2.render_calls, 0);
    }
}
