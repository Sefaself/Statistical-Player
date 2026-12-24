//! Whole-track waveform computation and SQLite cache.
//!
//! `compute_waveform` decodes a file once with the same Symphonia source used
//! for playback, ignoring volume and DSP, and fills the fixed 4096 buckets.
//! The `waveforms` table stores each bucket as two bytes: minimum then maximum
//! (as signed `i8` samples), so a full blob is 8192 bytes.

use crate::audio::source::AudioSource;
use crate::audio::waveform::{BUCKETS, WaveformBuilder};
use anyhow::{Context, Result, anyhow, bail};
use crossbeam_channel::{Receiver, Sender, unbounded};
use rusqlite::{Connection, OptionalExtension, params};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, UNIX_EPOCH};

/// Snapshot of a track's file path, size and modification time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackFileStamp {
    pub path: PathBuf,
    pub file_size: i64,
    pub mtime_ms: i64,
}

/// Decodes the whole file and returns 4096 min/max buckets.
pub fn compute_waveform(path: &Path) -> Result<Vec<(i8, i8)>> {
    let started = Instant::now();
    let mut source = AudioSource::open(path)?;
    let metadata = source.metadata();
    let duration = metadata
        .duration
        .ok_or_else(|| anyhow!("Cannot determine duration of {}", path.display()))?;
    let total_frames = (duration.as_secs_f64() * metadata.sample_rate as f64).round() as u64;

    let mut builder = WaveformBuilder::new(total_frames);
    let mut buffer = vec![0.0_f32; 8192];
    loop {
        let read = source.read_stereo(&mut buffer)?;
        if read == 0 {
            break;
        }
        builder.feed(&buffer[..read]);
        if read < buffer.len() {
            break;
        }
    }
    let peaks = builder.finish();

    tracing::info!(
        path = %path.display(),
        compute_ms = started.elapsed().as_secs_f64() * 1000.0,
        track_seconds = duration.as_secs_f64(),
        "Computed waveform"
    );
    Ok(peaks)
}

/// Reads the path, size and mtime stored for a track row.
pub fn track_file_stamp(conn: &Connection, track_id: i64) -> Result<Option<TrackFileStamp>> {
    conn.query_row(
        "SELECT path, file_size, mtime_ms FROM tracks WHERE id = ?1",
        [track_id],
        |row| {
            Ok(TrackFileStamp {
                path: PathBuf::from(row.get::<_, String>(0)?),
                file_size: row.get(1)?,
                mtime_ms: row.get(2)?,
            })
        },
    )
    .optional()
    .context("Failed to read track file stamp")
}

/// Reads the track row (id and file stamp) for an exact file path.
fn track_row_by_path(conn: &Connection, path: &Path) -> Result<Option<(i64, TrackFileStamp)>> {
    let path_str = path.to_string_lossy();
    conn.query_row(
        "SELECT id, path, file_size, mtime_ms FROM tracks WHERE path = ?1",
        [path_str.as_ref()],
        |row| {
            Ok((
                row.get(0)?,
                TrackFileStamp {
                    path: PathBuf::from(row.get::<_, String>(1)?),
                    file_size: row.get(2)?,
                    mtime_ms: row.get(3)?,
                },
            ))
        },
    )
    .optional()
    .context("Failed to read track row by path")
}

/// Saves all 4096 buckets in the `waveforms` table.
pub fn save_waveform(conn: &Connection, track_id: i64, peaks: &[(i8, i8)]) -> Result<()> {
    if peaks.len() != BUCKETS {
        bail!("Waveform has {} buckets, expected {BUCKETS}", peaks.len());
    }
    let blob = encode_peaks(peaks);
    conn.execute(
        "INSERT INTO waveforms (track_id, buckets, peaks) VALUES (?1, ?2, ?3)
         ON CONFLICT(track_id) DO UPDATE SET
           buckets = excluded.buckets,
           peaks = excluded.peaks",
        params![track_id, BUCKETS as i64, blob.as_slice()],
    )
    .context("Failed to save waveform")?;
    Ok(())
}

