//! Player core thread: manages playlist queue, repeat mode, state transitions, and UI snapshots.
//!
//! Enforces architectural rules:
//! - Core never imports `egui`.
//! - Wakes UI via a `Box<dyn Fn() + Send>`.
//! - Communicates with the audio thread via `AudioCommand`, `AudioEvent`, and atomic `AudioStatus`.
//! - Publishes immutable `PlayerSnapshot` with a monotonic version number.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::audio::{AudioCommand, AudioEvent, AudioThread};
use crate::core::media_publisher::MediaPublisher;
use crate::core::play_counter::PlayCounter;
use crate::core::session::Session;
use crate::core::settings::Settings;
use crate::core::types::{
    MediaPlaybackState, MediaTrackMetadata, MediaUpdate, PlaybackState, PlayerCommand,
    PlayerSnapshot, RepeatMode, TrackItem,
};
use crate::library::stats::{PlayEventRequest, StatsWriter, now_unix_ms};

/// Core loop poll interval while playing (used as the base for seek-jump detection).
const PLAYING_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Largest position step the play counter accepts as listening (at 1x speed).
/// The audio thread publishes the position about every 100 ms, a bit more on a busy
/// system, so this needs plenty of margin. Seeks are announced with `on_seek`.
const MAX_POSITION_STEP: Duration = Duration::from_millis(500);

/// Bytes read from the start of the next queued track to wake a sleeping HDD.
const PREFETCH_BYTES: usize = 1024 * 1024;

/// Ensures at most one HDD wake prefetch read runs at a time (avoid parallel disk reads).
static PREFETCH_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// Reads the first ~1 MB of `path` on a background thread to wake a sleeping hard disk.
/// No decoding is performed and all errors are ignored.
fn prefetch_next_track_head(path: PathBuf) {
    if PREFETCH_IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }

    let spawned = std::thread::Builder::new()
        .name("hdd-prefetch".to_string())
        .spawn(move || {
            use std::io::Read;
            if let Ok(mut file) = std::fs::File::open(&path) {
                let mut buf = [0u8; 64 * 1024];
                let mut remaining = PREFETCH_BYTES;
                while remaining > 0 {
                    let want = buf.len().min(remaining);
                    match file.read(&mut buf[..want]) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => remaining -= n,
                    }
                }
            }
            PREFETCH_IN_FLIGHT.store(false, Ordering::Release);
        });

    if spawned.is_err() {
        PREFETCH_IN_FLIGHT.store(false, Ordering::Release);
    }
}

/// Handle for communicating with the player core thread.
pub struct PlayerHandle {
    cmd_tx: crossbeam_channel::Sender<PlayerCommand>,
    snapshot_slot: Arc<std::sync::Mutex<Arc<PlayerSnapshot>>>,
    status: Arc<crate::audio::AudioStatus>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl PlayerHandle {
    /// Sends a command to the player core.
    pub fn send(
        &self,
        cmd: PlayerCommand,
    ) -> Result<(), crossbeam_channel::SendError<PlayerCommand>> {
        self.cmd_tx.send(cmd)
    }

    /// Returns a cloned sender so platform integrations (e.g. tray menus) can
    /// forward playback commands directly to the core thread.
    pub fn command_sender(&self) -> crossbeam_channel::Sender<PlayerCommand> {
        self.cmd_tx.clone()
    }

    /// Reads the latest atomic snapshot of player state.
    pub fn snapshot(&self) -> Arc<PlayerSnapshot> {
        Arc::clone(&*self.snapshot_slot.lock().unwrap())
    }

    /// Accesses the underlying real-time audio status (underruns, peak meters, volume).
    pub fn status(&self) -> &Arc<crate::audio::AudioStatus> {
        &self.status
    }
}

impl Drop for PlayerHandle {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(PlayerCommand::Quit);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Spawner for the player core thread.
pub struct PlayerCore;

impl PlayerCore {
    /// Spawns the player core thread.
    ///
    /// Takes ownership of `audio` and calls `wake_ui` whenever a new snapshot is published.
    pub fn spawn(audio: AudioThread, wake_ui: Box<dyn Fn() + Send>) -> PlayerHandle {
        Self::spawn_with_stats(audio, wake_ui, None)
    }

    /// Spawns the player core thread with an optional background [`StatsWriter`]
    /// for non-blocking play-count persistence and live queue updates.
    pub fn spawn_with_stats(
        audio: AudioThread,
        wake_ui: Box<dyn Fn() + Send>,
        stats: Option<StatsWriter>,
    ) -> PlayerHandle {
        Self::spawn_with_media(audio, wake_ui, stats, |_| None)
    }

