//! Smooth playback position for UI visualizers.
//!
//! Audio snapshots report position at a much lower rate than the display frame
//! rate (the audio thread samples position periodically and the core publishes
//! snapshots). Extrapolating from those snapshots on every UI frame keeps the
//! waveform playhead and time readout moving at the shared frame cadence
//! without adding work to the audio thread.

use std::path::PathBuf;
use std::time::Duration;

use crate::core::{PlaybackState, PlayerSnapshot};

/// Snap directly to a reported position when it differs by more than this.
/// Smaller differences are treated as sampling jitter and corrected gradually.
const SNAP_THRESHOLD_SECS: f64 = 0.25;
/// Fraction of a small mismatch corrected on a snapshot update.
const CORRECTION_GAIN: f64 = 0.2;

/// Extrapolated playback position driven by the UI frame clock.
#[derive(Debug, Default)]
pub struct PlaybackClock {
    position_secs: f64,
    initialized: bool,
    last_version: Option<u64>,
    last_state: Option<PlaybackState>,
    current_index: Option<usize>,
    track_id: Option<u64>,
    track_path: Option<PathBuf>,
}

impl PlaybackClock {
    /// Advances the displayed position by `dt` and reconciles it with `snapshot`.
    ///
    /// Returns the current position in seconds. While playing, elapsed frame
    /// time moves the position forward between coarse snapshot updates. Track
    /// changes, state changes and seeks snap to the reported position; small
    /// snapshot jitter is smoothed instead of stepping the playhead.
    pub fn advance(&mut self, snapshot: &PlayerSnapshot, dt: Duration) -> f64 {
        let reported = snapshot.position.as_secs_f64();
        let track = snapshot.current_track();
        let first = !self.initialized;
        let track_changed = !first
            && (snapshot.current_index != self.current_index
                || track.map(|t| t.id) != self.track_id
                || track.map(|t| t.path.as_path()) != self.track_path.as_deref());
        let state_changed = !first && self.last_state != Some(snapshot.state);
        let snapshot_changed = !first && self.last_version != Some(snapshot.version);

        let was_playing = self.last_state == Some(PlaybackState::Playing);
        if was_playing && snapshot.state == PlaybackState::Playing && !track_changed {
            let speed = if snapshot.speed.is_finite() && snapshot.speed > 0.0 {
                f64::from(snapshot.speed)
            } else {
                1.0
            };
            self.position_secs += dt.as_secs_f64().max(0.0) * speed;
        }

        if first || track_changed || state_changed {
            self.position_secs = reported;
        } else if snapshot_changed {
            let error = reported - self.position_secs;
            if snapshot.state != PlaybackState::Playing || error.abs() > SNAP_THRESHOLD_SECS {
                self.position_secs = reported;
            } else if error != 0.0 {
                self.position_secs += error * CORRECTION_GAIN;
            }
        }

        self.position_secs = clamp_to_duration(self.position_secs, snapshot.duration);
        self.initialized = true;
        self.last_version = Some(snapshot.version);
        self.last_state = Some(snapshot.state);
        if track_changed || first {
            self.current_index = snapshot.current_index;
            self.track_id = track.map(|t| t.id);
            self.track_path = track.map(|t| t.path.clone());
        }
        self.position_secs
    }

    /// Current extrapolated position in seconds.
    pub fn position_secs(&self) -> f64 {
        self.position_secs
    }

    /// Resets the clock to the authoritative snapshot position (for example
    /// once a pending seek has been reflected by the player).
    pub fn sync_to_snapshot(&mut self, snapshot: &PlayerSnapshot) -> f64 {
        self.position_secs = clamp_to_duration(snapshot.position.as_secs_f64(), snapshot.duration);
        self.position_secs
    }
}

