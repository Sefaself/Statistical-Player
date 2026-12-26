//! Library persistence and incremental diffing against SQLite.
//!
//! Synchronizes walked album directories into `roots`, `albums`, and `tracks`
//! without deleting rows or touching `track_stats` / `play_events`.

use crate::library::album_rules::{
    AlbumTrackMeta, TrackOrderInput, derive_album_metadata, sort_track_indices,
};
use crate::library::art::generate_album_thumbnails;
use crate::library::db::open_db;
use crate::library::loader::{ScannedTrackTags, read_track_tags};
use crate::library::query::{AlbumOrder, AlbumRow, load_album_rows};
use crate::library::scanner::{WalkedAudioFile, walk_roots};
use anyhow::{Context, Result};
use rusqlite::{Connection, params};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use unicode_normalization::UnicodeNormalization;

/// Maximum number of tag-reading worker threads (kept low for hard-disk libraries).
const MAX_TAG_THREADS: usize = 2;

/// Number of track writes grouped into each SQLite transaction.
const TX_BATCH_SIZE: usize = 200;

/// Minimum interval between progress callbacks (at most 10 Hz).
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

/// Progress snapshot emitted during [`sync_library`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanProgress {
    pub files_total: usize,
    pub files_scanned: usize,
    pub skipped_files: usize,
}

/// Summary returned after [`sync_library`] completes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncSummary {
    pub albums_synced: usize,
    pub tracks_added_or_updated: usize,
    pub tracks_unchanged: usize,
    pub tracks_marked_missing: usize,
    pub skipped_files: usize,
}

struct ExistingTrack {
    id: i64,
    root_id: i64,
    path: String,
    file_size: i64,
    mtime_ms: i64,
    missing: i64,
    title: String,
    artist: String,
    album_artist: Option<String>,
    album: Option<String>,
    track_no: Option<u32>,
    disc_no: Option<u32>,
    year: Option<u32>,
    duration_ms: i64,
    codec: String,
    sample_rate: u32,
    bit_depth: Option<u32>,
    channels: u16,
    bitrate_kbps: Option<u32>,
    lrc_path: Option<String>,
}

struct PreparedTrack<'a> {
    path: &'a Path,
    path_str: String,
    file_size: i64,
    mtime_ms: i64,
    title: String,
    artist: String,
    album_artist: Option<String>,
    album: Option<String>,
    track_no: Option<u32>,
    disc_no: Option<u32>,
    year: Option<u32>,
    duration_ms: i64,
    codec: String,
    sample_rate: u32,
    bit_depth: Option<u32>,
    channels: u16,
    bitrate_kbps: Option<u32>,
    lrc_path: Option<String>,
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn normalized_stem(path: &Path) -> Option<String> {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.nfc().collect::<String>().to_lowercase())
}

fn upsert_roots(conn: &mut Connection, roots: &[PathBuf]) -> Result<Vec<(i64, PathBuf, bool)>> {
    let tx = conn.transaction().context("Failed to start roots tx")?;
    // Roots that are no longer configured stay in the DB so their albums, tracks
    // and stats survive; they are only hidden by the read queries.
    tx.execute("UPDATE roots SET configured = 0", [])?;
    let mut result = Vec::with_capacity(roots.len());
    for root in roots {
        let online = root.exists();
        let online_int: i64 = i64::from(online);
        let path_str = path_to_string(root);
        let id: i64 = tx.query_row(
            "INSERT INTO roots (path, online, configured) VALUES (?1, ?2, 1)
             ON CONFLICT(path) DO UPDATE SET online = excluded.online, configured = 1
             RETURNING id",
            params![path_str, online_int],
            |row| row.get(0),
        )?;
        result.push((id, root.clone(), online));
    }
    tx.commit().context("Failed to commit roots tx")?;
    Ok(result)
}

