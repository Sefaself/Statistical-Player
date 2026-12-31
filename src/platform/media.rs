//! OS media keys and media widgets via souvlaki.
//!
//! Souvlaki callbacks only forward `PlayerCommand`s over a channel to the core
//! thread. The core thread sends metadata, playback state and periodic position
//! updates to a dedicated worker thread that owns the `MediaControls` handle, so
//! nothing here depends on the UI repaint loop.

use std::ffi::c_void;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, unbounded};
use souvlaki::{
    MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig,
    SeekDirection,
};

use crate::core::{MediaPlaybackState, MediaUpdate, PlayerCommand};

/// Step used for platform "seek forward/backward" events that have no offset.
const SEEK_STEP: Duration = Duration::from_secs(5);

/// Shared latest position/duration so the souvlaki callback can resolve relative seeks.
#[derive(Debug, Default)]
struct PositionTracker {
    position_micros: AtomicU64,
    duration_micros: AtomicU64,
}

impl PositionTracker {
    fn set_position(&self, position: Duration) {
        self.position_micros
            .store(duration_to_micros(position), Ordering::Relaxed);
    }

    fn position(&self) -> Duration {
        micros_to_duration(self.position_micros.load(Ordering::Relaxed))
    }

    fn set_duration(&self, duration: Duration) {
        self.duration_micros
            .store(duration_to_micros(duration), Ordering::Relaxed);
    }

    fn duration(&self) -> Duration {
        micros_to_duration(self.duration_micros.load(Ordering::Relaxed))
    }
}

fn duration_to_micros(duration: Duration) -> u64 {
    duration.as_micros().min(u64::MAX as u128) as u64
}

fn micros_to_duration(micros: u64) -> Duration {
    Duration::from_micros(micros)
}

/// Starts OS media controls and returns the channel for core-thread updates.
///
/// `hwnd` is the Windows window handle from eframe; it is ignored on other
/// platforms. Failures are logged and return `None` so the player keeps running
/// without media-key support.
pub fn start(
    hwnd: Option<*mut c_void>,
    command_tx: Sender<PlayerCommand>,
) -> Option<Sender<MediaUpdate>> {
    #[cfg(target_os = "windows")]
    if hwnd.is_none() {
        tracing::warn!("Media controls disabled: Windows window handle is unavailable");
        return None;
    }

    let config = PlatformConfig {
        display_name: "Statistical Player",
        dbus_name: "statistical_player",
        hwnd,
    };

    let mut controls = match MediaControls::new(config) {
        Ok(controls) => controls,
        Err(err) => {
            tracing::warn!("OS media controls unavailable: {err}");
            return None;
        }
    };

    let tracker = Arc::new(PositionTracker::default());
    let callback_tracker = Arc::clone(&tracker);
    if let Err(err) = controls.attach(move |event| {
        let position = callback_tracker.position();
        let duration = callback_tracker.duration();
        if let Some(command) = media_control_command(event, position, duration) {
            let _ = command_tx.send(command);
        }
    }) {
        tracing::warn!("Failed to attach OS media control events: {err}");
        return None;
    }

    let (update_tx, update_rx) = unbounded();
    let spawn_result = std::thread::Builder::new()
        .name("media-controls".to_string())
        .spawn(move || run_media_worker(controls, update_rx, tracker));
    match spawn_result {
        Ok(_) => {
            tracing::info!("OS media controls started");
            Some(update_tx)
        }
        Err(err) => {
            tracing::warn!("Failed to start media controls thread: {err}");
            None
        }
    }
}

