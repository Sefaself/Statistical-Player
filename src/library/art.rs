//! Cover art selection and off-thread 384x384 JPEG thumbnail generation.
//!
//! Selection order (Section 4):
//! 1. Embedded picture of the album's first track (via `lofty`).
//! 2. Folder image named `cover`, `folder`, `front`, or `albumart`
//!    (`jpg`, `jpeg`, `png`, `webp`, case-insensitive).
//! 3. `Placeholder` (stored as `NULL` `cover_key` in `albums`).

use anyhow::{Context, Result};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageReader, Limits};
use lofty::file::TaggedFileExt;
use lofty::probe::Probe;
use rusqlite::{Connection, params};
use std::fs::{self, File};
use std::io::{BufWriter, Cursor};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use tracing::warn;

/// Target square thumbnail dimension in pixels.
pub const THUMBNAIL_SIZE: u32 = 384;

/// JPEG output quality for cached thumbnails.
pub const JPEG_QUALITY: u8 = 85;

/// Maximum number of thumbnail worker threads.
const MAX_ART_THREADS: usize = 2;

/// Maximum decoded image dimensions and allocation (128 MiB) to guard against
/// corrupt or huge images.
const MAX_IMAGE_DIM: u32 = 8192;
const MAX_DECODE_ALLOC_BYTES: u64 = 128 * 1024 * 1024;

/// Source selected for an album's cover art.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoverSource {
    /// Embedded picture bytes from the album's first track.
    Embedded(Vec<u8>),
    /// Path to a cover image file in the album folder.
    File(PathBuf),
    /// No valid cover found; UI draws a generated placeholder (`cover_key = NULL`).
    Placeholder,
}

fn fnv1a_128_hex(bytes: &[u8]) -> String {
    const OFFSET_BASIS: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut hash = OFFSET_BASIS;
    for &b in bytes {
        hash ^= b as u128;
        hash = hash.wrapping_mul(PRIME);
    }
    format!("{hash:032x}")
}

fn extract_embedded_picture(track_path: &Path) -> Option<Vec<u8>> {
    let tagged = match Probe::open(track_path).and_then(|p| p.read()) {
        Ok(t) => t,
        Err(e) => {
            warn!(
                "Could not read tags for embedded cover in {}: {e}",
                track_path.display()
            );
            return None;
        }
    };

    let tag = tagged.primary_tag().or_else(|| tagged.first_tag())?;
    let pic = tag.pictures().first()?;
    if pic.data().is_empty() {
        return None;
    }
    Some(pic.data().to_vec())
}

/// Decodes an image with the cover-art size and allocation limits.
fn decode_cover_image(bytes: &[u8]) -> Option<DynamicImage> {
    let mut reader = match ImageReader::new(Cursor::new(bytes)).with_guessed_format() {
        Ok(r) => r,
        Err(e) => {
            warn!("Could not guess cover image format: {e}");
            return None;
        }
    };

    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIM);
    limits.max_image_height = Some(MAX_IMAGE_DIM);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    reader.limits(limits);

    match reader.decode() {
        Ok(img) => Some(img),
        Err(e) => {
            warn!("Skipping corrupt or oversized cover image: {e}");
            None
        }
    }
}

/// Returns the RGBA bytes and dimensions of the track's own embedded cover art.
/// Reuses a cached thumbnail with the same image hash when available, otherwise
/// decodes the embedded picture in memory and resizes it to `THUMBNAIL_SIZE`.
/// Returns `None` when the track has no readable embedded cover.
pub fn load_track_cover_rgba(track_path: &Path, cache_dir: &Path) -> Option<(u32, u32, Vec<u8>)> {
    let bytes = extract_embedded_picture(track_path)?;
    let cover_key = fnv1a_128_hex(&bytes);
    let cached = cache_dir.join("art").join(format!("{cover_key}.jpg"));
    if let Ok(img) = image::open(&cached) {
        let rgba = img.to_rgba8();
        return Some((rgba.width(), rgba.height(), rgba.into_raw()));
    }
    let img = decode_cover_image(&bytes)?;
    let thumb = img.resize_to_fill(THUMBNAIL_SIZE, THUMBNAIL_SIZE, FilterType::Lanczos3);
    let rgba = thumb.to_rgba8();
    Some((rgba.width(), rgba.height(), rgba.into_raw()))
}