    /// Spawns the player core thread and starts OS media controls.
    ///
    /// `start_media` runs once on the calling thread with a clone of the core
    /// command sender, and returns the channel for metadata/state updates (or
    /// `None` if media controls are unavailable).
    pub fn spawn_with_media<F>(
        audio: AudioThread,
        wake_ui: Box<dyn Fn() + Send>,
        stats: Option<StatsWriter>,
        start_media: F,
    ) -> PlayerHandle
    where
        F: FnOnce(
            crossbeam_channel::Sender<PlayerCommand>,
        ) -> Option<crossbeam_channel::Sender<MediaUpdate>>,
    {
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
        let media_tx = start_media(cmd_tx.clone());
        let initial_snapshot = Arc::new(PlayerSnapshot::default());
        let snapshot_slot = Arc::new(std::sync::Mutex::new(initial_snapshot));
        let slot_for_thread = Arc::clone(&snapshot_slot);
        let audio_status = Arc::clone(audio.status());

        let handle = std::thread::Builder::new()
            .name("player-core".to_string())
            .spawn(move || {
                run_core_loop(audio, wake_ui, cmd_rx, slot_for_thread, stats, media_tx);
            })
            .expect("Failed to spawn player core thread");

        PlayerHandle {
            cmd_tx,
            snapshot_slot,
            status: audio_status,
            handle: Some(handle),
        }
    }
}

/// Builds the OS media metadata for `track`, resolving the cached album cover
/// only once when the track changes.
fn media_metadata_for_track(track: &TrackItem, duration: Duration) -> MediaTrackMetadata {
    let cover_path = cover_key_for_track(track).and_then(|key| {
        let cache_dir = Settings::cache_dir()?;
        let path = cache_dir.join("art").join(format!("{key}.jpg"));
        path.is_file().then_some(path)
    });
    MediaTrackMetadata {
        title: track.title.clone(),
        artist: track.artist.clone(),
        album: track.album.clone(),
        duration: (!duration.is_zero()).then_some(duration),
        cover_path,
    }
}

/// Returns the album cover key from the queue item, falling back to the library
/// database for tracks loaded without one (for example from opening a folder).
fn cover_key_for_track(track: &TrackItem) -> Option<String> {
    if let Some(key) = &track.cover_key {
        return Some(key.clone());
    }
    let db_path = crate::library::db::default_db_path().ok()?;
    if !db_path.is_file() {
        return None;
    }
    let conn = crate::library::db::open_db(db_path.parent()?).ok()?;
    let path = track.path.to_string_lossy();
    conn.query_row(
        "SELECT a.cover_key FROM tracks t
         JOIN albums a ON a.id = t.album_id
         WHERE t.path = ?1",
        [path.as_ref()],
        |row| row.get(0),
    )
    .ok()
    .flatten()
}

struct CoreState {
    audio: AudioThread,
    wake_ui: Box<dyn Fn() + Send>,
    cmd_rx: crossbeam_channel::Receiver<PlayerCommand>,
    snapshot_slot: Arc<std::sync::Mutex<Arc<PlayerSnapshot>>>,
    queue: Vec<TrackItem>,
    current_index: Option<usize>,
    state: PlaybackState,
    repeat_mode: RepeatMode,
    volume: f32,
    speed: f32,
    current_generation: u32,
    is_auto_advancing: bool,
    consecutive_failures: usize,
    format_line: String,
    current_duration: Duration,
    status_message: Option<String>,
    error_message: Option<String>,
    version: u64,
    last_published: Option<PlayerSnapshot>,
    /// Destination path for atomic `session.toml` persistence.
    session_path: Option<PathBuf>,
    /// Last selected album ID in the coverflow strip.
    coverflow_album_id: Option<i64>,
    /// Last vertical scroll offset of the queue table in logical points.
    queue_scroll_offset: f32,
    /// Whether `AudioStatus.position()` belongs to the current track.
    ///
    /// False while a track is loading or restored-but-not-loaded: until the
    /// audio thread finishes `Load`, the status still holds the previous track's
    /// position.
    position_valid: bool,
    /// Whether the restored current track has not been sent to the audio thread yet.
    ///
    /// Deferring `AudioCommand::Load` until the user presses Play prevents the paused
    /// audio callback from draining the beginning of the ring buffer before playback.
    restored_needs_load: bool,
    /// Whether the current session state has unsaved changes since startup/last save.
    session_dirty: bool,
    /// Tracks source-time listening for the 50% play-counting rule.
    play_counter: PlayCounter,
    /// Background SQLite writer for play events (never blocks the core loop).
    stats: Option<StatsWriter>,
    /// Metadata for the current track, cached so the core loop does no disk I/O.
    media_metadata: Option<MediaTrackMetadata>,
    /// Change detection and position throttle for OS media controls.
    media_publisher: MediaPublisher,
    /// Channel to the media-controls worker thread, if OS controls started.
    media_tx: Option<crossbeam_channel::Sender<MediaUpdate>>,
}

impl CoreState {
    fn new(
        audio: AudioThread,
        wake_ui: Box<dyn Fn() + Send>,
        cmd_rx: crossbeam_channel::Receiver<PlayerCommand>,
        snapshot_slot: Arc<std::sync::Mutex<Arc<PlayerSnapshot>>>,
        stats: Option<StatsWriter>,
        media_tx: Option<crossbeam_channel::Sender<MediaUpdate>>,
    ) -> Self {
        Self {
            audio,
            wake_ui,
            cmd_rx,
            snapshot_slot,
            queue: Vec::new(),
            current_index: None,
            state: PlaybackState::Stopped,
            repeat_mode: RepeatMode::Off,
            volume: 1.0,
            speed: 1.0,
            current_generation: 0,
            is_auto_advancing: false,
            consecutive_failures: 0,
            format_line: String::new(),
            current_duration: Duration::ZERO,
            status_message: None,
            error_message: None,
            version: 0,
            last_published: None,
            session_path: None,
            coverflow_album_id: None,
            queue_scroll_offset: 0.0,
            restored_needs_load: false,
            position_valid: false,
            session_dirty: false,
            play_counter: PlayCounter::new(),
            stats,
            media_metadata: None,
            media_publisher: MediaPublisher::default(),
            media_tx,
        }
    }

    fn current_session(&self) -> Session {
        Session {
            queue: self.queue.iter().map(|t| t.path.clone()).collect(),
            current_index: self.current_index,
            coverflow_album_id: self.coverflow_album_id,
            queue_scroll_offset: self.queue_scroll_offset,
        }
    }

