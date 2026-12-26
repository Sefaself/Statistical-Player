//! SQLite database foundation for the music library and playback statistics.
//!
//! Opens `library.db` in the OS data directory, enables foreign keys and WAL
//! journal mode, and runs numbered schema migrations via `PRAGMA user_version`.

use crate::core::settings::Settings;
use anyhow::{Context, Result, bail};
use rusqlite::Connection;
use std::fs;
use std::path::{Path, PathBuf};

/// Current database schema version.
pub const LATEST_SCHEMA_VERSION: u32 = 2;

const MIGRATION_1: &str = "
CREATE TABLE roots (
  id INTEGER PRIMARY KEY,
  path TEXT NOT NULL UNIQUE,
  online INTEGER NOT NULL DEFAULT 1
);

CREATE TABLE albums (
  id INTEGER PRIMARY KEY,
  root_id INTEGER NOT NULL REFERENCES roots(id),
  path TEXT NOT NULL UNIQUE,
  title TEXT NOT NULL,
  artist TEXT,
  year INTEGER,
  track_count INTEGER NOT NULL,
  duration_ms INTEGER NOT NULL,
  cover_key TEXT,
  added_at INTEGER NOT NULL,
  manual_order INTEGER
);

CREATE TABLE tracks (
  id INTEGER PRIMARY KEY,
  album_id INTEGER NOT NULL REFERENCES albums(id),
  album_index INTEGER NOT NULL,
  path TEXT NOT NULL UNIQUE,
  file_size INTEGER NOT NULL,
  mtime_ms INTEGER NOT NULL,
  title TEXT NOT NULL,
  artist TEXT NOT NULL,
  album_artist TEXT,
  album TEXT,
  track_no INTEGER,
  disc_no INTEGER,
  year INTEGER,
  duration_ms INTEGER NOT NULL,
  codec TEXT NOT NULL,
  sample_rate INTEGER NOT NULL,
  bit_depth INTEGER,
  channels INTEGER NOT NULL,
  bitrate_kbps INTEGER,
  lrc_path TEXT,
  missing INTEGER NOT NULL DEFAULT 0,
  added_at INTEGER NOT NULL
);
CREATE INDEX tracks_album ON tracks(album_id, album_index);

