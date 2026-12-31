//! Play-session tracker implementing the 50% listening rule (ROADMAP section 9).
//!
//! Pure state machine with no I/O, threads, or UI imports so it can be tested
//! deterministically. All time values are in **source time**, which makes the
//! threshold independent of playback speed.

use std::path::PathBuf;
use std::time::Duration;

/// Completed play event emitted once per play session when listened time
/// reaches 50% of the track duration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayRecord {
    pub path: PathBuf,
    pub listened: Duration,
    pub duration: Duration,
}

/// Tracks accumulated source-time listening for the current play session.
#[derive(Debug, Default)]
pub struct PlayCounter {
    active_path: Option<PathBuf>,
    duration: Duration,
    listened: Duration,
    last_position: Option<Duration>,
    counted: bool,
}

impl PlayCounter {
    /// Creates an idle counter with no active play session.
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts a new play session for `path` from the beginning of the track.
    ///
    /// Called on explicit play, automatic advance, restart, and repeat loops.
    pub fn start_session(&mut self, path: PathBuf, duration: Duration) {
        self.active_path = Some(path);
        self.duration = duration;
        self.listened = Duration::ZERO;
        // Anchor at zero so the very first playing update counts the initial
        // frames from the start of the track (important for short tracks).
        self.last_position = Some(Duration::ZERO);
        self.counted = false;
    }

    /// Ends the current play session (e.g. when stopped or queue is empty).
    pub fn clear(&mut self) {
        self.active_path = None;
        self.duration = Duration::ZERO;
        self.listened = Duration::ZERO;
        self.last_position = None;
        self.counted = false;
    }

    /// Updates the known duration for the active session (e.g. after decoding metadata).
    pub fn set_duration(&mut self, duration: Duration) {
        self.duration = duration;
    }

    /// Marks the counter as paused so the gap before resuming adds nothing.
    pub fn on_pause(&mut self) {
        self.last_position = None;
    }

    /// Marks a seek so the resulting position jump adds nothing.
    /// Does not reset `listened` or start a new session.
    pub fn on_seek(&mut self) {
        self.last_position = None;
    }

    /// Feeds a new playback position update in source time.
    ///
    /// - Accumulates only while `is_playing` is `true`.
    /// - Forward jumps larger than `max_step` (unannounced seeks) add nothing.
    /// - Backward jumps add nothing.
    /// - Returns `Some(PlayRecord)` at most once per session when
    ///   `listened >= duration / 2` (checked with integer math).
    pub fn update(
        &mut self,
        is_playing: bool,
        position: Duration,
        max_step: Duration,
    ) -> Option<PlayRecord> {
        if !is_playing {
            self.on_pause();
            return None;
        }

        let path = self.active_path.as_ref()?;

        if self.counted || self.duration.is_zero() {
            self.last_position = Some(position);
            return None;
        }

        if let Some(prev) = self.last_position
            && position >= prev
        {
            let delta = position - prev;
            if delta <= max_step {
                self.listened = self.listened.saturating_add(delta);
            }
        }
        self.last_position = Some(position);

        // Compare `listened * 2 >= duration` in nanoseconds to avoid rounding
        // down odd durations or skipping very short tracks.
        if self.listened.as_nanos().saturating_mul(2) >= self.duration.as_nanos() {
            self.counted = true;
            return Some(PlayRecord {
                path: path.clone(),
                listened: self.listened,
                duration: self.duration,
            });
        }

        None
    }

    /// Returns how much source time has been accumulated in the current session.
    pub fn listened(&self) -> Duration {
        self.listened
    }