    fn save_session_now(&mut self) {
        let Some(ref path) = self.session_path else {
            return;
        };
        let session = self.current_session();
        if let Err(err) = session.save_to(path) {
            tracing::warn!("Failed to save session to {}: {err}", path.display());
            return;
        }
        self.session_dirty = false;
    }

    fn load_track(&mut self, index: usize, autoplay: bool, is_auto_advance: bool) {
        if index >= self.queue.len() {
            return;
        }
        self.current_index = Some(index);
        self.current_generation = self.current_generation.wrapping_add(1);
        let generation = self.current_generation;
        self.is_auto_advancing = is_auto_advance;
        self.state = PlaybackState::Loading;
        self.error_message = None;
        self.restored_needs_load = false;
        self.position_valid = false;

        let media_metadata =
            media_metadata_for_track(&self.queue[index], self.queue[index].duration);
        let track = &self.queue[index];
        self.format_line = format!("{} • {}", track.artist, track.title);
        self.current_duration = track.duration;
        self.media_metadata = Some(media_metadata);
        self.play_counter
            .start_session(track.path.clone(), track.duration);

        let _ = self.audio.send(AudioCommand::Load {
            path: track.path.clone(),
            generation,
            start: Duration::ZERO,
            autoplay,
        });
        if autoplay && let Some(next_track) = self.next_track_to_prefetch(index) {
            prefetch_next_track_head(next_track.path.clone());
        }
        self.session_dirty = true;
        self.save_session_now();
    }

    fn next_track_to_prefetch(&self, current_index: usize) -> Option<&TrackItem> {
        if self.queue.len() <= 1 {
            return None;
        }
        match self.repeat_mode {
            RepeatMode::Track => None,
            RepeatMode::Queue => self.queue.get((current_index + 1) % self.queue.len()),
            RepeatMode::Off => self.queue.get(current_index + 1),
        }
    }

