# Statistical Player — UI design spec

Dec 10, 2026 · @Sefaself

**Status:** approved direction. Where this file disagrees with ROADMAP.md section 10 (theme, radius, spacing, control bar, queue columns) or section 11 (coverflow placement), **this file wins**. ROADMAP section 10 has not been rewritten yet; fold this in when convenient (copy to `docs/UI-DESIGN.md` in the repo).

**Visual reference:** the Design canvas "Statistical Player UI" (macOS window, dark mode): https://claude.ai/artifact/7aWs9ahpAeQP3NiZAsdioq. Numbers below were taken from it; refine against the running app.

## 1. Principles

- One fixed layout made of **rounded blocks**: every region is its own block on a darker window background.
- **All interface text is lowercase** (rule in section 9). Music metadata is never altered.
- The control bar is tinted by the **cover art** of the playing track, so the app changes mood with the music.
- Cross-platform, but designed on macOS first: a title bar with traffic lights.
- No shadows inside the app. The only shadow is the OS window shadow. Separation comes from 1 px borders and a lighter panel color.

## 2. Window and layout

Reference window 1500 x 920 (min about 900 x 600). Everything below scales from that.

| Region | Size and position |
| --- | --- |
| Title bar | 40 px. macOS traffic lights at the left (12 px circles, 8 px gap, 16 px from the left edge), app name centered in quiet text |
| Body padding | 10 px on the left, right and bottom; 10 px gutters between all blocks |
| Search | Pill, 44 px high, top of the left column (width 440 px, about 29% of the window) |
| Queue | Block under the search, fills the rest of the left column |
| Coverflow | **Full width of the right column**, 250 px high |
| Tabs block | Fills the rest of the right column (about 440 px) |
| Control bar | Full width, 76 px high, gradient (section 5) |
| Waveform seekbar | Full width, 84 px high, **its own rounded block** (it no longer bleeds to the window edge) |

The old top-right info panel stays dropped. The corner it used is now taken by the full-width coverflow. Ideas for a future panel there are parked in section 10.

Splitter positions and window size are remembered, as in ROADMAP section 10.

## 3. Shape and spacing

- Outer blocks: **16 px radius**, 1 px border. Items inside a block (header row, tab group, spectrum and spectrogram panes): **10 px radius**. Queue rows: 8 px. Buttons: 12 px. Search field and tab pills: fully rounded.
- Gutters and window padding: **10 px**. Inside a block: 6 to 10 px padding.
- This replaces the roadmap's "6 px corner radius" and "4 px grid".

## 4. Color tokens (dark)

| Token | Value | Use |
| --- | --- | --- |
| Window | `#121212` | background behind the blocks |
| Panel | `#1f1f1f` | queue, tabs block, search, waveform block |
| Inset | `#181818` | queue header row, tab group, coverflow edge |
| Border | `#2e2e2e` | 1 px on every block |
| Raised / selected | `#333333`, border `#4a4a4a` | selected tab pill |
| Text primary | `#e8e8e8` | rows, labels |
| Text secondary | `#a0a0a0` | headers, artist, numbers |
| Text quiet | `#8a8a8a` | placeholder, axis labels, title bar text |
| Accent | `#4fa3ff` | playing marker, played waveform, spectrum bars, focus ring |
| Playing row | accent at 16% opacity | background of the current row |
| Waveform unplayed | `#8a8a8a` | |

All text must keep at least **4.5:1 contrast** on its background. Light mode: derive from the roadmap's light tokens later and re-check contrast; not designed yet.

## 5. Control bar and the art gradient

Layout in three parts. Left: cover (56 px square, 8 px radius), title (20 px semibold), artist (13 px), format line (12 px medium, for example `aac 320 kbps`). Center: buttons. Right: VU meter, time, volume.

- **Buttons:** 44 px squares, 12 px radius, 8 px gap, outline icons, translucent white fill (14%; play/pause 26%). Order: stop, restart track, previous, play/pause, next, randomize queue, repeat, settings.
- **VU:** two horizontal bars (FL, FR), 130 px wide, 6 px high, accent gradient fill.
- **Time:** `3:05 / 4:19`, 20 px semibold, tabular digits, fixed 128 px cell so it never jitters.
- **Volume:** speaker icon and a slim slider (about 84 px).

**Gradient from the cover**
1. Take the cover's dominant color (prefer the most saturated common color, not the average).
2. **Clamp it** so white text on it has at least 4.5:1 contrast. This is the one hard rule: bright yellow would otherwise make the white text unreadable. The mockup uses `#8c6e10` for the yellow Backrooms cover.
3. Horizontal gradient: tint at 0%, a 45/55 mix of tint and `#262626` at 45%, `#262626` at 100%.
4. Text on the bar is always white. With no cover or a failed extraction, use a neutral `#333333` to `#262626` gradient.
5. Extract the color once when the track changes, off the UI thread, and cache it with the thumbnail.

