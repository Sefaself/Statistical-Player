//! Session persistence: stores the active queue, current track index, and playback position.
//!
//! Saved in the OS-standard data directory as `session.toml` (separate from `settings.toml`).
//! Writes are atomic (write to a sibling temp file, then rename) so a crash never leaves a
//! half-written file.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use tracing::warn;

use crate::core::Settings;

/// Persistent playback session saved in `session.toml`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Session {
    /// Track file paths in play order.
    #[serde(default)]
    pub queue: Vec<PathBuf>,
    /// Index of the current track inside `queue`, if any.
    #[serde(default)]
    pub current_index: Option<usize>,
    /// Selected album ID in the coverflow strip, if any.
    #[serde(default)]
    pub coverflow_album_id: Option<i64>,
    /// Vertical scroll offset of the queue table in logical points.
    #[serde(default)]
    pub queue_scroll_offset: f32,
}

impl Session {
    /// Returns the default path to `session.toml` in the OS data directory.
    pub fn default_path() -> Option<PathBuf> {
        Settings::data_dir().map(|dir| dir.join("session.toml"))
    }

    /// Serializes this session to TOML.
    pub fn to_toml_string(&self) -> Result<String> {
        toml::to_string_pretty(self).context("Failed to serialize session to TOML")
    }

    /// Deserializes a session from TOML text.
    pub fn from_toml_str(content: &str) -> Result<Self> {
        toml::from_str::<Self>(content).context("Failed to parse session TOML")
    }

    /// Loads a session from `path`, returning an empty default if the file is missing or corrupt.
    pub fn load_from(path: &Path) -> Self {
        if !path.exists() {
            return Self::default();
        }
        match fs::read_to_string(path) {
            Ok(content) => match Self::from_toml_str(&content) {
                Ok(session) => session,
                Err(err) => {
                    warn!(
                        "Failed to parse session file {}: {err}; starting with empty queue",
                        path.display()
                    );
                    Self::default()
                }
            },
            Err(err) => {
                warn!(
                    "Failed to read session file {}: {err}; starting with empty queue",
                    path.display()
                );
                Self::default()
            }
        }
    }

    /// Loads the session from the default OS data directory path.
    pub fn load() -> Self {
        match Self::default_path() {
            Some(path) => Self::load_from(&path),
            None => {
                warn!("Could not determine OS data directory; starting with empty session");
                Self::default()
            }
        }
    }

    /// Saves this session atomically to `path` (write to a temp file in the same directory,
    /// then rename over `path`).
    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create session dir {}", parent.display()))?;
        }

        let content = self.to_toml_string()?;
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("session.toml");
        let tmp_path = path.with_file_name(format!("{file_name}.tmp"));

        fs::write(&tmp_path, content)
            .with_context(|| format!("Failed to write temp session file {}", tmp_path.display()))?;

        // On Windows, fs::rename replaces the destination atomically in modern Rust std.
        fs::rename(&tmp_path, path).with_context(|| {
            let _ = fs::remove_file(&tmp_path);
            format!(
                "Failed to rename {} to {}",
                tmp_path.display(),
                path.display()
            )
        })?;

        Ok(())
    }

    /// Saves this session to the default OS data directory path.
    pub fn save(&self) -> Result<()> {
        let path = Self::default_path()
            .context("Could not determine OS data directory to save session")?;
        self.save_to(&path)
    }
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
                "statistical_player_session_test_{}_{}_{}",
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
    fn empty_session_round_trips() {
        let session = Session::default();
        let toml_str = session.to_toml_string().expect("serialize");
        let decoded = Session::from_toml_str(&toml_str).expect("deserialize");
        assert_eq!(decoded, session);
        assert!(decoded.queue.is_empty());
        assert_eq!(decoded.current_index, None);
        assert_eq!(decoded.coverflow_album_id, None);
        assert_eq!(decoded.queue_scroll_offset, 0.0);
    }

    #[test]
    fn missing_file_falls_back_to_empty() {
        let dir = TestDir::new("missing");
        let path = dir.path.join("does_not_exist.toml");
        let loaded = Session::load_from(&path);
        assert_eq!(loaded, Session::default());
    }

    #[test]
    fn corrupt_file_falls_back_to_empty_without_crashing() {
        let dir = TestDir::new("corrupt");
        let path = dir.path.join("session.toml");
        fs::write(&path, "queue = [not valid toml {{{{").expect("write corrupt");
        let loaded = Session::load_from(&path);
        assert_eq!(loaded, Session::default());
    }

    #[test]
    fn unicode_paths_round_trip_and_save_atomically() {
        let dir = TestDir::new("unicode");
        let path = dir.path.join("session.toml");
        let session = Session {
            queue: vec![
                PathBuf::from(r"M:\Music\Sigur Rós\Ágætis byrjun\01 Svefn-g-englar.flac"),
                PathBuf::from("/Users/test/音楽/Café del Mar/track — 02.mp3"),
                PathBuf::from(r"D:\Аудио\Песня '№1'.wav"),
            ],
            current_index: Some(1),
            coverflow_album_id: Some(42),
            queue_scroll_offset: 312.5,
        };

        session.save_to(&path).expect("save session");
        // Temp file should be cleaned up by rename.
        assert!(!path.with_file_name("session.toml.tmp").exists());

        let loaded = Session::load_from(&path);
        assert_eq!(loaded, session);
    }

    #[test]
    fn overwrite_existing_session_atomically() {
        let dir = TestDir::new("overwrite");
        let path = dir.path.join("session.toml");
        let first = Session {
            queue: vec![PathBuf::from("/a.flac"), PathBuf::from("/b.flac")],
            current_index: Some(0),
            coverflow_album_id: Some(1),
            queue_scroll_offset: 48.0,
        };
        let second = Session {
            queue: vec![PathBuf::from("/c.flac")],
            current_index: Some(0),
            coverflow_album_id: Some(7),
            queue_scroll_offset: 192.0,
        };

        first.save_to(&path).expect("save first");
        second.save_to(&path).expect("save second");
        let loaded = Session::load_from(&path);
        assert_eq!(loaded, second);
    }

    #[test]
    fn old_session_with_position_ms_still_deserializes() {
        let old = r#"
queue = ["/a.flac"]
current_index = 0
position_ms = 94320
"#;
        let loaded = Session::from_toml_str(old).expect("deserialize old session");
        assert_eq!(loaded.queue, vec![PathBuf::from("/a.flac")]);
        assert_eq!(loaded.current_index, Some(0));
        assert_eq!(loaded.coverflow_album_id, None);
        assert_eq!(loaded.queue_scroll_offset, 0.0);
    }
}