    fn handle_command(&mut self, cmd: PlayerCommand) -> bool {
        match cmd {
            PlayerCommand::Play | PlayerCommand::Resume => match self.state {
                PlaybackState::Paused => {
                    if self.restored_needs_load {
                        if let Some(idx) = self.current_index {
                            self.load_track(idx, true, false);
                        }
                    } else {
                        let _ = self.audio.send(AudioCommand::Play);
                        self.state = PlaybackState::Playing;
                    }
                }
                PlaybackState::Stopped => {
                    if let Some(idx) = self.current_index {
                        self.load_track(idx, true, false);
                    } else if !self.queue.is_empty() {
                        self.load_track(0, true, false);
                    }
                }
                PlaybackState::Loading | PlaybackState::Playing => {}
            },
            PlayerCommand::PlayIndex(index) => {
                if index < self.queue.len() {
                    self.consecutive_failures = 0;
                    self.load_track(index, true, false);
                }
            }
            PlayerCommand::Pause => {
                if self.state == PlaybackState::Playing || self.state == PlaybackState::Loading {
                    let _ = self.audio.send(AudioCommand::Pause);
                    self.state = PlaybackState::Paused;
                    self.play_counter.on_pause();
                    self.session_dirty = true;
                    self.save_session_now();
                }
            }
            PlayerCommand::TogglePlayPause => {
                if self.state == PlaybackState::Playing {
                    let _ = self.audio.send(AudioCommand::Pause);
                    self.state = PlaybackState::Paused;
                    self.play_counter.on_pause();
                    self.session_dirty = true;
                    self.save_session_now();
                } else {
                    self.handle_command(PlayerCommand::Play);
                }
            }
            PlayerCommand::Stop => {
                let _ = self.audio.send(AudioCommand::Stop);
                self.state = PlaybackState::Stopped;
                self.is_auto_advancing = false;
                self.consecutive_failures = 0;
                self.restored_needs_load = false;
                self.play_counter.clear();
                self.session_dirty = true;
                self.save_session_now();
            }
            PlayerCommand::Next => {
                if !self.queue.is_empty() {
                    let next_idx = match self.repeat_mode {
                        RepeatMode::Queue => {
                            (self.current_index.unwrap_or(0) + 1) % self.queue.len()
                        }
                        _ => self.current_index.map(|i| i + 1).unwrap_or(0),
                    };
                    if next_idx < self.queue.len() {
                        self.consecutive_failures = 0;
                        self.load_track(next_idx, true, false);
                    } else {
                        let _ = self.audio.send(AudioCommand::Stop);
                        self.state = PlaybackState::Stopped;
                    }
                }
            }
            PlayerCommand::Previous => {
                if !self.queue.is_empty() {
                    let pos = self.audio.status().position();
                    if pos > Duration::from_secs(3) {
                        self.play_counter.on_seek();
                        let _ = self.audio.send(AudioCommand::Seek(Duration::ZERO));
                    } else if let Some(idx) = self.current_index {
                        if idx > 0 {
                            self.consecutive_failures = 0;
                            self.load_track(idx - 1, true, false);
                        } else if self.repeat_mode == RepeatMode::Queue {
                            self.consecutive_failures = 0;
                            self.load_track(self.queue.len() - 1, true, false);
                        } else {
                            self.play_counter.on_seek();
                            let _ = self.audio.send(AudioCommand::Seek(Duration::ZERO));
                        }
                    }
                }
            }
            PlayerCommand::Restart => {
                if self.restored_needs_load {
                    if let Some(idx) = self.current_index {
                        self.load_track(idx, true, false);
                    }
                } else {
                    if let Some(track) = self.current_index.and_then(|i| self.queue.get(i)) {
                        self.play_counter
                            .start_session(track.path.clone(), self.current_duration);
                    }
                    let _ = self.audio.send(AudioCommand::Seek(Duration::ZERO));
                    let _ = self.audio.send(AudioCommand::Play);
                    self.state = PlaybackState::Playing;
                }
            }
            PlayerCommand::Seek(target) => {
                self.play_counter.on_seek();
                let _ = self.audio.send(AudioCommand::Seek(target));
            }
            PlayerCommand::SetVolume(vol) => {
                self.volume = vol.clamp(0.0, 1.0);
                let _ = self.audio.send(AudioCommand::SetVolume(self.volume));
            }
            PlayerCommand::SetSpeed(spd) => {
                self.speed = spd;
            }
            PlayerCommand::ReplaceQueue(new_queue) => {
                self.queue = new_queue;
                self.consecutive_failures = 0;
                if !self.queue.is_empty() {
                    self.load_track(0, true, false);
                } else {
                    self.current_index = None;
                    self.state = PlaybackState::Stopped;
                    self.media_metadata = None;
                    self.play_counter.clear();
                    let _ = self.audio.send(AudioCommand::Stop);
                    self.session_dirty = true;
                    self.save_session_now();
                }
            }
            PlayerCommand::RestoreQueue {
                queue,
                current_index,
            } => {
                self.queue = queue;
                self.consecutive_failures = 0;
                self.is_auto_advancing = false;
                self.error_message = None;
                if self.queue.is_empty() {
                    self.current_index = None;
                    self.state = PlaybackState::Stopped;
                    self.restored_needs_load = false;
                    self.position_valid = false;
                    self.media_metadata = None;
                    self.play_counter.clear();
                    let _ = self.audio.send(AudioCommand::Stop);
                } else {
                    let idx = current_index.filter(|&i| i < self.queue.len()).unwrap_or(0);
                    self.current_index = Some(idx);
                    self.current_generation = self.current_generation.wrapping_add(1);
                    self.state = PlaybackState::Paused;
                    self.position_valid = false;
                    // Defer AudioCommand::Load until Play so the paused audio callback
                    // does not drain the start of the track while sitting idle.
                    self.restored_needs_load = true;

                    let media_metadata =
                        media_metadata_for_track(&self.queue[idx], self.queue[idx].duration);
                    let track = &self.queue[idx];
                    self.format_line = format!("{} • {}", track.artist, track.title);
                    self.current_duration = track.duration;
                    self.media_metadata = Some(media_metadata);
                    self.play_counter.clear();
                    let _ = self.audio.send(AudioCommand::Stop);
                }
                self.session_dirty = false;
            }
            PlayerCommand::UpdateUiSession {
                coverflow_album_id,
                queue_scroll_offset,
            } => {
                let changed = self.coverflow_album_id != coverflow_album_id
                    || (self.queue_scroll_offset - queue_scroll_offset).abs() > 0.5;
                self.coverflow_album_id = coverflow_album_id;
                self.queue_scroll_offset = queue_scroll_offset.max(0.0);
                if changed {
                    self.session_dirty = true;
                }
            }
            PlayerCommand::EnableSessionSaving(path) => {
                self.session_path = Some(path);
            }
            PlayerCommand::RandomizeQueue => {
                randomize_after_current(&mut self.queue, self.current_index);
                self.session_dirty = true;
                self.save_session_now();
            }
            PlayerCommand::SetRepeat(mode) => {
                self.repeat_mode = mode;
            }
            PlayerCommand::OpenFolder(_) => {
                // Handled at library scan level
            }
            PlayerCommand::Quit => {
                if self.session_dirty {
                    self.save_session_now();
                }
                let _ = self.audio.send(AudioCommand::Shutdown);
                return false;
            }
        }
        true
    }

    fn process_audio_events(&mut self) {
        while let Ok(event) = self.audio.events().try_recv() {
            match event {
                AudioEvent::Loaded {
                    generation,
                    metadata,
                } => {
                    if generation == self.current_generation {
                        self.consecutive_failures = 0;
                        self.format_line = metadata.format_line();
                        if let Some(dur) = metadata.duration {
                            self.current_duration = dur;
                            self.play_counter.set_duration(dur);
                        }
                        if let Some(media_metadata) = self.media_metadata.as_mut() {
                            media_metadata.duration =
                                (!self.current_duration.is_zero()).then_some(self.current_duration);
                        }
                        if self.state == PlaybackState::Loading {
                            self.state = PlaybackState::Playing;
                        }
                        self.position_valid = true;
                        self.error_message = None;
                    }
                }
                AudioEvent::LoadFailed { generation, error } => {
                    if generation == self.current_generation {
                        if self.is_auto_advancing {
                            self.consecutive_failures += 1;
                            if self.consecutive_failures >= self.queue.len()
                                || self.queue.is_empty()
                            {
                                self.state = PlaybackState::Stopped;
                                let _ = self.audio.send(AudioCommand::Stop);
                                self.error_message =
                                    Some(format!("All tracks failed to load: {error}"));
                                self.is_auto_advancing = false;
                            } else {
                                let next_idx = match self.repeat_mode {
                                    RepeatMode::Track => self.current_index.unwrap_or(0),
                                    RepeatMode::Queue => {
                                        (self.current_index.unwrap_or(0) + 1) % self.queue.len()
                                    }
                                    RepeatMode::Off => self.current_index.unwrap_or(0) + 1,
                                };
                                if next_idx < self.queue.len() {
                                    self.load_track(next_idx, true, true);
                                } else {
                                    self.state = PlaybackState::Stopped;
                                    let _ = self.audio.send(AudioCommand::Stop);
                                    self.error_message =
                                        Some(format!("Failed to load track: {error}"));
                                    self.is_auto_advancing = false;
                                }
                            }
                        } else {
                            // Explicit play: stay stopped with error message
                            self.state = PlaybackState::Stopped;
                            let _ = self.audio.send(AudioCommand::Stop);
                            self.error_message = Some(format!("Failed to load track: {error}"));
                            self.is_auto_advancing = false;
                        }
                    }
                }
                AudioEvent::Error(err) => {
                    self.error_message = Some(err);
                }
            }
        }
    }

