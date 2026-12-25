//! Automated tests for the audio engine, Symphonia source decoding, and NullSink.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use statistical_player::audio::AudioEngine;
use statistical_player::audio::AudioSource;
use statistical_player::audio::{CallbackShared, NullSink};

fn fixture_path() -> PathBuf {
    PathBuf::from("tests/fixtures/wav_16bit.wav")
}

#[test]
fn test_audio_source_probe_and_read() {
    let wav_path = fixture_path();
    assert!(wav_path.exists(), "Expected fixture wav_16bit.wav to exist");

    let mut source = AudioSource::open(&wav_path).expect("Failed to open AudioSource");
    let meta = source.metadata();

    assert_eq!(meta.sample_rate, 44100);
    assert_eq!(meta.channels, 2);
    assert!(meta.duration.is_some());

    let mut buffer = vec![0.0_f32; 1024];
    let read = source.read_stereo(&mut buffer).expect("read_stereo failed");

    assert!(read > 0);
    assert_eq!(read % 2, 0, "Stereo samples must be read in pairs");

    // Verify samples are non-zero
    let has_non_zero = buffer[..read].iter().any(|&s| s.abs() > 0.01);
    assert!(
        has_non_zero,
        "Expected decoded audio samples to be non-zero"
    );
}

#[test]
fn test_audio_engine_with_null_sink() {
    let wav_path = fixture_path();

    let (mut engine, null_sink) = AudioEngine::new_null(44100);

    let meta = engine
        .load_file(&wav_path)
        .expect("Failed to load file into engine");
    assert_eq!(meta.sample_rate, 44100);

    // Initial position is 0
    assert_eq!(engine.position(), Duration::ZERO);

    // Step null sink forward by 4410 frames (~100ms)
    let stepped = null_sink.step(4410);
    assert_eq!(stepped, 4410);

    // Position advances accurately
    let pos = engine.position();
    assert!(
        pos.as_millis() >= 90 && pos.as_millis() <= 110,
        "Position was {:?}",
        pos
    );

    // Peak levels reflect non-zero playback
    assert!(engine.peak_left() > 0.0);
    assert!(engine.peak_right() > 0.0);

    // Volume quadratic mapping: 0.5 slider position -> 0.25 gain
    engine.set_volume(0.5);
    let shared = null_sink.shared();
    let gain = shared.volume_gain();
    assert!((gain - 0.25).abs() < 1e-4, "Gain was {}", gain);

    // Test seek
    engine
        .seek(Duration::from_millis(500))
        .expect("Seek failed");
    let seek_pos = engine.position();
    assert!(seek_pos.as_millis() >= 490 && seek_pos.as_millis() <= 510);
}

#[test]
fn test_ogg_vorbis_pipeline_decoding() {
    for fixture in &["vorbis_44100.ogg", "vorbis_48000.ogg"] {
        let ogg_path = PathBuf::from("tests/fixtures").join(fixture);
        let (mut engine, _null_sink) = AudioEngine::new_null(44100);

        let meta = engine
            .load_file(&ogg_path)
            .unwrap_or_else(|e| panic!("Failed to load {fixture} into engine: {e}"));

        assert_eq!(meta.codec_name, "Vorbis");
        assert!(
            engine.frames_written() > 0,
            "{fixture} wrote 0 frames into engine"
        );

        let mut buf = vec![0.0_f32; 1024];
        let mut source = AudioSource::open(&ogg_path)
            .unwrap_or_else(|e| panic!("Failed to open AudioSource for {fixture}: {e}"));
        let read = source
            .read_stereo(&mut buf)
            .unwrap_or_else(|e| panic!("read_stereo failed for {fixture}: {e}"));
        assert!(
            read > 0,
            "AudioSource::read_stereo produced 0 frames for {fixture}"
        );
    }
}

#[test]
fn test_engine_resampling_output_frame_counts() {
    let fixture = PathBuf::from("tests/fixtures/flac_16bit.flac");
    assert!(fixture.exists(), "flac_16bit.flac fixture must exist");

    for &dev_rate in &[44100_u32, 48000_u32, 96000_u32] {
        let (mut engine, null_sink) = AudioEngine::new_null(dev_rate);
        let meta = engine
            .load_file(&fixture)
            .unwrap_or_else(|e| panic!("Failed to load fixture at {dev_rate} Hz: {e}"));

        let duration = meta
            .duration
            .expect("Fixture must have known duration")
            .as_secs_f64();
        let expected_frames = duration * dev_rate as f64;

        // Play to completion using null sink
        let mut loop_count = 0;
        while !engine.is_track_ended() {
            engine.fill_buffer();
            null_sink.step(1024);
            loop_count += 1;
            assert!(
                loop_count < 100_000,
                "Playback loop exceeded safety limit without ending at {dev_rate} Hz"
            );
        }

        let output_frames = engine.frames_written() as f64;
        let diff = (output_frames - expected_frames).abs() / expected_frames;
        assert!(
            diff < 0.01,
            "At {dev_rate} Hz: expected ~{expected_frames:.0} frames, got {output_frames:.0} (diff: {:.2}%)",
            diff * 100.0
        );
    }
}

