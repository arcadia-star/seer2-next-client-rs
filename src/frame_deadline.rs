use std::sync::OnceLock;
use std::time::{Duration, Instant};

const MIN_TARGET_FPS: f64 = 1.0;
const DEFAULT_MAX_RENDER_FPS: f64 = 60.0;

fn max_render_fps() -> f64 {
    static MAX_FPS: OnceLock<f64> = OnceLock::new();
    *MAX_FPS.get_or_init(|| {
        std::env::var("RUFFLE_MAX_RENDER_FPS")
            .ok()
            .and_then(|raw| raw.trim().parse::<f64>().ok())
            .filter(|fps| fps.is_finite() && *fps >= MIN_TARGET_FPS)
            .map(|fps| fps.clamp(MIN_TARGET_FPS, 240.0))
            .unwrap_or(DEFAULT_MAX_RENDER_FPS)
    })
}

/// Paces movie redraws to the movie's target frame rate (clamped to `[1, 60]` FPS
/// by default), avoiding redundant renders on high-refresh monitors or bursts of
/// input events while preventing catch-up spikes after slow frames.
#[derive(Debug, Default)]
pub struct FrameDeadline {
    next_redraw_deadline: Option<Instant>,
}

impl FrameDeadline {
    pub fn new() -> Self {
        Self {
            next_redraw_deadline: None,
        }
    }

    pub fn frame_interval(target_fps: f64) -> Duration {
        let clamped_fps = if target_fps.is_finite() {
            target_fps.clamp(MIN_TARGET_FPS, max_render_fps())
        } else {
            DEFAULT_MAX_RENDER_FPS
        };
        Duration::from_secs_f64(1.0 / clamped_fps)
    }

    /// Returns `true` if a redraw is due at `now`.
    pub fn should_redraw(&self, now: Instant) -> bool {
        self.next_redraw_deadline
            .is_none_or(|deadline| now >= deadline)
    }

    /// Schedules the next redraw strictly relative to `now` (`now + interval`)
    /// rather than `deadline + interval` so a slow frame never triggers a
    /// back-to-back catch-up burst.
    pub fn mark_rendered(&mut self, now: Instant, target_fps: f64) {
        self.next_redraw_deadline = Some(now + Self::frame_interval(target_fps));
    }

    /// Allows the next redraw to run immediately (e.g. after resize or expose).
    pub fn force_immediate_redraw(&mut self) {
        self.next_redraw_deadline = None;
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.next_redraw_deadline
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_target_fps_between_1_and_60() {
        assert_eq!(
            FrameDeadline::frame_interval(0.0),
            Duration::from_secs_f64(1.0)
        );
        assert_eq!(
            FrameDeadline::frame_interval(240.0),
            Duration::from_secs_f64(1.0 / 60.0)
        );
        assert_eq!(
            FrameDeadline::frame_interval(30.0),
            Duration::from_secs_f64(1.0 / 30.0)
        );
        assert_eq!(
            FrameDeadline::frame_interval(f64::NAN),
            Duration::from_secs_f64(1.0 / 60.0)
        );
    }

    #[test]
    fn advances_from_now_without_catchup_bursts() {
        let t0 = Instant::now();
        let mut deadline = FrameDeadline::new();
        assert!(deadline.should_redraw(t0));

        deadline.mark_rendered(t0, 60.0);
        assert!(!deadline.should_redraw(t0 + Duration::from_millis(5)));
        assert!(deadline.should_redraw(t0 + Duration::from_millis(20)));

        // Simulate a 100ms stall: next deadline must be relative to stalled `now`, not `t0`.
        let stalled = t0 + Duration::from_millis(100);
        deadline.mark_rendered(stalled, 60.0);
        assert!(!deadline.should_redraw(stalled + Duration::from_millis(5)));

        deadline.force_immediate_redraw();
        assert!(deadline.should_redraw(stalled));
    }
}