    fn check_track_ended(&mut self) {
        let (status_gen, track_ended) = self.audio.status().generation_and_track_ended();
        if track_ended
            && status_gen == self.current_generation
            && (self.state == PlaybackState::Playing || self.state == PlaybackState::Loading)
        {
            self.consecutive_failures = 0;
            match self.repeat_mode {
                RepeatMode::Track => {
                    if let Some(idx) = self.current_index {
                        self.load_track(idx, true, true);
                    }
                }
                RepeatMode::Queue => {
                    if !self.queue.is_empty() {
                        let next_idx = (self.current_index.unwrap_or(0) + 1) % self.queue.len();
                        self.load_track(next_idx, true, true);
                    }
                }
                RepeatMode::Off => {
                    let next_idx = self.current_index.map(|i| i + 1).unwrap_or(0);
                    if next_idx < self.queue.len() {
                        self.load_track(next_idx, true, true);
                    } else {
                        self.state = PlaybackState::Stopped;
                        self.play_counter.clear();
                        let _ = self.audio.send(AudioCommand::Stop);
                        self.status_message = Some("Queue finished".to_string());
                    }
                }
            }
        }
    }

    fn update_play_counter(&mut self) {
        let is_playing = self.state == PlaybackState::Playing
            && self.position_valid
            && self
                .audio
                .status()
                .shared()
                .output_enabled
                .load(Ordering::Relaxed);
        let position = if is_playing {
            self.audio.status().position()
        } else {
            Duration::ZERO
        };
        // Scale the jump guard by playback speed so fast playback (e.g. 2x)
        // never triggers false seek detection.
        let max_step = MAX_POSITION_STEP.mul_f64(self.speed.max(1.0) as f64);

        if let Some(record) = self.play_counter.update(is_playing, position, max_step)
            && let Some(ref stats) = self.stats
        {
            stats.record(PlayEventRequest {
                path: record.path,
                played_at_ms: now_unix_ms(),
                listened_ms: record.listened.as_millis().min(i64::MAX as u128) as i64,
                duration_ms: record.duration.as_millis().min(i64::MAX as u128) as i64,
            });
        }
    }

    fn process_stats_updates(&mut self) {
        let Some(ref stats) = self.stats else {
            return;
        };
        while let Some(updated) = stats.try_recv_update() {
            for track in &mut self.queue {
                if track.path == updated.path {
                    track.play_count = updated.play_count;
                }
            }
        }
    }

    fn publish_snapshot(&mut self) {
        let position = if matches!(self.state, PlaybackState::Stopped | PlaybackState::Loading)
            || !self.position_valid
        {
            // The audio status still holds the previous track's position until
            // the audio thread handles Load/Stop. Never expose that stale
            // position for a new or not-yet-loaded track.
            Duration::ZERO
        } else {
            self.audio.status().position()
        };

        let snapshot_state = if self.state == PlaybackState::Playing
            && !self
                .audio
                .status()
                .shared()
                .output_enabled
                .load(Ordering::Relaxed)
        {
            PlaybackState::Loading
        } else {
            self.state
        };

        let current_snap = PlayerSnapshot {
            version: self.version,
            state: snapshot_state,
            queue: self.queue.clone(),
            current_index: self.current_index,
            position,
            duration: self.current_duration,
            volume: self.volume,
            speed: self.speed,
            repeat_mode: self.repeat_mode,
            format_line: self.format_line.clone(),
            status_message: self.status_message.clone(),
            error_message: self.error_message.clone(),
        };

        let change = snapshot_change(self.last_published.as_ref(), &current_snap);

        if change != SnapshotChange::None {
            let wake = should_wake_ui(change, current_snap.state);
            self.version = self.version.wrapping_add(1);
            let snap = Arc::new(PlayerSnapshot {
                version: self.version,
                ..current_snap
            });
            *self.snapshot_slot.lock().unwrap() = Arc::clone(&snap);
            self.last_published = Some((*snap).clone());

            if wake {
                (self.wake_ui)();
            }
        }
    }