fn load_existing_tracks(conn: &Connection) -> Result<HashMap<String, ExistingTrack>> {
    let mut stmt = conn.prepare(
        "SELECT t.id, a.root_id, t.path, t.file_size, t.mtime_ms, t.missing,
                t.title, t.artist, t.album_artist, t.album, t.track_no, t.disc_no,
                t.year, t.duration_ms, t.codec, t.sample_rate, t.bit_depth,
                t.channels, t.bitrate_kbps, t.lrc_path
         FROM tracks t
         JOIN albums a ON a.id = t.album_id",
    )?;

    let rows = stmt.query_map([], |row| {
        Ok(ExistingTrack {
            id: row.get(0)?,
            root_id: row.get(1)?,
            path: row.get(2)?,
            file_size: row.get(3)?,
            mtime_ms: row.get(4)?,
            missing: row.get(5)?,
            title: row.get(6)?,
            artist: row.get(7)?,
            album_artist: row.get(8)?,
            album: row.get(9)?,
            track_no: row.get(10)?,
            disc_no: row.get(11)?,
            year: row.get(12)?,
            duration_ms: row.get(13)?,
            codec: row.get(14)?,
            sample_rate: row.get(15)?,
            bit_depth: row.get(16)?,
            channels: row.get(17)?,
            bitrate_kbps: row.get(18)?,
            lrc_path: row.get(19)?,
        })
    })?;

    let mut map = HashMap::new();
    for row in rows {
        let track = row?;
        map.insert(track.path.clone(), track);
    }
    Ok(map)
}

