# Performance log

Measurements against the budgets in roadmap section 16. Newest findings first.

## Machines
- **Windows desktop (dev):** 28 threads, output device at 192 kHz, music library on a hard disk.
- **MacBook Neo:** A18 Pro, 6 CPU cores, 5 GPU cores, macOS 27.3, SSD, release build.

## Windows library and flat coverflow, 2026-12-24 (release build)
- Rescan unchanged library: **under 0.5 s**.
- Double-click to sound on the 2,670-track compilation: **instant**.
- Idle: **0% CPU**.
- Playing: **0.2% CPU / 0.2% GPU**.
- Scrolling: **0.5% CPU / 3% GPU**.
- Memory: **127 MB RAM**.

## Budget status (Phase 1)
| Budget | Windows | macOS |
| --- | --- | --- |
| Memory under 250 MB | OK (about 189 MB) | OK (about 125-153 MB) |
| CPU under 4% while playing, window visible | OK (about 0.5%) | **FAIL (20-26%)** |
| Zero underruns in a one-hour soak | pending (re-run with fixed counter) | pending |
| Flat memory over one hour | OK for 50 min (+0.5 MB) | pending |

## macOS, 2026-12-11 (release build)
- Memory: 69 MB idle at launch, 125 MB playing (Activity Monitor). Footprint 152.5 MB, peak 227.6 MB.
- CPU, window visible and fullscreen, big queue (3,100 tracks): **25%**, 20 repaints/s.
- CPU, small queue: 20%. Paused: 3% at 2 repaints/s (probably the F12 overlay's 500 ms refresh).
- CPU, window fullscreen on another desktop (nothing drawn): **1.5%**. So engine and decoding are cheap; drawing is what costs.
- WindowServer sat at about 27% CPU while our window was visible.
- Same build on Windows: **0.5%**.
- `sample` of the main thread (10 s): 84% idle in the event loop; of the 16% spent drawing, about two thirds is blocked in `CAMetalLayer nextDrawable` (waiting for the display, not CPU). The main thread alone does not explain 25%.
- **Open:** per-thread CPU (`ps -M -p <pid>`), small window vs fullscreen, repaint reduction (see next actions).
- Per-thread CPU (`ps -M`), playing, window visible: main 6.3%, one worker thread 9.2% (almost all kernel time, probably graphics-related; thread not identified yet), all others under 1%. The audio callback thread (real-time priority) shows 0.0%.

## Windows soak test, 2026-12-11 (partial, 50 of 60 minutes)
Start 21:31, stopped 22:21. M4A compilation folder loaded as the queue.

| Moment | Memory |
| --- | --- |
| Just opened, no playlist | 168.0 MB |
| After fiddling with the UI (hover, buttons, theme switch) | 177.9 MB |
| Folder picker open | 182.7 MB |
| Compilation queue loaded | 183.3 MB |
| Playback started, track 1 | 188.8 MB |
| After manual skips | 188.3 MB (varies with track length) |
| Test start | 188.3 MB |
| Test end | 188.8 MB |

Result: memory flat (+0.5 MB in 50 minutes). Underrun count of that run is **not valid** (see below). CPU was not recorded.

## macOS soak test, 2026-12-14 (release build, window visible, screen on at zero brightness)
Started 18:09, stopped 23:44 (5 h 35 min), M4A compilation queue, Repeat Queue.

| Moment | Memory |
| --- | --- |
| Playlist opened | 122 MB |
| Playback started | 127.3 MB |
| After manual track changes | 126-128 MB (fluctuates) |
| Test start 18:09 | 127.8 MB |
| Checkpoint 21:43 | 134.5 MB |
| Test end 23:44 | 149.5 MB |

- **Underruns: 0** over 5 h 35 min.
- Memory drifted up about 22 MB (about 1.9 MB/h for the first 3.5 h, about 7.4 MB/h for the last 2 h). Well under the 250 MB budget; not flat over long runs.
- **Open:** per-load vs per-time growth. Test: fixtures folder, Repeat Track, 30-60 min; and `leaks <pid>` after a long run.
- CPU: not recorded.

## Underrun counter
- Old behaviour: counted every dry output frame while paused, stopped or loading. The soak showed 81,786,618, about 7 minutes of idle time at 192 kHz.
- Fixed: one underrun per starvation episode, only while playing (armed after refill, disarmed on pause, stop, flush and load).
- Hand check: pause, stop, seek and skip stay at 0. A track started from a sleeping hard disk counted +1 after the disk spun up: a real stall.
- Known limit: a stall during the very first refill after a load is not counted.

## Next actions
1. Get per-thread CPU on the Mac (`ps -M -p <pid>`) and compare small window vs fullscreen.
2. Reduce repaints: wake the UI for position-only changes at most 4 times a second (and when the displayed second changes), instead of every 50 ms.
3. Re-run the one-hour soak on the Mac with the fixed counter: window on another desktop, F12 open, note CPU, memory and underruns at start and end.
4. Phase 3 budget (30 fps VU and waveform) needs the Mac drawing cost understood first.
5. Idea for later: a larger read-ahead before resuming, to hide hard-disk spin-up.