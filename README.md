# Statistical Player

A fast, (yet-to-be) good-looking, cross-platform desktop music player written in pure Rust, inspired by my own heavily customized foobar2000 layout :3

> **Status: early beta.** See [`CHANGELOG.md`](CHANGELOG.md) for what changed in each version.

<img width="2322" height="1502" alt="0 4 0 mac" src="https://github.com/user-attachments/assets/22d7b05e-3265-40f1-82b7-f212388de0a0" />

## Goals

- One fixed layout: queue on the left, coverflow-like interface on top, tabbed visualizers in the center, control bar with waveform seekbar at the bottom.
- Folder-based library: one folder is one album (as of right now).
- Full-precision decoding (FLAC, MP3, AAC in M4A, WAV, OGG Vorbis) in pure Rust, no C audio dependencies.
- Low CPU and battery use, even when minimized.
- Windows, macOS and Linux support (CI builds all three).

The full development plan is in [`docs/ROADMAP.md`](docs/ROADMAP.md).

## What works

- Decoding with [symphonia](https://github.com/pdeljanov/Symphonia), output with [cpal](https://github.com/RustAudio/cpal), with resampling to the device sample rate.
- Folder library with a database, incremental scanning and cover thumbnails.
- Coverflow, virtualized queue, waveform seekbar and stereo VU meter.
- Dark and light themes, with a control bar tinted by the cover art.
- Open or drag and drop a folder; play, pause, stop, next, previous, restart, randomize, repeat, volume and mute.
- F12 debug overlay and a command-line library audit tool.

**Not there yet:** search, tabbed visualizers, lyrics, statistics, gapless playback, OS media controls.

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

Bundled assets keep their own licenses: the Geist and Poppins fonts are under the SIL Open Font License (see `assets/fonts/OFL.txt`) and the Phosphor icons are under MIT (see `assets/fonts/phosphor/`).

## Why!?

I was sick and tired of juggling different music players across Windows, macOS and Linux. I wanted something that does exactly what I need, and behaves the same on every platform.
I know there are plenty of good music players out there, but none of them fit my stupid specific needs and quirks.

I'm building this for me, and honestly I don't expect anyone to use it, but if you find it useful, go ahead.