fn read_tags_parallel(
    files: &[&WalkedAudioFile],
    initial_skipped: usize,
    progress: &impl Fn(ScanProgress),
) -> (HashMap<String, ScannedTrackTags>, usize) {
    let total = files.len();
    if total == 0 {
        progress(ScanProgress {
            files_total: 0,
            files_scanned: 0,
            skipped_files: initial_skipped,
        });
        return (HashMap::new(), 0);
    }

    let worker_count = MAX_TAG_THREADS.min(total);
    let next_idx = AtomicUsize::new(0);
    let (tx, rx) = crossbeam_channel::unbounded::<(usize, Option<ScannedTrackTags>)>();

    let mut results: HashMap<String, ScannedTrackTags> = HashMap::with_capacity(total);
    let mut skipped = 0usize;

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            let tx = tx.clone();
            let next_idx = &next_idx;
            scope.spawn(move || {
                loop {
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    if idx >= total {
                        break;
                    }
                    let tags = read_track_tags(&files[idx].path).ok();
                    if tx.send((idx, tags)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);

        let mut scanned = 0usize;
        let mut last_emit = Instant::now() - PROGRESS_INTERVAL;
        for (idx, maybe_tags) in rx {
            scanned += 1;
            match maybe_tags {
                Some(tags) => {
                    results.insert(path_to_string(&files[idx].path), tags);
                }
                None => {
                    skipped += 1;
                }
            }

            if last_emit.elapsed() >= PROGRESS_INTERVAL {
                last_emit = Instant::now();
                progress(ScanProgress {
                    files_total: total,
                    files_scanned: scanned,
                    skipped_files: initial_skipped + skipped,
                });
            }
        }

        progress(ScanProgress {
            files_total: total,
            files_scanned: scanned,
            skipped_files: initial_skipped + skipped,
        });
    });

    (results, skipped)
}

/// Walks `roots`, diffs against `tracks`, reads tags for new/changed files,
/// updates `albums` and `tracks` in ~200-track transactions, and marks vanished
/// files as `missing = 1` without deleting rows or touching `track_stats`.
pub fn sync_library(
    conn: &mut Connection,
    roots: &[PathBuf],
    progress: impl Fn(ScanProgress),
) -> Result<SyncSummary> {
    let root_rows = upsert_roots(conn, roots)?;
    let online_roots: Vec<(i64, PathBuf)> = root_rows
        .iter()
        .filter(|(_, _, online)| *online)
        .map(|(id, p, _)| (*id, p.clone()))
        .collect();
    let online_root_paths: Vec<PathBuf> = online_roots.iter().map(|(_, p)| p.clone()).collect();
    let online_root_ids: HashSet<i64> = online_roots.iter().map(|(id, _)| *id).collect();

    let walk = walk_roots(&online_root_paths);
    let existing_tracks = load_existing_tracks(conn)?;

    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut to_read: Vec<&WalkedAudioFile> = Vec::new();
    let mut tracks_unchanged = 0usize;

    for album in &walk.albums {
        for file in &album.audio_files {
            let key = path_to_string(&file.path);
            seen_paths.insert(key.clone());
            match existing_tracks.get(&key) {
                Some(existing)
                    if existing.file_size == file.size as i64
                        && existing.mtime_ms == file.mtime_ms =>
                {
                    tracks_unchanged += 1;
                }
                _ => to_read.push(file),
            }
        }
    }

    let (read_tags, tag_skipped) = read_tags_parallel(&to_read, walk.skipped_entries, &progress);
    let total_skipped = walk.skipped_entries + tag_skipped;
    let now_ms = now_unix_ms();

    let mut summary = SyncSummary {
        tracks_unchanged,
        skipped_files: total_skipped,
        ..Default::default()
    };

    let mut tx = conn.transaction().context("Failed to start sync tx")?;
    let mut tracks_in_tx = 0usize;

    for album in &walk.albums {
        let root_id = online_roots[album.root_index].0;
        let lrc_map: HashMap<String, String> = album
            .lrc_files
            .iter()
            .filter_map(|p| normalized_stem(p).map(|stem| (stem, path_to_string(p))))
            .collect();

        let mut prepared: Vec<PreparedTrack<'_>> = Vec::with_capacity(album.audio_files.len());
        for file in &album.audio_files {
            let key = path_to_string(&file.path);
            let lrc_path = normalized_stem(&file.path).and_then(|s| lrc_map.get(&s).cloned());

            if let Some(scanned) = read_tags.get(&key) {
                summary.tracks_added_or_updated += 1;
                let t = &scanned.track;
                prepared.push(PreparedTrack {
                    path: &file.path,
                    path_str: key,
                    file_size: file.size as i64,
                    mtime_ms: file.mtime_ms,
                    title: t.title.clone(),
                    artist: t.artist.clone(),
                    album_artist: scanned.album_artist.clone(),
                    album: scanned.raw_album.clone(),
                    track_no: t.track_no,
                    disc_no: t.disc_no,
                    year: t.year,
                    duration_ms: t.duration.as_millis().min(i64::MAX as u128) as i64,
                    codec: t.codec.clone(),
                    sample_rate: t.sample_rate,
                    bit_depth: t.bit_depth,
                    channels: t.channels,
                    bitrate_kbps: t.bitrate_kbps,
                    lrc_path,
                });
            } else if let Some(existing) = existing_tracks.get(&key)
                && existing.file_size == file.size as i64
                && existing.mtime_ms == file.mtime_ms
            {
                prepared.push(PreparedTrack {
                    path: &file.path,
                    path_str: key,
                    file_size: existing.file_size,
                    mtime_ms: existing.mtime_ms,
                    title: existing.title.clone(),
                    artist: existing.artist.clone(),
                    album_artist: existing.album_artist.clone(),
                    album: existing.album.clone(),
                    track_no: existing.track_no,
                    disc_no: existing.disc_no,
                    year: existing.year,
                    duration_ms: existing.duration_ms,
                    codec: existing.codec.clone(),
                    sample_rate: existing.sample_rate,
                    bit_depth: existing.bit_depth,
                    channels: existing.channels,
                    bitrate_kbps: existing.bitrate_kbps,
                    lrc_path: lrc_path.or_else(|| existing.lrc_path.clone()),
                });
            }
        }

        if prepared.is_empty() {
            continue;
        }

        let folder_name = album
            .dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Unknown Album");

        let metas: Vec<AlbumTrackMeta<'_>> = prepared
            .iter()
            .map(|t| AlbumTrackMeta {
                album: t.album.as_deref(),
                album_artist: t.album_artist.as_deref(),
                artist: Some(t.artist.as_str()),
                year: t.year,
            })
            .collect();
        let album_meta = derive_album_metadata(&metas, folder_name);

        let order_inputs: Vec<TrackOrderInput<'_>> = prepared
            .iter()
            .map(|t| TrackOrderInput {
                path: t.path,
                disc_no: t.disc_no,
                track_no: t.track_no,
            })
            .collect();
        let sorted_indices = sort_track_indices(&order_inputs);

        let track_count = prepared.len() as i64;
        let total_duration_ms: i64 = prepared.iter().map(|t| t.duration_ms).sum();
        let album_path = path_to_string(&album.dir);

        let album_id: i64 = tx.query_row(
            "INSERT INTO albums (root_id, path, title, artist, year, track_count, duration_ms, added_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(path) DO UPDATE SET
               root_id = excluded.root_id,
               title = excluded.title,
               artist = excluded.artist,
               year = excluded.year,
               track_count = excluded.track_count,
               duration_ms = excluded.duration_ms
             RETURNING id",
            params![
                root_id,
                album_path,
                album_meta.title,
                album_meta.artist,
                album_meta.year,
                track_count,
                total_duration_ms,
                now_ms
            ],
            |row| row.get(0),
        )?;

        for (album_index, &idx) in sorted_indices.iter().enumerate() {
            let t = &prepared[idx];
            tx.execute(
                "INSERT INTO tracks (
                    album_id, album_index, path, file_size, mtime_ms,
                    title, artist, album_artist, album, track_no, disc_no, year,
                    duration_ms, codec, sample_rate, bit_depth, channels, bitrate_kbps,
                    lrc_path, missing, added_at
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5,
                    ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                    ?13, ?14, ?15, ?16, ?17, ?18,
                    ?19, 0, ?20
                 )
                 ON CONFLICT(path) DO UPDATE SET
                    album_id = excluded.album_id,
                    album_index = excluded.album_index,
                    file_size = excluded.file_size,
                    mtime_ms = excluded.mtime_ms,
                    title = excluded.title,
                    artist = excluded.artist,
                    album_artist = excluded.album_artist,
                    album = excluded.album,
                    track_no = excluded.track_no,
                    disc_no = excluded.disc_no,
                    year = excluded.year,
                    duration_ms = excluded.duration_ms,
                    codec = excluded.codec,
                    sample_rate = excluded.sample_rate,
                    bit_depth = excluded.bit_depth,
                    channels = excluded.channels,
                    bitrate_kbps = excluded.bitrate_kbps,
                    lrc_path = excluded.lrc_path,
                    missing = 0",
                params![
                    album_id,
                    album_index as i64,
                    t.path_str,
                    t.file_size,
                    t.mtime_ms,
                    t.title,
                    t.artist,
                    t.album_artist,
                    t.album,
                    t.track_no,
                    t.disc_no,
                    t.year,
                    t.duration_ms,
                    t.codec,
                    t.sample_rate,
                    t.bit_depth,
                    t.channels,
                    t.bitrate_kbps,
                    t.lrc_path,
                    now_ms
                ],
            )?;
        }

        summary.albums_synced += 1;
        tracks_in_tx += prepared.len();
        if tracks_in_tx >= TX_BATCH_SIZE {
            tx.commit().context("Failed to commit sync batch tx")?;
            tx = conn.transaction().context("Failed to start next sync tx")?;
            tracks_in_tx = 0;
        }
    }

    for existing in existing_tracks.values() {
        if online_root_ids.contains(&existing.root_id)
            && !seen_paths.contains(&existing.path)
            && existing.missing == 0
        {
            tx.execute(
                "UPDATE tracks SET missing = 1 WHERE id = ?1",
                params![existing.id],
            )?;
            summary.tracks_marked_missing += 1;
        }
    }

    tx.commit().context("Failed to commit final sync tx")?;
    Ok(summary)
}

