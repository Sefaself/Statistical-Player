//! Player core thread: manages playlist queue, repeat mode, state transitions, and UI snapshots.
//!
//! Enforces architectural rules:
//! - Core never imports `egui`.
//! - Wakes UI via a `Box<dyn Fn() + Send>`.
//! - Communicates with the audio thread via `AudioCommand`, `AudioEvent`, and atomic `AudioStatus`.
//! - Publishes immutable `PlayerSnapshot` with a monotonic version number.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::audio::{AudioCommand, AudioEvent, AudioThread};
use crate::core::session::Session;
use crate::core::types::{PlaybackState, PlayerCommand, PlayerSnapshot, RepeatMode, TrackItem};

/// Minimum spacing between UI wakes that are caused only by a position update.
///
/// The core still publishes a snapshot every 50 ms while playing, but the UI is
/// redrawn at most four times a second unless the displayed whole second changed.
const POSITION_WAKE_INTERVAL: Duration = Duration::from_millis(250);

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
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
        let initial_snapshot = Arc::new(PlayerSnapshot::default());
        let snapshot_slot = Arc::new(std::sync::Mutex::new(initial_snapshot));
        let slot_for_thread = Arc::clone(&snapshot_slot);
        let audio_status = Arc::clone(audio.status());

        let handle = std::thread::Builder::new()
            .name("player-core".to_string())
            .spawn(move || {
                run_core_loop(audio, wake_ui, cmd_rx, slot_for_thread);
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
    /// When the UI was last woken. Used to rate-limit position-only wakes.
    last_ui_wake: Option<Instant>,
    /// Destination path for atomic `session.toml` persistence.
    session_path: Option<PathBuf>,
    /// Last selected album ID in the coverflow strip.
    coverflow_album_id: Option<i64>,
    /// Last vertical scroll offset of the queue table in logical points.
    queue_scroll_offset: f32,
    /// Whether the restored current track has not been sent to the audio thread yet.
    ///
    /// Deferring `AudioCommand::Load` until the user presses Play prevents the paused
    /// audio callback from draining the beginning of the ring buffer before playback.
    restored_needs_load: bool,
    /// Whether the current session state has unsaved changes since startup/last save.
    session_dirty: bool,
}

impl CoreState {
    fn new(
        audio: AudioThread,
        wake_ui: Box<dyn Fn() + Send>,
        cmd_rx: crossbeam_channel::Receiver<PlayerCommand>,
        snapshot_slot: Arc<std::sync::Mutex<Arc<PlayerSnapshot>>>,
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
            last_ui_wake: None,
            session_path: None,
            coverflow_album_id: None,
            queue_scroll_offset: 0.0,
            restored_needs_load: false,
            session_dirty: false,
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

        let track = &self.queue[index];
        self.format_line = format!("{} • {}", track.artist, track.title);
        self.current_duration = track.duration;

        let _ = self.audio.send(AudioCommand::Load {
            path: track.path.clone(),
            generation,
            start: Duration::ZERO,
            autoplay,
        });
        self.session_dirty = true;
        self.save_session_now();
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
                    self.session_dirty = true;
                    self.save_session_now();
                }
            }
            PlayerCommand::TogglePlayPause => {
                if self.state == PlaybackState::Playing {
                    let _ = self.audio.send(AudioCommand::Pause);
                    self.state = PlaybackState::Paused;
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
                        let _ = self.audio.send(AudioCommand::Seek(Duration::ZERO));
                    } else if let Some(idx) = self.current_index {
                        if idx > 0 {
                            self.consecutive_failures = 0;
                            self.load_track(idx - 1, true, false);
                        } else if self.repeat_mode == RepeatMode::Queue {
                            self.consecutive_failures = 0;
                            self.load_track(self.queue.len() - 1, true, false);
                        } else {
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
                    let _ = self.audio.send(AudioCommand::Seek(Duration::ZERO));
                    let _ = self.audio.send(AudioCommand::Play);
                    self.state = PlaybackState::Playing;
                }
            }
            PlayerCommand::Seek(target) => {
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
                    let _ = self.audio.send(AudioCommand::Stop);
                } else {
                    let idx = current_index.filter(|&i| i < self.queue.len()).unwrap_or(0);
                    self.current_index = Some(idx);
                    self.current_generation = self.current_generation.wrapping_add(1);
                    self.state = PlaybackState::Paused;
                    // Defer AudioCommand::Load until Play so the paused audio callback
                    // does not drain the start of the track while sitting idle.
                    self.restored_needs_load = true;

                    let track = &self.queue[idx];
                    self.format_line = format!("{} • {}", track.artist, track.title);
                    self.current_duration = track.duration;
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
                        }
                        if self.state == PlaybackState::Loading {
                            self.state = PlaybackState::Playing;
                        }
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
                        let _ = self.audio.send(AudioCommand::Stop);
                        self.status_message = Some("Queue finished".to_string());
                    }
                }
            }
        }
    }

    fn publish_snapshot(&mut self) {
        let position = if self.state == PlaybackState::Stopped {
            Duration::ZERO
        } else {
            self.audio.status().position()
        };

        let current_snap = PlayerSnapshot {
            version: self.version,
            state: self.state,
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
            let previous_position = self
                .last_published
                .as_ref()
                .map(|prev| prev.position)
                .unwrap_or(Duration::ZERO);
            let now = Instant::now();
            let wake = should_wake_ui(
                change,
                now,
                self.last_ui_wake,
                previous_position,
                current_snap.position,
            );

            self.version = self.version.wrapping_add(1);
            let snap = Arc::new(PlayerSnapshot {
                version: self.version,
                ..current_snap
            });
            *self.snapshot_slot.lock().unwrap() = Arc::clone(&snap);
            self.last_published = Some((*snap).clone());

            if wake {
                self.last_ui_wake = Some(now);
                (self.wake_ui)();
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

/// Decides whether the UI should be repainted for `change`.
///
/// Position-only changes wake at most once per `POSITION_WAKE_INTERVAL`, and also
/// immediately when the displayed whole second changes. Every other change wakes
/// immediately.
fn should_wake_ui(
    change: SnapshotChange,
    now: Instant,
    last_wake: Option<Instant>,
    previous_position: Duration,
    current_position: Duration,
) -> bool {
    match change {
        SnapshotChange::None => false,
        SnapshotChange::Other => true,
        SnapshotChange::PositionOnly => {
            let Some(last_wake) = last_wake else {
                return true;
            };
            previous_position.as_secs() != current_position.as_secs()
                || now.saturating_duration_since(last_wake) >= POSITION_WAKE_INTERVAL
        }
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
) {
    let mut state = CoreState::new(audio, wake_ui, cmd_rx, snapshot_slot);

    // Initial snapshot publish
    state.publish_snapshot();

    loop {
        let timeout = if state.state == PlaybackState::Playing {
            Duration::from_millis(50)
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
        state.check_track_ended();
        state.publish_snapshot();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot_at(millis: u64) -> PlayerSnapshot {
        PlayerSnapshot {
            position: Duration::from_millis(millis),
            ..PlayerSnapshot::default()
        }
    }

    #[test]
    fn position_only_changes_wake_at_most_twelve_times_in_three_seconds() {
        let start = Instant::now();
        let mut last_wake = Some(start);
        let mut wakes = 0;

        // 60 position updates, one every 50 ms (the core loop while playing).
        for step in 1..=60 {
            let now = start + Duration::from_millis(50 * step);
            let previous = Duration::from_millis(50 * (step - 1));
            let current = Duration::from_millis(50 * step);

            assert_eq!(
                snapshot_change(Some(&snapshot_at(50 * (step - 1))), &snapshot_at(50 * step)),
                SnapshotChange::PositionOnly
            );

            if should_wake_ui(
                SnapshotChange::PositionOnly,
                now,
                last_wake,
                previous,
                current,
            ) {
                wakes += 1;
                last_wake = Some(now);
            }
        }

        assert!(
            wakes <= 12,
            "position-only changes must wake at most 12 times in 3 s, woke {wakes}"
        );
        assert!(
            wakes >= 10,
            "position-only changes should wake about four times a second, woke {wakes}"
        );
    }

    #[test]
    fn new_whole_second_wakes_immediately() {
        let now = Instant::now();
        let last_wake = now - Duration::from_millis(50);

        assert!(should_wake_ui(
            SnapshotChange::PositionOnly,
            now,
            Some(last_wake),
            Duration::from_millis(980),
            Duration::from_millis(1000),
        ));
    }

    #[test]
    fn position_within_the_same_second_waits_for_the_interval() {
        let now = Instant::now();
        let previous = Duration::from_millis(100);
        let current = Duration::from_millis(150);

        // Only 50 ms since the last wake: do not repaint.
        assert!(!should_wake_ui(
            SnapshotChange::PositionOnly,
            now,
            Some(now - Duration::from_millis(50)),
            previous,
            current,
        ));

        // 250 ms since the last wake: repaint.
        assert!(should_wake_ui(
            SnapshotChange::PositionOnly,
            now,
            Some(now - Duration::from_millis(250)),
            previous,
            current,
        ));
    }

    #[test]
    fn state_track_and_other_changes_wake_immediately() {
        let previous = snapshot_at(100);
        let now = Instant::now();
        // Even a wake 1 ms ago must not suppress a non-position change.
        let last_wake = now - Duration::from_millis(1);

        let mut paused = previous.clone();
        paused.state = PlaybackState::Paused;
        assert_eq!(
            snapshot_change(Some(&previous), &paused),
            SnapshotChange::Other
        );
        assert!(should_wake_ui(
            SnapshotChange::Other,
            now,
            Some(last_wake),
            previous.position,
            paused.position,
        ));

        let mut next_track = previous.clone();
        next_track.current_index = Some(2);
        assert_eq!(
            snapshot_change(Some(&previous), &next_track),
            SnapshotChange::Other
        );
        assert!(should_wake_ui(
            SnapshotChange::Other,
            now,
            Some(last_wake),
            previous.position,
            next_track.position,
        ));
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
            Instant::now(),
            None,
            previous.position,
            previous.position,
        ));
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
}
