//! VU meter ballistics and dB mapping (pure, time-step driven).
//!
//! Instant attack, 20 dB/s release, and a ~1 second peak-hold tick.

use std::time::Duration;

/// Bottom of the VU scale in dB (silence floor).
pub const MIN_DB: f32 = -60.0;
/// Top of the VU scale in dB.
pub const MAX_DB: f32 = 0.0;
/// Release speed in dB per second.
pub const RELEASE_DB_PER_SEC: f32 = 20.0;
/// How long the peak-hold tick stays at a new peak.
pub const PEAK_HOLD_SECS: f32 = 1.0;

/// Maps a linear peak amplitude (0.0..=1.0) to dB on the -60..0 scale.
pub fn amplitude_to_db(peak: f32) -> f32 {
    let magnitude = peak.abs();
    if !magnitude.is_finite() || magnitude <= 0.0 {
        return MIN_DB;
    }
    (20.0 * magnitude.log10()).clamp(MIN_DB, MAX_DB)
}

/// Maps dB to a 0.0..=1.0 bar fraction.
pub fn db_to_fraction(db: f32) -> f32 {
    ((db.clamp(MIN_DB, MAX_DB) - MIN_DB) / (MAX_DB - MIN_DB)).clamp(0.0, 1.0)
}

/// Ballistics for one VU bar.
#[derive(Debug, Clone)]
pub struct VuBallistics {
    level_db: f32,
    peak_hold_db: f32,
    hold_remaining_secs: f32,
    clip_remaining_secs: f32,
}

impl Default for VuBallistics {
    fn default() -> Self {
        Self {
            level_db: MIN_DB,
            peak_hold_db: MIN_DB,
            hold_remaining_secs: 0.0,
            clip_remaining_secs: 0.0,
        }
    }
}

impl VuBallistics {
    /// Current displayed level in dB.
    pub fn level_db(&self) -> f32 {
        self.level_db
    }

    /// Peak-hold tick level in dB.
    pub fn peak_hold_db(&self) -> f32 {
        self.peak_hold_db
    }

    /// Current level as a 0.0..=1.0 bar fraction.
    pub fn level_fraction(&self) -> f32 {
        db_to_fraction(self.level_db)
    }

    /// Peak-hold tick as a 0.0..=1.0 bar fraction.
    pub fn peak_hold_fraction(&self) -> f32 {
        db_to_fraction(self.peak_hold_db)
    }

    /// True while a peak at or above full scale (distortion) is latched.
    pub fn is_clipping(&self) -> bool {
        self.clip_remaining_secs > 0.0
    }

    /// True once both level and peak-hold tick have reached the silence floor.
    pub fn is_at_floor(&self) -> bool {
        self.level_db <= MIN_DB + 1e-4 && self.peak_hold_db <= MIN_DB + 1e-4
    }

    /// Advances the ballistics by `dt` for a new linear input peak.
    pub fn update(&mut self, peak_linear: f32, dt: Duration) {
        let dt_secs = dt.as_secs_f32().max(0.0);
        let magnitude = peak_linear.abs();
        let target_db = amplitude_to_db(magnitude);
        let release_step = RELEASE_DB_PER_SEC * dt_secs;

        if magnitude.is_finite() && magnitude >= 1.0 {
            self.clip_remaining_secs = PEAK_HOLD_SECS;
        } else {
            self.clip_remaining_secs = (self.clip_remaining_secs - dt_secs).max(0.0);
        }

        // Instant attack, bounded release toward the current input.
        if target_db >= self.level_db {
            self.level_db = target_db;
        } else {
            self.level_db = (self.level_db - release_step).max(target_db).max(MIN_DB);
        }

        // Peak hold stays at a new maximum for ~1 s, then releases with the bar.
        if target_db >= self.peak_hold_db {
            self.peak_hold_db = target_db;
            self.hold_remaining_secs = PEAK_HOLD_SECS;
        } else if self.hold_remaining_secs > 0.0 {
            let expired = self.hold_remaining_secs.min(dt_secs);
            self.hold_remaining_secs -= expired;
            let leftover = dt_secs - expired;
            if leftover > 0.0 {
                self.peak_hold_db = (self.peak_hold_db - RELEASE_DB_PER_SEC * leftover)
                    .max(self.level_db)
                    .max(MIN_DB);
            }
        } else {
            self.peak_hold_db = (self.peak_hold_db - release_step)
                .max(self.level_db)
                .max(MIN_DB);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f32, b: f32) {
        assert!((a - b).abs() < 1e-3, "expected {b}, got {a}");
    }

    #[test]
    fn attack_is_instant() {
        let mut vu = VuBallistics::default();
        vu.update(0.5, Duration::from_millis(16));
        approx(vu.level_db(), amplitude_to_db(0.5));
        approx(vu.peak_hold_db(), amplitude_to_db(0.5));

        vu.update(1.0, Duration::from_millis(16));
        approx(vu.level_db(), 0.0);
        approx(vu.peak_hold_db(), 0.0);
    }

    #[test]
    fn release_is_20_db_per_second() {
        let mut vu = VuBallistics::default();
        vu.update(1.0, Duration::from_millis(16));
        approx(vu.level_db(), 0.0);

        // Half a second of silence releases by 10 dB.
        vu.update(0.0, Duration::from_millis(500));
        approx(vu.level_db(), -10.0);
    }

    #[test]
    fn peak_hold_expires_after_about_one_second() {
        let mut vu = VuBallistics::default();
        vu.update(1.0, Duration::from_millis(16));
        approx(vu.peak_hold_db(), 0.0);

        // Still held after 0.8 s.
        vu.update(0.5, Duration::from_millis(800));
        approx(vu.peak_hold_db(), 0.0);

        // The hold window expires after another 0.2 s; the remaining 0.1 s decays.
        vu.update(0.5, Duration::from_millis(300));
        approx(vu.peak_hold_db(), -2.0);
        vu.update(0.5, Duration::from_millis(100));
        approx(vu.peak_hold_db(), -4.0);
    }

    #[test]
    fn clipping_latches_for_hold_window() {
        let mut vu = VuBallistics::default();
        assert!(!vu.is_clipping());

        vu.update(0.5, Duration::from_millis(16));
        assert!(!vu.is_clipping());

        vu.update(1.0, Duration::from_millis(16));
        assert!(vu.is_clipping());

        vu.update(0.5, Duration::from_millis(500));
        assert!(vu.is_clipping());

        vu.update(0.5, Duration::from_millis(600));
        assert!(!vu.is_clipping());
    }

    #[test]
    fn silence_reaches_floor() {
        let mut vu = VuBallistics::default();
        vu.update(0.0, Duration::from_millis(16));
        assert_eq!(vu.level_db(), MIN_DB);
        assert_eq!(vu.peak_hold_db(), MIN_DB);
        assert_eq!(vu.level_fraction(), 0.0);
        assert_eq!(vu.peak_hold_fraction(), 0.0);
        assert!(vu.is_at_floor());

        assert_eq!(amplitude_to_db(0.0), MIN_DB);
        assert_eq!(amplitude_to_db(1.0), MAX_DB);
        approx(db_to_fraction(MIN_DB), 0.0);
        approx(db_to_fraction(MAX_DB), 1.0);

        // A loud peak decays down to the -60 dB floor.
        vu.update(1.0, Duration::from_millis(16));
        assert!(!vu.is_at_floor());
        vu.update(0.0, Duration::from_secs(10));
        assert_eq!(vu.level_db(), MIN_DB);
        assert!(vu.is_at_floor());
    }
}
