//! Playback statistics persistence: writes `play_events` and updates `track_stats`
//! on a dedicated background thread so the player core loop never blocks on SQLite.

use std::path::PathBuf;
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender, unbounded};
use rusqlite::{Connection, OptionalExtension, params};

use crate::library::db::open_db;

/// A counted play ready to be written to SQLite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayEventRequest {
    pub path: PathBuf,
    pub played_at_ms: i64,
    pub listened_ms: i64,
    pub duration_ms: i64,
}

/// Updated `play_count` returned after committing a play event transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdatedPlayCount {
    pub path: PathBuf,
    pub play_count: u32,
}

/// Returns the current UTC timestamp in Unix milliseconds.
pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

/// Records one counted play in a single SQLite transaction.
///
/// Looks up the track by exact `path`. Files outside the library return `Ok(None)`.
/// In the same transaction:
/// 1. Inserts a row into `play_events`.
/// 2. Upserts `track_stats` so `play_count = imported_base + COUNT(play_events)`,
///    `first_played` is set if empty, and `last_played` is set to `played_at_ms`.
pub fn record_play_event(
    conn: &mut Connection,
    req: &PlayEventRequest,
) -> Result<Option<UpdatedPlayCount>> {
    let Some(path_str) = req.path.to_str() else {
        return Ok(None);
    };

    let tx = conn
        .transaction()
        .context("Failed to start play-event transaction")?;

    let track_id: Option<i64> = tx
        .query_row("SELECT id FROM tracks WHERE path = ?1", [path_str], |row| {
            row.get(0)
        })
        .optional()
        .context("Failed to look up track by path")?;

    let Some(track_id) = track_id else {
        return Ok(None);
    };

    tx.execute(
        "INSERT INTO play_events (track_id, played_at, listened_ms, duration_ms)
         VALUES (?1, ?2, ?3, ?4)",
        params![track_id, req.played_at_ms, req.listened_ms, req.duration_ms],
    )
    .context("Failed to insert play_events row")?;

    let play_count: i64 = tx
        .query_row(
            "INSERT INTO track_stats (track_id, play_count, first_played, last_played, imported_base)
             VALUES (?1, 1, ?2, ?2, 0)
             ON CONFLICT(track_id) DO UPDATE SET
               play_count = imported_base + (SELECT COUNT(*) FROM play_events WHERE track_id = ?1),
               first_played = COALESCE(first_played, ?2),
               last_played = ?2
             RETURNING play_count",
            params![track_id, req.played_at_ms],
            |row| row.get(0),
        )
        .context("Failed to upsert track_stats row")?;

    tx.commit()
        .context("Failed to commit play-event transaction")?;

    Ok(Some(UpdatedPlayCount {
        path: req.path.clone(),
        play_count: play_count.max(0) as u32,
    }))
}

/// Non-blocking handle to a background thread that commits play events to SQLite.
pub struct StatsWriter {
    req_tx: Option<Sender<PlayEventRequest>>,
    update_rx: Receiver<UpdatedPlayCount>,
    handle: Option<JoinHandle<()>>,
}

impl StatsWriter {
    /// Spawns a background writer that opens `library.db` inside `db_dir`.
    ///
    /// Sending events never blocks the caller. Dropping the handle flushes all
    /// queued events before the thread exits.
    pub fn spawn(db_dir: PathBuf) -> Self {
        let (req_tx, req_rx) = unbounded::<PlayEventRequest>();
        let (update_tx, update_rx) = unbounded::<UpdatedPlayCount>();

        let handle = std::thread::Builder::new()
            .name("stats-writer".to_string())
            .spawn(move || {
                let mut conn = match open_db(&db_dir) {
                    Ok(c) => c,
                    Err(err) => {
                        tracing::warn!(
                            "Stats writer failed to open DB in {}: {err:#}",
                            db_dir.display()
                        );
                        return;
                    }
                };

                while let Ok(req) = req_rx.recv() {
                    match record_play_event(&mut conn, &req) {
                        Ok(Some(updated)) => {
                            let _ = update_tx.send(updated);
                        }
                        Ok(None) => {}
                        Err(err) => {
                            tracing::warn!(
                                "Failed to record play event for {}: {err:#}",
                                req.path.display()
                            );
                        }
                    }
                }
            })
            .ok();

        Self {
            req_tx: Some(req_tx),
            update_rx,
            handle,
        }
    }

    /// Enqueues a play event without blocking the player core loop.
    pub fn record(&self, req: PlayEventRequest) {
        if let Some(ref tx) = self.req_tx {
            let _ = tx.send(req);
        }
    }

    /// Polls for any completed `track_stats` updates without blocking.
    pub fn try_recv_update(&self) -> Option<UpdatedPlayCount> {
        self.update_rx.try_recv().ok()
    }
}