CREATE TABLE track_stats (
  track_id INTEGER PRIMARY KEY REFERENCES tracks(id),
  play_count INTEGER NOT NULL DEFAULT 0,
  first_played INTEGER,
  last_played INTEGER,
  imported_base INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE play_events (
  id INTEGER PRIMARY KEY,
  track_id INTEGER NOT NULL REFERENCES tracks(id),
  played_at INTEGER NOT NULL,
  listened_ms INTEGER NOT NULL,
  duration_ms INTEGER NOT NULL
);
CREATE INDEX play_events_time ON play_events(played_at);

CREATE TABLE waveforms (
  track_id INTEGER PRIMARY KEY REFERENCES tracks(id),
  buckets INTEGER NOT NULL,
  peaks BLOB NOT NULL
);
";

const MIGRATION_2: &str = "
ALTER TABLE roots ADD COLUMN configured INTEGER NOT NULL DEFAULT 1;
";

/// Returns the path to `library.db` inside `base_dir`.
pub fn db_path(base_dir: &Path) -> PathBuf {
    base_dir.join("library.db")
}

/// Returns the default `library.db` path in the OS data directory.
pub fn default_db_path() -> Result<PathBuf> {
    let dir = Settings::data_dir().context("Could not determine OS data directory")?;
    Ok(db_path(&dir))
}

/// Opens (or creates) `library.db` inside `base_dir`, configures SQLite pragmas,
/// and applies any pending schema migrations.
pub fn open_db(base_dir: &Path) -> Result<Connection> {
    fs::create_dir_all(base_dir)
        .with_context(|| format!("Failed to create database directory {}", base_dir.display()))?;

    let path = db_path(base_dir);
    let mut conn = Connection::open(&path)
        .with_context(|| format!("Failed to open SQLite database at {}", path.display()))?;

    conn.pragma_update(None, "foreign_keys", "ON")
        .context("Failed to enable SQLite foreign_keys")?;
    conn.pragma_update(None, "journal_mode", "WAL")
        .context("Failed to set SQLite journal_mode to WAL")?;

    migrate(&mut conn)?;
    Ok(conn)
}

/// Opens (or creates) `library.db` in the OS data directory.
pub fn open_default_db() -> Result<Connection> {
    let dir = Settings::data_dir().context("Could not determine OS data directory")?;
    open_db(&dir)
}

/// Reads the current `PRAGMA user_version` from the connection.
pub fn schema_version(conn: &Connection) -> Result<u32> {
    let version: u32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .context("Failed to read PRAGMA user_version")?;
    Ok(version)
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let current = schema_version(conn)?;
    if current > LATEST_SCHEMA_VERSION {
        bail!(
            "Database schema version {current} is newer than supported version {LATEST_SCHEMA_VERSION}"
        );
    }

    if current < 1 {
        let tx = conn
            .transaction()
            .context("Failed to start migration 1 transaction")?;
        tx.execute_batch(MIGRATION_1)
            .context("Failed to apply migration 1 schema")?;
        tx.pragma_update(None, "user_version", 1)
            .context("Failed to update user_version to 1")?;
        tx.commit().context("Failed to commit migration 1")?;
    }

    if current < 2 {
        let tx = conn
            .transaction()
            .context("Failed to start migration 2 transaction")?;
        tx.execute_batch(MIGRATION_2)
            .context("Failed to apply migration 2 schema")?;
        tx.pragma_update(None, "user_version", 2)
            .context("Failed to update user_version to 2")?;
        tx.commit().context("Failed to commit migration 2")?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "statistical_player_db_test_{}_{}_{}",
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
    fn fresh_db_reaches_latest_version_and_creates_schema() {
        let dir = TestDir::new("fresh");
        let conn = open_db(&dir.path).expect("open fresh db");

        assert_eq!(schema_version(&conn).unwrap(), LATEST_SCHEMA_VERSION);

        let journal_mode: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(journal_mode.to_lowercase(), "wal");

        let fk_enabled: i64 = conn
            .pragma_query_value(None, "foreign_keys", |row| row.get(0))
            .unwrap();
        assert_eq!(fk_enabled, 1);

        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )
            .unwrap();
        let tables: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            tables,
            vec![
                "albums",
                "play_events",
                "roots",
                "track_stats",
                "tracks",
                "waveforms"
            ]
        );

        let mut idx_stmt = conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'index' AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )
            .unwrap();
        let indexes: Vec<String> = idx_stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(indexes, vec!["play_events_time", "tracks_album"]);
    }

    #[test]
    fn opening_twice_is_a_noop() {
        let dir = TestDir::new("reopen");
        {
            let conn = open_db(&dir.path).expect("first open");
            conn.execute("INSERT INTO roots (path) VALUES (?1)", ["/music"])
                .unwrap();
        }

        let conn = open_db(&dir.path).expect("second open");
        assert_eq!(schema_version(&conn).unwrap(), LATEST_SCHEMA_VERSION);

        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM roots", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn v1_database_migrates_to_v2_with_configured_default() {
        let dir = TestDir::new("migrate_v2");
        let path = db_path(&dir.path);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(MIGRATION_1).unwrap();
            conn.pragma_update(None, "user_version", 1).unwrap();
            conn.execute("INSERT INTO roots (path) VALUES ('/music')", [])
                .unwrap();
        }

        let conn = open_db(&dir.path).unwrap();
        assert_eq!(schema_version(&conn).unwrap(), 2);
        let configured: i64 = conn
            .query_row(
                "SELECT configured FROM roots WHERE path = '/music'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(configured, 1);
    }

    #[test]
    fn foreign_keys_are_enforced() {
        let dir = TestDir::new("fk");
        let conn = open_db(&dir.path).expect("open db");

        // Inserting an album referencing a non-existent root_id must fail.
        let err = conn
            .execute(
                "INSERT INTO albums (root_id, path, title, track_count, duration_ms, added_at)
                 VALUES (999, '/music/album', 'Test', 1, 1000, 0)",
                [],
            )
            .unwrap_err();
        assert!(
            matches!(
                err,
                rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error {
                        code: rusqlite::ErrorCode::ConstraintViolation,
                        ..
                    },
                    _
                )
            ),
            "expected foreign key ConstraintViolation, got {err:?}"
        );
    }
}
