//! Pure album rules: track ordering and album metadata derivation.
//!
//! No database, no filesystem I/O, and no UI dependencies.
//! Strings are NFC-normalized for comparison and sort keys only;
//! original paths are preserved untouched.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::Path;
use unicode_normalization::UnicodeNormalization;

/// Minimal track fields needed to compute track order inside an album.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackOrderInput<'a> {
    pub path: &'a Path,
    pub disc_no: Option<u32>,
    pub track_no: Option<u32>,
}

/// Minimal track metadata needed to derive album-level title, artist, and year.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlbumTrackMeta<'a> {
    pub album: Option<&'a str>,
    pub album_artist: Option<&'a str>,
    pub artist: Option<&'a str>,
    pub year: Option<u32>,
}

/// Derived album-level metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumMetadata {
    pub title: String,
    pub artist: String,
    pub year: Option<u32>,
}

/// Normalizes a string to Unicode NFC for comparison and sort keys.
fn to_nfc(s: &str) -> String {
    s.nfc().collect()
}

/// Compares two strings case-insensitively and numerically on ASCII digit runs.
///
/// Assumes callers have already NFC-normalized inputs when Unicode equivalence
/// is required (for example, macOS NFD vs NFC filenames).
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let mut ia = a.char_indices().peekable();
    let mut ib = b.char_indices().peekable();

    while let (Some(&(pos_a, ca)), Some(&(pos_b, cb))) = (ia.peek(), ib.peek()) {
        if ca.is_ascii_digit() && cb.is_ascii_digit() {
            let start_a = pos_a;
            let mut end_a = pos_a;
            while let Some(&(p, c)) = ia.peek() {
                if c.is_ascii_digit() {
                    end_a = p + c.len_utf8();
                    ia.next();
                } else {
                    break;
                }
            }

            let start_b = pos_b;
            let mut end_b = pos_b;
            while let Some(&(p, c)) = ib.peek() {
                if c.is_ascii_digit() {
                    end_b = p + c.len_utf8();
                    ib.next();
                } else {
                    break;
                }
            }

            let num_a = &a[start_a..end_a];
            let num_b = &b[start_b..end_b];
            let trimmed_a = num_a.trim_start_matches('0');
            let trimmed_b = num_b.trim_start_matches('0');

            match trimmed_a.len().cmp(&trimmed_b.len()) {
                Ordering::Equal => match trimmed_a.cmp(trimmed_b) {
                    Ordering::Equal => match num_a.len().cmp(&num_b.len()) {
                        Ordering::Equal => continue,
                        non_eq => return non_eq,
                    },
                    non_eq => return non_eq,
                },
                non_eq => return non_eq,
            }
        } else {
            ia.next();
            ib.next();
            let ord = ca.to_lowercase().cmp(cb.to_lowercase());
            if ord != Ordering::Equal {
                return ord;
            }
        }
    }

    ia.peek().is_some().cmp(&ib.peek().is_some())
}