/// Returns the RGBA bytes and dimensions of the track's cover art at its native
/// resolution (no resize), used by the info tab. Prefers embedded art, then a
/// folder cover image. Returns `None` when no full-size cover can be decoded.
pub fn load_track_cover_full_rgba(track_path: &Path) -> Option<(u32, u32, Vec<u8>)> {
    let album_dir = track_path.parent().unwrap_or_else(|| Path::new(""));
    let source = choose_cover(album_dir, Some(track_path), &find_folder_covers(album_dir));
    let bytes = match source {
        CoverSource::Embedded(bytes) => bytes,
        CoverSource::File(path) => fs::read(&path).ok()?,
        CoverSource::Placeholder => return None,
    };
    let img = decode_cover_image(&bytes)?;
    let rgba = img.to_rgba8();
    Some((rgba.width(), rgba.height(), rgba.into_raw()))
}

/// Returns the RGBA pixels of the track's own embedded cover art, square-resized
/// for tint extraction. Reuses a cached thumbnail with the same image hash when
/// available, otherwise decodes the embedded picture in memory. Returns `None`
/// when the track has no readable embedded cover.
pub fn load_track_cover_pixels(track_path: &Path, cache_dir: &Path) -> Option<Vec<[u8; 4]>> {
    let (_w, _h, rgba) = load_track_cover_rgba(track_path, cache_dir)?;
    Some(
        rgba.as_chunks::<4>()
            .0
            .iter()
            .map(|p| [p[0], p[1], p[2], p[3]])
            .collect(),
    )
}

fn cover_stem_rank(path: &Path) -> Option<u8> {
    let stem = path.file_stem()?.to_str()?.to_ascii_lowercase();
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if !matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "webp") {
        return None;
    }
    match stem.as_str() {
        "cover" => Some(0),
        "folder" => Some(1),
        "front" => Some(2),
        "albumart" => Some(3),
        _ => None,
    }
}

/// Chooses the cover source for an album:
/// 1. Embedded picture of `first_track_path`
/// 2. Best matching image in `cover_files` (`cover`, `folder`, `front`, `albumart`)
/// 3. [`CoverSource::Placeholder`]
pub fn choose_cover(
    _album_dir: &Path,
    first_track_path: Option<&Path>,
    cover_files: &[PathBuf],
) -> CoverSource {
    if let Some(track) = first_track_path
        && let Some(bytes) = extract_embedded_picture(track)
    {
        return CoverSource::Embedded(bytes);
    }

    let best_file = cover_files
        .iter()
        .filter_map(|p| cover_stem_rank(p).map(|rank| (rank, p)))
        .min_by(|(ra, pa), (rb, pb)| ra.cmp(rb).then_with(|| pa.cmp(pb)))
        .map(|(_, p)| p.clone());

    match best_file {
        Some(path) => CoverSource::File(path),
        None => CoverSource::Placeholder,
    }
}

/// Decodes `source`, center-crops to a square, scales to 384x384, and saves as
/// `<cache_dir>/art/<cover_key>.jpg` (JPEG quality 85).
///
/// Returns `Ok(None)` for [`CoverSource::Placeholder`] or when the source image
/// is unreadable, corrupt, or exceeds decode limits.
pub fn make_thumbnail(source: &CoverSource, cache_dir: &Path) -> Result<Option<String>> {
    let bytes: Vec<u8> = match source {
        CoverSource::Placeholder => return Ok(None),
        CoverSource::Embedded(data) => data.clone(),
        CoverSource::File(path) => match fs::read(path) {
            Ok(data) => data,
            Err(e) => {
                warn!("Skipping unreadable cover file {}: {e}", path.display());
                return Ok(None);
            }
        },
    };

    if bytes.is_empty() {
        return Ok(None);
    }

    let cover_key = fnv1a_128_hex(&bytes);
    let art_dir = cache_dir.join("art");
    let dest = art_dir.join(format!("{cover_key}.jpg"));
    if dest.exists() {
        return Ok(Some(cover_key));
    }

    let Some(img) = decode_cover_image(&bytes) else {
        return Ok(None);
    };

    let thumb = img.resize_to_fill(THUMBNAIL_SIZE, THUMBNAIL_SIZE, FilterType::Lanczos3);
    let rgb = DynamicImage::ImageRgb8(thumb.to_rgb8());

    fs::create_dir_all(&art_dir)
        .with_context(|| format!("Failed to create art cache dir {}", art_dir.display()))?;

    let tmp_dest = art_dir.join(format!("{cover_key}.jpg.tmp"));
    {
        let file = File::create(&tmp_dest)
            .with_context(|| format!("Failed to create thumbnail {}", tmp_dest.display()))?;
        let mut writer = BufWriter::new(file);
        let encoder = JpegEncoder::new_with_quality(&mut writer, JPEG_QUALITY);
        rgb.write_with_encoder(encoder)
            .with_context(|| format!("Failed to encode JPEG {}", tmp_dest.display()))?;
    }
    fs::rename(&tmp_dest, &dest)
        .with_context(|| format!("Failed to finalize thumbnail {}", dest.display()))?;

    Ok(Some(cover_key))
}