fn write_wav_pcm16(
    path: &std::path::Path,
    sample_rate: u32,
    duration_secs: f32,
    freq_hz: f32,
    amp: f32,
) {
    let total_frames = (sample_rate as f32 * duration_secs) as usize;
    let data_bytes = (total_frames * 2 * 2) as u32;
    let mut bytes = Vec::with_capacity(44 + data_bytes as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    bytes.extend_from_slice(b"WAVE");
    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes()); // PCM chunk size
    bytes.extend_from_slice(&1_u16.to_le_bytes()); // PCM format
    bytes.extend_from_slice(&2_u16.to_le_bytes()); // stereo
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    bytes.extend_from_slice(&(sample_rate * 4).to_le_bytes());
    bytes.extend_from_slice(&4_u16.to_le_bytes());
    bytes.extend_from_slice(&16_u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_bytes.to_le_bytes());

    for i in 0..total_frames {
        let t = i as f32 / sample_rate as f32;
        let sample = if amp > 0.0 {
            (2.0 * std::f32::consts::PI * freq_hz * t).sin() * amp
        } else {
            0.0
        };
        let s16 = (sample * 32767.0).clamp(-32768.0, 32767.0) as i16;
        bytes.extend_from_slice(&s16.to_le_bytes());
        bytes.extend_from_slice(&s16.to_le_bytes());
    }
    std::fs::write(path, bytes).expect("Failed to write test WAV");
}

#[test]
fn test_no_stale_audio_after_natural_ends_and_flush() {
    let tmp = std::env::temp_dir().join("stat_player_stale_audio_test");
    let _ = std::fs::create_dir_all(&tmp);
    let short_wav = tmp.join("short.wav");
    let loud_wav = tmp.join("loud_old.wav");
    let silent_wav = tmp.join("silent_new.wav");

    write_wav_pcm16(&short_wav, 44100, 0.5, 440.0, 0.5);
    write_wav_pcm16(&loud_wav, 44100, 2.0, 100.0, 0.8);
    write_wav_pcm16(&silent_wav, 44100, 1.0, 0.0, 0.0);

    let (mut engine, null_sink) = AudioEngine::new_null(44100);

    // 1. Play 3 short tracks to their natural end (including 200ms drain tail)
    for _ in 0..3 {
        engine.load_file(&short_wav).expect("load short");
        while !engine.is_track_ended() {
            engine.fill_buffer();
            null_sink.step(1024);
        }
    }

    // 2. Load a long loud track and let the 1.5s ring buffer fill
    engine.load_file(&loud_wav).expect("load loud");
    engine.fill_buffer();

    // 3. Immediately switch to a silent track (flush)
    engine.load_file(&silent_wav).expect("load silent");

    // 4. Step NullSink and assert NO old loud audio survived the flush
    let mut max_peak = 0.0_f32;
    for _ in 0..20 {
        null_sink.step(1024);
        max_peak = max_peak.max(engine.peak_left()).max(engine.peak_right());
    }

    let _ = std::fs::remove_dir_all(&tmp);

    assert!(
        max_peak < 0.001,
        "Stale audio from previous track survived flush! max_peak = {max_peak}"
    );
}