/// Loads cached buckets, or `None` when the track has no cached waveform.
pub fn load_waveform(conn: &Connection, track_id: i64) -> Result<Option<Vec<(i8, i8)>>> {
    let row: Option<(i64, Vec<u8>)> = conn
        .query_row(
            "SELECT buckets, peaks FROM waveforms WHERE track_id = ?1",
            [track_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .context("Failed to load waveform")?;

    match row {
        Some((buckets, blob)) => Ok(Some(decode_peaks(buckets, &blob)?)),
        None => Ok(None),
    }
}

/// Saves the waveform only if the track row and file still match `expected`.
///
/// Returns `false` without writing when the track was rescanned, removed, or
/// the file on disk changed while the waveform was being computed.
pub fn save_waveform_if_unchanged(
    conn: &Connection,
    track_id: i64,
    expected: &TrackFileStamp,
    peaks: &[(i8, i8)],
) -> Result<bool> {
    let Some(current) = track_file_stamp(conn, track_id)? else {
        return Ok(false);
    };
    if &current != expected {
        return Ok(false);
    }
    if !file_matches_stamp(&expected.path, expected)? {
        return Ok(false);
    }
    save_waveform(conn, track_id, peaks)?;
    Ok(true)
}

fn encode_peaks(peaks: &[(i8, i8)]) -> Vec<u8> {
    let mut blob = Vec::with_capacity(peaks.len() * 2);
    for &(lo, hi) in peaks {
        blob.push(lo as u8);
        blob.push(hi as u8);
    }
    blob
}

fn decode_peaks(buckets: i64, blob: &[u8]) -> Result<Vec<(i8, i8)>> {
    if buckets != BUCKETS as i64 {
        bail!("Waveform has {buckets} buckets, expected {BUCKETS}");
    }
    if blob.len() != BUCKETS * 2 {
        bail!(
            "Waveform blob has {} bytes, expected {}",
            blob.len(),
            BUCKETS * 2
        );
    }
    Ok(blob
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| (pair[0] as i8, pair[1] as i8))
        .collect())
}

fn file_matches_stamp(path: &Path, stamp: &TrackFileStamp) -> Result<bool> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to read {}", path.display()));
        }
    };
    if metadata.len() as i64 != stamp.file_size {
        return Ok(false);
    }
    Ok(metadata_mtime_ms(&metadata) == Some(stamp.mtime_ms))
}

fn metadata_mtime_ms(metadata: &fs::Metadata) -> Option<i64> {
    metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|elapsed| elapsed.as_millis() as i64)
}

/// A request to compute (or load from cache) one file's waveform.
///
/// `track_id` is only a caller label; the worker looks up the library row by
/// `path`, because folder-flow queues may not carry database ids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaveformJob {
    pub track_id: i64,
    pub path: PathBuf,
    pub generation: u64,
}

impl WaveformJob {
    pub fn new(track_id: i64, path: impl Into<PathBuf>, generation: u64) -> Self {
        Self {
            track_id,
            path: path.into(),
            generation,
        }
    }
}

/// Result sent back to the UI/core through the worker's event channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaveformEvent {
    Ready {
        track_id: i64,
        path: PathBuf,
        generation: u64,
        peaks: Vec<(i8, i8)>,
        from_cache: bool,
    },
    Failed {
        track_id: i64,
        path: PathBuf,
        generation: u64,
        error: String,
    },
}

#[derive(Debug, Clone)]
pub enum WaveformCommand {
    RequestCurrent(WaveformJob),
    RequestNext(WaveformJob),
    SetGeneration(u64),
    Shutdown,
}

/// Single background waveform worker.
///
/// The thread owns its own SQLite connection and decodes one file at a time
/// (the library lives on a hard disk). It never touches the audio thread.
pub struct WaveformWorker {
    cmd_tx: Sender<WaveformCommand>,
    event_rx: Receiver<WaveformEvent>,
    join: Option<JoinHandle<()>>,
}

type ComputeFn = Box<dyn Fn(&Path) -> Result<Vec<(i8, i8)>> + Send + 'static>;
type WaveformCompute<'a> = &'a dyn Fn(&Path) -> Result<Vec<(i8, i8)>>;

