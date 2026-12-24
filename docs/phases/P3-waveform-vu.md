# Phase 3: control bar, waveform and VU (v0.3)

Sessions, in order (one branch and one session each):
1. VU meter: callback writes per-block peak L/R to atomics (f32 bits); UI reads them
   each frame; ballistics in the UI (instant attack, release ~20 dB/s, peak-hold
   ~1 s); horizontal bars FL/FR, -60..0 dB. No allocation, locks or logging in the
   callback. Repaint only while playing and visible.
2. Waveform computation and cache: worker decodes the track once, 4096 buckets of
   min/max (one byte each), stored in `waveforms` (new migration only if the schema
   needs it; never edit migration 1). Current track first, next track in the
   background. Max 1 worker thread (HDD).
3. Waveform seekbar drawing and seek: render once into a texture, draw twice with
   clip rects (unplayed gray, played accent), playhead, hover time tooltip, drag
   preview, max ~10 seeks/s plus one on release. Flat dim line while computing.
4. HDD pre-roll: keep output silent until the ring buffer is ~80% full before
   starting/resuming; log it. Optionally prefetch the next track's first MB.
5. Control bar rework per UI-DESIGN.md (rounded blocks, art-tinted gradient, new
   font) and settings window skeleton (follow-playing-track toggle).

Done when (ROADMAP section 12 criteria): waveform ready < 1 s for a 3-min FLAC, seek
by click resumes < 150 ms, paused window = no repaints, CPU within budget. The
Phase 3 soak (1 h+, memory drift, underruns) runs once at the end.