fn clamp_to_duration(position_secs: f64, duration: Duration) -> f64 {
    let position = if position_secs.is_finite() {
        position_secs.max(0.0)
    } else {
        0.0
    };
    let duration_secs = duration.as_secs_f64();
    if duration_secs > 0.0 {
        position.min(duration_secs)
    } else {
        position
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::TrackItem;

    fn snapshot(
        version: u64,
        position_ms: u64,
        duration_ms: u64,
        state: PlaybackState,
    ) -> PlayerSnapshot {
        PlayerSnapshot {
            version,
            position: Duration::from_millis(position_ms),
            duration: Duration::from_millis(duration_ms),
            state,
            speed: 1.0,
            current_index: Some(0),
            ..PlayerSnapshot::default()
        }
    }

    fn tracked_snapshot(
        version: u64,
        track_id: u64,
        position_ms: u64,
        state: PlaybackState,
    ) -> PlayerSnapshot {
        let mut snap = snapshot(version, position_ms, 180_000, state);
        snap.queue = vec![TrackItem::simple(
            track_id,
            PathBuf::from(format!("/music/track-{track_id}.flac")),
        )];
        snap
    }

    fn approx(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-6,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn extrapolates_at_frame_rate_between_snapshots() {
        let snap = snapshot(1, 0, 180_000, PlaybackState::Playing);
        let mut clock = PlaybackClock::default();

        approx(clock.advance(&snap, Duration::from_millis(16)), 0.0);
        for _ in 0..59 {
            clock.advance(&snap, Duration::from_millis(16));
        }
        approx(clock.position_secs(), 0.944);
    }

    #[test]
    fn position_advances_every_frame_between_coarse_snapshots() {
        let dt = Duration::from_micros(16_667);
        let mut clock = PlaybackClock::default();
        let mut version = 1;
        let mut snap = snapshot(version, 0, 180_000, PlaybackState::Playing);
        let mut previous = clock.advance(&snap, Duration::ZERO);
        let mut largest_step = 0.0_f64;

        // Two seconds at 60 fps while audio reports position in 100 ms steps
        // (delayed by three frames, like the real snapshot pipeline).
        for frame in 1..=120 {
            if frame >= 3 && (frame - 3) % 6 == 0 {
                let reported_ms = ((frame - 3) / 6) * 100;
                version += 1;
                snap = snapshot(version, reported_ms, 180_000, PlaybackState::Playing);
            }
            let position = clock.advance(&snap, dt);
            assert!(
                position > previous,
                "frame {frame} did not advance: {previous} -> {position}"
            );
            largest_step = largest_step.max(position - previous);
            previous = position;
        }

        assert!(largest_step < 0.05, "jump of {largest_step}s");
        assert!((previous - 2.0).abs() < 0.1, "ended at {previous}s");
    }

    #[test]
    fn paused_state_does_not_advance() {
        let snap = snapshot(1, 5_000, 180_000, PlaybackState::Paused);
        let mut clock = PlaybackClock::default();

        approx(clock.advance(&snap, Duration::from_millis(16)), 5.0);
        approx(clock.advance(&snap, Duration::from_secs(1)), 5.0);
    }

    #[test]
    fn state_change_snaps_to_reported_position_without_advancing() {
        let playing = snapshot(1, 1_000, 180_000, PlaybackState::Playing);
        let paused = snapshot(2, 1_050, 180_000, PlaybackState::Paused);
        let mut clock = PlaybackClock::default();

        clock.advance(&playing, Duration::from_millis(16));
        approx(clock.advance(&playing, Duration::from_millis(100)), 1.1);
        approx(clock.advance(&paused, Duration::from_secs(1)), 1.05);
    }

    #[test]
    fn small_snapshot_jitter_is_smoothed_and_large_jumps_snap() {
        let first = snapshot(1, 10_000, 180_000, PlaybackState::Playing);
        let mut clock = PlaybackClock::default();
        approx(clock.advance(&first, Duration::ZERO), 10.0);
        approx(clock.advance(&first, Duration::from_millis(100)), 10.1);

        // A 0.1 s correction only moves a fraction of the way.
        let closer = snapshot(2, 10_200, 180_000, PlaybackState::Playing);
        let corrected = clock.advance(&closer, Duration::ZERO);
        assert!(corrected > 10.1 && corrected < 10.2);
        approx(corrected, 10.12);

        // A larger jump (seek) snaps immediately.
        let jumped = snapshot(3, 20_000, 180_000, PlaybackState::Playing);
        approx(clock.advance(&jumped, Duration::ZERO), 20.0);
    }

    #[test]
    fn resuming_from_pause_does_not_jump_by_stalled_dt() {
        let paused = snapshot(1, 5_000, 180_000, PlaybackState::Paused);
        let playing = snapshot(2, 5_000, 180_000, PlaybackState::Playing);
        let mut clock = PlaybackClock::default();

        approx(clock.advance(&paused, Duration::from_millis(16)), 5.0);
        approx(clock.advance(&playing, Duration::from_secs(5)), 5.0);
        approx(clock.advance(&playing, Duration::from_secs(1)), 6.0);
    }

    #[test]
    fn track_change_snaps_to_new_track_start() {
        let first = tracked_snapshot(1, 10, 30_000, PlaybackState::Playing);
        let second = tracked_snapshot(2, 20, 0, PlaybackState::Playing);
        let mut clock = PlaybackClock::default();

        approx(clock.advance(&first, Duration::ZERO), 30.0);
        approx(clock.advance(&first, Duration::from_millis(100)), 30.1);
        approx(clock.advance(&second, Duration::from_millis(100)), 0.0);
    }

    #[test]
    fn position_is_clamped_to_track_duration() {
        let snap = snapshot(1, 9_900, 10_000, PlaybackState::Playing);
        let mut clock = PlaybackClock::default();

        approx(clock.advance(&snap, Duration::ZERO), 9.9);
        approx(clock.advance(&snap, Duration::from_millis(500)), 10.0);
    }

    #[test]
    fn sync_to_snapshot_sets_the_authoritative_position() {
        let snap = snapshot(1, 2_500, 180_000, PlaybackState::Playing);
        let mut clock = PlaybackClock::default();
        clock.advance(&snap, Duration::ZERO);

        let target = snapshot(2, 90_000, 180_000, PlaybackState::Playing);
        approx(clock.sync_to_snapshot(&target), 90.0);
        approx(clock.position_secs(), 90.0);
    }
}