impl WaveformWorker {
    /// Spawns the single worker thread for the database at `db_path`.
    pub fn spawn(db_path: impl Into<PathBuf>, wake_ui: Box<dyn Fn() + Send>) -> Result<Self> {
        Self::spawn_with_compute(db_path.into(), wake_ui, Box::new(compute_waveform))
    }

    fn spawn_with_compute(
        db_path: PathBuf,
        wake_ui: Box<dyn Fn() + Send>,
        compute: ComputeFn,
    ) -> Result<Self> {
        let conn = Connection::open(&db_path).with_context(|| {
            format!(
                "Failed to open waveform worker database {}",
                db_path.display()
            )
        })?;
        conn.busy_timeout(Duration::from_secs(5))
            .context("Failed to set waveform worker busy timeout")?;
        conn.pragma_update(None, "foreign_keys", "ON")
            .context("Failed to enable foreign keys in waveform worker")?;

        let (cmd_tx, cmd_rx) = unbounded();
        let (event_tx, event_rx) = unbounded();
        let join = thread::Builder::new()
            .name("waveform-worker".to_string())
            .spawn(move || worker_loop(conn, cmd_rx, event_tx, wake_ui, compute))
            .context("Failed to spawn waveform worker thread")?;

        Ok(Self {
            cmd_tx,
            event_rx,
            join: Some(join),
        })
    }

    /// Receiver for completed or failed waveform jobs.
    pub fn events(&self) -> &Receiver<WaveformEvent> {
        &self.event_rx
    }

    /// Queues a high-priority job for the current track.
    pub fn request_current(&self, job: WaveformJob) {
        let _ = self.cmd_tx.send(WaveformCommand::RequestCurrent(job));
    }

    /// Queues a low-priority job for the next queued track.
    pub fn request_next(&self, job: WaveformJob) {
        let _ = self.cmd_tx.send(WaveformCommand::RequestNext(job));
    }

    /// Drops pending jobs from older track-change generations.
    pub fn set_generation(&self, generation: u64) {
        let _ = self.cmd_tx.send(WaveformCommand::SetGeneration(generation));
    }

    /// Stops the worker thread and waits for it to exit.
    pub fn shutdown(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        if let Some(join) = self.join.take() {
            let _ = self.cmd_tx.send(WaveformCommand::Shutdown);
            let _ = join.join();
        }
    }
}

impl Drop for WaveformWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Default)]
struct PendingJobs {
    current: Option<WaveformJob>,
    next: Option<WaveformJob>,
    latest_generation: u64,
}

impl PendingJobs {
    fn handle(&mut self, cmd: WaveformCommand) -> bool {
        match cmd {
            WaveformCommand::RequestCurrent(job) => {
                if job.generation < self.latest_generation {
                    return true;
                }
                self.latest_generation = job.generation;
                self.drop_stale();
                if self.next.as_ref().is_some_and(|next| next.path == job.path) {
                    self.next = None;
                }
                self.current = Some(job);
            }
            WaveformCommand::RequestNext(job) => {
                if job.generation < self.latest_generation {
                    return true;
                }
                if job.generation > self.latest_generation {
                    self.latest_generation = job.generation;
                    self.drop_stale();
                }
                if self
                    .current
                    .as_ref()
                    .is_some_and(|current| current.path == job.path)
                {
                    return true;
                }
                self.next = Some(job);
            }
            WaveformCommand::SetGeneration(generation) => {
                if generation > self.latest_generation {
                    self.latest_generation = generation;
                    self.drop_stale();
                }
            }
            WaveformCommand::Shutdown => return false,
        }
        true
    }

    fn drop_stale(&mut self) {
        if self
            .current
            .as_ref()
            .is_some_and(|job| job.generation < self.latest_generation)
        {
            self.current = None;
        }
        if self
            .next
            .as_ref()
            .is_some_and(|job| job.generation < self.latest_generation)
        {
            self.next = None;
        }
    }

