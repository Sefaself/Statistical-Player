# Changelog

## v0.4.0 (2026-12-27), early beta

### Added
- New layout of rounded blocks, with the Geist font.
- Control bar tinted by the current track's cover art, with a cover thumbnail.
- Draggable splitter between the queue and the right column.
- Draggable width between the title and artist columns.
- Window size, maximized state and splitter position are remembered.

### Changed
- Redesigned settings window with a fixed size.
- New slim volume slider, lowercase interface text.
- Windows uses DirectX 12 by default. `WGPU_BACKEND` overrides it.

### Fixed
- Resizing on Windows could leave the window stuck at about 1 FPS.
- Resuming after a pause skipped ahead.
- Removing a library folder left its albums in the library.
- The top bar grew while a folder was loading.
- Light mode readability in the control bar and seek tooltip.
- The coverflow was clipped at the minimum window width.

### Known issues
- On Windows in light mode, the title bar can stay dark until the window
  regains focus.
- The playhead can briefly lag when a track starts.
- The search field is a placeholder.

## v0.3.0 (2026-12-25), early beta

### Added
- Stereo VU meter in the control bar (`fl`/`fr` bars) using pre-volume peaks,
  dB-scaled ballistics, peak hold, and clipping indicators.
- Background waveform analysis: one-time full-track decoding into 4096
  min/max buckets, stored in SQLite and served by a single low-priority worker.
- Waveform seekbar replacing the plain slider: texture-cached mirrored waveform,
  played/unplayed coloring, hover time tooltip, preview line while dragging,
  and seek on release.
- High-DPI waveform rendering at physical pixel resolution.
- Central playback frame pacing controlled by the new `target_fps` setting
  (default 60).

### Fixed
- Waveform requests are keyed by file path, so open-folder queues resolve the
  correct library track; files outside the library compute without caching or
  warnings.
- Dragging the waveform seekbar no longer sends repeated seeks; playback
  continues undisturbed until release.
- VU and playhead repainting follow one policy: no duplicate VU timers and no
  repaints while paused/stopped after the VU has decayed, or while minimized.

## v0.2.0 (2026-12-24), early beta

### Added
- Library database with an incremental scanner for fast cold scans and unchanged rescans.
- Cover discovery and thumbnail cache for library albums.
- Flat coverflow with album thumbnails and double-click queue loading.

### Fixed
- Queue scroll reset and follow-playing-track behavior.

## v0.1.0 (2026-12-17), early beta

First playable beta. Tested on Windows and macOS; builds on Linux. Release exe is for Windows only.

### Added
- Audio engine: Symphonia decoding (FLAC, MP3, AAC in M4A, WAV, OGG Vorbis), full-precision f32 pipeline, resampling to the device rate, seeking, end-of-track drain, 10 ms fades on seek, pause and track change.
- Dedicated audio thread and player core thread: queue, repeat (off, queue, track), next, previous, restart, stop, one-shot randomize, skip on broken files.
- Folder loader: recursive, background tag reading, natural sort, progress while loading. Open folder button, drag and drop, last folder remembered.
- UI: virtualized queue table, control bar (transport buttons, seek slider, volume and mute, format line), Phosphor icons, light and dark theme, F12 debug overlay.
- Command line tools: `audit`, `scan`, `play`, `queue`.

### Fixed
- Stale audio from the previous track after skipping, once tracks had ended naturally.
- Crackle on seeking and track changes.
- Seek slider snapping back after a click, and playing the target twice.
- Underrun counter counting idle time while paused or stopped.
- UI repainting 20 times a second during playback (now about 4).
- Excessive repeated log output in hot paths.

### Known issues
- No gapless playback and no library database yet.
- Memory drifts up by a few MB per hour on very long runs (under investigation).
- A sleeping hard disk can cause one audible stall at the first read.
- Unsigned exe: Windows SmartScreen shows a warning.

All notable changes to Statistical Player are documented here, organized by phase.

## [v0.0.0] - Phase 0: Foundation - 2026-10-23

### Added
- Git repository setup with `.gitignore`, `.gitattributes`, `CLAUDE.md`, and `AGENTS.md`.
- Documentation foundation (`docs/ROADMAP.md`, `docs/DECISIONS.md`, `docs/PERF.md`, `docs/phases/P0-P1.md`).
- Multi-platform GitHub Actions CI workflow for Windows, macOS, and Linux.
- Embedded Poppins fonts (`Regular`, `Medium`, `SemiBold`) with SIL OFL license.
- Clean application architecture modules: `ui`, `core`, `audio`, `library`, `lyrics`, `platform`.
- Theming engine supporting Light and Dark themes with the roadmap token palette.
- Cross-platform configuration persistence in OS config directory (`settings.toml`).
- Structured logging with `tracing` and `tracing-appender` to rotating log files and stderr.
- Crash reporting via a custom panic hook writing backtraces to the log directory.