    fn publish_media(&mut self, now: Instant) {
        let Some(tx) = self.media_tx.clone() else {
            return;
        };
        let position = if matches!(self.state, PlaybackState::Stopped | PlaybackState::Loading)
            || !self.position_valid
        {
            Duration::ZERO
        } else {
            self.audio.status().position()
        };
        let state = if self.state == PlaybackState::Playing
            && !self
                .audio
                .status()
                .shared()
                .output_enabled
                .load(Ordering::Relaxed)
        {
            MediaPlaybackState::Stopped
        } else {
            match self.state {
                PlaybackState::Stopped | PlaybackState::Loading => MediaPlaybackState::Stopped,
                PlaybackState::Paused => MediaPlaybackState::Paused,
                PlaybackState::Playing => MediaPlaybackState::Playing,
            }
        };

        let updates =
            self.media_publisher
                .updates(now, self.media_metadata.as_ref(), state, position);
        for update in updates {
            if tx.send(update).is_err() {
                tracing::warn!("OS media controls stopped accepting updates; disabling them");
                self.media_tx = None;
                break;
            }
        }
    }
}

/// How the current snapshot differs from the last one that was published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SnapshotChange {
    /// Nothing the UI draws has changed.
    None,
    /// Only the playback position changed.
    PositionOnly,
    /// Something other than the position changed (state, track, queue, volume, ...).
    Other,
}

/// Classifies the change between the last published snapshot and the new one.
fn snapshot_change(previous: Option<&PlayerSnapshot>, current: &PlayerSnapshot) -> SnapshotChange {
    let Some(previous) = previous else {
        return SnapshotChange::Other;
    };

    let other_changed = previous.state != current.state
        || previous.current_index != current.current_index
        || previous.duration != current.duration
        || (previous.volume - current.volume).abs() > 1e-4
        || (previous.speed - current.speed).abs() > 1e-4
        || previous.repeat_mode != current.repeat_mode
        || previous.format_line != current.format_line
        || previous.status_message != current.status_message
        || previous.error_message != current.error_message
        || previous.queue != current.queue;

    if other_changed {
        SnapshotChange::Other
    } else if previous.position.as_millis() != current.position.as_millis() {
        SnapshotChange::PositionOnly
    } else {
        SnapshotChange::None
    }
}

/// Decides whether the UI should be woken for `change`.
///
/// While playing, position-only changes do not wake the UI: the shared UI frame
/// clock already repaints every animation frame and reads the latest snapshot.
/// Every other change wakes immediately, and position-only changes outside
/// playback (such as a seek while paused) wake immediately too so the seekbar
/// updates without waiting for input.
fn should_wake_ui(change: SnapshotChange, current_state: PlaybackState) -> bool {
    match change {
        SnapshotChange::None => false,
        SnapshotChange::Other => true,
        SnapshotChange::PositionOnly => current_state != PlaybackState::Playing,
    }
}

/// Shuffles elements in `queue` after `current_idx`.
///
/// If `current_idx` is `Some(i)`, elements at `0..=i` remain untouched.
/// If `current_idx` is `None`, the whole slice is shuffled.
fn randomize_after_current(queue: &mut [TrackItem], current_idx: Option<usize>) {
    let start = match current_idx {
        Some(idx) => idx + 1,
        None => 0,
    };
    if start >= queue.len() {
        return;
    }
    let slice = &mut queue[start..];
    if slice.len() <= 1 {
        return;
    }

    let mut rng = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x853c49e6748fea9b);

    for i in (1..slice.len()).rev() {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        let j = (rng as usize) % (i + 1);
        slice.swap(i, j);
    }
}