    fn take_next(&mut self) -> Option<WaveformJob> {
        self.drop_stale();
        self.current.take().or_else(|| self.next.take())
    }
}

fn worker_loop(
    conn: Connection,
    cmd_rx: Receiver<WaveformCommand>,
    event_tx: Sender<WaveformEvent>,
    wake_ui: Box<dyn Fn() + Send>,
    compute: ComputeFn,
) {
    let mut pending = PendingJobs::default();
    loop {
        while let Ok(cmd) = cmd_rx.try_recv() {
            if !pending.handle(cmd) {
                return;
            }
        }

        let Some(job) = pending.take_next() else {
            match cmd_rx.recv() {
                Ok(cmd) => {
                    if !pending.handle(cmd) {
                        return;
                    }
                    continue;
                }
                Err(_) => return,
            }
        };

        if job.generation < pending.latest_generation {
            continue;
        }

        let event = process_job(&conn, &job, compute.as_ref());

        while let Ok(cmd) = cmd_rx.try_recv() {
            if !pending.handle(cmd) {
                return;
            }
        }
        if job.generation >= pending.latest_generation {
            let _ = event_tx.send(event);
            wake_ui();
        }
    }
}

fn process_job(
    conn: &Connection,
    job: &WaveformJob,
    compute: WaveformCompute<'_>,
) -> WaveformEvent {
    let row = match track_row_by_path(conn, &job.path) {
        Ok(row) => row,
        Err(error) => {
            return failed_event(job, format!("Failed to look up track by path: {error:#}"));
        }
    };

    if let Some((db_track_id, _)) = &row {
        match load_waveform(conn, *db_track_id) {
            Ok(Some(peaks)) => {
                tracing::info!(
                    track_id = *db_track_id,
                    path = %job.path.display(),
                    "Waveform cache hit"
                );
                return WaveformEvent::Ready {
                    track_id: job.track_id,
                    path: job.path.clone(),
                    generation: job.generation,
                    peaks,
                    from_cache: true,
                };
            }
            Ok(None) => {}
            Err(error) => {
                return failed_event(job, format!("Failed to load waveform cache: {error:#}"));
            }
        }
    }

    match compute(&job.path) {
        Ok(peaks) => {
            if let Some((db_track_id, stamp)) = &row {
                match save_waveform_if_unchanged(conn, *db_track_id, stamp, &peaks) {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::debug!(
                            track_id = *db_track_id,
                            "Waveform not cached because the track changed"
                        );
                    }
                    Err(error) => {
                        tracing::warn!(
                            track_id = *db_track_id,
                            error = %format!("{error:#}"),
                            "Failed to cache waveform"
                        );
                    }
                }
            }
            WaveformEvent::Ready {
                track_id: job.track_id,
                path: job.path.clone(),
                generation: job.generation,
                peaks,
                from_cache: false,
            }
        }
        Err(error) => failed_event(job, format!("{error:#}")),
    }
}

