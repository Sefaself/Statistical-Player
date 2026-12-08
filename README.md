# Statistical Player

A fast, (yet-to-be) good-looking, cross-platform desktop music player written in pure Rust, inspired by my own heavily customized foobar2000 layout :3

> **Status: early development (Phase 1, pre-v0.1).** You can open or drop a folder, browse it in a queue table and play it with a basic control bar. Everything else from the plan is still ahead.

## Goals

- One fixed layout: queue on the left, coverflow-like interface on top, tabbed visualizers in the center, control bar with waveform seekbar at the bottom.
- Folder-based library: one folder is one album (as of right now).
- Full-precision decoding (FLAC, MP3, AAC in M4A, WAV, OGG Vorbis) in pure Rust, no C audio dependencies.
- Low CPU and battery use, even when minimized.
- Windows, macOS and Linux support (CI builds all three).

The full development plan is in [`docs/ROADMAP.md`](docs/ROADMAP.md).

## What works as of right now (12/08/2026)

- Decoding with [symphonia](https://github.com/pdeljanov/Symphonia), output with [cpal](https://github.com/RustAudio/cpal), through a lock-free ring buffer.
- Resampling to the device sample rate, seeking, end-of-track drain.
- Open a folder (subfolders included) or drag and drop one onto the window, and browse thousands of tracks in a virtualized queue table.
- Remembers the last opened folder.
- Play, pause, stop, next, previous, restart, randomize, repeat modes, seek slider, volume and mute.
- Click-free seeking and track changes.
- A dedicated audio thread and a player core thread, with skip-on-failure for broken files.
- F12 debug overlay (frame time, underruns, buffer fill, device rate).
- A library audit tool that checks every file in a folder.
- Real-time safety test: the audio callback is checked for zero allocations.

**Known gaps:** gapless playback, library database, coverflow, visualizers, waveform seekbar, lyrics, statistics, OS media controls.

## Build and run

Requires a current stable Rust toolchain. On Windows you also need the Visual Studio C++ Build Tools. On Linux you need ALSA development headers (`libasound2-dev`).

```bash
cargo run                                   # the player window
cargo run -- audit <folder>                 # check every audio file in a folder
cargo run -- scan <folder>                  # time the folder loader
cargo run -- play <file>                    # play one file with position and peak readout
cargo run -- queue <f1> <f2> ... [--repeat off|track|queue]
cargo test                                  # full test suite (uses a null audio sink)
cargo build --release                       # single standalone executable in target/release
```

## Project layout

```text
src/core/      player core thread, queue, commands, snapshot, settings
src/audio/     decoder, resampler, audio thread, sinks
src/library/   folder loader, audit tool
src/ui/        egui window, theme, fonts, queue table, control bar, debug overlay
docs/          roadmap, decisions log, phase plans
```

Settings are saved as a plain `settings.toml` in your OS config folder (on Windows: `%APPDATA%\statistical-player\StatisticalPlayer\config\`). Your music files are never modified.

## Contributing

This is a personal learning project and development is slow and deliberate (one small phase at a time). Issues and suggestions are welcome, but do expect slow replies...

## License

[GPL-3.0](LICENSE). If you build on this, keep it open too.

Bundled assets keep their own licenses: the Poppins font is under the SIL Open Font License (see `assets/fonts/OFL.txt`) and the Phosphor icons are under MIT (see `assets/fonts/phosphor/`).

## Why!?

I was sick and tired of juggling different music players across Windows, macOS and Linux. I wanted something that does exactly what I need, and behaves the same on every platform.
I know there are plenty of good music players out there, but none of them fit my stupid specific needs and quirks.

I'm building this for me, and honestly I don't expect anyone to use it, but if you find it useful, go ahead.
