//! Read queries for album snapshots and album track lists.
//!
//! Reads from SQLite without touching audio files on disk.

use crate::core::{Session, TrackItem};
use crate::library::loader::read_track_tags;
use rusqlite::{Connection, params_from_iter};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

/// Ordering for album snapshots in the library/coverflow view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AlbumOrder {
    /// Alphabetical by title (case- and accent-insensitive).
    #[default]
    Alphabetical,
    /// Stub for Phase 8 manual coverflow order; currently falls back to Alphabetical.
    Manual,
}

/// Lightweight album summary row for the UI snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumRow {
    pub id: i64,
    pub title: String,
    pub artist: Option<String>,
    pub year: Option<u32>,
    pub track_count: u32,
    pub duration_ms: u64,
    pub cover_key: Option<String>,
}

/// Builds a case- and accent-insensitive sort key by stripping combining marks
/// after NFD decomposition, recomposing to NFC, and lowercasing.
fn album_sort_key(title: &str) -> (String, String) {
    let base: String = title
        .nfd()
        .filter(|&c| !is_combining_mark(c))
        .nfc()
        .collect::<String>()
        .to_lowercase();
    let exact_nfc: String = title.nfc().collect::<String>().to_lowercase();
    (base, exact_nfc)
}

/// Loads visible album rows from `conn`, sorted according to `order`.
///
/// Only albums belonging to a configured root and having at least one
/// non-missing track are returned.
pub fn load_album_rows(conn: &Connection, order: AlbumOrder) -> rusqlite::Result<Vec<AlbumRow>> {
    let mut stmt = conn.prepare(
        "SELECT a.id, a.title, a.artist, a.year, a.track_count, a.duration_ms, a.cover_key
         FROM albums a
         JOIN roots r ON r.id = a.root_id
         WHERE r.configured = 1
           AND EXISTS (
               SELECT 1 FROM tracks t WHERE t.album_id = a.id AND t.missing = 0
           )",
    )?;

    let mut rows: Vec<AlbumRow> = stmt
        .query_map([], |row| {
            let track_count: i64 = row.get(4)?;
            let duration_ms: i64 = row.get(5)?;
            Ok(AlbumRow {
                id: row.get(0)?,
                title: row.get(1)?,
                artist: row.get(2)?,
                year: row.get(3)?,
                track_count: track_count.max(0) as u32,
                duration_ms: duration_ms.max(0) as u64,
                cover_key: row.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    match order {
        AlbumOrder::Alphabetical | AlbumOrder::Manual => {
            rows.sort_by_cached_key(|r| (album_sort_key(&r.title), r.id));
        }
    }

    Ok(rows)
}

/// Loads all non-missing tracks for `album_id`, ordered by `album_index`.
pub fn load_album_tracks(conn: &Connection, album_id: i64) -> rusqlite::Result<Vec<TrackItem>> {
    let mut stmt = conn.prepare(
        "SELECT t.id, t.path, t.track_no, t.disc_no, t.title, t.artist, t.album,
                t.year, t.duration_ms, COALESCE(ts.play_count, 0), t.codec,
                t.sample_rate, t.bit_depth, t.channels, t.bitrate_kbps, a.cover_key
         FROM tracks t
         LEFT JOIN track_stats ts ON ts.track_id = t.id
         LEFT JOIN albums a ON a.id = t.album_id
         WHERE t.album_id = ?1 AND t.missing = 0
         ORDER BY t.album_index ASC",
    )?;

    let rows = stmt
        .query_map([album_id], |row| {
            let id: i64 = row.get(0)?;
            let path: String = row.get(1)?;
            let album: Option<String> = row.get(6)?;
            let duration_ms: i64 = row.get(8)?;
            let play_count: i64 = row.get(9)?;
            let channels: i64 = row.get(13)?;

            Ok(TrackItem {
                id: id.max(0) as u64,
                path: PathBuf::from(path),
                track_no: row.get(2)?,
                disc_no: row.get(3)?,
                title: row.get(4)?,
                artist: row.get(5)?,
                album: album.unwrap_or_else(|| "Unknown Album".to_string()),
                year: row.get(7)?,
                duration: Duration::from_millis(duration_ms.max(0) as u64),
                play_count: play_count.max(0) as u32,
                codec: row.get(10)?,
                sample_rate: row.get(11)?,
                bit_depth: row.get(12)?,
                channels: channels.clamp(0, u16::MAX as i64) as u16,
                bitrate_kbps: row.get(14)?,
                cover_key: row.get(15)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    Ok(rows)
}

/// Maximum number of paths per SQLite `IN (...)` batch lookup.
/// Stays comfortably below SQLite's historical 999-parameter limit.
const PATH_LOOKUP_BATCH_SIZE: usize = 500;

/// Loads non-missing tracks for the given `paths` in batched SQLite queries.
///
/// Returns a map keyed by exact file path so callers can preserve any queue order.
pub fn load_tracks_by_paths(
    conn: &Connection,
    paths: &[PathBuf],
) -> rusqlite::Result<HashMap<PathBuf, TrackItem>> {
    let mut found = HashMap::with_capacity(paths.len());
    if paths.is_empty() {
        return Ok(found);
    }

    for chunk in paths.chunks(PATH_LOOKUP_BATCH_SIZE) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT t.id, t.path, t.track_no, t.disc_no, t.title, t.artist, t.album,
                    t.year, t.duration_ms, COALESCE(ts.play_count, 0), t.codec,
                    t.sample_rate, t.bit_depth, t.channels, t.bitrate_kbps, a.cover_key
             FROM tracks t
             LEFT JOIN track_stats ts ON ts.track_id = t.id
             LEFT JOIN albums a ON a.id = t.album_id
             WHERE t.missing = 0 AND t.path IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let params: Vec<String> = chunk
            .iter()
            .filter_map(|p| p.to_str().map(|s| s.to_string()))
            .collect();
        if params.len() != chunk.len() {
            // Non-UTF-8 paths cannot match TEXT column values; skip them in the DB lookup
            // so the caller can fall back to reading tags from disk.
            let utf8_placeholders = std::iter::repeat_n("?", params.len())
                .collect::<Vec<_>>()
                .join(", ");
            if params.is_empty() {
                continue;
            }
            let utf8_sql = format!(
                "SELECT t.id, t.path, t.track_no, t.disc_no, t.title, t.artist, t.album,
                        t.year, t.duration_ms, COALESCE(ts.play_count, 0), t.codec,
                        t.sample_rate, t.bit_depth, t.channels, t.bitrate_kbps, a.cover_key
                 FROM tracks t
                 LEFT JOIN track_stats ts ON ts.track_id = t.id
                 LEFT JOIN albums a ON a.id = t.album_id
                 WHERE t.missing = 0 AND t.path IN ({utf8_placeholders})"
            );
            let mut utf8_stmt = conn.prepare(&utf8_sql)?;
            let rows = utf8_stmt.query_map(params_from_iter(params.iter()), row_to_track_item)?;
            for row in rows {
                let item = row?;
                found.insert(item.path.clone(), item);
            }
            continue;
        }

        let rows = stmt.query_map(params_from_iter(params.iter()), row_to_track_item)?;
        for row in rows {
            let item = row?;
            found.insert(item.path.clone(), item);
        }
    }

    Ok(found)
}

fn row_to_track_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<TrackItem> {
    let id: i64 = row.get(0)?;
    let path: String = row.get(1)?;
    let album: Option<String> = row.get(6)?;
    let duration_ms: i64 = row.get(8)?;
    let play_count: i64 = row.get(9)?;
    let channels: i64 = row.get(13)?;

    Ok(TrackItem {
        id: id.max(0) as u64,
        path: PathBuf::from(path),
        track_no: row.get(2)?,
        disc_no: row.get(3)?,
        title: row.get(4)?,
        artist: row.get(5)?,
        album: album.unwrap_or_else(|| "Unknown Album".to_string()),
        year: row.get(7)?,
        duration: Duration::from_millis(duration_ms.max(0) as u64),
        play_count: play_count.max(0) as u32,
        codec: row.get(10)?,
        sample_rate: row.get(11)?,
        bit_depth: row.get(12)?,
        channels: channels.clamp(0, u16::MAX as i64) as u16,
        bitrate_kbps: row.get(14)?,
        cover_key: row.get(15)?,
    })
}

/// Playback statistics and library dates for one track, shown in the info tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackInfoStats {
    pub play_count: u32,
    pub first_played_ms: Option<i64>,
    pub last_played_ms: Option<i64>,
    pub added_at_ms: i64,
    pub file_size: u64,
    /// File modification time from the library database, used as a fallback.
    pub modified_ms: i64,
    /// Filesystem creation time when the OS provides it; filled by the UI worker.
    pub created_ms: Option<i64>,
}

/// Loads statistics and the `added_at` date for the track at `path`.
///
/// Returns `Ok(None)` when the path is not in the library database (for
/// example a folder opened directly without adding it to the library).
pub fn load_track_info_stats(
    conn: &Connection,
    path: &Path,
) -> rusqlite::Result<Option<TrackInfoStats>> {
    let Some(path_str) = path.to_str() else {
        return Ok(None);
    };
    let mut stmt = conn.prepare(
        "SELECT COALESCE(ts.play_count, 0), ts.first_played, ts.last_played, t.added_at,
                t.file_size, t.mtime_ms
         FROM tracks t
         LEFT JOIN track_stats ts ON ts.track_id = t.id
         WHERE t.path = ?1",
    )?;
    let mut rows = stmt.query([path_str])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let play_count: i64 = row.get(0)?;
    let file_size: i64 = row.get(4)?;
    Ok(Some(TrackInfoStats {
        play_count: play_count.max(0) as u32,
        first_played_ms: row.get(1)?,
        last_played_ms: row.get(2)?,
        added_at_ms: row.get(3)?,
        file_size: file_size.max(0) as u64,
        modified_ms: row.get(5)?,
        created_ms: None,
    }))
}

/// Result of resolving a saved [`Session`] into playable `TrackItem`s.
#[derive(Debug, Clone, PartialEq)]
pub struct RestoredQueue {
    pub tracks: Vec<TrackItem>,
    pub current_index: Option<usize>,
    pub coverflow_album_id: Option<i64>,
    pub queue_scroll_offset: f32,
    pub dropped: usize,
}

/// Resolves `session.queue` into `TrackItem`s in saved play order.
///
/// Paths are looked up in `conn` (when available) using batched queries instead of
/// one query per track. Existing files missing from the DB fall back to reading tags
/// via `lofty` (`read_track_tags`), and missing files are dropped and counted.
pub fn restore_session_tracks(conn: Option<&Connection>, session: &Session) -> RestoredQueue {
    if session.queue.is_empty() {
        return RestoredQueue {
            tracks: Vec::new(),
            current_index: None,
            coverflow_album_id: session.coverflow_album_id,
            queue_scroll_offset: 0.0,
            dropped: 0,
        };
    }

    let db_tracks = conn
        .and_then(|c| load_tracks_by_paths(c, &session.queue).ok())
        .unwrap_or_default();

    let saved_index = session.current_index;
    let mut tracks = Vec::with_capacity(session.queue.len());
    let mut new_current_index = None;
    let mut dropped = 0usize;

    for (i, path) in session.queue.iter().enumerate() {
        if !path.is_file() {
            dropped += 1;
            continue;
        }

        let item = if let Some(cached) = db_tracks.get(path) {
            cached.clone()
        } else if let Ok(scanned) = read_track_tags(path) {
            scanned.track
        } else {
            TrackItem::simple(0, path.clone())
        };

        let next_pos = tracks.len();
        if saved_index == Some(i) {
            new_current_index = Some(next_pos);
        } else if new_current_index.is_none()
            && let Some(s) = saved_index
            && i > s
        {
            new_current_index = Some(next_pos);
        }

        tracks.push(item);
    }

    if !tracks.is_empty() && new_current_index.is_none() && saved_index.is_some() {
        new_current_index = Some(tracks.len() - 1);
    }
    if tracks.is_empty() {
        new_current_index = None;
    }

    RestoredQueue {
        tracks,
        current_index: new_current_index,
        coverflow_album_id: session.coverflow_album_id,
        queue_scroll_offset: session.queue_scroll_offset.max(0.0),
        dropped,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::db::open_db;
    use rusqlite::params;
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
                "statistical_player_query_test_{}_{}_{}",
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

    #[test]
    fn album_rows_ordered_case_and_accent_insensitively() {
        let dir = TestDir::new("album_order");
        let conn = open_db(&dir.path).unwrap();

        conn.execute("INSERT INTO roots (path) VALUES ('/music')", [])
            .unwrap();
        let root_id = conn.last_insert_rowid();

        let titles = [
            "Zebra",
            "éclair",        // NFC 'é' -> sorts under 'e'
            "beta",          // lowercase 'b'
            "E\u{0300}tude", // NFD 'È' -> sorts under 'e'
            "Alpha",
        ];
        for (i, title) in titles.iter().enumerate() {
            conn.execute(
                "INSERT INTO albums (root_id, path, title, artist, year, track_count, duration_ms, cover_key, added_at)
                 VALUES (?1, ?2, ?3, 'Artist', 2020, 1, 1000, NULL, 0)",
                params![root_id, format!("/music/{i}"), title],
            )
            .unwrap();
            let album_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO tracks (
                    album_id, album_index, path, file_size, mtime_ms,
                    title, artist, album_artist, album, track_no, disc_no, year,
                    duration_ms, codec, sample_rate, bit_depth, channels, bitrate_kbps,
                    lrc_path, missing, added_at
                 ) VALUES (
                    ?1, 0, ?2, 100, 1,
                    ?3, 'Artist', 'Artist', ?3, 1, 1, 2020,
                    1000, 'FLAC', 44100, 16, 2, 900,
                    NULL, 0, 0
                 )",
                params![album_id, format!("/music/{i}/01.flac"), title],
            )
            .unwrap();
        }

        let rows = load_album_rows(&conn, AlbumOrder::Alphabetical).unwrap();
        let got: Vec<&str> = rows.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(
            got,
            vec!["Alpha", "beta", "éclair", "E\u{0300}tude", "Zebra"]
        );

        // Manual stub currently falls back to Alphabetical.
        let manual_rows = load_album_rows(&conn, AlbumOrder::Manual).unwrap();
        assert_eq!(manual_rows, rows);
    }

    fn insert_test_album(
        conn: &Connection,
        root_id: i64,
        path: &str,
        title: &str,
        track_missing: i64,
    ) -> i64 {
        conn.execute(
            "INSERT INTO albums (root_id, path, title, artist, year, track_count, duration_ms, added_at)
             VALUES (?1, ?2, ?3, 'Artist', 2024, 1, 1000, 0)",
            params![root_id, path, title],
        )
        .unwrap();
        let album_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO tracks (
                album_id, album_index, path, file_size, mtime_ms,
                title, artist, album_artist, album, track_no, disc_no, year,
                duration_ms, codec, sample_rate, bit_depth, channels, bitrate_kbps,
                lrc_path, missing, added_at
             ) VALUES (
                ?1, 0, ?2, 100, 1,
                ?3, 'Artist', 'Artist', ?3, 1, 1, 2024,
                1000, 'FLAC', 44100, 16, 2, 900,
                NULL, ?4, 0
             )",
            params![album_id, format!("{path}/01.flac"), title, track_missing],
        )
        .unwrap();
        album_id
    }

    #[test]
    fn album_rows_hide_unconfigured_roots_and_all_missing_albums() {
        let dir = TestDir::new("album_visibility");
        let conn = open_db(&dir.path).unwrap();

        conn.execute(
            "INSERT INTO roots (path, configured) VALUES ('/music', 1)",
            [],
        )
        .unwrap();
        let configured_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO roots (path, configured) VALUES ('/removed', 0)",
            [],
        )
        .unwrap();
        let removed_id = conn.last_insert_rowid();

        insert_test_album(&conn, configured_id, "/music/visible", "Visible", 0);
        insert_test_album(&conn, configured_id, "/music/missing", "All Missing", 1);
        insert_test_album(&conn, removed_id, "/removed/hidden", "Removed Root", 0);

        let rows = load_album_rows(&conn, AlbumOrder::Alphabetical).unwrap();
        let titles: Vec<&str> = rows.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, vec!["Visible"]);

        // Offline configured roots still show their non-missing albums.
        conn.execute(
            "UPDATE roots SET online = 0 WHERE id = ?1",
            params![configured_id],
        )
        .unwrap();
        let rows = load_album_rows(&conn, AlbumOrder::Alphabetical).unwrap();
        let titles: Vec<&str> = rows.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, vec!["Visible"]);
    }

    #[test]
    fn restore_session_mixes_db_known_unknown_and_deleted_files() {
        let dir = TestDir::new("restore_mix");
        let conn = open_db(&dir.path).unwrap();

        let known_path = dir.path.join("01_known.wav");
        let unknown_path = dir.path.join("02_unknown.wav");
        let deleted_path = dir.path.join("03_deleted.wav");
        let trailing_known_path = dir.path.join("04_trailing.wav");

        fs::write(&known_path, b"not-a-real-wav").unwrap();
        fs::write(&unknown_path, b"not-a-real-wav").unwrap();
        fs::write(&trailing_known_path, b"not-a-real-wav").unwrap();

        conn.execute(
            "INSERT INTO roots (path) VALUES (?1)",
            [dir.path.to_str().unwrap()],
        )
        .unwrap();
        let root_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO albums (root_id, path, title, artist, year, track_count, duration_ms, added_at)
             VALUES (?1, ?2, 'Test Album', 'Test Artist', 2024, 2, 240000, 0)",
            params![root_id, dir.path.to_str().unwrap()],
        )
        .unwrap();
        let album_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO tracks (
                album_id, album_index, path, file_size, mtime_ms,
                title, artist, album_artist, album, track_no, disc_no, year,
                duration_ms, codec, sample_rate, bit_depth, channels, bitrate_kbps,
                lrc_path, missing, added_at
             ) VALUES (
                ?1, 0, ?2, 100, 1,
                'DB Known Title', 'DB Artist', 'DB Artist', 'Test Album', 1, 1, 2024,
                120000, 'WAV', 44100, 16, 2, 1411,
                NULL, 0, 0
             )",
            params![album_id, known_path.to_str().unwrap()],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO tracks (
                album_id, album_index, path, file_size, mtime_ms,
                title, artist, album_artist, album, track_no, disc_no, year,
                duration_ms, codec, sample_rate, bit_depth, channels, bitrate_kbps,
                lrc_path, missing, added_at
             ) VALUES (
                ?1, 1, ?2, 100, 1,
                'DB Trailing Title', 'DB Artist', 'DB Artist', 'Test Album', 4, 1, 2024,
                120000, 'WAV', 44100, 16, 2, 1411,
                NULL, 0, 0
             )",
            params![album_id, trailing_known_path.to_str().unwrap()],
        )
        .unwrap();

        // Play order intentionally differs from album_index and includes a deleted file before current_index.
        let session = Session {
            queue: vec![
                deleted_path.clone(),
                trailing_known_path.clone(),
                unknown_path.clone(),
                known_path.clone(),
            ],
            current_index: Some(2),
            coverflow_album_id: Some(12),
            queue_scroll_offset: 180.0,
        };

        let restored = restore_session_tracks(Some(&conn), &session);
        assert_eq!(restored.dropped, 1);
        assert_eq!(restored.tracks.len(), 3);
        assert_eq!(restored.tracks[0].title, "DB Trailing Title");
        assert_eq!(restored.tracks[1].path, unknown_path);
        assert_eq!(restored.tracks[2].title, "DB Known Title");
        assert_eq!(restored.current_index, Some(1));
        assert_eq!(restored.coverflow_album_id, Some(12));
        assert_eq!(restored.queue_scroll_offset, 180.0);

        // If the saved current track itself was deleted, select the next surviving track.
        let session_deleted_current = Session {
            queue: vec![known_path.clone(), deleted_path, trailing_known_path],
            current_index: Some(1),
            coverflow_album_id: None,
            queue_scroll_offset: 0.0,
        };
        let restored_deleted = restore_session_tracks(Some(&conn), &session_deleted_current);
        assert_eq!(restored_deleted.dropped, 1);
        assert_eq!(restored_deleted.tracks.len(), 2);
        assert_eq!(restored_deleted.current_index, Some(1));
    }

    #[test]
    fn restore_session_without_db_still_loads_existing_files() {
        let dir = TestDir::new("restore_no_db");
        let track_path = dir.path.join("song.wav");
        fs::write(&track_path, b"not-a-real-wav").unwrap();

        let session = Session {
            queue: vec![track_path.clone()],
            current_index: Some(0),
            coverflow_album_id: Some(5),
            queue_scroll_offset: 72.0,
        };

        let restored = restore_session_tracks(None, &session);
        assert_eq!(restored.dropped, 0);
        assert_eq!(restored.tracks.len(), 1);
        assert_eq!(restored.tracks[0].path, track_path);
        assert_eq!(restored.current_index, Some(0));
        assert_eq!(restored.coverflow_album_id, Some(5));
        assert_eq!(restored.queue_scroll_offset, 72.0);
    }

    #[test]
    fn restore_large_queue_from_db_is_fast() {
        let dir = TestDir::new("restore_perf");
        let conn = open_db(&dir.path).unwrap();

        conn.execute(
            "INSERT INTO roots (path) VALUES (?1)",
            [dir.path.to_str().unwrap()],
        )
        .unwrap();
        let root_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO albums (root_id, path, title, artist, year, track_count, duration_ms, added_at)
             VALUES (?1, ?2, 'Big Album', 'Big Artist', 2024, 2670, 0, 0)",
            params![root_id, dir.path.to_str().unwrap()],
        )
        .unwrap();
        let album_id = conn.last_insert_rowid();

        let mut paths = Vec::with_capacity(2670);
        let tx = conn.unchecked_transaction().unwrap();
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO tracks (
                        album_id, album_index, path, file_size, mtime_ms,
                        title, artist, album_artist, album, track_no, disc_no, year,
                        duration_ms, codec, sample_rate, bit_depth, channels, bitrate_kbps,
                        lrc_path, missing, added_at
                     ) VALUES (
                        ?1, ?2, ?3, 100, 1,
                        ?4, 'Big Artist', 'Big Artist', 'Big Album', ?2, 1, 2024,
                        180000, 'FLAC', 44100, 16, 2, 900,
                        NULL, 0, 0
                     )",
                )
                .unwrap();
            for i in 0..2670usize {
                let p = dir.path.join(format!("track_{i:04}.flac"));
                stmt.execute(params![
                    album_id,
                    i as i64,
                    p.to_str().unwrap(),
                    format!("Track {i:04}")
                ])
                .unwrap();
                paths.push(p);
            }
        }
        tx.commit().unwrap();

        let start = std::time::Instant::now();
        let map = load_tracks_by_paths(&conn, &paths).unwrap();
        let elapsed = start.elapsed();
        assert_eq!(map.len(), 2670);
        assert!(
            elapsed < Duration::from_secs(1),
            "batched DB lookup for 2,670 tracks took {elapsed:?}"
        );
    }

    #[test]
    fn info_stats_include_play_dates_and_added_at() {
        let dir = TestDir::new("info_stats");
        let conn = open_db(&dir.path).unwrap();
        conn.execute("INSERT INTO roots (path) VALUES ('/music')", [])
            .unwrap();
        let root_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO albums (root_id, path, title, track_count, duration_ms, added_at)
             VALUES (?1, '/music/album', 'Album', 1, 1000, 0)",
            params![root_id],
        )
        .unwrap();
        let album_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO tracks (
                album_id, album_index, path, file_size, mtime_ms,
                title, artist, duration_ms, codec, sample_rate, channels, added_at
             ) VALUES (?1, 0, '/music/album/01.flac', 100, 1,
                       'Song', 'Artist', 1000, 'FLAC', 44100, 2, 1700000000000)",
            params![album_id],
        )
        .unwrap();
        let track_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO track_stats (track_id, play_count, first_played, last_played, imported_base)
             VALUES (?1, 3, 1710000000000, 1720000000000, 0)",
            params![track_id],
        )
        .unwrap();

        let stats = load_track_info_stats(&conn, Path::new("/music/album/01.flac"))
            .unwrap()
            .expect("track row should exist");
        assert_eq!(
            stats,
            TrackInfoStats {
                play_count: 3,
                first_played_ms: Some(1710000000000),
                last_played_ms: Some(1720000000000),
                added_at_ms: 1700000000000,
                file_size: 100,
                modified_ms: 1,
                created_ms: None,
            }
        );

        // A library track with no stats row still reports its added date.
        conn.execute(
            "INSERT INTO tracks (
                album_id, album_index, path, file_size, mtime_ms,
                title, artist, duration_ms, codec, sample_rate, channels, added_at
             ) VALUES (?1, 1, '/music/album/02.flac', 100, 1,
                       'Song 2', 'Artist', 1000, 'FLAC', 44100, 2, 1700000001000)",
            params![album_id],
        )
        .unwrap();
        let unplayed = load_track_info_stats(&conn, Path::new("/music/album/02.flac"))
            .unwrap()
            .expect("unplayed track should exist");
        assert_eq!(unplayed.play_count, 0);
        assert_eq!(unplayed.first_played_ms, None);
        assert_eq!(unplayed.last_played_ms, None);
        assert_eq!(unplayed.added_at_ms, 1700000001000);
        assert_eq!(unplayed.file_size, 100);
        assert_eq!(unplayed.modified_ms, 1);
        assert_eq!(unplayed.created_ms, None);

        assert_eq!(
            load_track_info_stats(&conn, Path::new("/music/album/unknown.flac")).unwrap(),
            None
        );
    }

    #[test]
    fn album_tracks_exclude_missing_and_round_trip_fields() {
        let dir = TestDir::new("album_tracks");
        let conn = open_db(&dir.path).unwrap();

        conn.execute("INSERT INTO roots (path) VALUES ('/music')", [])
            .unwrap();
        let root_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO albums (root_id, path, title, artist, year, track_count, duration_ms, added_at)
             VALUES (?1, '/music/album', 'Test Album', 'Test Artist', 2022, 2, 300000, 0)",
            params![root_id],
        )
        .unwrap();
        let album_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO tracks (
                album_id, album_index, path, file_size, mtime_ms,
                title, artist, album_artist, album, track_no, disc_no, year,
                duration_ms, codec, sample_rate, bit_depth, channels, bitrate_kbps,
                lrc_path, missing, added_at
             ) VALUES (
                ?1, 1, '/music/album/02.flac', 2048, 100,
                'Second Track', 'Test Artist', 'Test Artist', 'Test Album', 2, 1, 2022,
                185500, 'FLAC', 44100, 16, 2, 950,
                NULL, 0, 0
             )",
            params![album_id],
        )
        .unwrap();
        let t2_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO tracks (
                album_id, album_index, path, file_size, mtime_ms,
                title, artist, album_artist, album, track_no, disc_no, year,
                duration_ms, codec, sample_rate, bit_depth, channels, bitrate_kbps,
                lrc_path, missing, added_at
             ) VALUES (
                ?1, 0, '/music/album/01.flac', 1024, 100,
                'Missing Track', 'Test Artist', 'Test Artist', 'Test Album', 1, 1, 2022,
                120000, 'FLAC', 44100, 16, 2, 900,
                NULL, 1, 0
             )",
            params![album_id],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO track_stats (track_id, play_count, imported_base) VALUES (?1, 4, 4)",
            params![t2_id],
        )
        .unwrap();

        let tracks = load_album_tracks(&conn, album_id).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(
            tracks[0],
            TrackItem {
                id: t2_id as u64,
                path: PathBuf::from("/music/album/02.flac"),
                track_no: Some(2),
                disc_no: Some(1),
                title: "Second Track".to_string(),
                artist: "Test Artist".to_string(),
                album: "Test Album".to_string(),
                year: Some(2022),
                duration: Duration::from_millis(185_500),
                play_count: 4,
                codec: "FLAC".to_string(),
                sample_rate: 44100,
                bit_depth: Some(16),
                channels: 2,
                bitrate_kbps: Some(950),
                cover_key: None,
            }
        );
    }
}