    /// Returns whether the current session has already counted a play.
    pub fn is_counted(&self) -> bool {
        self.counted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(name: &str) -> PathBuf {
        PathBuf::from(format!("/music/{name}"))
    }

    #[test]
    fn counts_once_at_half_duration() {
        let mut pc = PlayCounter::new();
        let dur = Duration::from_secs(10);
        let max_step = Duration::from_millis(100);
        pc.start_session(p("song.flac"), dur);

        let mut counted_at = None;
        let mut count = 0;
        for step in 1..=200 {
            let pos = Duration::from_millis(step * 50);
            if let Some(rec) = pc.update(true, pos, max_step) {
                count += 1;
                counted_at = Some(rec.listened);
                assert_eq!(rec.path, p("song.flac"));
                assert_eq!(rec.duration, dur);
            }
        }

        assert_eq!(count, 1);
        assert_eq!(counted_at, Some(Duration::from_secs(5)));
    }

    #[test]
    fn pause_and_resume_do_not_add_paused_gap() {
        let mut pc = PlayCounter::new();
        let max_step = Duration::from_millis(100);
        pc.start_session(p("song.flac"), Duration::from_secs(10));

        // Listen for 2.0s.
        for ms in (50..=2000).step_by(50) {
            assert!(
                pc.update(true, Duration::from_millis(ms), max_step)
                    .is_none()
            );
        }
        assert_eq!(pc.listened(), Duration::from_secs(2));

        // Pause; position happens to jump to 6.0s while paused.
        pc.on_pause();
        assert!(pc.update(false, Duration::from_secs(6), max_step).is_none());
        assert_eq!(pc.listened(), Duration::from_secs(2));

        // Resume at 6.0s; the gap adds nothing.
        assert!(pc.update(true, Duration::from_secs(6), max_step).is_none());
        assert_eq!(pc.listened(), Duration::from_secs(2));

        // Listen another 2.95s -> not counted yet (4.95s total).
        for ms in (6050..=8950).step_by(50) {
            assert!(
                pc.update(true, Duration::from_millis(ms), max_step)
                    .is_none()
            );
        }
        assert_eq!(pc.listened(), Duration::from_millis(4950));

        // Final 50ms -> reaches 5.0s and counts.
        assert!(
            pc.update(true, Duration::from_millis(9000), max_step)
                .is_some()
        );
    }

    #[test]
    fn explicit_seek_and_large_jump_add_nothing() {
        let mut pc = PlayCounter::new();
        let max_step = Duration::from_millis(100);
        pc.start_session(p("song.flac"), Duration::from_secs(10));

        // Listen 1.0s.
        for ms in (50..=1000).step_by(50) {
            assert!(
                pc.update(true, Duration::from_millis(ms), max_step)
                    .is_none()
            );
        }

        // Explicit seek straight to 8.0s adds nothing.
        pc.on_seek();
        assert!(pc.update(true, Duration::from_secs(8), max_step).is_none());
        assert_eq!(pc.listened(), Duration::from_secs(1));

        // Seek backward to 2.0s adds nothing.
        pc.on_seek();
        assert!(pc.update(true, Duration::from_secs(2), max_step).is_none());
        assert_eq!(pc.listened(), Duration::from_secs(1));

        // Unannounced forward jump larger than max_step adds nothing.
        assert!(pc.update(true, Duration::from_secs(3), max_step).is_none());
        assert_eq!(pc.listened(), Duration::from_secs(1));

        // Remaining 4.0s of real listening reaches 5.0s and counts.
        let mut counted = false;
        for ms in (3050..=7000).step_by(50) {
            if pc
                .update(true, Duration::from_millis(ms), max_step)
                .is_some()
            {
                counted = true;
            }
        }
        assert!(counted);
    }

    #[test]
    fn restart_and_repeat_start_new_sessions() {
        let mut pc = PlayCounter::new();
        let dur = Duration::from_secs(4);
        let max_step = Duration::from_millis(100);

        // Session 1: count at 2.0s.
        pc.start_session(p("song.flac"), dur);
        let mut total_counts = 0;
        for ms in (50..=2500).step_by(50) {
            if pc
                .update(true, Duration::from_millis(ms), max_step)
                .is_some()
            {
                total_counts += 1;
            }
        }
        assert_eq!(total_counts, 1);

        // Restart starts session 2.
        pc.start_session(p("song.flac"), dur);
        assert!(!pc.is_counted());
        assert_eq!(pc.listened(), Duration::ZERO);
        for ms in (50..=2000).step_by(50) {
            if pc
                .update(true, Duration::from_millis(ms), max_step)
                .is_some()
            {
                total_counts += 1;
            }
        }
        assert_eq!(total_counts, 2);

        // Repeat loop starts session 3.
        pc.start_session(p("song.flac"), dur);
        for ms in (50..=2000).step_by(50) {
            if pc
                .update(true, Duration::from_millis(ms), max_step)
                .is_some()
            {
                total_counts += 1;
            }
        }
        assert_eq!(total_counts, 3);
    }

    #[test]
    fn short_tracks_count_at_half_without_minimum_length() {
        let max_step = Duration::from_millis(100);

        // 3-second track counts after 1.5s.
        let mut pc = PlayCounter::new();
        pc.start_session(p("short3s.flac"), Duration::from_secs(3));
        for ms in (50..=1450).step_by(50) {
            assert!(
                pc.update(true, Duration::from_millis(ms), max_step)
                    .is_none()
            );
        }
        assert!(
            pc.update(true, Duration::from_millis(1500), max_step)
                .is_some()
        );

        // 100ms track counts after 50ms.
        let mut tiny = PlayCounter::new();
        tiny.start_session(p("tiny.wav"), Duration::from_millis(100));
        assert!(
            tiny.update(true, Duration::from_millis(49), max_step)
                .is_none()
        );
        assert!(
            tiny.update(true, Duration::from_millis(50), max_step)
                .is_some()
        );
    }

    #[test]
    fn zero_duration_never_counts() {
        let mut pc = PlayCounter::new();
        pc.start_session(p("unknown.flac"), Duration::ZERO);
        for ms in (50..=5000).step_by(50) {
            assert!(
                pc.update(true, Duration::from_millis(ms), Duration::from_millis(100))
                    .is_none()
            );
        }
        assert!(!pc.is_counted());
    }

    #[test]
    fn source_time_threshold_is_independent_of_playback_speed() {
        let dur = Duration::from_secs(10);
        let tick = Duration::from_millis(50);

        for speed in [0.5_f64, 1.0_f64, 2.0_f64] {
            let mut pc = PlayCounter::new();
            pc.start_session(p("speed.flac"), dur);
            let source_step = tick.mul_f64(speed);
            let max_step = tick.mul_f64(2.0 * speed.max(1.0));

            let mut pos = Duration::ZERO;
            let mut counted_source = None;
            for _ in 0..500 {
                pos = (pos + source_step).min(dur);
                if let Some(rec) = pc.update(true, pos, max_step) {
                    counted_source = Some(rec.listened);
                    break;
                }
            }

            assert_eq!(
                counted_source,
                Some(Duration::from_secs(5)),
                "speed {speed}x should count at exactly 5s of source time"
            );
        }
    }
}