#[test]
fn test_seek_fade_prevents_click_on_loud_sine() {
    let tmp = std::env::temp_dir().join("stat_player_seek_fade_test");
    let _ = std::fs::create_dir_all(&tmp);
    let sine_wav = tmp.join("loud_440.wav");
    write_wav_pcm16(&sine_wav, 44100, 3.0, 440.0, 0.95);

    let (mut engine, null_sink) = AudioEngine::new_null(44100);
    engine.load_file(&sine_wav).expect("load loud_440");

    // Render 1024 frames before seek
    let mut before_buf = vec![0.0_f32; 1024 * 2];
    null_sink.step_into(&mut before_buf);
    let last_before = before_buf[before_buf.len() - 2];

    // Seek to 1.234s (random phase jump in 440 Hz sine)
    engine
        .seek(Duration::from_millis(1234))
        .expect("seek failed");

    // Render 2048 frames across the flush fade-out + discard + fade-in (keeping buffer fed)
    let mut after_buf = vec![0.0_f32; 2048 * 2];
    for chunk in after_buf.chunks_mut(512 * 2) {
        engine.fill_buffer();
        null_sink.step_into(chunk);
    }

    let _ = std::fs::remove_dir_all(&tmp);

    // Measure largest sample-to-sample jump on left channel across the boundary and entire transition
    let mut max_jump = (after_buf[0] - last_before).abs();
    for i in 1..2048 {
        let jump = (after_buf[i * 2] - after_buf[(i - 1) * 2]).abs();
        if jump > max_jump {
            max_jump = jump;
        }
    }

    // Without fade, seeking a 0.95-amplitude 440 Hz sine can jump up to ~1.9.
    // With 10ms linear fade-out + fade-in, max step-to-step delta stays well below 0.12.
    assert!(
        max_jump < 0.12,
        "Click detected across seek! max sample-to-sample jump = {max_jump}"
    );
}

#[test]
fn test_fade_in_waits_for_new_audio_after_seek_gap() {
    // Reproduces the seek window where the callback drains the old buffer before the
    // decoder has refilled it. The fade-in must not run during that silence, otherwise
    // the first new sample already plays at full gain and clicks.
    let sample_rate = 48_000;
    let capacity = (1.5 * sample_rate as f64 * 2.0) as usize;
    let (mut producer, consumer) = rtrb::RingBuffer::new(capacity);
    let shared = Arc::new(CallbackShared::default());
    let sink = NullSink::new(consumer, Arc::clone(&shared), sample_rate);

    // Old audio: 1024 loud frames in the ring buffer.
    let old_frames = 1024_u64;
    for _ in 0..old_frames * 2 {
        let _ = producer.push(0.9);
    }

    // A seek publishes discard_target = frames written (the end of the old audio).
    shared.discard_target.store(old_frames, Ordering::Release);

    // Callback runs while the seek is still refilling: fades out old audio, discards
    // the rest, then renders silence because the producer has not pushed new frames yet.
    let mut gap_buf = vec![0.0_f32; 2048 * 2];
    sink.step_into(&mut gap_buf);

    // New audio arrives only now.
    for _ in 0..480 * 2 {
        let _ = producer.push(0.9);
    }

    let mut after = vec![0.0_f32; 480 * 2];
    sink.step_into(&mut after);

    let first_new_sample = after[0].abs();
    assert!(
        first_new_sample < 0.05,
        "New audio after a seek gap must fade in from silence, first sample = {first_new_sample}"
    );

    let last_new_sample = after[after.len() - 2].abs();
    assert!(
        last_new_sample > 0.85,
        "Fade-in should reach full gain after 10 ms, last sample = {last_new_sample}"
    );
}

fn write_underrun_track(name: &str, duration_secs: f32) -> PathBuf {
    let tmp = std::env::temp_dir().join("stat_player_underrun_test");
    let _ = std::fs::create_dir_all(&tmp);
    let path = tmp.join(name);
    write_wav_pcm16(&path, 44100, duration_secs, 440.0, 0.5);
    path
}

fn capacity_frames_44k() -> usize {
    statistical_player::audio::engine::ring_buffer_capacity(44100) / 2
}

#[test]
fn test_no_underruns_while_paused_for_a_minute() {
    let wav = write_underrun_track("paused.wav", 10.0);
    let (mut engine, sink) = AudioEngine::new_null(44100);
    engine.load_file(&wav).expect("load");
    engine.play().expect("play");

    engine.pause().expect("pause");
    let mut buf = vec![0.0_f32; 1024 * 2];
    // Render one block so the 10 ms fade-out completes.
    sink.step_into(&mut buf);
    let buffered_after_fade = engine.buffered_frames();
    let position_after_fade = engine.position();

    // ~60 s of callbacks at 44.1 kHz.
    for _ in 0..2580 {
        sink.step_into(&mut buf);
    }

    assert_eq!(
        engine.buffered_frames(),
        buffered_after_fade,
        "paused audio should stay buffered"
    );
    assert_eq!(
        engine.position(),
        position_after_fade,
        "position must not advance while paused"
    );
    assert_eq!(
        engine.underruns(),
        0,
        "paused callbacks counted as underruns"
    );
}