fn find_folder_covers(album_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(album_dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_file() && cover_stem_rank(p).is_some())
        .collect()
}

/// Generates thumbnails for `album_ids` on at most 2 worker threads and updates
/// `albums.cover_key` in `conn` (`NULL` for placeholder or corrupt images).
///
/// Returns the number of albums that received a non-NULL `cover_key`.
pub fn generate_album_thumbnails(
    conn: &mut Connection,
    album_ids: &[i64],
    cache_dir: &Path,
) -> Result<usize> {
    if album_ids.is_empty() {
        return Ok(0);
    }

    struct AlbumJob {
        album_id: i64,
        album_dir: PathBuf,
        first_track: Option<PathBuf>,
    }

    let mut jobs = Vec::with_capacity(album_ids.len());
    for &album_id in album_ids {
        let album_path: Option<String> = conn
            .query_row("SELECT path FROM albums WHERE id = ?1", [album_id], |r| {
                r.get(0)
            })
            .ok();
        let Some(album_path) = album_path else {
            continue;
        };

        let first_track: Option<String> = conn
            .query_row(
                "SELECT path FROM tracks WHERE album_id = ?1 AND missing = 0 ORDER BY album_index ASC LIMIT 1",
                [album_id],
                |r| r.get(0),
            )
            .ok();

        jobs.push(AlbumJob {
            album_id,
            album_dir: PathBuf::from(album_path),
            first_track: first_track.map(PathBuf::from),
        });
    }

    if jobs.is_empty() {
        return Ok(0);
    }

    let worker_count = MAX_ART_THREADS.min(jobs.len());
    let next_idx = AtomicUsize::new(0);
    let (tx, rx) = crossbeam_channel::unbounded::<(i64, Option<String>)>();

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            let tx = tx.clone();
            let next_idx = &next_idx;
            let jobs = &jobs;
            scope.spawn(move || {
                loop {
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    if idx >= jobs.len() {
                        break;
                    }
                    let job = &jobs[idx];
                    let folder_covers = find_folder_covers(&job.album_dir);
                    let source =
                        choose_cover(&job.album_dir, job.first_track.as_deref(), &folder_covers);
                    let cover_key = match make_thumbnail(&source, cache_dir) {
                        Ok(k) => k,
                        Err(e) => {
                            warn!(
                                "Thumbnail generation failed for album {}: {e}",
                                job.album_id
                            );
                            None
                        }
                    };
                    if tx.send((job.album_id, cover_key)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
    });

    let tx_db = conn.transaction().context("Failed to start cover_key tx")?;
    let mut generated = 0usize;
    for (album_id, cover_key) in rx {
        if cover_key.is_some() {
            generated += 1;
        }
        tx_db.execute(
            "UPDATE albums SET cover_key = ?1 WHERE id = ?2",
            params![cover_key, album_id],
        )?;
    }
    tx_db.commit().context("Failed to commit cover_key tx")?;

    Ok(generated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::db::open_db;
    use image::{ImageBuffer, Rgb};
    use lofty::config::WriteOptions;
    use lofty::picture::Picture;
    use lofty::prelude::{AudioFile, TaggedFileExt};
    use lofty::tag::{Tag, TagType};
    use std::sync::atomic::AtomicU64;

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "statistical_player_art_test_{}_{}_{}",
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

    fn write_png(path: &Path, width: u32, height: u32, rgb: [u8; 3]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let img = ImageBuffer::from_fn(width, height, |_, _| Rgb(rgb));
        img.save(path).unwrap();
    }

    #[test]
    fn folder_cover_chosen_and_thumbnail_is_384x384() {
        let dir = TestDir::new("folder_cover");
        let album_dir = dir.path.join("album");
        let cache_dir = dir.path.join("cache");

        let cover_path = album_dir.join("FoLdEr.PnG");
        write_png(&cover_path, 800, 600, [10, 120, 220]);

        let source = choose_cover(&album_dir, None, std::slice::from_ref(&cover_path));
        assert_eq!(source, CoverSource::File(cover_path));

        let key = make_thumbnail(&source, &cache_dir)
            .unwrap()
            .expect("valid thumbnail key");
        let out_path = cache_dir.join("art").join(format!("{key}.jpg"));
        assert!(out_path.exists());

        let decoded = ImageReader::open(&out_path).unwrap().decode().unwrap();
        assert_eq!((decoded.width(), decoded.height()), (384, 384));
    }

    #[test]
    fn full_cover_keeps_native_resolution() {
        let dir = TestDir::new("full_cover");
        let album_dir = dir.path.join("album");
        fs::create_dir_all(&album_dir).unwrap();
        write_png(&album_dir.join("cover.png"), 800, 600, [10, 120, 220]);
        let track_path = album_dir.join("01.flac");
        fs::copy("tests/fixtures/flac_16bit.flac", &track_path).unwrap();

        let (width, height, rgba) = load_track_cover_full_rgba(&track_path).unwrap();
        assert_eq!((width, height), (800, 600));
        assert_eq!(rgba.len(), (800 * 600 * 4) as usize);
    }

    #[test]
    fn embedded_cover_wins_over_folder_cover() {
        let dir = TestDir::new("embedded_wins");
        let album_dir = dir.path.join("album");
        let cache_dir = dir.path.join("cache");
        fs::create_dir_all(&album_dir).unwrap();

        let folder_cover = album_dir.join("cover.png");
        write_png(&folder_cover, 200, 200, [0, 255, 0]);

        let embedded_png = dir.path.join("embedded.png");
        write_png(&embedded_png, 500, 300, [255, 0, 0]);
        let embedded_bytes = fs::read(&embedded_png).unwrap();

        let flac_path = album_dir.join("01.flac");
        fs::copy("tests/fixtures/flac_16bit.flac", &flac_path).unwrap();
        let mut tagged = Probe::open(&flac_path).unwrap().read().unwrap();
        if tagged.primary_tag().is_none() {
            tagged.insert_tag(Tag::new(TagType::VorbisComments));
        }
        let pic = Picture::from_reader(&mut Cursor::new(&embedded_bytes)).unwrap();
        tagged.primary_tag_mut().unwrap().push_picture(pic);
        tagged
            .save_to_path(&flac_path, WriteOptions::default())
            .unwrap();

        let source = choose_cover(&album_dir, Some(&flac_path), &[folder_cover]);
        assert_eq!(source, CoverSource::Embedded(embedded_bytes));

        let key = make_thumbnail(&source, &cache_dir).unwrap().unwrap();
        let out_path = cache_dir.join("art").join(format!("{key}.jpg"));
        let decoded = ImageReader::open(&out_path).unwrap().decode().unwrap();
        assert_eq!((decoded.width(), decoded.height()), (384, 384));
    }

    #[test]
    fn embedded_cover_beats_folder_cover_jpg() {
        let dir = TestDir::new("embedded_beats_jpg");
        let album_dir = dir.path.join("album");
        fs::create_dir_all(&album_dir).unwrap();

        let folder_jpg = album_dir.join("cover.jpg");
        ImageBuffer::from_fn(200, 200, |_, _| Rgb([0u8, 200, 0]))
            .save(&folder_jpg)
            .unwrap();

        let embedded_png = dir.path.join("embedded.png");
        write_png(&embedded_png, 320, 320, [200, 0, 0]);
        let embedded_bytes = fs::read(&embedded_png).unwrap();

        let flac_path = album_dir.join("01.flac");
        fs::copy("tests/fixtures/flac_16bit.flac", &flac_path).unwrap();
        let mut tagged = Probe::open(&flac_path).unwrap().read().unwrap();
        if tagged.primary_tag().is_none() {
            tagged.insert_tag(Tag::new(TagType::VorbisComments));
        }
        let pic = Picture::from_reader(&mut Cursor::new(&embedded_bytes)).unwrap();
        tagged.primary_tag_mut().unwrap().push_picture(pic);
        tagged
            .save_to_path(&flac_path, WriteOptions::default())
            .unwrap();

        let source = choose_cover(&album_dir, Some(&flac_path), &[folder_jpg]);
        assert_eq!(source, CoverSource::Embedded(embedded_bytes));
    }

    #[test]
    fn track_cover_pixels_use_current_tracks_embedded_picture() {
        let dir = TestDir::new("track_cover_pixels");
        let cache_dir = dir.path.join("cache");
        let embedded_png = dir.path.join("embedded.png");
        write_png(&embedded_png, 300, 300, [230, 30, 20]);
        let embedded_bytes = fs::read(&embedded_png).unwrap();

        let flac_path = dir.path.join("01.flac");
        fs::copy("tests/fixtures/flac_16bit.flac", &flac_path).unwrap();
        let mut tagged = Probe::open(&flac_path).unwrap().read().unwrap();
        if tagged.primary_tag().is_none() {
            tagged.insert_tag(Tag::new(TagType::VorbisComments));
        }
        let pic = Picture::from_reader(&mut Cursor::new(&embedded_bytes)).unwrap();
        tagged.primary_tag_mut().unwrap().push_picture(pic);
        tagged
            .save_to_path(&flac_path, WriteOptions::default())
            .unwrap();

        let pixels =
            load_track_cover_pixels(&flac_path, &cache_dir).expect("embedded cover pixels");
        assert_eq!(pixels.len(), (THUMBNAIL_SIZE * THUMBNAIL_SIZE) as usize);
        assert!(pixels.iter().all(|p| p[0] > 200 && p[1] < 60 && p[2] < 60));

        let plain_path = dir.path.join("02.flac");
        fs::copy("tests/fixtures/flac_16bit.flac", &plain_path).unwrap();
        assert!(load_track_cover_pixels(&plain_path, &cache_dir).is_none());
    }

    #[test]
    fn corrupt_and_oversized_images_return_none_without_error() {
        let dir = TestDir::new("corrupt_and_large");
        let cache_dir = dir.path.join("cache");

        let corrupt_path = dir.path.join("cover.jpg");
        fs::write(&corrupt_path, b"not a valid jpeg at all").unwrap();
        let res = make_thumbnail(&CoverSource::File(corrupt_path), &cache_dir).unwrap();
        assert_eq!(res, None);

        // Large generated image (2000x1500) still scales cleanly to 384x384 without panicking.
        let large_path = dir.path.join("large.png");
        write_png(&large_path, 2000, 1500, [42, 42, 42]);
        let key = make_thumbnail(&CoverSource::File(large_path), &cache_dir)
            .unwrap()
            .unwrap();
        let out_path = cache_dir.join("art").join(format!("{key}.jpg"));
        let decoded = ImageReader::open(&out_path).unwrap().decode().unwrap();
        assert_eq!((decoded.width(), decoded.height()), (384, 384));
    }

    #[test]
    fn worker_updates_db_cover_key_and_leaves_placeholder_null() {
        let dir = TestDir::new("worker_db");
        let cache_dir = dir.path.join("cache");
        let mut conn = open_db(&dir.path).unwrap();

        let album_with_cover = dir.path.join("with_cover");
        let album_empty = dir.path.join("no_cover");
        fs::create_dir_all(&album_empty).unwrap();
        write_png(
            &album_with_cover.join("cover.png"),
            400,
            400,
            [100, 150, 200],
        );

        conn.execute(
            "INSERT INTO roots (path) VALUES (?1)",
            [dir.path.to_string_lossy().as_ref()],
        )
        .unwrap();
        let root_id: i64 = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO albums (root_id, path, title, track_count, duration_ms, added_at)
             VALUES (?1, ?2, 'With Cover', 0, 0, 0)",
            params![root_id, album_with_cover.to_string_lossy().as_ref()],
        )
        .unwrap();
        let id1 = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO albums (root_id, path, title, track_count, duration_ms, added_at)
             VALUES (?1, ?2, 'No Cover', 0, 0, 0)",
            params![root_id, album_empty.to_string_lossy().as_ref()],
        )
        .unwrap();
        let id2 = conn.last_insert_rowid();

        let generated = generate_album_thumbnails(&mut conn, &[id1, id2], &cache_dir).unwrap();
        assert_eq!(generated, 1);

        let key1: Option<String> = conn
            .query_row("SELECT cover_key FROM albums WHERE id = ?1", [id1], |r| {
                r.get(0)
            })
            .unwrap();
        let key2: Option<String> = conn
            .query_row("SELECT cover_key FROM albums WHERE id = ?1", [id2], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(key1.is_some());
        assert_eq!(key2, None);
    }
}