fn failed_event(job: &WaveformJob, error: String) -> WaveformEvent {
    WaveformEvent::Failed {
        track_id: job.track_id,
        path: job.path.clone(),
        generation: job.generation,
        error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::db::{db_path, open_db};
    use std::f32::consts::TAU;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "statistical_player_waveform_test_{}_{}_{}",
                label,
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create test temp dir");
            Self { path }
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn write_wav(path: &Path, sample_rate: u32, channels: u16, samples: &[f32]) {
        let data_len = (samples.len() * 2) as u32;
        let mut bytes = Vec::with_capacity(44 + data_len as usize);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(b"fmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&channels.to_le_bytes());
        bytes.extend_from_slice(&sample_rate.to_le_bytes());
        bytes.extend_from_slice(&(sample_rate * channels as u32 * 2).to_le_bytes());
        bytes.extend_from_slice(&(channels * 2).to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_len.to_le_bytes());
        for &sample in samples {
            let pcm = (sample.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16;
            bytes.extend_from_slice(&pcm.to_le_bytes());
        }
        fs::write(path, bytes).expect("write wav fixture");
    }

    fn sine_samples(sample_rate: u32, frames: usize, freq: f32, amplitude: f32) -> Vec<f32> {
        (0..frames)
            .map(|i| {
                let t = i as f32 / sample_rate as f32;
                (TAU * freq * t).sin() * amplitude
            })
            .collect()
    }

    fn insert_track(conn: &Connection, path: &Path) -> i64 {
        let metadata = fs::metadata(path).expect("fixture metadata");
        let file_size = metadata.len() as i64;
        let mtime_ms = metadata_mtime_ms(&metadata).expect("fixture mtime");
        conn.execute("INSERT INTO roots (id, path) VALUES (1, '/music')", [])
            .unwrap();
        conn.execute(
            "INSERT INTO albums (id, root_id, path, title, track_count, duration_ms, added_at)
             VALUES (1, 1, '/music/album', 'Test', 1, 1000, 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tracks (
                id, album_id, album_index, path, file_size, mtime_ms, title, artist,
                duration_ms, codec, sample_rate, channels, added_at
             ) VALUES (1, 1, 0, ?1, ?2, ?3, 'Song', 'Artist', 1000, 'PCM', 44100, 1, 0)",
            params![path.to_str().unwrap(), file_size, mtime_ms],
        )
        .unwrap();
        1
    }

    #[test]
    fn compute_save_load_round_trip() {
        let dir = TestDir::new("roundtrip");
        let wav_path = dir.path.join("song.wav");
        let sample_rate = 8000;
        let frames = 8000;
        write_wav(
            &wav_path,
            sample_rate,
            1,
            &sine_samples(sample_rate, frames, 220.0, 0.5),
        );

        let conn = open_db(&dir.path).expect("open db");
        let track_id = insert_track(&conn, &wav_path);

        let computed = compute_waveform(&wav_path).expect("compute waveform");
        assert_eq!(computed.len(), BUCKETS);
        assert!(computed.iter().any(|&(lo, hi)| lo != 0 || hi != 0));

        let stamp = track_file_stamp(&conn, track_id)
            .expect("read stamp")
            .expect("track row");
        assert!(
            save_waveform_if_unchanged(&conn, track_id, &stamp, &computed).expect("save waveform")
        );

        let loaded = load_waveform(&conn, track_id)
            .expect("load waveform")
            .expect("cached waveform");
        assert_eq!(loaded, computed);
    }

    #[test]
    fn corrupt_file_returns_error() {
        let dir = TestDir::new("corrupt");
        let bogus = dir.path.join("broken.flac");
        fs::write(&bogus, b"this is not a real audio file").unwrap();
        assert!(compute_waveform(&bogus).is_err());

        let truncated = dir.path.join("truncated.wav");
        fs::write(&truncated, b"RIFF\0\0\0\0WAVEfmt ").unwrap();
        assert!(compute_waveform(&truncated).is_err());
    }

    #[test]
    fn save_skips_when_track_row_or_file_changed() {
        let dir = TestDir::new("invalidate");
        let wav_path = dir.path.join("song.wav");
        let sample_rate = 8000;
        write_wav(
            &wav_path,
            sample_rate,
            1,
            &sine_samples(sample_rate, 4000, 220.0, 0.5),
        );

        let conn = open_db(&dir.path).expect("open db");
        let track_id = insert_track(&conn, &wav_path);
        let peaks = compute_waveform(&wav_path).expect("compute waveform");
        let stamp = track_file_stamp(&conn, track_id).unwrap().unwrap();

        conn.execute(
            "UPDATE tracks SET mtime_ms = mtime_ms + 1 WHERE id = ?1",
            [track_id],
        )
        .unwrap();
        assert!(!save_waveform_if_unchanged(&conn, track_id, &stamp, &peaks).unwrap());
        assert!(load_waveform(&conn, track_id).unwrap().is_none());

        conn.execute(
            "UPDATE tracks SET mtime_ms = ?1 WHERE id = ?2",
            params![stamp.mtime_ms, track_id],
        )
        .unwrap();
        let mut bytes = fs::read(&wav_path).unwrap();
        bytes.push(0);
        fs::write(&wav_path, bytes).unwrap();
        assert!(!save_waveform_if_unchanged(&conn, track_id, &stamp, &peaks).unwrap());
        assert!(load_waveform(&conn, track_id).unwrap().is_none());
    }

    #[test]
    fn pending_jobs_prioritize_current_and_drop_stale() {
        let mut pending = PendingJobs::default();
        pending.handle(WaveformCommand::RequestNext(WaveformJob::new(
            2,
            "next.flac",
            1,
        )));
        pending.handle(WaveformCommand::RequestCurrent(WaveformJob::new(
            1,
            "current.flac",
            1,
        )));
        assert_eq!(pending.take_next().unwrap().track_id, 1);
        assert_eq!(pending.take_next().unwrap().track_id, 2);
        assert!(pending.take_next().is_none());

        pending.handle(WaveformCommand::RequestCurrent(WaveformJob::new(
            3,
            "old-current.flac",
            1,
        )));
        pending.handle(WaveformCommand::RequestNext(WaveformJob::new(
            4,
            "old-next.flac",
            1,
        )));
        pending.handle(WaveformCommand::SetGeneration(2));
        assert!(pending.take_next().is_none());

        pending.handle(WaveformCommand::RequestNext(WaveformJob::new(
            5,
            "stale-next.flac",
            1,
        )));
        assert!(pending.take_next().is_none());

        pending.handle(WaveformCommand::RequestCurrent(WaveformJob::new(
            6,
            "new-current.flac",
            2,
        )));
        assert_eq!(pending.take_next().unwrap().track_id, 6);
    }

    #[test]
    fn worker_request_receive_and_cache_hit() {
        let dir = TestDir::new("worker");
        let wav_path = dir.path.join("song.wav");
        let sample_rate = 8000;
        write_wav(
            &wav_path,
            sample_rate,
            1,
            &sine_samples(sample_rate, 8000, 220.0, 0.5),
        );

        let conn = open_db(&dir.path).expect("open db");
        let track_id = insert_track(&conn, &wav_path);

        let computes = Arc::new(AtomicUsize::new(0));
        let wakes = Arc::new(AtomicUsize::new(0));
        let computes_for_thread = Arc::clone(&computes);
        let compute: ComputeFn = Box::new(move |path: &Path| {
            computes_for_thread.fetch_add(1, Ordering::SeqCst);
            compute_waveform(path)
        });
        let wakes_for_thread = Arc::clone(&wakes);
        let wake_ui: Box<dyn Fn() + Send> = Box::new(move || {
            wakes_for_thread.fetch_add(1, Ordering::SeqCst);
        });

        let worker = WaveformWorker::spawn_with_compute(db_path(&dir.path), wake_ui, compute)
            .expect("spawn worker");

        worker.request_current(WaveformJob::new(track_id, wav_path.clone(), 1));
        let first = worker
            .events()
            .recv_timeout(Duration::from_secs(5))
            .expect("first event");
        let first_peaks = match first {
            WaveformEvent::Ready {
                track_id: id,
                path,
                generation,
                peaks,
                from_cache,
            } => {
                assert_eq!(id, track_id);
                assert_eq!(path, wav_path);
                assert_eq!(generation, 1);
                assert!(!from_cache);
                assert_eq!(peaks.len(), BUCKETS);
                assert!(peaks.iter().any(|&(lo, hi)| lo != 0 || hi != 0));
                peaks
            }
            other => panic!("unexpected event: {other:?}"),
        };
        assert_eq!(computes.load(Ordering::SeqCst), 1);

        worker.request_current(WaveformJob::new(track_id, wav_path.clone(), 2));
        let second = worker
            .events()
            .recv_timeout(Duration::from_secs(5))
            .expect("second event");
        match second {
            WaveformEvent::Ready {
                track_id: id,
                path,
                generation,
                peaks,
                from_cache,
            } => {
                assert_eq!(id, track_id);
                assert_eq!(path, wav_path);
                assert_eq!(generation, 2);
                assert_eq!(peaks, first_peaks);
                assert!(from_cache);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(computes.load(Ordering::SeqCst), 1);
        assert_eq!(wakes.load(Ordering::SeqCst), 2);

        worker.shutdown();
    }

    #[test]
    fn worker_request_uses_path_when_track_id_is_wrong() {
        let dir = TestDir::new("wrong_id");
        let wav_path = dir.path.join("song.wav");
        let sample_rate = 8000;
        write_wav(
            &wav_path,
            sample_rate,
            1,
            &sine_samples(sample_rate, 8000, 220.0, 0.5),
        );

        let conn = open_db(&dir.path).expect("open db");
        let db_track_id = insert_track(&conn, &wav_path);

        let computes = Arc::new(AtomicUsize::new(0));
        let computes_for_thread = Arc::clone(&computes);
        let compute: ComputeFn = Box::new(move |path: &Path| {
            computes_for_thread.fetch_add(1, Ordering::SeqCst);
            compute_waveform(path)
        });
        let wake_ui: Box<dyn Fn() + Send> = Box::new(|| {});
        let worker = WaveformWorker::spawn_with_compute(db_path(&dir.path), wake_ui, compute)
            .expect("spawn worker");

        let wrong_id = db_track_id + 1234;
        worker.request_current(WaveformJob::new(wrong_id, wav_path.clone(), 1));
        let first = worker
            .events()
            .recv_timeout(Duration::from_secs(5))
            .expect("wrong-id request should succeed");
        match first {
            WaveformEvent::Ready {
                track_id,
                path,
                generation,
                peaks,
                from_cache,
            } => {
                assert_eq!(track_id, wrong_id);
                assert_eq!(path, wav_path);
                assert_eq!(generation, 1);
                assert!(!from_cache);
                assert_eq!(peaks.len(), BUCKETS);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(computes.load(Ordering::SeqCst), 1);
        // Cached under the row found by path, never under the wrong supplied id.
        assert!(load_waveform(&conn, db_track_id).unwrap().is_some());
        assert!(load_waveform(&conn, wrong_id).unwrap().is_none());

        worker.request_current(WaveformJob::new(wrong_id, wav_path, 2));
        let second = worker
            .events()
            .recv_timeout(Duration::from_secs(5))
            .expect("second event");
        match second {
            WaveformEvent::Ready {
                generation,
                from_cache,
                ..
            } => {
                assert_eq!(generation, 2);
                assert!(from_cache);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(computes.load(Ordering::SeqCst), 1);
        worker.shutdown();
    }

    #[test]
    fn worker_computes_without_caching_when_path_not_in_db() {
        let dir = TestDir::new("not_in_db");
        let wav_path = dir.path.join("song.wav");
        let sample_rate = 8000;
        write_wav(
            &wav_path,
            sample_rate,
            1,
            &sine_samples(sample_rate, 8000, 220.0, 0.5),
        );

        let conn = open_db(&dir.path).expect("open db");
        let computes = Arc::new(AtomicUsize::new(0));
        let computes_for_thread = Arc::clone(&computes);
        let compute: ComputeFn = Box::new(move |path: &Path| {
            computes_for_thread.fetch_add(1, Ordering::SeqCst);
            compute_waveform(path)
        });
        let wake_ui: Box<dyn Fn() + Send> = Box::new(|| {});
        let worker = WaveformWorker::spawn_with_compute(db_path(&dir.path), wake_ui, compute)
            .expect("spawn worker");

        worker.request_current(WaveformJob::new(42, wav_path.clone(), 1));
        let event = worker
            .events()
            .recv_timeout(Duration::from_secs(5))
            .expect("event for uncached file");
        match event {
            WaveformEvent::Ready {
                track_id,
                path,
                from_cache,
                peaks,
                ..
            } => {
                assert_eq!(track_id, 42);
                assert_eq!(path, wav_path);
                assert!(!from_cache);
                assert_eq!(peaks.len(), BUCKETS);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(computes.load(Ordering::SeqCst), 1);
        let waveform_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM waveforms", [], |row| row.get(0))
            .unwrap();
        assert_eq!(waveform_count, 0);
        worker.shutdown();
    }
}