#[test]
fn test_no_underruns_while_stopped() {
    let wav = write_underrun_track("stopped.wav", 10.0);
    let (mut engine, sink) = AudioEngine::new_null(44100);
    engine.load_file(&wav).expect("load");
    engine.play().expect("play");

    let mut buf = vec![0.0_f32; 1024 * 2];
    sink.step_into(&mut buf);

    // AudioCommand::Stop does pause + flush.
    engine.pause().expect("pause");
    engine.flush();

    for _ in 0..120 {
        sink.step_into(&mut buf);
    }
    assert_eq!(
        engine.underruns(),
        0,
        "stopped callbacks counted as underruns"
    );
}

#[test]
fn test_no_underruns_normal_playback_to_end() {
    let wav = write_underrun_track("to_end.wav", 1.0);
    let (mut engine, sink) = AudioEngine::new_null(44100);
    engine.load_file(&wav).expect("load");
    engine.play().expect("play");

    while !engine.is_track_ended() {
        engine.fill_buffer();
        sink.step(1024);
    }

    assert_eq!(
        engine.underruns(),
        0,
        "normal playback (including the drain tail) counted as underruns"
    );
}

#[test]
fn test_no_underruns_after_seek_and_track_change() {
    let a = write_underrun_track("seek_a.wav", 10.0);
    let b = write_underrun_track("seek_b.wav", 10.0);
    let (mut engine, sink) = AudioEngine::new_null(44100);
    let mut buf = vec![0.0_f32; 4096 * 2];

    engine.load_file(&a).expect("load a");
    engine.play().expect("play");
    sink.step_into(&mut buf);

    engine
        .seek(Duration::from_secs(3))
        .expect("seek while playing");
    for _ in 0..20 {
        // Mirror the audio thread: render, then refill once there is free space.
        sink.step_into(&mut buf);
        engine.fill_buffer();
    }
    assert_eq!(
        engine.underruns(),
        0,
        "seek while playing counted as an underrun"
    );

    engine.load_file(&b).expect("load b (track change)");
    for _ in 0..20 {
        sink.step_into(&mut buf);
        engine.fill_buffer();
    }
    assert_eq!(engine.underruns(), 0, "track change counted as an underrun");

    engine.pause().expect("pause");
    engine
        .seek(Duration::from_secs(2))
        .expect("seek while paused");
    for _ in 0..20 {
        // Fade-discards the old audio, then stays silent while paused.
        sink.step_into(&mut buf);
    }
    assert_eq!(
        engine.underruns(),
        0,
        "seek while paused counted as an underrun"
    );
}

#[test]
fn test_underruns_count_once_per_starvation_episode() {
    let wav = write_underrun_track("episode.wav", 10.0);
    let (mut engine, sink) = AudioEngine::new_null(44100);
    let capacity_frames = capacity_frames_44k();

    engine.load_file(&wav).expect("load");
    engine.play().expect("play");

    // Drain the whole ring buffer while the decoder is not refilling it.
    sink.step(capacity_frames + 2048);
    assert_eq!(
        engine.underruns(),
        1,
        "one starvation episode must count exactly once"
    );
    sink.step(2048);
    assert_eq!(
        engine.underruns(),
        1,
        "the same starvation episode must not count again"
    );

    // The decoder recovers: the next real frame ends the episode.
    engine.fill_buffer();
    sink.step(1024);
    assert_eq!(engine.underruns(), 1);

    // A second starvation is a second episode.
    sink.step(capacity_frames + 2048);
    assert_eq!(
        engine.underruns(),
        2,
        "two starvation episodes must count twice"
    );
}

#[test]
fn test_resume_after_pause_continues_without_skipping() {
    let wav = write_underrun_track("resume.wav", 10.0);
    let (mut engine, sink) = AudioEngine::new_null(44100);

    engine.load_file(&wav).expect("load");
    engine.play().expect("play");
    let mut buf = vec![0.0_f32; 1024 * 2];
    sink.step_into(&mut buf);

    engine.pause().expect("pause");
    // Finish the fade-out, then hold paused for a long time.
    sink.step_into(&mut buf);
    let paused_position = engine.position();
    for _ in 0..2580 {
        sink.step_into(&mut buf);
    }
    assert_eq!(
        engine.position(),
        paused_position,
        "position moved while paused"
    );
    assert_eq!(
        engine.underruns(),
        0,
        "paused callbacks counted as underruns"
    );

    // Resume: one rendered block should advance the position by only that block,
    // not by the ~1.5 s buffer that was previously drained while paused.
    engine.play().expect("resume");
    sink.step_into(&mut buf);
    let advance = engine.position().saturating_sub(paused_position);
    assert!(
        advance <= Duration::from_millis(30),
        "resume skipped ahead by {advance:?} instead of ~one 1024-frame block plus 10 ms fade"
    );
    assert_eq!(
        engine.underruns(),
        0,
        "resuming from a buffered pause should not starve"
    );
}
