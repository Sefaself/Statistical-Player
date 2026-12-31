//! Plays a real file through the player core in real time, with the audio thread's
//! own position updates, and checks that the play is counted.

use std::time::{Duration, Instant};

use statistical_player::audio::AudioThread;
use statistical_player::core::{PlayerCommand, PlayerCore, TrackItem};
use statistical_player::library::db::open_db;
use statistical_player::library::stats::StatsWriter;

/// Writes a silent 16-bit mono 48 kHz WAV.
fn write_wav(path: &std::path::Path, seconds: u32) {
    let data_len = 48_000 * 2 * seconds;
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&48_000u32.to_le_bytes());
    wav.extend_from_slice(&96_000u32.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.resize(wav.len() + data_len as usize, 0);
    std::fs::write(path, wav).unwrap();
}

#[test]
fn full_listen_is_counted_in_real_time() {
    let dir = std::env::temp_dir().join(format!("sp_play_count_rt_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("song.wav");
    write_wav(&file, 3);

    let conn = open_db(&dir).unwrap();
    conn.execute("INSERT INTO roots (path) VALUES ('/r')", [])
        .unwrap();
    conn.execute(
        "INSERT INTO albums (root_id, path, title, track_count, duration_ms, added_at)
         VALUES (1, '/r/a', 'A', 1, 3000, 0)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO tracks (album_id, album_index, path, file_size, mtime_ms, title, artist,
                             duration_ms, codec, sample_rate, channels, added_at)
         VALUES (1, 0, ?1, 1, 1, 'S', 'A', 3000, 'PCM', 48000, 1, 0)",
        [file.to_str().unwrap()],
    )
    .unwrap();

    let (audio, sink) = AudioThread::spawn_null(48_000).unwrap();
    let player = PlayerCore::spawn_with_stats(
        audio,
        Box::new(|| {}),
        Some(StatsWriter::spawn(dir.clone())),
    );
    let mut track = TrackItem::simple(0, file.clone());
    track.duration = Duration::from_secs(3);
    player
        .send(PlayerCommand::ReplaceQueue(vec![track]))
        .unwrap();

    // Consume audio at the speed a real device would.
    let start = Instant::now();
    let mut consumed = 0;
    while start.elapsed() < Duration::from_secs(5) && consumed < 48_000 * 3 {
        let due = (start.elapsed().as_secs_f64() * 48_000.0) as usize;
        consumed += sink.step(due.saturating_sub(consumed).min(4_800));
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(player); // Joins the core and flushes the stats writer.

    let events: i64 = conn
        .query_row("SELECT COUNT(*) FROM play_events", [], |r| r.get(0))
        .unwrap();
    assert_eq!(events, 1);
    let _ = std::fs::remove_dir_all(&dir);
}