/// Returns the indices of `tracks` sorted by album track order:
/// 1. `disc_no` (missing counts as 1)
/// 2. `track_no` (missing sorts after numbered tracks)
/// 3. Case-insensitive, numeric-aware filename order (NFC-normalized for comparison)
pub fn sort_track_indices(tracks: &[TrackOrderInput<'_>]) -> Vec<usize> {
    // Precompute NFC-normalized filenames once so sorting does not re-normalize
    // on every comparison.
    let keys: Vec<(u32, u32, String)> = tracks
        .iter()
        .map(|t| {
            let disc = t.disc_no.unwrap_or(1);
            let track = t.track_no.unwrap_or(u32::MAX);
            let name = t
                .path
                .file_name()
                .map(|n| n.to_string_lossy())
                .unwrap_or_default();
            (disc, track, to_nfc(&name))
        })
        .collect();

    let mut indices: Vec<usize> = (0..tracks.len()).collect();
    indices.sort_by(|&i, &j| {
        let (da, ta, ref na) = keys[i];
        let (db, tb, ref nb) = keys[j];
        da.cmp(&db)
            .then_with(|| ta.cmp(&tb))
            .then_with(|| natural_cmp(na, nb))
    });
    indices
}

/// Derives the album title: the `Album` tag if at least 80% of tracks share the
/// same non-empty value (compared in NFC), otherwise `folder_name`.
pub fn derive_album_title(tracks: &[AlbumTrackMeta<'_>], folder_name: &str) -> String {
    let total = tracks.len();
    if total == 0 {
        return folder_name.to_string();
    }

    let mut counts: HashMap<String, usize> = HashMap::new();
    for track in tracks {
        if let Some(raw) = track.album {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let normalized = to_nfc(trimmed);
                *counts.entry(normalized).or_insert(0) += 1;
            }
        }
    }

    // 80% threshold using exact integer math: count / total >= 4 / 5.
    if let Some((title, count)) = counts.into_iter().max_by_key(|(_, c)| *c)
        && count * 5 >= total * 4
    {
        return title;
    }

    folder_name.to_string()
}

/// Returns `Some(value)` if every track has a non-empty value for the field
/// selected by `get_field` and all NFC-normalized values match.
fn consistent_tag<'a, F>(tracks: &[AlbumTrackMeta<'a>], get_field: F) -> Option<String>
where
    F: Fn(&AlbumTrackMeta<'a>) -> Option<&'a str>,
{
    let mut expected: Option<String> = None;
    for track in tracks {
        let raw = get_field(track)?.trim();
        if raw.is_empty() {
            return None;
        }
        let normalized = to_nfc(raw);
        match &expected {
            None => expected = Some(normalized),
            Some(first) if first == &normalized => {}
            Some(_) => return None,
        }
    }
    expected
}

/// Derives the album artist: consistent `Album Artist`, else consistent `Artist`,
/// else `"Various Artists"`.
pub fn derive_album_artist(tracks: &[AlbumTrackMeta<'_>]) -> String {
    if tracks.is_empty() {
        return "Various Artists".to_string();
    }

    if let Some(album_artist) = consistent_tag(tracks, |t| t.album_artist) {
        return album_artist;
    }
    if let Some(artist) = consistent_tag(tracks, |t| t.artist) {
        return artist;
    }
    "Various Artists".to_string()
}

/// Derives the album year: the earliest year only if all tracks agree on the
/// same non-empty year, otherwise `None`.
pub fn derive_album_year(tracks: &[AlbumTrackMeta<'_>]) -> Option<u32> {
    let first = tracks.first()?.year?;
    if tracks.iter().all(|t| t.year == Some(first)) {
        Some(first)
    } else {
        None
    }
}

/// Derives title, artist, and year for an album from its tracks and folder name.
pub fn derive_album_metadata(tracks: &[AlbumTrackMeta<'_>], folder_name: &str) -> AlbumMetadata {
    AlbumMetadata {
        title: derive_album_title(tracks, folder_name),
        artist: derive_album_artist(tracks),
        year: derive_album_year(tracks),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn make_meta<'a>(
        album: Option<&'a str>,
        album_artist: Option<&'a str>,
        artist: Option<&'a str>,
        year: Option<u32>,
    ) -> AlbumTrackMeta<'a> {
        AlbumTrackMeta {
            album,
            album_artist,
            artist,
            year,
        }
    }

    #[test]
    fn empty_input_behaves_cleanly() {
        assert!(sort_track_indices(&[]).is_empty());
        assert_eq!(derive_album_title(&[], "My Folder"), "My Folder");
        assert_eq!(derive_album_artist(&[]), "Various Artists");
        assert_eq!(derive_album_year(&[]), None);

        let meta = derive_album_metadata(&[], "Empty Album");
        assert_eq!(
            meta,
            AlbumMetadata {
                title: "Empty Album".to_string(),
                artist: "Various Artists".to_string(),
                year: None,
            }
        );
    }

    #[test]
    fn multi_disc_and_missing_disc_defaults_to_one() {
        let p_d2_t1 = PathBuf::from("/music/album/d2t1.flac");
        let p_none_t2 = PathBuf::from("/music/album/t2.flac");
        let p_d1_t1 = PathBuf::from("/music/album/d1t1.flac");
        let p_d2_t2 = PathBuf::from("/music/album/d2t2.flac");

        let inputs = [
            TrackOrderInput {
                path: &p_d2_t1,
                disc_no: Some(2),
                track_no: Some(1),
            },
            TrackOrderInput {
                path: &p_none_t2,
                disc_no: None, // counts as disc 1
                track_no: Some(2),
            },
            TrackOrderInput {
                path: &p_d1_t1,
                disc_no: Some(1),
                track_no: Some(1),
            },
            TrackOrderInput {
                path: &p_d2_t2,
                disc_no: Some(2),
                track_no: Some(2),
            },
        ];

        let order = sort_track_indices(&inputs);
        let ordered_paths: Vec<&Path> = order.iter().map(|&i| inputs[i].path).collect();
        assert_eq!(
            ordered_paths,
            vec![
                p_d1_t1.as_path(),
                p_none_t2.as_path(),
                p_d2_t1.as_path(),
                p_d2_t2.as_path(),
            ]
        );
    }

    #[test]
    fn missing_track_numbers_and_natural_sort() {
        let p_10 = PathBuf::from("/music/album/Track 10.mp3");
        let p_2 = PathBuf::from("/music/album/track 2.mp3");
        let p_1 = PathBuf::from("/music/album/Track 1.mp3");
        let p_numbered = PathBuf::from("/music/album/Zeta.mp3");

        let inputs = [
            TrackOrderInput {
                path: &p_10,
                disc_no: None,
                track_no: None,
            },
            TrackOrderInput {
                path: &p_2,
                disc_no: None,
                track_no: None,
            },
            TrackOrderInput {
                path: &p_numbered,
                disc_no: None,
                track_no: Some(1),
            },
            TrackOrderInput {
                path: &p_1,
                disc_no: None,
                track_no: None,
            },
        ];

        let order = sort_track_indices(&inputs);
        let ordered_paths: Vec<&Path> = order.iter().map(|&i| inputs[i].path).collect();
        assert_eq!(
            ordered_paths,
            vec![
                p_numbered.as_path(),
                p_1.as_path(),
                p_2.as_path(),
                p_10.as_path(),
            ]
        );
    }

    #[test]
    fn title_eighty_percent_rule_at_79_and_80() {
        let mut tracks_79 = Vec::with_capacity(100);
        for i in 0..100 {
            if i < 79 {
                tracks_79.push(make_meta(Some("Shared Album"), None, None, None));
            } else {
                tracks_79.push(make_meta(Some("Other Album"), None, None, None));
            }
        }
        assert_eq!(
            derive_album_title(&tracks_79, "Compilation Folder"),
            "Compilation Folder"
        );

        let mut tracks_80 = Vec::with_capacity(100);
        for i in 0..100 {
            if i < 80 {
                tracks_80.push(make_meta(Some("Shared Album"), None, None, None));
            } else {
                tracks_80.push(make_meta(Some("Other Album"), None, None, None));
            }
        }
        assert_eq!(
            derive_album_title(&tracks_80, "Compilation Folder"),
            "Shared Album"
        );
    }

    #[test]
    fn artist_and_year_rules() {
        let aa_tracks = [
            make_meta(None, Some("Album Artist"), Some("Feat A"), Some(2020)),
            make_meta(None, Some("Album Artist"), Some("Feat B"), Some(2020)),
        ];
        assert_eq!(derive_album_artist(&aa_tracks), "Album Artist");
        assert_eq!(derive_album_year(&aa_tracks), Some(2020));

        let artist_tracks = [
            make_meta(None, None, Some("Solo Artist"), Some(2020)),
            make_meta(None, None, Some("Solo Artist"), Some(2021)),
        ];
        assert_eq!(derive_album_artist(&artist_tracks), "Solo Artist");
        assert_eq!(derive_album_year(&artist_tracks), None);

        let mixed_tracks = [
            make_meta(None, None, Some("Artist A"), Some(2020)),
            make_meta(None, None, Some("Artist B"), None),
        ];
        assert_eq!(derive_album_artist(&mixed_tracks), "Various Artists");
        assert_eq!(derive_album_year(&mixed_tracks), None);
    }

    #[test]
    fn nfd_and_nfc_accents_match_and_preserve_paths() {
        // NFD: 'e' + combining grave accent (U+0300)
        let nfd_album = "Caffe\u{0300} Italia";
        // NFC: precomposed 'è' (U+00E8)
        let nfc_album = "Caff\u{00e8} Italia";

        let tracks = [
            make_meta(Some(nfd_album), Some("Lucio Battisti"), None, Some(1972)),
            make_meta(Some(nfc_album), Some("Lucio Battisti"), None, Some(1972)),
        ];
        let meta = derive_album_metadata(&tracks, "Fallback");
        assert_eq!(meta.title, nfc_album);
        assert_eq!(meta.artist, "Lucio Battisti");
        assert_eq!(meta.year, Some(1972));

        // Filename sorting: NFD "Caffè 2.flac" vs NFC "Caffè 10.flac",
        // keeping original path bytes intact.
        let p_nfd = PathBuf::from(format!("/music/{nfd_album} 2.flac"));
        let p_nfc = PathBuf::from(format!("/music/{nfc_album} 10.flac"));
        let inputs = [
            TrackOrderInput {
                path: &p_nfc,
                disc_no: None,
                track_no: None,
            },
            TrackOrderInput {
                path: &p_nfd,
                disc_no: None,
                track_no: None,
            },
        ];
        let order = sort_track_indices(&inputs);
        assert_eq!(order, vec![1, 0]);
        assert_eq!(inputs[order[0]].path, p_nfd.as_path());
        assert_eq!(inputs[order[1]].path, p_nfc.as_path());
    }
}
