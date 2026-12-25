//! Shared UI frame clock for repaint pacing and live visualizations.
//!
//! The app calls `begin` once per frame to get the elapsed time all visualizers
//! animate with, then `schedule_next` after drawing to request the next frame at
//! the configured target rate. Scheduling from the frame start (rather than the
//! frame end) keeps drawing time out of the frame interval.

use std::time::{Duration, Instant};

use egui::Context;

/// Largest frame delta exposed to visualizers, so a stall does not produce a
/// huge animation jump.
pub const MAX_FRAME_DT: Duration = Duration::from_millis(250);

/// Timing information shared by every live visualizer in a UI frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameTime {
    /// Clamped time since the previous UI frame.
    pub dt: Duration,
    /// Configured frame-rate target for playback UI and visualizers.
    pub target_fps: u32,
}

/// Returns the frame period for `target_fps` (at least 1).
pub fn frame_interval(target_fps: u32) -> Duration {
    Duration::from_nanos(1_000_000_000 / u64::from(target_fps.max(1)))
}

/// Delay from `now` until the next frame should start, or `None` if the target
/// frame start has already passed and a repaint should be immediate.
fn next_repaint_delay(frame_start: Instant, now: Instant, target_fps: u32) -> Option<Duration> {
    let deadline = frame_start + frame_interval(target_fps);
    if deadline <= now {
        None
    } else {
        Some(deadline - now)
    }
}

/// Tracks frame-to-frame timing for the whole UI.
#[derive(Debug, Default)]
pub struct FrameClock {
    last_frame_start: Option<Instant>,
}

impl FrameClock {
    /// Starts a UI frame and returns the timing shared by all visualizers.
    pub fn begin(&mut self, frame_start: Instant, target_fps: u32) -> FrameTime {
        let dt = self
            .last_frame_start
            .map(|last| frame_start.saturating_duration_since(last))
            .unwrap_or(Duration::ZERO)
            .min(MAX_FRAME_DT);
        self.last_frame_start = Some(frame_start);
        FrameTime {
            dt,
            target_fps: target_fps.max(1),
        }
    }

    /// Requests the next animation frame while `active`, paced from the frame
    /// start so rendering time does not lengthen the frame period.
    pub fn schedule_next(
        &self,
        ctx: &Context,
        frame_start: Instant,
        frame: FrameTime,
        active: bool,
    ) {
        if !active {
            return;
        }
        match next_repaint_delay(frame_start, Instant::now(), frame.target_fps) {
            Some(delay) => ctx.request_repaint_after(delay),
            None => ctx.request_repaint(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn begin_reports_elapsed_time_and_target_fps() {
        let start = Instant::now();
        let mut clock = FrameClock::default();

        let first = clock.begin(start, 30);
        assert_eq!(first.dt, Duration::ZERO);
        assert_eq!(first.target_fps, 30);

        let second = clock.begin(start + Duration::from_millis(33), 60);
        assert_eq!(second.dt, Duration::from_millis(33));
        assert_eq!(second.target_fps, 60);
    }

    #[test]
    fn frame_delta_is_clamped_after_a_stall() {
        let start = Instant::now();
        let mut clock = FrameClock::default();
        let _ = clock.begin(start, 60);

        let stalled = clock.begin(start + Duration::from_secs(2), 60);
        assert_eq!(stalled.dt, MAX_FRAME_DT);
    }

    #[test]
    fn repaint_deadline_is_based_on_the_frame_start() {
        let start = Instant::now();
        let interval = frame_interval(30);

        // Ten milliseconds of drawing leaves interval - 10 ms until the next frame.
        assert_eq!(
            next_repaint_delay(start, start + Duration::from_millis(10), 30),
            Some(interval - Duration::from_millis(10))
        );
        // Reaching or missing the deadline schedules the next frame immediately.
        assert_eq!(next_repaint_delay(start, start + interval, 30), None);
        assert_eq!(
            next_repaint_delay(start, start + Duration::from_millis(100), 30),
            None
        );
    }

    #[test]
    fn frame_interval_tracks_target_fps() {
        assert_eq!(frame_interval(0), Duration::from_secs(1));
        assert_eq!(frame_interval(30), Duration::from_nanos(33_333_333));
        assert_eq!(frame_interval(60), Duration::from_nanos(16_666_666));
        assert_eq!(frame_interval(120), Duration::from_nanos(8_333_333));
    }
}
