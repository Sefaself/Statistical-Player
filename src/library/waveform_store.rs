//! Whole-track waveform computation and SQLite cache.
//!
//! `compute_waveform` decodes a file once with the same Symphonia source used
//! for playback, ignoring volume and DSP, and fills the fixed 4096 buckets.
//! The `waveforms` table stores each bucket as two bytes: minimum then maximum
//! (as signed `i8` samples), so a full blob is 8192 bytes.

use crate::audio::source::AudioSource;
use crate::audio::waveform::{BUCKETS, WaveformBuilder};
use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{Connection, OptionalExtension, params};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, UNIX_EPOCH};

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::db::open_db;
    use std::f32::consts::TAU;
    use std::sync::atomic::{AtomicU64, Ordering};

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
}