impl Drop for StatsWriter {
    fn drop(&mut self) {
        // Close the request channel so the worker drains remaining events and exits.
        self.req_tx.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::db::open_db;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "statistical_player_stats_test_{}_{}_{}",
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

    fn insert_track(conn: &Connection, path: &str) -> i64 {
        conn.execute("INSERT INTO roots (path) VALUES ('/music')", [])
            .unwrap();
        let root_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO albums (root_id, path, title, track_count, duration_ms, added_at)
             VALUES (?1, '/music/album', 'Album', 1, 10000, 0)",
            [root_id],
        )
        .unwrap();
        let album_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO tracks (
                album_id, album_index, path, file_size, mtime_ms,
                title, artist, duration_ms, codec, sample_rate, channels, added_at
             ) VALUES (?1, 0, ?2, 100, 1, 'Song', 'Artist', 10000, 'FLAC', 44100, 2, 0)",
            params![album_id, path],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    #[test]
    fn records_events_and_maintains_stats_in_one_transaction() {
        let dir = TestDir::new("basic");
        let mut conn = open_db(&dir.path).unwrap();
        let track_path = PathBuf::from("/music/album/01.flac");
        let track_id = insert_track(&conn, track_path.to_str().unwrap());

        let u1 = record_play_event(
            &mut conn,
            &PlayEventRequest {
                path: track_path.clone(),
                played_at_ms: 1_000,
                listened_ms: 5_000,
                duration_ms: 10_000,
            },
        )
        .unwrap()
        .expect("should match library track");
        assert_eq!(u1.play_count, 1);

        let u2 = record_play_event(
            &mut conn,
            &PlayEventRequest {
                path: track_path,
                played_at_ms: 2_000,
                listened_ms: 5_100,
                duration_ms: 10_000,
            },
        )
        .unwrap()
        .expect("should match library track");
        assert_eq!(u2.play_count, 2);

        let (play_count, first_played, last_played, imported_base): (i64, i64, i64, i64) = conn
            .query_row(
                "SELECT play_count, first_played, last_played, imported_base
                 FROM track_stats WHERE track_id = ?1",
                [track_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(play_count, 2);
        assert_eq!(first_played, 1_000);
        assert_eq!(last_played, 2_000);
        assert_eq!(imported_base, 0);

        let event_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM play_events WHERE track_id = ?1",
                [track_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(event_count, 2);
    }

    #[test]
    fn play_count_adds_imported_base_plus_event_count_and_preserves_first_played() {
        let dir = TestDir::new("imported_base");
        let mut conn = open_db(&dir.path).unwrap();
        let track_path = PathBuf::from("/music/album/02.flac");
        let track_id = insert_track(&conn, track_path.to_str().unwrap());

        conn.execute(
            "INSERT INTO track_stats (track_id, play_count, first_played, last_played, imported_base)
             VALUES (?1, 5, 500, 900, 5)",
            [track_id],
        )
        .unwrap();

        let u = record_play_event(
            &mut conn,
            &PlayEventRequest {
                path: track_path,
                played_at_ms: 3_000,
                listened_ms: 5_000,
                duration_ms: 10_000,
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(u.play_count, 6);

        let (play_count, first_played, last_played, imported_base): (i64, i64, i64, i64) = conn
            .query_row(
                "SELECT play_count, first_played, last_played, imported_base
                 FROM track_stats WHERE track_id = ?1",
                [track_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(play_count, 6);
        assert_eq!(first_played, 500);
        assert_eq!(last_played, 3_000);
        assert_eq!(imported_base, 5);
    }

    #[test]
    fn ignores_files_outside_library() {
        let dir = TestDir::new("outside");
        let mut conn = open_db(&dir.path).unwrap();

        let result = record_play_event(
            &mut conn,
            &PlayEventRequest {
                path: PathBuf::from("/elsewhere/random.mp3"),
                played_at_ms: 1_000,
                listened_ms: 5_000,
                duration_ms: 10_000,
            },
        )
        .unwrap();
        assert!(result.is_none());

        let events: i64 = conn
            .query_row("SELECT COUNT(*) FROM play_events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(events, 0);
    }

    #[test]
    fn background_writer_persists_and_reports_updated_count() {
        let dir = TestDir::new("worker");
        let track_path = PathBuf::from("/music/album/03.flac");
        {
            let conn = open_db(&dir.path).unwrap();
            insert_track(&conn, track_path.to_str().unwrap());
        }

        let writer = StatsWriter::spawn(dir.path.clone());
        writer.record(PlayEventRequest {
            path: track_path.clone(),
            played_at_ms: 1_234,
            listened_ms: 5_000,
            duration_ms: 10_000,
        });

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut got = None;
        while std::time::Instant::now() < deadline {
            if let Some(u) = writer.try_recv_update() {
                got = Some(u);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        assert_eq!(
            got,
            Some(UpdatedPlayCount {
                path: track_path,
                play_count: 1,
            })
        );
    }
}
