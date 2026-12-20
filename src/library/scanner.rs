//! Filesystem walker and album candidate grouping (no database writes).
//!
//! Walks configured root folders, skips hidden directories and symlinks,
//! collects audio files (`mp3`, `m4a`, `flac`, `wav`, `ogg`), cover images,
//! and `.lrc` lyric files, and groups them by parent directory.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;
use tracing::warn;
use walkdir::{DirEntry, WalkDir};

/// Metadata collected from the filesystem for a single supported audio file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkedAudioFile {
    pub path: PathBuf,
    pub size: u64,
    pub mtime_ms: i64,
}

/// One directory that directly contains at least one supported audio file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumCandidate {
    /// Index into the `roots` slice passed to [`walk_roots`].
    pub root_index: usize,
    /// Directory path (album identity).
    pub dir: PathBuf,
    /// Supported audio files directly inside `dir`.
    pub audio_files: Vec<WalkedAudioFile>,
    /// Cover image files (`cover`, `folder`, `front`, `albumart`) inside `dir`.
    pub cover_files: Vec<PathBuf>,
    /// `.lrc` lyric files directly inside `dir`.
    pub lrc_files: Vec<PathBuf>,
}

/// Output of [`walk_roots`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WalkResult {
    pub albums: Vec<AlbumCandidate>,
    /// Number of unreadable filesystem entries skipped with a warning.
    pub skipped_entries: usize,
}

#[derive(Default)]
struct DirBucket {
    root_index: usize,
    audio_files: Vec<WalkedAudioFile>,
    cover_files: Vec<PathBuf>,
    lrc_files: Vec<PathBuf>,
}

fn is_hidden_dir_or_symlink(entry: &DirEntry) -> bool {
    if entry.depth() == 0 {
        return false;
    }
    if entry.path_is_symlink() {
        return true;
    }
    if entry.file_type().is_dir()
        && let Some(name) = entry.file_name().to_str()
        && name.starts_with('.')
    {
        return true;
    }
    false
}

fn is_audio_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp3" | "m4a" | "flac" | "wav" | "ogg"
    )
}

fn is_cover_image(path: &Path) -> bool {
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
        return false;
    };
    let stem_matches = matches!(
        stem.to_ascii_lowercase().as_str(),
        "cover" | "folder" | "front" | "albumart"
    );
    let ext_matches = matches!(
        ext.to_ascii_lowercase().as_str(),
        "jpg" | "jpeg" | "png" | "webp"
    );
    stem_matches && ext_matches
}

fn is_lrc_file(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("lrc"))
}

fn system_time_to_millis(time: std::time::SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_millis().min(i64::MAX as u128) as i64,
        Err(e) => -(e.duration().as_millis().min(i64::MAX as u128) as i64),
    }
}

