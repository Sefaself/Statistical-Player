//! Decides when the player core publishes metadata, playback state and position
//! to the OS media controls.
//!
//! Kept as a pure state machine with an injected clock so throttle behavior is
//! testable without threads or a real media backend.

use std::time::{Duration, Instant};

use crate::core::types::{MediaPlaybackState, MediaTrackMetadata, MediaUpdate};

/// How often playback position is republished while playing.
pub const MEDIA_POSITION_INTERVAL: Duration = Duration::from_secs(1);

/// Tracks what has already been sent to the media-controls worker.
#[derive(Debug, Default)]
pub struct MediaPublisher {
    last_metadata: Option<MediaTrackMetadata>,
    last_state: Option<MediaPlaybackState>,
    last_position: Duration,
    last_position_at: Option<Instant>,
}

impl MediaPublisher {
    /// Returns the updates that should be sent at `now`.
    ///
    /// Metadata is published only when it changes, playback state changes are
    /// published immediately with the current position, and while playing the
    /// position is republished about once per second. A position change while
    /// paused (such as a seek) is published once as soon as it is observed.
    pub fn updates(
        &mut self,
        now: Instant,
        metadata: Option<&MediaTrackMetadata>,
        state: MediaPlaybackState,
        position: Duration,
    ) -> Vec<MediaUpdate> {
        let mut updates = Vec::new();

        if let Some(metadata) = metadata
            && self.last_metadata.as_ref() != Some(metadata)
        {
            updates.push(MediaUpdate::Metadata(metadata.clone()));
            self.last_metadata = Some(metadata.clone());
        }

        if self.last_state != Some(state) {
            updates.push(MediaUpdate::Playback { state, position });
            self.last_state = Some(state);
            self.last_position = position;
            self.last_position_at = Some(now);
            return updates;
        }

        let due = self
            .last_position_at
            .is_none_or(|at| now.saturating_duration_since(at) >= MEDIA_POSITION_INTERVAL);
        match state {
            MediaPlaybackState::Playing if due => {
                updates.push(MediaUpdate::Position(position));
                self.last_position = position;
                self.last_position_at = Some(now);
            }
            MediaPlaybackState::Paused if position != self.last_position => {
                updates.push(MediaUpdate::Position(position));
                self.last_position = position;
                self.last_position_at = Some(now);
            }
            _ => {}
        }

        updates
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata(title: &str) -> MediaTrackMetadata {
        MediaTrackMetadata {
            title: title.to_string(),
            artist: "Artist".to_string(),
            album: "Album".to_string(),
            duration: Some(Duration::from_secs(180)),
            cover_path: None,
        }
    }

    #[test]
    fn metadata_and_state_publish_only_when_they_change() {
        let mut publisher = MediaPublisher::default();
        let now = Instant::now();
        let track = metadata("One");

        let first = publisher.updates(
            now,
            Some(&track),
            MediaPlaybackState::Playing,
            Duration::from_secs(10),
        );
        assert_eq!(
            first,
            vec![
                MediaUpdate::Metadata(track.clone()),
                MediaUpdate::Playback {
                    state: MediaPlaybackState::Playing,
                    position: Duration::from_secs(10),
                },
            ]
        );

        let unchanged = publisher.updates(
            now + Duration::from_millis(100),
            Some(&track),
            MediaPlaybackState::Playing,
            Duration::from_secs(10),
        );
        assert!(unchanged.is_empty());

        let paused = publisher.updates(
            now + Duration::from_millis(200),
            Some(&track),
            MediaPlaybackState::Paused,
            Duration::from_secs(10),
        );
        assert_eq!(
            paused,
            vec![MediaUpdate::Playback {
                state: MediaPlaybackState::Paused,
                position: Duration::from_secs(10),
            }]
        );
    }

    #[test]
    fn position_is_throttled_to_about_one_second_while_playing() {
        let mut publisher = MediaPublisher::default();
        let now = Instant::now();
        let track = metadata("One");

        publisher.updates(
            now,
            Some(&track),
            MediaPlaybackState::Playing,
            Duration::ZERO,
        );

        assert!(
            publisher
                .updates(
                    now + Duration::from_millis(900),
                    Some(&track),
                    MediaPlaybackState::Playing,
                    Duration::from_millis(900),
                )
                .is_empty()
        );

        let due = publisher.updates(
            now + Duration::from_millis(1000),
            Some(&track),
            MediaPlaybackState::Playing,
            Duration::from_millis(1000),
        );
        assert_eq!(
            due,
            vec![MediaUpdate::Position(Duration::from_millis(1000))]
        );

        assert!(
            publisher
                .updates(
                    now + Duration::from_millis(1500),
                    Some(&track),
                    MediaPlaybackState::Playing,
                    Duration::from_millis(1500),
                )
                .is_empty()
        );
    }

    #[test]
    fn paused_seek_publishes_new_position_once() {
        let mut publisher = MediaPublisher::default();
        let now = Instant::now();
        let track = metadata("One");

        publisher.updates(
            now,
            Some(&track),
            MediaPlaybackState::Paused,
            Duration::from_secs(30),
        );

        let seek = publisher.updates(
            now + Duration::from_millis(100),
            Some(&track),
            MediaPlaybackState::Paused,
            Duration::from_secs(60),
        );
        assert_eq!(seek, vec![MediaUpdate::Position(Duration::from_secs(60))]);

        let repeat = publisher.updates(
            now + Duration::from_millis(200),
            Some(&track),
            MediaPlaybackState::Paused,
            Duration::from_secs(60),
        );
        assert!(repeat.is_empty());
    }

    #[test]
    fn track_change_publishes_metadata_and_keeps_state() {
        let mut publisher = MediaPublisher::default();
        let now = Instant::now();
        publisher.updates(
            now,
            Some(&metadata("One")),
            MediaPlaybackState::Playing,
            Duration::from_secs(5),
        );

        let next = publisher.updates(
            now + Duration::from_millis(100),
            Some(&metadata("Two")),
            MediaPlaybackState::Playing,
            Duration::ZERO,
        );
        assert_eq!(next, vec![MediaUpdate::Metadata(metadata("Two"))]);
    }

    #[test]
    fn stopped_state_does_not_emit_position_updates() {
        let mut publisher = MediaPublisher::default();
        let now = Instant::now();
        let track = metadata("One");

        publisher.updates(
            now,
            Some(&track),
            MediaPlaybackState::Stopped,
            Duration::ZERO,
        );
        let later = publisher.updates(
            now + Duration::from_secs(5),
            Some(&track),
            MediaPlaybackState::Stopped,
            Duration::from_millis(1),
        );
        assert!(later.is_empty());
    }
}
