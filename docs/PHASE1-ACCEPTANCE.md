# Phase 1 Acceptance Checklist (v0.1 — Core Playback Beta)

Acceptance criteria from `docs/ROADMAP.md` Section 19, classified by verification method: **automated test** (exact test names) or **by hand** (exact steps for the owner).

---

## 1. Library Audit Tool & Compilation Folder Report
- **Automated test**:
  - `audit_tests::test_supported_audio_extensions` — verifies extension filtering (`.mp3`, `.m4a`, `.flac`, `.wav`, `.ogg`, `.alac`).
  - `audit_tests::test_audit_fixtures_directory` — runs the audit pipeline on `tests/fixtures/`, verifying codec counts, AAC profile detection, and failure reporting on `empty.mp3` and `truncated.mp3`.
- **By hand**:
  1. Run `cargo run -- audit <path-to-compilation-folder>`.
  2. Inspect `docs/audit-report.md` to confirm codec, sample rate, bit depth, AAC audio object type, and any unsupported/corrupt files are listed.

---

## 2. Folder Loading Speed & UI Responsiveness (2,670-Track Target)
- **Automated test**:
  - `loader_tests::test_natural_cmp_numeric_and_case_insensitive` — natural filename sorting (`Track 2` before `Track 10`).
  - `loader_tests::test_sort_tracks_ordering_disc_track_filename` — ordering by folder, disc (`missing = 1`), track number, then natural filename.
  - `loader_tests::test_loader_corrupt_file_skipped_and_nested_folders` — skips corrupt files (counting them) and hidden directories while scanning nested folders.
  - `loader_tests::test_loader_empty_folder` — emits `Done` cleanly with 0 tracks on an empty folder.
- **By hand**:
  1. Benchmark the background scanner: `cargo run -- scan <path-to-2670-compilation>`.
  2. Confirm **Time to first batch** is under **2 seconds** and **Total time** is under **30 seconds**.
  3. Launch `cargo run`, open or drag-and-drop the compilation folder, and confirm rows appear progressively while `"Loading N tracks..."` is shown and the window stays responsive (scrolling/resizing never freezes).
  4. Close and reopen the app: confirm the last opened folder reloads automatically on startup without auto-playing.

---

## 3. Format Playback, Resampling & Format Line
- **Automated test**:
  - `audio_pipeline_tests::test_audio_source_probe_and_read` — probes and decodes stereo `f32` PCM.
  - `audio_pipeline_tests::test_ogg_vorbis_pipeline_decoding` — decodes 44.1 kHz and 48 kHz Vorbis `.ogg` fixtures through the engine.
  - `audio_pipeline_tests::test_engine_resampling_output_frame_counts` — verifies output frame counts at 44,100, 48,000, and 96,000 Hz within 1%.
  - `resampler_tests::test_equal_rate_bit_identical` — passthrough mode is bit-identical when source and device rates match.
  - `resampler_tests::test_resampler_frame_count_and_pitch` — verifies 440 Hz sine pitch accuracy and output frame count across 44.1/48 kHz → 44.1/48/192 kHz.
  - `ui::control_bar::tests::test_format_track_line` — verifies `FLAC 16-bit`, `AAC 256 kbps`, `MP3 320 kbps`, and codec-only fallback.
- **By hand**:
  1. Play one **MP3**, one **AAC M4A**, one **FLAC 16-bit 44.1 kHz**, and one **FLAC 24-bit 96 kHz** track in the GUI.
  2. Confirm clean audio without pitch shift or distortion, and confirm the format line under the artist matches each file (e.g. `FLAC 16-bit`, `FLAC 24-bit`, `AAC 256 kbps`, `MP3 320 kbps`).

---

## 4. Transport Controls, Queue Logic & Click-Free Transitions
- **Automated test**:
  - `realtime_safety_tests::test_audio_callback_zero_allocations` — verifies zero heap allocations across `f32`, `i16`, `i32`, underrun, discard/flush, drain tail, and flush fade-out/fade-in paths.
  - `audio_pipeline_tests::test_no_stale_audio_after_natural_ends_and_flush` — plays 3 tracks to natural EOF, fills buffer with a loud tone, flushes to silence, and asserts zero stale audio leaks.
  - `audio_pipeline_tests::test_seek_fade_prevents_click_on_loud_sine` — verifies 10 ms linear fade-out/fade-in prevents sample jumps across a seek.
  - `audio_thread_tests::test_audio_thread_load_play_reach_end`, `test_audio_thread_stale_generation_ignored`, `test_audio_thread_seek`, `test_audio_thread_pause_and_resume`, `test_audio_thread_load_failed`, `test_audio_thread_status_device_rate_and_buffer_fill`.
  - `player_core_tests::test_core_queue_advances_and_stops_on_repeat_off`, `test_core_repeat_track`, `test_core_repeat_queue`, `test_core_randomize_keeps_current`, `test_core_auto_advance_skips_failed_track`, `test_core_explicit_play_stays_stopped_on_failure`, `test_core_stop_preserves_queue`, `test_core_stale_track_ended_ignored`.
- **By hand**:
  1. Double-click a row in the middle of the queue, then test **Stop**, **Restart**, **Previous**, **Play/Pause**, **Next**, **Randomize**, **Repeat** (`Off` → `Queue` → `Track`), **Mute/Unmute**, and dragging the **Seek** and **Volume** sliders.
  2. Confirm there are no clicks or pops on seek, pause/resume, or track changes, and no brief burst of old-track audio when skipping.
  3. Resize the window to ~900 px and check with both short and very long titles that the 7 transport buttons stay horizontally centered and aligned without overlap.

---

## 5. One-Hour Playback Soak Test & CPU Budget
- **By hand**:
  1. Build and run the release binary: `cargo run --release`.
  2. Open your biggest music folder (e.g. the 2,670-track compilation) and start playback.
  3. Set **Repeat = Queue** (click Repeat once so the icon highlights in accent color).
  4. Press **F12** to open the debug overlay and note the initial **Underruns** (`0`), **Buffer fill**, **Device rate**, and **Repaints/sec**. Press **F12** again if you want to test normal idle repainting during the run.
  5. Open **Windows Task Manager** (`Ctrl+Shift+Esc`) → find `statistical-player.exe` → record **start Memory (MB)** and **CPU %**.
  6. Let the player run continuously for **1 hour** (do not close or pause).
  7. At the 1-hour mark, press **F12** and record:
     - **Underruns**: target `0`.
     - **End Memory (MB)** in Task Manager: target flat (no steady growth over the hour).
     - **CPU %** in Task Manager: target `< 4%` of one core while playing.

---

## 6. Cross-Platform Build (macOS)
- **By hand**:
  1. On your MacBook, clone/pull the repository and run `cargo test` and `cargo run --release`.
  2. Open a folder and play a file to confirm CoreAudio output, font rendering, and native folder dialog work cleanly.