/// Walks `roots` recursively and groups supported audio files by parent directory.
///
/// Skips hidden directories (starting with `.`) and symlinks. Unreadable entries
/// are logged at `warn` and skipped without aborting. Only directories with at
/// least one supported audio file directly inside become [`AlbumCandidate`]s.
pub fn walk_roots(roots: &[PathBuf]) -> WalkResult {
    let mut dirs: BTreeMap<PathBuf, DirBucket> = BTreeMap::new();
    let mut skipped_entries = 0usize;

    for (root_index, root) in roots.iter().enumerate() {
        let walker = WalkDir::new(root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| !is_hidden_dir_or_symlink(e));

        for entry_res in walker {
            let entry = match entry_res {
                Ok(e) => e,
                Err(e) => {
                    warn!("Skipping unreadable entry under {}: {e}", root.display());
                    skipped_entries += 1;
                    continue;
                }
            };

            if !entry.file_type().is_file() {
                continue;
            }

            let path = entry.path();
            let Some(parent) = path.parent() else {
                continue;
            };

            if is_audio_extension(path) {
                let meta = match entry.metadata() {
                    Ok(m) => m,
                    Err(e) => {
                        warn!("Skipping unreadable metadata for {}: {e}", path.display());
                        skipped_entries += 1;
                        continue;
                    }
                };
                let mtime_ms = meta.modified().map(system_time_to_millis).unwrap_or(0);

                let bucket = dirs
                    .entry(parent.to_path_buf())
                    .or_insert_with(|| DirBucket {
                        root_index,
                        ..Default::default()
                    });
                bucket.audio_files.push(WalkedAudioFile {
                    path: path.to_path_buf(),
                    size: meta.len(),
                    mtime_ms,
                });
            } else if is_cover_image(path) {
                let bucket = dirs
                    .entry(parent.to_path_buf())
                    .or_insert_with(|| DirBucket {
                        root_index,
                        ..Default::default()
                    });
                bucket.cover_files.push(path.to_path_buf());
            } else if is_lrc_file(path) {
                let bucket = dirs
                    .entry(parent.to_path_buf())
                    .or_insert_with(|| DirBucket {
                        root_index,
                        ..Default::default()
                    });
                bucket.lrc_files.push(path.to_path_buf());
            }
        }
    }

    let albums = dirs
        .into_iter()
        .filter(|(_, bucket)| !bucket.audio_files.is_empty())
        .map(|(dir, bucket)| AlbumCandidate {
            root_index: bucket.root_index,
            dir,
            audio_files: bucket.audio_files,
            cover_files: bucket.cover_files,
            lrc_files: bucket.lrc_files,
        })
        .collect();

    WalkResult {
        albums,
        skipped_entries,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
                "statistical_player_scanner_test_{}_{}_{}",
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

    fn touch(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, b"dummy").unwrap();
    }

    #[test]
    fn artist_folder_with_album_subfolders_is_not_an_album() {
        let root = TestDir::new("artist");
        let artist_dir = root.path.join("Artist Name");
        let album_a = artist_dir.join("Album A");
        let album_b = artist_dir.join("Album B");

        touch(&album_a.join("01.flac"));
        touch(&album_a.join("01.lrc"));
        touch(&album_a.join("COVER.JPG"));
        touch(&album_b.join("01.M4A"));
        // Hidden folder should be skipped.
        touch(&artist_dir.join(".hidden").join("secret.mp3"));

        let res = walk_roots(std::slice::from_ref(&root.path));
        assert_eq!(res.skipped_entries, 0);

        let dirs: Vec<&Path> = res.albums.iter().map(|a| a.dir.as_path()).collect();
        assert_eq!(dirs, vec![album_a.as_path(), album_b.as_path()]);
        assert!(!dirs.contains(&artist_dir.as_path()));

        assert_eq!(res.albums[0].audio_files.len(), 1);
        assert_eq!(res.albums[0].cover_files.len(), 1);
        assert_eq!(res.albums[0].lrc_files.len(), 1);
    }

    #[test]
    fn folder_with_own_tracks_plus_subfolders_yields_separate_albums() {
        let root = TestDir::new("nested");
        let parent_album = root.path.join("Soundtrack");
        let bonus_disc = parent_album.join("CD2");

        touch(&parent_album.join("01.mp3"));
        touch(&parent_album.join("notes.txt")); // ignored
        touch(&bonus_disc.join("01.mp3"));

        let res = walk_roots(std::slice::from_ref(&root.path));
        let dirs: Vec<&Path> = res.albums.iter().map(|a| a.dir.as_path()).collect();
        assert_eq!(dirs, vec![parent_album.as_path(), bonus_disc.as_path()]);
    }

    #[test]
    fn missing_root_is_skipped_with_warning_not_fatal() {
        let root = TestDir::new("missing");
        let valid_album = root.path.join("Valid");
        touch(&valid_album.join("track.ogg"));

        let nonexistent = root.path.join("does_not_exist");
        let res = walk_roots(&[nonexistent, root.path.clone()]);
        assert_eq!(res.skipped_entries, 1);
        assert_eq!(res.albums.len(), 1);
        assert_eq!(res.albums[0].dir, valid_album);
    }

    #[test]
    fn mixed_case_extensions_are_collected() {
        let root = TestDir::new("mixed_case");
        let album = root.path.join("Mixed");

        touch(&album.join("01.Mp3"));
        touch(&album.join("02.m4A"));
        touch(&album.join("03.FlAc"));
        touch(&album.join("04.WaV"));
        touch(&album.join("05.OgG"));
        touch(&album.join("FoLdEr.PnG"));
        touch(&album.join("01.LrC"));

        let res = walk_roots(std::slice::from_ref(&root.path));
        assert_eq!(res.albums.len(), 1);
        assert_eq!(res.albums[0].audio_files.len(), 5);
        assert_eq!(res.albums[0].cover_files.len(), 1);
        assert_eq!(res.albums[0].lrc_files.len(), 1);
    }
}