Implementation note: egui has no gradient fill. Draw the bar as a mesh with per-vertex colors. The same applies to rounded corners on gradients and images: egui cannot clip to a rounded rectangle, so draw the content and then cover the corners with background-colored corner masks (works because the gaps are a solid color). Plan this once and reuse it for the coverflow, covers and the control bar.

## 6. Coverflow

- Full-width block, radial dark background (`#2a2a2a` at the top center fading to `#1a1a1a`).
- Sleeves 150 px square. The selected one faces the viewer, pushed forward (looks about 10% larger). 7 sleeves fully drawn on each side.
- Side sleeves rotated **62 degrees**, tilted so the inner edge is farther away. Offsets from the center for the neighbors, nearest first: 125, 160, 190, 217, 241, 262, 281 px (steps get smaller, so only slices show). Each one is pushed back 20 px more than the previous.
- Brightness falls with distance: 80%, 72%, 65%, 58%, 52%, 46%, 40%.
- Caption centered under the selected sleeve: album title 15 px semibold, artist 12 px in secondary text. The caption sits under the art, not on top of it.
- Thin scrubber under the caption: 520 px wide, 4 px high, 8 px thumb-pill (`#7a7a7a`).
- Behavior, textures and animation stay as in ROADMAP section 11.

## 7. Tabs

- A pill-shaped group (`#181818`) holding: `info`, `lyrics`, `spectrogram`, `spectrum`, `oscilloscope`, `spectrogram + spectrum`, `dsp`. Pills are 32 px high with 13 px medium text.
- Selected pill: `#333333` fill, 1 px `#4a4a4a` border, white text. Others: quiet text, no fill.
- Content panes are inset blocks (`#121212`, 10 px radius).
- Spectrogram + spectrum: spectrogram about 60% width, spectrum about 40%, 10 px apart.
- Spectrum: bars with a light-blue to accent vertical gradient, a thin peak cap on each bar, grid line every 10 dB, labels `0` to `-60` in a 26 px gutter on the right. Spectrogram: grayscale, low frequencies at the bottom, brighter toward the bottom.
- The `dsp` tab replaces the mockup's old "dsp manager" label.

## 8. Queue

- Search pill above it (see open items).
- Header row: inset block, 32 px high, 12 px medium secondary text.
- Columns for now: playing marker / number, title, artist, year, length, plays (the roadmap list). Numbers right-aligned with tabular digits.
- Rows 26 px high (roadmap said about 24), 8 px radius. The playing row has the accent tint, white semibold title, and a small speaker icon in accent replacing its number.
- Everything else as ROADMAP section 10 (virtualized, double-click plays, no header sorting in v1).

## 9. Typography and the lowercase rule

- **Font:** Poppins (Regular, Medium, SemiBold), bundled, as the roadmap says. The first sketch used Suisse Int'l, which is a paid font and cannot ship. Poppins is wider, so check the queue and control bar layouts with it before finalizing column widths.
- **Sizes:** body and queue 13 px; table and tab labels 12 to 13; control-bar title 20 semibold; time 20 semibold; coverflow caption 15 semibold; nothing under 11 px.
- **Lowercase rule:**
  - Lowercase: every label we write ourselves (tabs, column headers, buttons, section and settings titles, menu items, tooltips) and the format line (`aac 320 kbps`, `dsp`, `vu`, `lrc`).
  - Never changed: track, artist and album names, and anything else read from tags or file names. `deadmau5`, `IU`, `AC/DC` and accented Italian names stay exactly as written.
  - Sentence case: anything longer than a few words (help text under a setting, error messages, the empty-state prompt). Whole sentences in lowercase read badly.
  - egui has no text-transform: the strings are simply written in lowercase in the code. Do not "correct" them to Title Case.
  - Native OS pieces (folder picker, macOS menu bar) stay in the system's case.

## 10. Open items

1. **Search bar.** It is in the design, but ROADMAP lists search as out of scope for v1. Decide: build it, or leave the field out until a later phase.
2. **Queue columns.** The first sketch also had album, date and size. Dropped for now to fit 440 px; revisit.
3. **Free-corner idea.** A "next in queue" strip or a stats card could return later; nothing is planned.
4. **Waveform block vs. edge-to-edge.** Chosen: its own rounded block. Easy to flip back.
5. **Light theme** is not designed yet.
6. **macOS title bar.** A custom title bar with the traffic lights inside the window needs the right eframe/winit window options on macOS and a sensible fallback on Windows and Linux. Research in the platform phase (Phase 4); until then, use the normal system title bar.
7. **Poppins fit.** Re-check column widths and control-bar text with the real font.