/// Converts an OS media control event into a command for the player core.
fn media_control_command(
    event: MediaControlEvent,
    position: Duration,
    duration: Duration,
) -> Option<PlayerCommand> {
    match event {
        MediaControlEvent::Play => Some(PlayerCommand::Play),
        MediaControlEvent::Pause => Some(PlayerCommand::Pause),
        MediaControlEvent::Toggle => Some(PlayerCommand::TogglePlayPause),
        MediaControlEvent::Next => Some(PlayerCommand::Next),
        MediaControlEvent::Previous => Some(PlayerCommand::Previous),
        MediaControlEvent::Stop => Some(PlayerCommand::Stop),
        MediaControlEvent::Seek(direction) => Some(PlayerCommand::Seek(seek_target(
            position, duration, direction, SEEK_STEP,
        ))),
        MediaControlEvent::SeekBy(direction, amount) => Some(PlayerCommand::Seek(seek_target(
            position, duration, direction, amount,
        ))),
        MediaControlEvent::SetPosition(MediaPosition(target)) => {
            Some(PlayerCommand::Seek(clamp_seek(target, duration)))
        }
        _ => None,
    }
}

fn seek_target(
    position: Duration,
    duration: Duration,
    direction: SeekDirection,
    amount: Duration,
) -> Duration {
    let target = match direction {
        SeekDirection::Forward => position.saturating_add(amount),
        SeekDirection::Backward => position.saturating_sub(amount),
    };
    clamp_seek(target, duration)
}

fn clamp_seek(target: Duration, duration: Duration) -> Duration {
    if duration.is_zero() {
        target
    } else {
        target.min(duration)
    }
}

/// Formats a local cover path for souvlaki.
///
/// Windows' souvlaki backend strips `file://` and passes the raw path to
/// `StorageFile::GetFileFromPathAsync`, while MPRIS expects a percent-encoded
/// `file://` URL.
fn file_url_for_path(path: &Path, percent_encode: bool) -> String {
    let raw = path.to_string_lossy();
    if !percent_encode {
        return format!("file://{raw}");
    }
    let normalized = raw.replace('\\', "/");
    let mut url = String::from("file://");
    for byte in normalized.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~' | b':') {
            url.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(url, "%{byte:02X}");
        }
    }
    url
}

fn cover_url_for_path(path: &Path) -> String {
    file_url_for_path(path, !cfg!(target_os = "windows"))
}

fn media_playback(state: MediaPlaybackState, position: Duration) -> MediaPlayback {
    match state {
        MediaPlaybackState::Stopped => MediaPlayback::Stopped,
        MediaPlaybackState::Paused => MediaPlayback::Paused {
            progress: Some(MediaPosition(position)),
        },
        MediaPlaybackState::Playing => MediaPlayback::Playing {
            progress: Some(MediaPosition(position)),
        },
    }
}