fn run_core_loop(
    audio: AudioThread,
    wake_ui: Box<dyn Fn() + Send>,
    cmd_rx: crossbeam_channel::Receiver<PlayerCommand>,
    snapshot_slot: Arc<std::sync::Mutex<Arc<PlayerSnapshot>>>,
    stats: Option<StatsWriter>,
    media_tx: Option<crossbeam_channel::Sender<MediaUpdate>>,
) {
    let mut state = CoreState::new(audio, wake_ui, cmd_rx, snapshot_slot, stats, media_tx);

    // Initial snapshot publish
    state.publish_snapshot();
    state.publish_media(Instant::now());

    loop {
        let timeout = if state.state == PlaybackState::Playing {
            PLAYING_POLL_INTERVAL
        } else {
            Duration::from_millis(250)
        };

        match state.cmd_rx.recv_timeout(timeout) {
            Ok(cmd) => {
                if !state.handle_command(cmd) {
                    break;
                }
                while let Ok(next_cmd) = state.cmd_rx.try_recv() {
                    if !state.handle_command(next_cmd) {
                        return;
                    }
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        }

        state.process_audio_events();
        state.update_play_counter();
        state.check_track_ended();
        state.process_stats_updates();
        state.publish_snapshot();
        state.publish_media(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn snapshot_at(millis: u64) -> PlayerSnapshot {
        PlayerSnapshot {
            position: Duration::from_millis(millis),
            ..PlayerSnapshot::default()
        }
    }

    #[test]
    fn position_only_changes_do_not_wake_while_playing() {
        // 60 position updates, one every 50 ms (the core loop while playing).
        for step in 1..=60 {
            let previous = snapshot_at(50 * (step - 1));
            let current = snapshot_at(50 * step);

            assert_eq!(
                snapshot_change(Some(&previous), &current),
                SnapshotChange::PositionOnly
            );
            assert!(!should_wake_ui(
                SnapshotChange::PositionOnly,
                PlaybackState::Playing
            ));
        }
    }

    #[test]
    fn position_only_changes_wake_when_not_playing() {
        for state in [
            PlaybackState::Stopped,
            PlaybackState::Loading,
            PlaybackState::Paused,
        ] {
            assert!(should_wake_ui(SnapshotChange::PositionOnly, state));
        }
    }

    #[test]
    fn state_track_and_other_changes_wake_immediately() {
        let previous = snapshot_at(100);

        let mut paused = previous.clone();
        paused.state = PlaybackState::Paused;
        assert_eq!(
            snapshot_change(Some(&previous), &paused),
            SnapshotChange::Other
        );
        assert!(should_wake_ui(SnapshotChange::Other, paused.state));

        let mut next_track = previous.clone();
        next_track.current_index = Some(2);
        assert_eq!(
            snapshot_change(Some(&previous), &next_track),
            SnapshotChange::Other
        );
        assert!(should_wake_ui(SnapshotChange::Other, previous.state));
    }

    #[test]
    fn identical_snapshots_do_not_wake() {
        let previous = snapshot_at(100);
        assert_eq!(
            snapshot_change(Some(&previous), &previous),
            SnapshotChange::None
        );
        assert!(!should_wake_ui(
            SnapshotChange::None,
            PlaybackState::Playing
        ));
        assert!(!should_wake_ui(SnapshotChange::None, PlaybackState::Paused));
    }

    #[test]
    fn loading_snapshot_does_not_leak_previous_track_position() {
        let (audio, _null_sink) = AudioThread::spawn_null(48_000).expect("spawn null audio");
        audio.status().set_position(Duration::from_secs(42));
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
        let slot = Arc::new(std::sync::Mutex::new(Arc::new(PlayerSnapshot::default())));
        let mut core = CoreState::new(
            audio,
            Box::new(|| {}),
            cmd_rx,
            Arc::clone(&slot),
            None,
            None,
        );
        core.queue = vec![
            TrackItem::simple(1, PathBuf::from("/fake/old.flac")),
            TrackItem::simple(2, PathBuf::from("/fake/new.flac")),
        ];
        core.current_index = Some(0);
        core.state = PlaybackState::Playing;
        core.position_valid = true;
        core.current_duration = Duration::from_secs(60);

        core.load_track(1, true, false);
        assert!(!core.position_valid);
        core.publish_snapshot();
        let loading = Arc::clone(&*slot.lock().unwrap());
        assert_eq!(loading.state, PlaybackState::Loading);
        assert_eq!(loading.current_index, Some(1));
        assert_eq!(loading.position, Duration::ZERO);

        // Pausing before the audio thread finishes loading must still show zero.
        core.state = PlaybackState::Paused;
        core.publish_snapshot();
        let paused = Arc::clone(&*slot.lock().unwrap());
        assert_eq!(paused.position, Duration::ZERO);

        core.state = PlaybackState::Playing;
        core.position_valid = true;
        core.publish_snapshot();
        let playing = Arc::clone(&*slot.lock().unwrap());
        assert_eq!(playing.position, Duration::from_secs(42));
        drop(cmd_tx);
    }

    #[test]
    fn restore_queue_leaves_player_paused_at_saved_index_from_start() {
        let (audio, _null_sink) = AudioThread::spawn_null(48_000).expect("spawn null audio");
        let player = PlayerCore::spawn(audio, Box::new(|| {}));

        let queue = vec![
            TrackItem::simple(1, PathBuf::from("/fake/01.flac")),
            TrackItem::simple(2, PathBuf::from("/fake/02.flac")),
            TrackItem::simple(3, PathBuf::from("/fake/03.flac")),
        ];

        player
            .send(PlayerCommand::RestoreQueue {
                queue: queue.clone(),
                current_index: Some(1),
            })
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut snap = player.snapshot();
        while (snap.queue.len() != 3 || snap.current_index != Some(1)) && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
            snap = player.snapshot();
        }

        assert_eq!(snap.queue, queue);
        assert_eq!(snap.current_index, Some(1));
        assert_eq!(snap.state, PlaybackState::Paused);
        assert_eq!(snap.position, Duration::ZERO);
    }

    #[test]
    fn core_publishes_media_metadata_state_and_paused_seek() {
        let (audio, _null_sink) = AudioThread::spawn_null(48_000).expect("spawn null audio");
        audio.status().set_position(Duration::from_secs(12));
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
        let slot = Arc::new(std::sync::Mutex::new(Arc::new(PlayerSnapshot::default())));
        let (media_tx, media_rx) = crossbeam_channel::unbounded();
        let mut core = CoreState::new(audio, Box::new(|| {}), cmd_rx, slot, None, Some(media_tx));

        let mut track = TrackItem::simple(1, PathBuf::from("/fake/song.flac"));
        track.title = "Song".to_string();
        track.artist = "Artist".to_string();
        track.album = "Album".to_string();
        track.duration = Duration::from_secs(180);
        track.cover_key = Some("missing-key".to_string());
        core.queue = vec![track];
        core.current_index = Some(0);
        core.current_duration = Duration::from_secs(180);
        core.media_metadata = Some(media_metadata_for_track(
            &core.queue[0],
            Duration::from_secs(180),
        ));
        core.state = PlaybackState::Paused;
        core.position_valid = true;

        let now = Instant::now();
        core.publish_media(now);
        let updates: Vec<MediaUpdate> = media_rx.try_iter().collect();
        assert_eq!(updates.len(), 2);
        match &updates[0] {
            MediaUpdate::Metadata(metadata) => {
                assert_eq!(metadata.title, "Song");
                assert_eq!(metadata.artist, "Artist");
                assert_eq!(metadata.album, "Album");
                assert_eq!(metadata.duration, Some(Duration::from_secs(180)));
                assert!(metadata.cover_path.is_none());
            }
            other => panic!("expected metadata, got {other:?}"),
        }
        assert_eq!(
            updates[1],
            MediaUpdate::Playback {
                state: MediaPlaybackState::Paused,
                position: Duration::from_secs(12),
            }
        );

        core.publish_media(now);
        assert!(media_rx.try_iter().next().is_none());

        core.audio.status().set_position(Duration::from_secs(60));
        core.publish_media(now + Duration::from_millis(100));
        assert_eq!(
            media_rx.try_iter().collect::<Vec<_>>(),
            vec![MediaUpdate::Position(Duration::from_secs(60))]
        );

        drop(cmd_tx);
    }

    #[test]
    fn session_saving_writes_queue_coverflow_and_scroll_on_quit() {
        let temp_dir = std::env::temp_dir().join(format!(
            "statistical_player_core_session_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let session_path = temp_dir.join("session.toml");

        {
            let (audio, _null_sink) = AudioThread::spawn_null(48_000).expect("spawn null audio");
            let player = PlayerCore::spawn(audio, Box::new(|| {}));
            player
                .send(PlayerCommand::EnableSessionSaving(session_path.clone()))
                .unwrap();
            player
                .send(PlayerCommand::ReplaceQueue(vec![
                    TrackItem::simple(1, PathBuf::from("/fake/a.flac")),
                    TrackItem::simple(2, PathBuf::from("/fake/b.flac")),
                ]))
                .unwrap();
            player
                .send(PlayerCommand::UpdateUiSession {
                    coverflow_album_id: Some(99),
                    queue_scroll_offset: 240.0,
                })
                .unwrap();
            // Dropping PlayerHandle sends Quit and joins the core thread.
        }

        let loaded = Session::load_from(&session_path);
        assert_eq!(
            loaded.queue,
            vec![PathBuf::from("/fake/a.flac"), PathBuf::from("/fake/b.flac")]
        );
        assert_eq!(loaded.current_index, Some(0));
        assert_eq!(loaded.coverflow_album_id, Some(99));
        assert_eq!(loaded.queue_scroll_offset, 240.0);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn core_play_counting_matches_by_path_and_updates_queue_live() {
        use crate::library::db::open_db;

        let temp_dir = std::env::temp_dir().join(format!(
            "statistical_player_core_play_count_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let track_path = PathBuf::from("/music/album/open_folder_song.flac");
        {
            let conn = open_db(&temp_dir).unwrap();
            conn.execute("INSERT INTO roots (path) VALUES ('/music')", [])
                .unwrap();
            let root_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO albums (root_id, path, title, track_count, duration_ms, added_at)
                 VALUES (?1, '/music/album', 'Album', 1, 1000, 0)",
                [root_id],
            )
            .unwrap();
            let album_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO tracks (
                    album_id, album_index, path, file_size, mtime_ms,
                    title, artist, duration_ms, codec, sample_rate, channels, added_at
                 ) VALUES (?1, 0, ?2, 100, 1, 'Song', 'Artist', 1000, 'FLAC', 44100, 2, 0)",
                rusqlite::params![album_id, track_path.to_str().unwrap()],
            )
            .unwrap();
        }

        let (audio, _null_sink) = AudioThread::spawn_null(48_000).expect("spawn null audio");
        audio
            .status()
            .shared()
            .output_enabled
            .store(true, Ordering::Relaxed);
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
        let slot = Arc::new(std::sync::Mutex::new(Arc::new(PlayerSnapshot::default())));
        let stats = StatsWriter::spawn(temp_dir.clone());
        let mut core = CoreState::new(
            audio,
            Box::new(|| {}),
            cmd_rx,
            Arc::clone(&slot),
            Some(stats),
            None,
        );

        // id = 0 mimics an open-folder track not loaded through the library query.
        let mut track = TrackItem::simple(0, track_path.clone());
        track.duration = Duration::from_millis(1000);
        core.queue = vec![track];
        core.current_index = Some(0);
        core.current_duration = Duration::from_millis(1000);
        core.state = PlaybackState::Playing;
        core.position_valid = true;
        core.play_counter
            .start_session(track_path.clone(), Duration::from_millis(1000));

        // Seek to 900ms must add nothing.
        core.handle_command(PlayerCommand::Seek(Duration::from_millis(900)));
        core.audio.status().set_position(Duration::from_millis(900));
        core.update_play_counter();
        assert!(!core.play_counter.is_counted());
        assert_eq!(core.play_counter.listened(), Duration::ZERO);

        // Pause must not add anything.
        core.handle_command(PlayerCommand::Pause);
        core.audio.status().set_position(Duration::from_millis(950));
        core.update_play_counter();
        assert_eq!(core.play_counter.listened(), Duration::ZERO);

        // Restart starts a fresh session from 0; advance in 50ms source steps to 500ms.
        core.handle_command(PlayerCommand::Restart);
        core.position_valid = true;
        core.audio
            .status()
            .shared()
            .output_enabled
            .store(true, Ordering::Relaxed);
        for ms in (50..=500).step_by(50) {
            core.audio.status().set_position(Duration::from_millis(ms));
            core.update_play_counter();
        }
        assert!(core.play_counter.is_counted());

        // Wait for the background SQLite writer to commit and update the queue snapshot.
        let deadline = Instant::now() + Duration::from_secs(2);
        while core.queue[0].play_count != 1 && Instant::now() < deadline {
            core.process_stats_updates();
            core.publish_snapshot();
            std::thread::sleep(Duration::from_millis(10));
        }

        let snap = Arc::clone(&*slot.lock().unwrap());
        assert_eq!(snap.queue[0].play_count, 1);

        // Drop stats writer and check DB row persisted.
        core.stats.take();
        let conn = open_db(&temp_dir).unwrap();
        let (play_count, event_count): (i64, i64) = (
            conn.query_row("SELECT play_count FROM track_stats", [], |r| r.get(0))
                .unwrap(),
            conn.query_row("SELECT COUNT(*) FROM play_events", [], |r| r.get(0))
                .unwrap(),
        );
        assert_eq!(play_count, 1);
        assert_eq!(event_count, 1);

        drop(cmd_tx);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
