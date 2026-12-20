//! Read queries for album snapshots and album track lists.
//!
//! Reads from SQLite without touching audio files on disk.

use crate::core::TrackItem;
use rusqlite::Connection;
use std::path::PathBuf;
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

/// Loads all album rows from `conn`, sorted according to `order`.
pub fn load_album_rows(conn: &Connection, order: AlbumOrder) -> rusqlite::Result<Vec<AlbumRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, title, artist, year, track_count, duration_ms, cover_key
         FROM albums",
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
                t.sample_rate, t.bit_depth, t.channels, t.bitrate_kbps
         FROM tracks t
         LEFT JOIN track_stats ts ON ts.track_id = t.id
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
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    Ok(rows)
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
            }
        );
    }
}