fn run_media_worker(
    mut controls: MediaControls,
    update_rx: Receiver<MediaUpdate>,
    tracker: Arc<PositionTracker>,
) {
    let mut playback_state = MediaPlaybackState::Stopped;
    let mut metadata_error_logged = false;
    let mut playback_error_logged = false;

    while let Ok(update) = update_rx.recv() {
        match update {
            MediaUpdate::Metadata(metadata) => {
                tracker.set_duration(metadata.duration.unwrap_or_default());
                let cover_url = metadata.cover_path.as_deref().map(cover_url_for_path);
                let result = controls.set_metadata(MediaMetadata {
                    title: Some(metadata.title.as_str()),
                    album: Some(metadata.album.as_str()),
                    artist: Some(metadata.artist.as_str()),
                    cover_url: cover_url.as_deref(),
                    duration: metadata.duration,
                });
                match result {
                    Ok(()) => metadata_error_logged = false,
                    Err(err) if !metadata_error_logged => {
                        tracing::warn!("Failed to publish OS media metadata: {err}");
                        metadata_error_logged = true;
                    }
                    Err(_) => {}
                }
            }
            MediaUpdate::Playback { state, position } => {
                playback_state = state;
                tracker.set_position(position);
                let result = controls.set_playback(media_playback(playback_state, position));
                match result {
                    Ok(()) => playback_error_logged = false,
                    Err(err) if !playback_error_logged => {
                        tracing::warn!("Failed to publish OS media playback state: {err}");
                        playback_error_logged = true;
                    }
                    Err(_) => {}
                }
            }
            MediaUpdate::Position(position) => {
                tracker.set_position(position);
                let result = controls.set_playback(media_playback(playback_state, position));
                match result {
                    Ok(()) => playback_error_logged = false,
                    Err(err) if !playback_error_logged => {
                        tracing::warn!("Failed to publish OS media position: {err}");
                        playback_error_logged = true;
                    }
                    Err(_) => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command_for(event: MediaControlEvent) -> Option<PlayerCommand> {
        media_control_command(event, Duration::from_secs(30), Duration::from_secs(100))
    }

    #[test]
    fn maps_transport_buttons_to_player_commands() {
        assert!(matches!(
            command_for(MediaControlEvent::Play),
            Some(PlayerCommand::Play)
        ));
        assert!(matches!(
            command_for(MediaControlEvent::Pause),
            Some(PlayerCommand::Pause)
        ));
        assert!(matches!(
            command_for(MediaControlEvent::Toggle),
            Some(PlayerCommand::TogglePlayPause)
        ));
        assert!(matches!(
            command_for(MediaControlEvent::Next),
            Some(PlayerCommand::Next)
        ));
        assert!(matches!(
            command_for(MediaControlEvent::Previous),
            Some(PlayerCommand::Previous)
        ));
        assert!(matches!(
            command_for(MediaControlEvent::Stop),
            Some(PlayerCommand::Stop)
        ));
    }

    #[test]
    fn maps_seek_events_and_clamps_to_duration() {
        let position = Duration::from_secs(30);
        let duration = Duration::from_secs(100);

        assert!(matches!(
            media_control_command(
                MediaControlEvent::Seek(SeekDirection::Forward),
                position,
                duration
            ),
            Some(PlayerCommand::Seek(target)) if target == Duration::from_secs(35)
        ));
        assert!(matches!(
            media_control_command(
                MediaControlEvent::Seek(SeekDirection::Backward),
                Duration::from_secs(2),
                duration
            ),
            Some(PlayerCommand::Seek(target)) if target == Duration::ZERO
        ));
        assert!(matches!(
            media_control_command(
                MediaControlEvent::SeekBy(SeekDirection::Forward, Duration::from_secs(90)),
                position,
                duration
            ),
            Some(PlayerCommand::Seek(target)) if target == duration
        ));
        assert!(matches!(
            media_control_command(
                MediaControlEvent::SetPosition(MediaPosition(Duration::from_secs(42))),
                position,
                duration
            ),
            Some(PlayerCommand::Seek(target)) if target == Duration::from_secs(42)
        ));
        assert!(matches!(
            media_control_command(
                MediaControlEvent::SetPosition(MediaPosition(Duration::from_secs(200))),
                position,
                duration
            ),
            Some(PlayerCommand::Seek(target)) if target == duration
        ));
    }

    #[test]
    fn ignores_unhandled_events() {
        assert!(command_for(MediaControlEvent::Raise).is_none());
        assert!(command_for(MediaControlEvent::Quit).is_none());
        assert!(command_for(MediaControlEvent::SetVolume(0.5)).is_none());
    }

    #[test]
    fn cover_urls_encode_spaces_for_mpris_and_keep_raw_windows_paths() {
        assert_eq!(
            file_url_for_path(Path::new("/music/My Album/cover 1.jpg"), true),
            "file:///music/My%20Album/cover%201.jpg"
        );
        assert_eq!(
            file_url_for_path(Path::new(r"C:\Music\My Album\cover 1.jpg"), false),
            r"file://C:\Music\My Album\cover 1.jpg"
        );
    }

    #[test]
    fn position_tracker_round_trips_microseconds() {
        let tracker = PositionTracker::default();
        tracker.set_position(Duration::from_millis(12_345));
        tracker.set_duration(Duration::from_secs(90));
        assert_eq!(tracker.position(), Duration::from_millis(12_345));
        assert_eq!(tracker.duration(), Duration::from_secs(90));
    }
}
