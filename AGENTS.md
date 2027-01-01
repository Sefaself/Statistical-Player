# Statistical Player: agent context

Desktop music player in Rust (eframe/egui, symphonia, cpal, lofty, rusqlite later). Windows,
macOS and Linux. GPL-3.0. Owner is a student who is new to Rust: keep code simple, explain new
concepts in one or two lines, no clever abstractions.

Read docs/ROADMAP.md (the plan), docs/DECISIONS.md (why things are the way they are) and
CLAUDE.md before changing anything. Work only on what you were asked to do.

## Architecture (Phase 1 is done)
- UI thread (src/ui/): egui. Sends PlayerCommand, reads PlayerSnapshot. Never touches audio.
- Core thread (src/core/player.rs): owns queue, current track, repeat mode, state. No egui imports.
  Publishes PlayerSnapshot (with a version number) and wakes the UI only when it changes.
- Audio thread (src/audio/thread.rs): owns the whole AudioEngine (decoder, resampler, cpal stream).
  Receives AudioCommand, publishes AudioStatus (atomics). Every Load has a generation number;
  stale events from older generations are ignored.
- cpal callback (src/audio/sink.rs): real-time code.
- Folder loader (src/library/loader.rs): background thread, lofty tags, progressive batches.
- Shared types: src/core/types.rs. Settings: src/core/settings.toml via src/core/settings.rs.

## Hard rules
- NEVER allocate, lock, log or do I/O inside the audio callback. Do not edit src/audio/ at all
  unless the task says so.
- Never modify the owner's music files.
- No unsafe code, except `src/platform/macos.rs` (see docs/DECISIONS.md).
- No new dependency without a note in docs/DECISIONS.md. Verify crate APIs against docs.rs for
  the exact version in Cargo.lock; do not rely on memory (egui 0.37, lofty 0.25 changed things).
- The UI must not repaint every frame: repaint only on snapshot change or while the user interacts.
- No emojis as icons: icons come from the Phosphor font via src/ui/icons.rs.
- Library is on a hard disk: avoid parallel disk reads (loader uses 3 worker threads on purpose).

## How to work
- Work on a new git branch, never on main. Commit in small steps. Never push, never force
  anything, never discard or revert changes without asking.
- Before saying a task is done run: cargo fmt && cargo clippy --all-targets -- -D warnings && cargo test
  and actually run the app. Say what you could not verify (audible behaviour, other OSes).
- Add a test for logic you add where it is practical (use AudioThread::spawn_null and generated
  fixtures; no real music files in the repo).
- If the task conflicts with the code or the roadmap, stop and tell me instead of improvising.

## Currently in flight
- Nothing else is in progress. Keep changes small and on your branch.