/// Opens `library.db` in `db_dir`, syncs `roots`, generates missing thumbnails
/// into `cache_dir`, and returns the sorted [`AlbumRow`] snapshot.
pub fn sync_and_load_albums(
    db_dir: &Path,
    cache_dir: &Path,
    roots: &[PathBuf],
    progress: impl Fn(ScanProgress),
) -> Result<Vec<AlbumRow>> {
    let mut conn = open_db(db_dir)?;
    sync_library(&mut conn, roots, progress)?;

    let mut stmt = conn.prepare("SELECT id FROM albums WHERE cover_key IS NULL")?;
    let missing_cover_ids: Vec<i64> = stmt
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);

    if !missing_cover_ids.is_empty() {
        generate_album_thumbnails(&mut conn, &missing_cover_ids, cache_dir)?;
    }

    load_album_rows(&conn, AlbumOrder::Alphabetical).context("Failed to load album rows")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::db::open_db;
    use lofty::config::WriteOptions;
    use lofty::prelude::{Accessor, AudioFile, TaggedFileExt};
    use lofty::probe::Probe;
    use lofty::tag::{Tag, TagType};
    use std::fs;
    use std::sync::atomic::AtomicU64;

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "statistical_player_store_test_{}_{}_{}",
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

    fn copy_flac(dest: &Path) {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::copy("tests/fixtures/flac_16bit.flac", dest).expect("copy flac fixture");
    }

    fn write_flac_tags(path: &Path, album: &str, disc: u32, track: u32) {
        let mut tagged = Probe::open(path).unwrap().read().unwrap();
        if tagged.primary_tag().is_none() {
            tagged.insert_tag(Tag::new(TagType::VorbisComments));
        }
        let tag = tagged.primary_tag_mut().unwrap();
        tag.set_album(album.to_string());
        tag.set_disk(disc);
        tag.set_track(track);
        tagged.save_to_path(path, WriteOptions::default()).unwrap();
    }

    #[test]
    fn first_scan_rescan_missing_add_corrupt_and_stats_survival() {
        let db_dir = TestDir::new("db");
        let music_dir = TestDir::new("music");
        let mut conn = open_db(&db_dir.path).unwrap();

        let album_dir = music_dir.path.join("My Album");
        let t1 = album_dir.join("01.flac");
        let t2 = album_dir.join("02.wav");
        let corrupt = album_dir.join("corrupt.mp3");

        copy_flac(&t1);
        fs::copy("tests/fixtures/wav_16bit.wav", &t2).unwrap();
        fs::copy("tests/fixtures/truncated.mp3", &corrupt).unwrap();

        // 1. First scan creates album and valid tracks, skips corrupt.
        let s1 = sync_library(&mut conn, std::slice::from_ref(&music_dir.path), |_| {}).unwrap();
        assert_eq!(s1.albums_synced, 1);
        assert_eq!(s1.tracks_added_or_updated, 2);
        assert_eq!(s1.skipped_files, 1);

        let t1_id: i64 = conn
            .query_row(
                "SELECT id FROM tracks WHERE path = ?1",
                [path_to_string(&t1)],
                |r| r.get(0),
            )
            .unwrap();
        let t2_id: i64 = conn
            .query_row(
                "SELECT id FROM tracks WHERE path = ?1",
                [path_to_string(&t2)],
                |r| r.get(0),
            )
            .unwrap();

        // Insert track_stats and play_events rows to verify both survive rescans and missing marks.
        conn.execute(
            "INSERT INTO track_stats (track_id, play_count, imported_base) VALUES (?1, 7, 5)",
            [t1_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO play_events (track_id, played_at, listened_ms, duration_ms) VALUES (?1, 1700000000000, 120000, 200000)",
            [t1_id],
        )
        .unwrap();

        // 2. Second scan changes nothing and keeps track ids.
        let s2 = sync_library(&mut conn, std::slice::from_ref(&music_dir.path), |_| {}).unwrap();
        assert_eq!(s2.tracks_added_or_updated, 0);
        assert_eq!(s2.tracks_unchanged, 2);

        let t1_id_after: i64 = conn
            .query_row(
                "SELECT id FROM tracks WHERE path = ?1",
                [path_to_string(&t1)],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(t1_id_after, t1_id);

        // 3. Deleting a file marks it missing=1 without deleting rows or stats.
        fs::remove_file(&t1).unwrap();
        let s3 = sync_library(&mut conn, std::slice::from_ref(&music_dir.path), |_| {}).unwrap();
        assert_eq!(s3.tracks_marked_missing, 1);

        let missing_flag: i64 = conn
            .query_row("SELECT missing FROM tracks WHERE id = ?1", [t1_id], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(missing_flag, 1);

        let play_count: i64 = conn
            .query_row(
                "SELECT play_count FROM track_stats WHERE track_id = ?1",
                [t1_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(play_count, 7);

        let event_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM play_events WHERE track_id = ?1",
                [t1_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(event_count, 1);

        // 4. Adding a file adds one row and preserves existing track id.
        let t3 = album_dir.join("03.ogg");
        fs::copy("tests/fixtures/vorbis_44100.ogg", &t3).unwrap();
        let s4 = sync_library(&mut conn, std::slice::from_ref(&music_dir.path), |_| {}).unwrap();
        assert_eq!(s4.tracks_added_or_updated, 1);
        assert_eq!(s4.tracks_unchanged, 1);

        let t2_id_after: i64 = conn
            .query_row(
                "SELECT id FROM tracks WHERE path = ?1",
                [path_to_string(&t2)],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(t2_id_after, t2_id);

        let total_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM tracks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(total_rows, 3);
    }

    #[test]
    fn single_folder_multi_disc_produces_one_album_ordered_by_disc_then_track() {
        let db_dir = TestDir::new("multidisc_db");
        let music_dir = TestDir::new("multidisc_music");
        let mut conn = open_db(&db_dir.path).unwrap();

        let album_dir = music_dir.path.join("Double Album");
        let specs = [
            ("d2_t2.flac", 2, 2),
            ("d1_t3.flac", 1, 3),
            ("d2_t1.flac", 2, 1),
            ("d1_t1.flac", 1, 1),
            ("d1_t2.flac", 1, 2),
        ];

        for (name, disc, track) in specs {
            let p = album_dir.join(name);
            copy_flac(&p);
            write_flac_tags(&p, "Double Album", disc, track);
        }

        let summary =
            sync_library(&mut conn, std::slice::from_ref(&music_dir.path), |_| {}).unwrap();
        assert_eq!(summary.albums_synced, 1);
        assert_eq!(summary.tracks_added_or_updated, 5);

        let album_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM albums", [], |r| r.get(0))
            .unwrap();
        assert_eq!(album_count, 1);

        let mut stmt = conn
            .prepare("SELECT album_index, disc_no, track_no FROM tracks ORDER BY album_index ASC")
            .unwrap();
        let rows: Vec<(i64, u32, u32)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();

        assert_eq!(
            rows,
            vec![(0, 1, 1), (1, 1, 2), (2, 1, 3), (3, 2, 1), (4, 2, 2),]
        );
    }

    #[test]
    fn removing_root_hides_albums_preserves_stats_and_readding_restores() {
        let db_dir = TestDir::new("remove_root_db");
        let music_a = TestDir::new("remove_root_a");
        let music_b = TestDir::new("remove_root_b");
        let mut conn = open_db(&db_dir.path).unwrap();

        let album_a = music_a.path.join("Album A");
        let album_b = music_b.path.join("Album B");
        copy_flac(&album_a.join("01.flac"));
        write_flac_tags(&album_a.join("01.flac"), "Album A", 1, 1);
        copy_flac(&album_b.join("01.flac"));
        write_flac_tags(&album_b.join("01.flac"), "Album B", 1, 1);

        let roots = vec![music_a.path.clone(), music_b.path.clone()];
        sync_library(&mut conn, &roots, |_| {}).unwrap();
        assert_eq!(
            load_album_rows(&conn, AlbumOrder::Alphabetical)
                .unwrap()
                .len(),
            2
        );

        let track_a_id: i64 = conn
            .query_row(
                "SELECT id FROM tracks WHERE path = ?1",
                [path_to_string(&album_a.join("01.flac"))],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO track_stats (track_id, play_count, imported_base) VALUES (?1, 3, 3)",
            [track_a_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO play_events (track_id, played_at, listened_ms, duration_ms) VALUES (?1, 1700000000000, 120000, 200000)",
            [track_a_id],
        )
        .unwrap();

        // Remove root B: only album A stays visible.
        sync_library(&mut conn, std::slice::from_ref(&music_a.path), |_| {}).unwrap();
        let visible = load_album_rows(&conn, AlbumOrder::Alphabetical).unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].title, "Album A");

        // Remove the last root: nothing visible, but all rows and stats remain.
        sync_library(&mut conn, &[], |_| {}).unwrap();
        assert!(
            load_album_rows(&conn, AlbumOrder::Alphabetical)
                .unwrap()
                .is_empty()
        );
        let track_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM tracks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(track_count, 2);
        let album_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM albums", [], |r| r.get(0))
            .unwrap();
        assert_eq!(album_count, 2);
        let play_count: i64 = conn
            .query_row(
                "SELECT play_count FROM track_stats WHERE track_id = ?1",
                [track_a_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(play_count, 3);
        let event_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM play_events WHERE track_id = ?1",
                [track_a_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(event_count, 1);

        // Re-adding the roots restores the albums with stats intact.
        sync_library(&mut conn, &roots, |_| {}).unwrap();
        let visible = load_album_rows(&conn, AlbumOrder::Alphabetical).unwrap();
        assert_eq!(visible.len(), 2);
        let play_count: i64 = conn
            .query_row(
                "SELECT play_count FROM track_stats WHERE track_id = ?1",
                [track_a_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(play_count, 3);
    }

    #[test]
    fn offline_configured_root_keeps_its_albums_visible() {
        let db_dir = TestDir::new("offline_root_db");
        let music_dir = TestDir::new("offline_root_music");
        let mut conn = open_db(&db_dir.path).unwrap();

        let album_dir = music_dir.path.join("Offline Album");
        copy_flac(&album_dir.join("01.flac"));
        write_flac_tags(&album_dir.join("01.flac"), "Offline Album", 1, 1);

        let roots = vec![music_dir.path.clone()];
        sync_library(&mut conn, &roots, |_| {}).unwrap();
        assert_eq!(
            load_album_rows(&conn, AlbumOrder::Alphabetical)
                .unwrap()
                .len(),
            1
        );

        // Simulate an unplugged drive: root stays configured but offline.
        fs::remove_dir_all(&music_dir.path).unwrap();
        sync_library(&mut conn, &roots, |_| {}).unwrap();

        let visible = load_album_rows(&conn, AlbumOrder::Alphabetical).unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].title, "Offline Album");
    }

    #[test]
    fn album_with_all_tracks_missing_is_hidden() {
        let db_dir = TestDir::new("all_missing_db");
        let music_dir = TestDir::new("all_missing_music");
        let mut conn = open_db(&db_dir.path).unwrap();

        let album_dir = music_dir.path.join("Vanishing Album");
        let track = album_dir.join("01.flac");
        copy_flac(&track);
        write_flac_tags(&track, "Vanishing Album", 1, 1);

        let roots = vec![music_dir.path.clone()];
        sync_library(&mut conn, &roots, |_| {}).unwrap();
        assert_eq!(
            load_album_rows(&conn, AlbumOrder::Alphabetical)
                .unwrap()
                .len(),
            1
        );

        fs::remove_file(&track).unwrap();
        sync_library(&mut conn, &roots, |_| {}).unwrap();
        assert!(
            load_album_rows(&conn, AlbumOrder::Alphabetical)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn sync_and_load_albums_populates_rows_and_thumbnails() {
        let db_dir = TestDir::new("sync_load_db");
        let cache_dir = TestDir::new("sync_load_cache");
        let music_dir = TestDir::new("sync_load_music");

        let album_dir = music_dir.path.join("Test Album");
        copy_flac(&album_dir.join("01.flac"));
        write_flac_tags(&album_dir.join("01.flac"), "Synced Album", 1, 1);

        let rows = sync_and_load_albums(
            &db_dir.path,
            &cache_dir.path,
            std::slice::from_ref(&music_dir.path),
            |_| {},
        )
        .unwrap();

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "Synced Album");
        assert_eq!(rows[0].track_count, 1);
        assert_eq!(rows[0].cover_key, None);
    }
}
