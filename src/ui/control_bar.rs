//! Bottom transport control bar with fixed-center transport buttons,
//! truncated now-playing metadata, waveform seekbar, volume/mute control,
//! and time readout.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use crossbeam_channel::{Receiver, unbounded};
use egui::{
    Align, Align2, Color32, ColorImage, CornerRadius, FontFamily, FontId, Id, Layout, Painter,
    Rect, RichText, Sense, Stroke, StrokeKind, TextureHandle, TextureOptions, Ui, UiBuilder, Vec2,
    epaint::RectShape, pos2,
};

use crate::core::{
    PlaybackState, PlayerCommand, PlayerHandle, PlayerSnapshot, RepeatMode, Settings, TrackItem,
};
use crate::library::art::load_track_cover_pixels;
use crate::library::db::{default_db_path, open_default_db};
use crate::library::waveform_store::{WaveformEvent, WaveformJob, WaveformWorker};
use crate::ui::fonts::{GEIST_BOLD_FAMILY, GEIST_LIGHT_FAMILY, PHOSPHOR_FONT_FAMILY};
use crate::ui::frame_clock::FrameTime;
use crate::ui::icons;
use crate::ui::playback_clock::PlaybackClock;
use crate::ui::theme::ThemeTokens;
use crate::ui::vu::VuBallistics;
use crate::ui::waveform_bar::WaveformBarState;

/// UI-local transient state for the control bar (waveform work, mute memory, art tint cache).
pub struct ControlBarState {
    pub waveform_worker: Option<WaveformWorker>,
    pub waveform_generation: u64,
    pub waveform: WaveformBarState,
    pub playback_clock: PlaybackClock,
    pub muted: bool,
    pub pre_mute_volume: f32,
    pub vu_l: VuBallistics,
    pub vu_r: VuBallistics,
    tint_cache: HashMap<PathBuf, Color32>,
    tint_track_path: Option<PathBuf>,
    tint_color: Color32,
    tint_rx: Option<Receiver<(PathBuf, Color32, Option<ColorImage>)>>,
    cover_texture: Option<TextureHandle>,
}

impl Default for ControlBarState {
    fn default() -> Self {
        Self {
            waveform_worker: None,
            waveform_generation: 0,
            waveform: WaveformBarState::default(),
            playback_clock: PlaybackClock::default(),
            muted: false,
            pre_mute_volume: 1.0,
            vu_l: VuBallistics::default(),
            vu_r: VuBallistics::default(),
            tint_cache: HashMap::new(),
            tint_track_path: None,
            tint_color: GRADIENT_NEUTRAL_START,
            tint_rx: None,
            cover_texture: None,
        }
    }
}

/// Finds the track queued after `current`, accounting for repeat-queue wrapping.
fn next_queued_track<'a>(
    snapshot: &'a PlayerSnapshot,
    current: &TrackItem,
) -> Option<&'a TrackItem> {
    let position = snapshot.queue.iter().position(|t| t.id == current.id)?;
    if let Some(next) = snapshot.queue.get(position + 1) {
        return Some(next);
    }
    if snapshot.repeat_mode == RepeatMode::Queue {
        return snapshot.queue.first().filter(|next| next.id != current.id);
    }
    None
}

/// Requests the current and next waveform on track changes and drains results.
fn sync_waveform(state: &mut ControlBarState, snapshot: &PlayerSnapshot, ctx: &egui::Context) {
    let current = snapshot.current_track();
    let current_path = current.map(|track| track.path.clone());

    if state.waveform.track_path != current_path {
        state.waveform.begin_track(current_path.clone());
        if let (Some(track), Some(path)) = (current, current_path.as_ref()) {
            state.waveform_generation = state.waveform_generation.wrapping_add(1);
            if state.waveform_worker.is_none() {
                match default_db_path() {
                    Ok(db_path) => {
                        let repaint_ctx = ctx.clone();
                        let wake_ui: Box<dyn Fn() + Send> =
                            Box::new(move || repaint_ctx.request_repaint());
                        match WaveformWorker::spawn(db_path, wake_ui) {
                            Ok(worker) => state.waveform_worker = Some(worker),
                            Err(error) => {
                                tracing::warn!("Failed to start waveform worker: {error:#}");
                            }
                        }
                    }
                    Err(error) => {
                        tracing::warn!(
                            "Failed to find library database for waveform worker: {error:#}"
                        );
                    }
                }
            }
            if let Some(worker) = state.waveform_worker.as_ref() {
                let generation = state.waveform_generation;
                let track_id = i64::try_from(track.id).unwrap_or_default();
                worker.request_current(WaveformJob::new(track_id, path.clone(), generation));
                if let Some(next) = next_queued_track(snapshot, track) {
                    let next_id = i64::try_from(next.id).unwrap_or_default();
                    worker.request_next(WaveformJob::new(next_id, next.path.clone(), generation));
                }
            }
        }
    }

    if let Some(worker) = state.waveform_worker.as_ref() {
        while let Ok(event) = worker.events().try_recv() {
            match event {
                WaveformEvent::Ready { path, peaks, .. } => {
                    if state.waveform.track_path.as_deref() == Some(path.as_path()) {
                        state.waveform.set_peaks(&path, peaks);
                    }
                }
                WaveformEvent::Failed { path, error, .. } => {
                    if state.waveform.track_path.as_deref() == Some(path.as_path()) {
                        tracing::warn!(path = %path.display(), "Waveform failed: {error}");
                    }
                }
            }
        }
    }
}

/// Maps a pointer x position to a 0..=1 volume fraction inside the slider rect.
fn volume_fraction_from_x(rect: Rect, x: f32) -> f32 {
    let travel = rect.width() - 2.0 * VOLUME_KNOB_RADIUS;
    if travel <= 0.0 {
        return 0.0;
    }
    ((x - (rect.left() + VOLUME_KNOB_RADIUS)) / travel).clamp(0.0, 1.0)
}

/// Draws a slim volume slider with a small knob, while keeping the whole
/// `height × width` area clickable and draggable.
fn volume_slider(
    ui: &mut Ui,
    value: &mut f32,
    width: f32,
    height: f32,
    tokens: ThemeTokens,
    rail_bg: Color32,
) -> bool {
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(width, height), Sense::click_and_drag());
    let old_value = *value;
    if let Some(pointer) = response.interact_pointer_pos() {
        *value = volume_fraction_from_x(rect, pointer.x);
    }
    *value = value.clamp(0.0, 1.0);

    let center_y = rect.center().y;
    let rail = Rect::from_min_max(
        pos2(rect.left(), center_y - VOLUME_RAIL_HEIGHT * 0.5),
        pos2(rect.right(), center_y + VOLUME_RAIL_HEIGHT * 0.5),
    );
    let knob_x =
        rect.left() + VOLUME_KNOB_RADIUS + (rect.width() - 2.0 * VOLUME_KNOB_RADIUS) * *value;
    let painter = ui.painter();
    painter.rect_filled(rail, CornerRadius::same(2), rail_bg);
    let filled = Rect::from_min_max(rail.min, pos2(knob_x, rail.max.y));
    painter.rect_filled(filled, CornerRadius::same(2), tokens.control_bar_fill);
    let knob_radius = if response.hovered() || response.dragged() {
        VOLUME_KNOB_HOVER_RADIUS
    } else {
        VOLUME_KNOB_RADIUS
    };
    painter.circle_filled(pos2(knob_x, center_y), knob_radius, tokens.primary_text);

    (*value - old_value).abs() > 1.0e-4
}

fn format_time(d: Duration) -> String {
    let total_secs = d.as_secs();
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    format!("{mins}:{secs:02}")
}

/// Formats the codec/bit-depth/bitrate line for a track.
///
/// Lossless codecs show `<CODEC> <N>-bit` when `bit_depth` is known.
/// Lossy codecs show `<CODEC> <N> kbps` when `bitrate_kbps` is known.
/// Falls back to codec name only if extra fields are absent.
pub fn format_track_line(track: &TrackItem) -> String {
    let codec = track.codec.trim();
    if codec.is_empty() {
        return String::new();
    }

    let is_lossless = matches!(
        codec.to_ascii_uppercase().as_str(),
        "FLAC" | "WAV" | "ALAC" | "PCM"
    );

    if is_lossless {
        if let Some(bits) = track.bit_depth {
            return format!("{codec} {bits}-bit");
        }
    } else if let Some(kbps) = track.bitrate_kbps
        && kbps > 0
    {
        return format!("{codec} {kbps} kbps");
    }

    codec.to_string()
}

/// Fixed width of the playback time cell so changing digits never shift the layout.
const TIME_CELL_WIDTH: f32 = 96.0;
/// Size of the now-playing cover thumbnail in the control bar.
const COVER_SIZE: f32 = 56.0;
/// Corner radius of the now-playing cover thumbnail.
const COVER_RADIUS: u8 = 8;
/// Space between the cover thumbnail and the text beside it.
const COVER_TEXT_GAP: f32 = 10.0;
/// Width of the volume slider rail.
const VOLUME_SLIDER_WIDTH: f32 = 84.0;
/// Thickness of the slim volume slider rail.
const VOLUME_RAIL_HEIGHT: f32 = 3.0;
/// Radius of the small volume slider knob.
const VOLUME_KNOB_RADIUS: f32 = 4.0;
const VOLUME_KNOB_HOVER_RADIUS: f32 = 5.5;
/// Minimum horizontal space before the VU meter hides on narrow windows.
const VU_MIN_WIDTH: f32 = 110.0;
/// Maximum horizontal space the VU meter takes on wide/fullscreen windows.
const VU_MAX_WIDTH: f32 = 280.0;
/// Width reserved for the `fl` / `fr` labels.
const VU_LABEL_WIDTH: f32 = 16.0;
/// Height of each VU bar.
const VU_BAR_HEIGHT: f32 = 9.0;
/// Vertical gap between the `fl` and `fr` bars.
const VU_ROW_GAP: f32 = 4.0;
/// How much accent blue is mixed with white at the left end of the gradient.
const VU_GRADIENT_START_MIX: f32 = 0.45;
/// Number of color samples in the fixed VU gradient texture.
const VU_GRADIENT_TEXELS: usize = 256;

const GRADIENT_NEUTRAL_START: Color32 = Color32::from_rgb(0x33, 0x33, 0x33);
const GRADIENT_MID_STOP: f32 = 0.45;
const MIN_WHITE_CONTRAST: f32 = 4.5;
const LIGHT_CLIP_TICK: Color32 = Color32::from_rgb(0xff, 0xe0, 0x8a);

fn srgb_channel_to_linear(c: u8) -> f32 {
    let s = c as f32 / 255.0;
    if s <= 0.04045 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

/// WCAG 2.1 relative luminance for an sRGB color.
fn relative_luminance(c: Color32) -> f32 {
    0.2126 * srgb_channel_to_linear(c.r())
        + 0.7152 * srgb_channel_to_linear(c.g())
        + 0.0722 * srgb_channel_to_linear(c.b())
}

/// WCAG 2.1 contrast ratio between two sRGB colors.
fn contrast_ratio(a: Color32, b: Color32) -> f32 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// Contrast ratio between white text (`L = 1.0`) and `c`.
fn contrast_ratio_with_white(c: Color32) -> f32 {
    contrast_ratio(Color32::WHITE, c)
}

/// Darkens `c` proportionally until white text on it meets >= 4.5:1 contrast.
fn clamp_for_white_text(c: Color32) -> Color32 {
    if contrast_ratio_with_white(c) >= MIN_WHITE_CONTRAST {
        return c;
    }
    let mut lo = 0.0_f32;
    let mut hi = 1.0_f32;
    for _ in 0..16 {
        let mid = (lo + hi) * 0.5;
        let candidate = Color32::from_rgb(
            (c.r() as f32 * mid).round() as u8,
            (c.g() as f32 * mid).round() as u8,
            (c.b() as f32 * mid).round() as u8,
        );
        if contrast_ratio_with_white(candidate) >= MIN_WHITE_CONTRAST {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    Color32::from_rgb(
        (c.r() as f32 * lo).round() as u8,
        (c.g() as f32 * lo).round() as u8,
        (c.b() as f32 * lo).round() as u8,
    )
}

fn light_bar_contrast_ok(background: Color32, tokens: ThemeTokens) -> bool {
    [
        tokens.primary_text,
        tokens.secondary_text,
        tokens.accent,
        tokens.control_bar_rail,
    ]
    .into_iter()
    .all(|fg| contrast_ratio(fg, background) >= MIN_WHITE_CONTRAST)
}

/// Lightens `c` toward white until all control-bar foreground tokens reach >= 4.5:1.
fn clamp_for_light_bar_text(c: Color32, tokens: ThemeTokens) -> Color32 {
    if light_bar_contrast_ok(c, tokens) {
        return c;
    }
    let mut lo = 0.0_f32;
    let mut hi = 1.0_f32;
    for _ in 0..20 {
        let mid = (lo + hi) * 0.5;
        if light_bar_contrast_ok(mix_color(c, Color32::WHITE, mid), tokens) {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    let candidate = mix_color(c, Color32::WHITE, hi);
    if light_bar_contrast_ok(candidate, tokens) {
        candidate
    } else {
        Color32::WHITE
    }
}

/// Resolves the raw cover tint (or neutral fallback) into the gradient start color.
fn control_bar_tint(raw_tint: Color32, tokens: ThemeTokens) -> Color32 {
    if tokens.dark_mode {
        raw_tint
    } else if raw_tint == GRADIENT_NEUTRAL_START {
        tokens.control_bar_neutral
    } else {
        clamp_for_light_bar_text(raw_tint, tokens)
    }
}

/// Returns the album cover thumbnail cache path for a track, if it exists in the DB.
fn album_cover_thumb_path(track_path: &std::path::Path) -> Option<PathBuf> {
    let cache_dir = Settings::cache_dir()?;
    let conn = open_default_db().ok()?;
    let path_str = track_path.to_string_lossy().into_owned();
    let cover_key: Option<String> = conn
        .query_row(
            "SELECT a.cover_key FROM tracks t
             JOIN albums a ON a.id = t.album_id
             WHERE t.path = ?1",
            [&path_str],
            |row| row.get(0),
        )
        .ok()
        .flatten();
    let key = cover_key?;
    Some(cache_dir.join("art").join(format!("{key}.jpg")))
}

/// Loads the current track's album thumbnail from the library cache, off the UI thread.
fn load_track_cover_image(track_path: &std::path::Path) -> Option<ColorImage> {
    let thumb_path = album_cover_thumb_path(track_path)?;
    let img = image::open(&thumb_path).ok()?;
    let rgba = img.to_rgba8();
    Some(ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        rgba.as_raw(),
    ))
}

/// Uses the current track's embedded cover when present, otherwise falls back
/// to the album cover thumbnail from the library cache.
fn load_track_tint_color(track_path: &std::path::Path) -> Color32 {
    let Some(cache_dir) = Settings::cache_dir() else {
        return GRADIENT_NEUTRAL_START;
    };
    if let Some(rgba) = load_track_cover_pixels(track_path, &cache_dir) {
        let pixels: Vec<Color32> = rgba
            .into_iter()
            .map(|p| Color32::from_rgba_unmultiplied(p[0], p[1], p[2], p[3]))
            .collect();
        return extract_dominant_color(&pixels);
    }

    let Some(thumb_path) = album_cover_thumb_path(track_path) else {
        return GRADIENT_NEUTRAL_START;
    };
    let Ok(img) = image::open(&thumb_path) else {
        return GRADIENT_NEUTRAL_START;
    };
    let rgba = img.to_rgba8();
    let pixels: Vec<Color32> = rgba
        .pixels()
        .map(|p| Color32::from_rgba_unmultiplied(p[0], p[1], p[2], p[3]))
        .collect();
    extract_dominant_color(&pixels)
}

/// Starts off-thread tint and cover thumbnail lookups when the playing track
/// changes and drains results. Both run on one worker thread to avoid parallel
/// reads from the hard disk.
fn sync_track_art(state: &mut ControlBarState, snapshot: &PlayerSnapshot, ctx: &egui::Context) {
    let current_path = snapshot.current_track().map(|t| t.path.clone());
    if state.tint_track_path != current_path {
        state.tint_track_path = current_path.clone();
        state.tint_color = GRADIENT_NEUTRAL_START;
        state.cover_texture = None;
        state.tint_rx = None;
        if let Some(path) = current_path {
            let cached_tint = state.tint_cache.get(&path).copied();
            if let Some(cached) = cached_tint {
                state.tint_color = cached;
            }
            let (tx, rx) = unbounded();
            state.tint_rx = Some(rx);
            let repaint_ctx = ctx.clone();
            let _ = std::thread::Builder::new()
                .name("control-bar-art".to_string())
                .spawn(move || {
                    let color = cached_tint.unwrap_or_else(|| load_track_tint_color(&path));
                    let cover = load_track_cover_image(&path);
                    let _ = tx.send((path, color, cover));
                    repaint_ctx.request_repaint();
                });
        }
    }

    if let Some(rx) = state.tint_rx.take() {
        let mut keep_rx = true;
        while let Ok((path, color, cover)) = rx.try_recv() {
            keep_rx = false;
            state.tint_cache.insert(path.clone(), color);
            if state.tint_track_path.as_deref() == Some(path.as_path()) {
                state.tint_color = color;
                state.cover_texture = cover.map(|image| {
                    ctx.load_texture(
                        format!("control_bar_cover_{}", path.display()),
                        image,
                        TextureOptions::LINEAR,
                    )
                });
            }
        }
        if keep_rx {
            state.tint_rx = Some(rx);
        }
    }
}

/// Picks the dominant color from cover pixels, preferring common vivid colors
/// (saturation weighted by brightness) instead of the raw average. Falls back
/// to `#333333`.
fn extract_dominant_color(pixels: &[Color32]) -> Color32 {
    // 4-bit-per-channel histogram: 4096 coarse buckets (count, sum_r, sum_g, sum_b).
    let mut buckets: std::collections::HashMap<u16, (u32, u64, u64, u64)> =
        std::collections::HashMap::new();
    for &p in pixels {
        if p.a() < 128 {
            continue;
        }
        let key = (((p.r() >> 4) as u16) << 8) | (((p.g() >> 4) as u16) << 4) | (p.b() >> 4) as u16;
        let entry = buckets.entry(key).or_insert((0, 0, 0, 0));
        entry.0 += 1;
        entry.1 += p.r() as u64;
        entry.2 += p.g() as u64;
        entry.3 += p.b() as u64;
    }

    let mut best_score = -1.0_f32;
    let mut best_color = GRADIENT_NEUTRAL_START;
    for &(count, sr, sg, sb) in buckets.values() {
        let r = (sr / count as u64) as u8;
        let g = (sg / count as u64) as u8;
        let b = (sb / count as u64) as u8;
        let max_c = r.max(g).max(b) as f32;
        let min_c = r.min(g).min(b) as f32;
        let saturation = if max_c > 0.0 {
            (max_c - min_c) / max_c
        } else {
            0.0
        };
        let value = max_c / 255.0;
        // Weight frequency by brightness and saturation so large near-black
        // backgrounds cannot win just by count, while vivid common colors
        // still beat muddy grays of the same frequency.
        let score = count as f32 * value * (0.25 + saturation * 2.0);
        if score > best_score {
            best_score = score;
            best_color = Color32::from_rgb(r, g, b);
        }
    }

    clamp_for_white_text(best_color)
}

/// Builds a 256x1 horizontal gradient image: `tint` at 0%, 45/55 mix with
/// `base` at 45%, and `base` at 100%.
fn control_bar_gradient_image(tint: Color32, base: Color32) -> ColorImage {
    const TEXELS: usize = 256;
    let mid = mix_color(tint, base, GRADIENT_MID_STOP);
    let pixels = (0..TEXELS)
        .map(|i| {
            let t = i as f32 / (TEXELS - 1) as f32;
            if t <= GRADIENT_MID_STOP {
                mix_color(tint, mid, t / GRADIENT_MID_STOP)
            } else {
                mix_color(
                    mid,
                    base,
                    (t - GRADIENT_MID_STOP) / (1.0 - GRADIENT_MID_STOP),
                )
            }
        })
        .collect();
    ColorImage::new([TEXELS, 1], pixels)
}

/// Draws a smoothly antialiased rounded horizontal 3-stop gradient block using
/// a 1D gradient texture on `RectShape` (same technique as the VU meter).
fn draw_control_bar_background(
    ctx: &egui::Context,
    painter: &Painter,
    rect: Rect,
    tint: Color32,
    base: Color32,
    border: Color32,
    radius: u8,
) {
    let corner = CornerRadius::same(radius);
    let tex = ctx.load_texture_cached(
        "statistical_player_control_bar_gradient",
        Id::unique((
            "control_bar_grad",
            tint.r(),
            tint.g(),
            tint.b(),
            base.r(),
            base.g(),
            base.b(),
        )),
        control_bar_gradient_image(tint, base),
        TextureOptions::LINEAR,
    );
    let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
    painter.add(RectShape::filled(rect, corner, Color32::WHITE).with_texture(tex.id(), uv));
    painter.rect_stroke(rect, corner, Stroke::new(1.0, border), StrokeKind::Inside);
}

fn mix_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()))
}

fn vu_gradient_image(end_color: Color32) -> ColorImage {
    let start_color = Color32::WHITE.lerp_to_gamma(end_color, VU_GRADIENT_START_MIX);
    let pixels = (0..VU_GRADIENT_TEXELS)
        .map(|i| {
            let t = i as f32 / (VU_GRADIENT_TEXELS - 1) as f32;
            mix_color(start_color, end_color, t)
        })
        .collect();
    ColorImage::new([VU_GRADIENT_TEXELS, 1], pixels)
}

/// UV range that reveals only the played fraction of the fixed gradient.
fn gradient_uv(level: f32) -> Rect {
    let level = level.clamp(0.0, 1.0);
    let texels = VU_GRADIENT_TEXELS as f32;
    let half_texel = 0.5 / texels;
    let gradient_span = 1.0 - 1.0 / texels;
    Rect::from_min_max(
        pos2(half_texel, 0.0),
        pos2(half_texel + level * gradient_span, 1.0),
    )
}

/// Fills the played part of `rail` with a rounded piece of the gradient texture
/// sampled at its fixed full-bar position (white-blue left, blue right).
fn draw_gradient_fill(
    painter: &Painter,
    rail: Rect,
    level: f32,
    gradient: &TextureHandle,
    end_color: Color32,
) {
    let level = level.clamp(0.0, 1.0);
    let fill_width = rail.width() * level;
    if fill_width <= 0.0 {
        return;
    }
    let fill = Rect::from_min_size(rail.min, Vec2::new(fill_width, rail.height()));
    if fill_width <= 2.0 {
        // Epaint tessellates very thin textured rects as untextured lines.
        let start_color = Color32::WHITE.lerp_to_gamma(end_color, VU_GRADIENT_START_MIX);
        let color = mix_color(start_color, end_color, level * 0.5);
        painter.rect_filled(fill, CornerRadius::same(3), color);
        return;
    }
    let shape = RectShape::filled(fill, CornerRadius::same(3), Color32::WHITE)
        .with_texture(gradient.id(), gradient_uv(level));
    painter.add(shape);
}

/// Returns `(tick_on_rail, tick_on_fill)` colors for the VU peak-hold tick.
fn vu_tick_colors(tokens: ThemeTokens, clipping: bool) -> (Color32, Color32) {
    if tokens.dark_mode {
        let color = if clipping {
            tokens.accent
        } else {
            tokens.primary_text
        };
        (color, color)
    } else if clipping {
        (LIGHT_CLIP_TICK, tokens.accent)
    } else {
        (Color32::WHITE, tokens.primary_text)
    }
}

/// Draws the two VU bars (fl over fr) inside `area`, or nothing if too narrow.
fn draw_vu_meter(
    ui: &Ui,
    area: Rect,
    vu_l: &VuBallistics,
    vu_r: &VuBallistics,
    tokens: ThemeTokens,
    rail_bg: Color32,
) {
    if area.width() < VU_MIN_WIDTH {
        return;
    }
    let bar_left = area.left() + VU_LABEL_WIDTH;
    let bar_width = area.right() - bar_left;
    if bar_width <= 0.0 {
        return;
    }
    let block_height = VU_BAR_HEIGHT * 2.0 + VU_ROW_GAP;
    let top_start = area.center().y - block_height * 0.5;
    let painter = ui.painter();
    let clipping = vu_l.is_clipping() || vu_r.is_clipping();
    let fill_color = tokens.control_bar_fill;
    let gradient = ui.ctx().load_texture_cached(
        "statistical_player_vu_gradient",
        Id::unique((
            "statistical_player_vu_gradient",
            fill_color.r(),
            fill_color.g(),
            fill_color.b(),
        )),
        vu_gradient_image(fill_color),
        TextureOptions::LINEAR,
    );
    let (tick_on_rail, tick_on_fill) = vu_tick_colors(tokens, clipping);

    for (index, (label, vu)) in [("fl", vu_l), ("fr", vu_r)].into_iter().enumerate() {
        let top = top_start + index as f32 * (VU_BAR_HEIGHT + VU_ROW_GAP);
        painter.text(
            pos2(area.left(), top + VU_BAR_HEIGHT * 0.5),
            Align2::LEFT_CENTER,
            label,
            FontId::monospace(10.0),
            tokens.secondary_text,
        );
        let rail = Rect::from_min_size(pos2(bar_left, top), Vec2::new(bar_width, VU_BAR_HEIGHT));
        painter.rect_filled(rail, CornerRadius::same(3), rail_bg);

        let level = vu.level_fraction();
        let fill_end = bar_left + bar_width * level;
        if level > 0.0 {
            draw_gradient_fill(painter, rail, level, &gradient, fill_color);
        }

        let hold = vu.peak_hold_fraction();
        if hold > 0.0 {
            let tick_x = (bar_left + bar_width * hold).clamp(bar_left, bar_left + bar_width - 2.0);
            let tick_color = if tick_x < fill_end {
                tick_on_fill
            } else {
                tick_on_rail
            };
            let tick = Rect::from_min_size(pos2(tick_x, top), Vec2::new(2.0, VU_BAR_HEIGHT));
            painter.rect_filled(tick, CornerRadius::same(1), tick_color);
        }
    }
}

/// Draws the 56 px now-playing cover, or a rounded placeholder when none is loaded.
fn draw_control_bar_cover(
    ui: &Ui,
    rect: Rect,
    texture: Option<&TextureHandle>,
    tokens: ThemeTokens,
) {
    if let Some(texture) = texture {
        egui::Image::new(texture)
            .corner_radius(CornerRadius::same(COVER_RADIUS))
            .paint_at(ui, rect);
        return;
    }
    let painter = ui.painter();
    let corner = CornerRadius::same(COVER_RADIUS);
    painter.rect_filled(rect, corner, tokens.inset);
    painter.rect_stroke(
        rect,
        corner,
        Stroke::new(1.0, tokens.border),
        StrokeKind::Inside,
    );
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        icons::MUSIC_NOTE,
        FontId::new(24.0, FontFamily::Name(PHOSPHOR_FONT_FAMILY.into())),
        tokens.secondary_text,
    );
}

/// Renders the bottom control bar:
/// - Top row: fixed-width left now-playing cell (cover, title, artist, format line),
///   horizontally centered transport buttons, fixed-width right volume + time cell.
/// - Bottom row: full-width waveform seekbar block.
pub fn show_control_bar(
    ui: &mut Ui,
    player: &PlayerHandle,
    snapshot: &PlayerSnapshot,
    state: &mut ControlBarState,
    frame: FrameTime,
    tokens: ThemeTokens,
) -> bool {
    sync_waveform(state, snapshot, ui.ctx());
    sync_track_art(state, snapshot, ui.ctx());

    // All playback motion runs from the shared UI frame clock.
    let is_playing = snapshot.state == PlaybackState::Playing;
    let dt = frame.dt;
    let status = player.status();
    let peak_l = status.peak_left();
    let peak_r = status.peak_right();
    state.vu_l.update(if is_playing { peak_l } else { 0.0 }, dt);
    state.vu_r.update(if is_playing { peak_r } else { 0.0 }, dt);

    // Extrapolate position on every frame; snapshots alone update too slowly
    // for a smooth playhead at the configured refresh rate.
    let mut playback_secs = state.playback_clock.advance(snapshot, frame.dt);

    // Drop the pending seek once the snapshot reflects it (or if it never arrives).
    if state.waveform.tick_seek_pending(snapshot) {
        playback_secs = state.playback_clock.sync_to_snapshot(snapshot);
    }
    let current_pos_secs = state.waveform.current_position_secs(playback_secs);

    // Row 1: 3-cell fixed layout inside its own rounded, art-tinted gradient block
    let row_height = 76.0_f32;
    let bar_rect = ui
        .allocate_space(Vec2::new(ui.available_width(), row_height))
        .1;
    let bar_tint = control_bar_tint(state.tint_color, tokens);
    draw_control_bar_background(
        ui.ctx(),
        ui.painter(),
        bar_rect,
        bar_tint,
        tokens.control_bar_base,
        tokens.border,
        ThemeTokens::OUTER_RADIUS,
    );
    let avail_rect = bar_rect.shrink2(Vec2::new(12.0, 8.0));

    let gap = 8.0_f32;
    let control_size = Vec2::new(35.0, 35.0);
    let button_spacing = 6.0_f32;
    // Eight buttons with seven gaps; buttons stay centered in the window.
    let center_w = 8.0 * control_size.x + 7.0 * button_spacing;
    let right_w = TIME_CELL_WIDTH + VOLUME_SLIDER_WIDTH + control_size.x + 36.0;
    let icon_size = 18.0_f32;

    let slider_rail_bg = tokens.control_bar_rail;

    // Keep transport buttons horizontally centered unless window is too narrow for center + right
    let max_center_x = (avail_rect.right() - right_w - gap - center_w * 0.5)
        .max(avail_rect.left() + center_w * 0.5);
    let center_x = avail_rect.center().x.min(max_center_x);
    let center_left = (center_x - center_w * 0.5).max(avail_rect.left());
    let center_right = (center_left + center_w).min(avail_rect.right());

    // Shrink left text cell first if space is tight
    let left_right = (center_left - gap).max(avail_rect.left());
    let left_rect = Rect::from_min_max(avail_rect.min, pos2(left_right, avail_rect.bottom()));
    let center_rect = Rect::from_min_max(
        pos2(center_left, avail_rect.top()),
        pos2(center_right, avail_rect.bottom()),
    );
    let right_left = (center_right + gap).max(avail_rect.right() - right_w);
    let right_rect = Rect::from_min_max(
        pos2(right_left, avail_rect.top()),
        pos2(avail_rect.right(), avail_rect.bottom()),
    );

    // VU meter sits to the right of the transport buttons, centered in the gap
    // before the mute/volume cell. It caps its width on wide windows and
    // disappears entirely when the gap gets too narrow.
    let gap_left = center_right + gap;
    let gap_right = (right_left - gap).max(gap_left);
    let available_width = gap_right - gap_left;
    let vu_width = available_width.min(VU_MAX_WIDTH);
    let vu_left = gap_left + (available_width - vu_width) * 0.5;
    let vu_area = Rect::from_min_max(
        pos2(vu_left, avail_rect.top()),
        pos2(vu_left + vu_width, avail_rect.bottom()),
    );

    // 1. Left cell: 56 px cover with title, artist, format line beside it
    if left_rect.width() > 8.0 {
        let mut left_ui = ui.new_child(
            UiBuilder::new()
                .max_rect(left_rect)
                .layout(Layout::left_to_right(Align::Center)),
        );
        left_ui.set_clip_rect(left_rect);
        left_ui.spacing_mut().item_spacing.x = COVER_TEXT_GAP;
        let (cover_rect, _) = left_ui.allocate_exact_size(Vec2::splat(COVER_SIZE), Sense::hover());
        draw_control_bar_cover(&left_ui, cover_rect, state.cover_texture.as_ref(), tokens);

        let text_width = (left_rect.width() - COVER_SIZE - COVER_TEXT_GAP).max(0.0);
        if text_width > 0.0 {
            left_ui.allocate_ui_with_layout(
                Vec2::new(text_width, left_rect.height()),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    if let Some(track) = snapshot.current_track() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&track.title)
                                    .family(FontFamily::Name(GEIST_BOLD_FAMILY.into()))
                                    .size(16.0)
                                    .color(tokens.primary_text),
                            )
                            .truncate(),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(&track.artist)
                                    .family(FontFamily::Name(GEIST_LIGHT_FAMILY.into()))
                                    .size(12.0)
                                    .color(tokens.secondary_text),
                            )
                            .truncate(),
                        );
                        let fmt_line = format_track_line(track);
                        if !fmt_line.is_empty() {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(fmt_line)
                                        .family(FontFamily::Name(GEIST_LIGHT_FAMILY.into()))
                                        .size(11.0)
                                        .color(tokens.secondary_text),
                                )
                                .truncate(),
                            );
                        }
                    } else {
                        ui.add(
                            egui::Label::new(
                                RichText::new("Nothing playing")
                                    .italics()
                                    .color(tokens.secondary_text),
                            )
                            .truncate(),
                        );
                    }
                },
            );
        }
    }

    // 2. Center cell: Transport buttons (fixed position, centered, uniform height)
    // Order: Stop, Restart, Previous, Play/Pause, Next, Randomize, Repeat, Settings
    let mut settings_clicked = false;
    {
        let mut center_ui = ui.new_child(
            UiBuilder::new()
                .max_rect(center_rect)
                .layout(Layout::left_to_right(Align::Center)),
        );
        center_ui.spacing_mut().item_spacing.x = button_spacing;
        center_ui.spacing_mut().button_padding = Vec2::ZERO;

        if icons::icon_button(
            &mut center_ui,
            icons::STOP,
            control_size,
            icon_size,
            tokens.primary_text,
            "stop",
        )
        .clicked()
        {
            let _ = player.send(PlayerCommand::Stop);
        }

        if icons::icon_button(
            &mut center_ui,
            icons::RESTART,
            control_size,
            icon_size,
            tokens.primary_text,
            "restart track",
        )
        .clicked()
        {
            let _ = player.send(PlayerCommand::Restart);
        }

        if icons::icon_button(
            &mut center_ui,
            icons::PREVIOUS,
            control_size,
            icon_size,
            tokens.primary_text,
            "previous track",
        )
        .clicked()
        {
            let _ = player.send(PlayerCommand::Previous);
        }

        let (play_icon, play_tooltip) = if snapshot.state == PlaybackState::Playing {
            (icons::PAUSE, "pause")
        } else {
            (icons::PLAY, "play")
        };
        if icons::icon_button(
            &mut center_ui,
            play_icon,
            control_size,
            icon_size,
            tokens.primary_text,
            play_tooltip,
        )
        .clicked()
        {
            let _ = player.send(PlayerCommand::TogglePlayPause);
        }

        if icons::icon_button(
            &mut center_ui,
            icons::NEXT,
            control_size,
            icon_size,
            tokens.primary_text,
            "next track",
        )
        .clicked()
        {
            let _ = player.send(PlayerCommand::Next);
        }

        if icons::icon_button(
            &mut center_ui,
            icons::SHUFFLE,
            control_size,
            icon_size,
            tokens.primary_text,
            "randomize upcoming queue",
        )
        .clicked()
        {
            let _ = player.send(PlayerCommand::RandomizeQueue);
        }

        let (repeat_icon, repeat_color, repeat_tooltip) = match snapshot.repeat_mode {
            RepeatMode::Off => (icons::REPEAT, tokens.secondary_text, "repeat: off"),
            RepeatMode::Queue => (icons::REPEAT, tokens.accent, "repeat: queue"),
            RepeatMode::Track => (icons::REPEAT_ONCE, tokens.accent, "repeat: track"),
        };
        if icons::icon_button(
            &mut center_ui,
            repeat_icon,
            control_size,
            icon_size,
            repeat_color,
            repeat_tooltip,
        )
        .clicked()
        {
            let _ = player.send(PlayerCommand::SetRepeat(snapshot.repeat_mode.cycle()));
        }

        if icons::icon_button(
            &mut center_ui,
            icons::SETTINGS,
            control_size,
            icon_size,
            tokens.primary_text,
            "settings",
        )
        .clicked()
        {
            settings_clicked = true;
        }
    }

    // 3. Right cell: Volume + Mute toggle and m:ss / m:ss time readout
    if right_rect.width() > 8.0 {
        let mut right_ui = ui.new_child(
            UiBuilder::new()
                .max_rect(right_rect)
                .layout(Layout::right_to_left(Align::Center)),
        );
        right_ui.set_clip_rect(right_rect);
        right_ui.spacing_mut().item_spacing.x = 6.0;
        right_ui.spacing_mut().button_padding = Vec2::ZERO;
        right_ui.spacing_mut().interact_size.y = control_size.y;

        let pos_str = format_time(Duration::from_secs_f64(current_pos_secs.max(0.0)));
        let dur_str = format_time(snapshot.duration);
        right_ui.allocate_ui_with_layout(
            Vec2::new(TIME_CELL_WIDTH, control_size.y),
            Layout::right_to_left(Align::Center),
            |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("{pos_str} / {dur_str}"))
                            .family(FontFamily::Name(GEIST_LIGHT_FAMILY.into()))
                            .size(12.0)
                            .color(tokens.primary_text),
                    )
                    .selectable(false),
                );
            },
        );

        let mut vol = if state.muted { 0.0 } else { snapshot.volume };
        if volume_slider(
            &mut right_ui,
            &mut vol,
            VOLUME_SLIDER_WIDTH,
            control_size.y,
            tokens,
            slider_rail_bg,
        ) {
            state.muted = vol <= 0.0001;
            if !state.muted {
                state.pre_mute_volume = vol;
            }
            let _ = player.send(PlayerCommand::SetVolume(vol));
        }

        let (mute_icon, mute_color, mute_tip) = if state.muted || snapshot.volume <= 0.0001 {
            (icons::VOLUME_MUTED, tokens.secondary_text, "unmute")
        } else {
            (icons::VOLUME_HIGH, tokens.primary_text, "mute")
        };
        if icons::icon_button(
            &mut right_ui,
            mute_icon,
            control_size,
            icon_size,
            mute_color,
            mute_tip,
        )
        .clicked()
        {
            if state.muted || snapshot.volume <= 0.0001 {
                state.muted = false;
                let restore = if state.pre_mute_volume > 0.01 {
                    state.pre_mute_volume
                } else {
                    1.0
                };
                let _ = player.send(PlayerCommand::SetVolume(restore));
            } else {
                state.pre_mute_volume = snapshot.volume;
                state.muted = true;
                let _ = player.send(PlayerCommand::SetVolume(0.0));
            }
        }
    }

    draw_vu_meter(
        ui,
        vu_area,
        &state.vu_l,
        &state.vu_r,
        tokens,
        slider_rail_bg,
    );

    // Row 2: Full-width waveform seekbar block under the buttons
    ui.add_space(ThemeTokens::GUTTER);
    state
        .waveform
        .show(ui, player, snapshot, playback_secs, tokens);

    settings_clicked
}

#[cfg(test)]
mod tests {
    use super::{
        GRADIENT_NEUTRAL_START, MIN_WHITE_CONTRAST, VOLUME_KNOB_RADIUS, VOLUME_SLIDER_WIDTH,
        VU_GRADIENT_START_MIX, VU_GRADIENT_TEXELS, contrast_ratio, control_bar_gradient_image,
        control_bar_tint, format_track_line, gradient_uv, mix_color, volume_fraction_from_x,
        vu_tick_colors,
    };
    use crate::core::TrackItem;
    use crate::ui::theme::ThemeTokens;
    use egui::{Color32, Rect, pos2};
    use std::path::PathBuf;

    #[test]
    fn volume_slider_maps_pointer_along_knob_travel() {
        let rect = Rect::from_min_max(pos2(10.0, 0.0), pos2(10.0 + VOLUME_SLIDER_WIDTH, 35.0));
        let left = 10.0 + VOLUME_KNOB_RADIUS;
        let right = 10.0 + VOLUME_SLIDER_WIDTH - VOLUME_KNOB_RADIUS;
        assert!(volume_fraction_from_x(rect, left).abs() < 1.0e-6);
        assert!((volume_fraction_from_x(rect, right) - 1.0).abs() < 1.0e-6);
        assert!((volume_fraction_from_x(rect, rect.center().x) - 0.5).abs() < 1.0e-6);
        assert_eq!(volume_fraction_from_x(rect, -100.0), 0.0);
        assert_eq!(volume_fraction_from_x(rect, 1000.0), 1.0);
    }

    #[test]
    fn gradient_stays_fixed_to_full_bar_width() {
        let end = Color32::from_rgb(0x4f, 0xa3, 0xff);
        let start = Color32::WHITE.lerp_to_gamma(end, VU_GRADIENT_START_MIX);
        let level = 0.5_f32;
        let fill_end = mix_color(start, end, level);
        // At half of a half-filled bar the color matches a quarter of the full gradient.
        let filled_mid = mix_color(start, fill_end, 0.5);
        let full_quarter = mix_color(start, end, 0.25);
        assert!((filled_mid.r() as i16 - full_quarter.r() as i16).abs() <= 2);
        assert!((filled_mid.g() as i16 - full_quarter.g() as i16).abs() <= 2);
        assert!((filled_mid.b() as i16 - full_quarter.b() as i16).abs() <= 2);
    }

    #[test]
    fn gradient_uv_reveals_fixed_texture_without_stretching() {
        let half = gradient_uv(0.5);
        assert!((half.max.x - 0.5).abs() < 1e-6);
        let full = gradient_uv(1.0);
        let half_texel = 0.5 / VU_GRADIENT_TEXELS as f32;
        assert!((full.min.x - half_texel).abs() < 1e-6);
        assert!((full.max.x - (1.0 - half_texel)).abs() < 1e-6);
    }

    #[test]
    fn test_format_track_line() {
        let mut flac = TrackItem::simple(1, PathBuf::from("a.flac"));
        flac.codec = "FLAC".to_string();
        flac.bit_depth = Some(16);
        assert_eq!(format_track_line(&flac), "FLAC 16-bit");

        let mut aac = TrackItem::simple(2, PathBuf::from("b.m4a"));
        aac.codec = "AAC".to_string();
        aac.bitrate_kbps = Some(256);
        assert_eq!(format_track_line(&aac), "AAC 256 kbps");

        let mut mp3 = TrackItem::simple(3, PathBuf::from("c.mp3"));
        mp3.codec = "MP3".to_string();
        mp3.bitrate_kbps = Some(320);
        assert_eq!(format_track_line(&mp3), "MP3 320 kbps");

        let mut missing = TrackItem::simple(4, PathBuf::from("d.ogg"));
        missing.codec = "Vorbis".to_string();
        assert_eq!(format_track_line(&missing), "Vorbis");
    }

    #[test]
    fn clamp_for_white_text_enforces_wcag_aa_contrast() {
        let bright_yellow = Color32::from_rgb(0xf5, 0xd0, 0x00);
        assert!(super::contrast_ratio_with_white(bright_yellow) < 4.5);
        let clamped = super::clamp_for_white_text(bright_yellow);
        assert!(super::contrast_ratio_with_white(clamped) >= 4.5);

        let dark_gray = Color32::from_rgb(0x33, 0x33, 0x33);
        assert_eq!(super::clamp_for_white_text(dark_gray), dark_gray);
    }

    #[test]
    fn extract_dominant_color_prefers_saturated_common_color() {
        let gray = Color32::from_rgb(0x80, 0x80, 0x80);
        let blue = Color32::from_rgb(0x20, 0x80, 0xff);
        let mut pixels = vec![gray; 20];
        pixels.extend(std::iter::repeat_n(blue, 15));
        let dominant = super::extract_dominant_color(&pixels);
        assert!(super::contrast_ratio_with_white(dominant) >= 4.5);
        assert!(dominant.b() > dominant.r());

        assert_eq!(
            super::extract_dominant_color(&[]),
            super::GRADIENT_NEUTRAL_START
        );
    }

    #[test]
    fn extract_dominant_color_ignores_near_black_noise() {
        let near_black = Color32::from_rgb(0x0b, 0x0a, 0x06);
        let yellow = Color32::from_rgb(0xe7, 0xb7, 0x02);
        let mut pixels = vec![near_black; 36_716];
        pixels.extend(std::iter::repeat_n(yellow, 14_057));
        let dominant = super::extract_dominant_color(&pixels);
        assert!(super::contrast_ratio_with_white(dominant) >= 4.5);
        assert!(dominant.r() > dominant.b() && dominant.g() > dominant.b());
    }

    #[test]
    fn extract_dominant_color_picks_green_over_dark_background() {
        let near_black = Color32::from_rgb(0x01, 0x05, 0x05);
        let dark_teal = Color32::from_rgb(0x02, 0x18, 0x13);
        let dark_green = Color32::from_rgb(0x06, 0x25, 0x19);
        let green = Color32::from_rgb(0x47, 0x96, 0x67);
        let mut pixels = vec![near_black; 32_758];
        pixels.extend(std::iter::repeat_n(dark_teal, 13_099));
        pixels.extend(std::iter::repeat_n(dark_green, 11_674));
        pixels.extend(std::iter::repeat_n(green, 7_072));
        let dominant = super::extract_dominant_color(&pixels);
        assert!(super::contrast_ratio_with_white(dominant) >= 4.5);
        assert!(dominant.g() > dominant.r() && dominant.g() > dominant.b());
        assert!(dominant.g() >= 100);
    }

    #[test]
    fn light_control_bar_gradient_keeps_foregrounds_above_4_5() {
        let tokens = ThemeTokens::LIGHT;
        assert!(!tokens.dark_mode);
        let raw_tints = [
            GRADIENT_NEUTRAL_START,
            Color32::from_rgb(0xf5, 0xd0, 0x00),
            Color32::from_rgb(0xff, 0x00, 0x00),
            Color32::from_rgb(0x00, 0xff, 0x00),
            Color32::from_rgb(0x00, 0x00, 0xff),
            Color32::from_rgb(0x00, 0x00, 0x00),
            Color32::from_rgb(0xff, 0xff, 0xff),
            Color32::from_rgb(0x80, 0x80, 0x80),
        ];
        for raw in raw_tints {
            let tint = control_bar_tint(raw, tokens);
            let gradient = control_bar_gradient_image(tint, tokens.control_bar_base);
            for pixel in gradient.pixels {
                for fg in [
                    tokens.primary_text,
                    tokens.secondary_text,
                    tokens.accent,
                    tokens.control_bar_rail,
                ] {
                    let ratio = contrast_ratio(fg, pixel);
                    assert!(
                        ratio >= MIN_WHITE_CONTRAST,
                        "fg {fg:?} on gradient pixel {pixel:?} for raw tint {raw:?} was {ratio:.2}"
                    );
                }
            }
        }
    }

    #[test]
    fn light_mode_controls_and_tooltip_meet_contrast() {
        let tokens = ThemeTokens::LIGHT;
        assert_eq!(tokens.control_bar_base, Color32::from_rgb(0xff, 0xff, 0xff));
        assert_eq!(
            tokens.control_bar_neutral,
            Color32::from_rgb(0xe9, 0xeb, 0xef)
        );

        // Text and icon buttons sit on panel (inactive) or raised (hover/active).
        for bg in [
            tokens.panel,
            tokens.raised,
            tokens.inset,
            tokens.window_background,
        ] {
            for fg in [
                tokens.primary_text,
                tokens.secondary_text,
                tokens.quiet_text,
                tokens.accent,
            ] {
                let ratio = contrast_ratio(fg, bg);
                assert!(
                    ratio >= MIN_WHITE_CONTRAST,
                    "fg {fg:?} on {bg:?} was {ratio:.2}"
                );
            }
        }

        // VU rail, volume rail and gradient base/neutral backgrounds.
        for bg in [
            tokens.control_bar_base,
            tokens.control_bar_neutral,
            tokens.panel,
        ] {
            assert!(contrast_ratio(tokens.control_bar_rail, bg) >= MIN_WHITE_CONTRAST);
        }
        assert!(
            contrast_ratio(tokens.control_bar_fill, tokens.control_bar_rail) >= MIN_WHITE_CONTRAST
        );

        // VU peak-hold ticks on both rail and fill, clipping or not.
        for clipping in [false, true] {
            let (on_rail, on_fill) = vu_tick_colors(tokens, clipping);
            let rail_ratio = contrast_ratio(on_rail, tokens.control_bar_rail);
            assert!(
                rail_ratio >= MIN_WHITE_CONTRAST,
                "clipping={clipping} tick on rail was {rail_ratio:.2}"
            );
            let fill_ratio = contrast_ratio(on_fill, tokens.control_bar_fill);
            assert!(
                fill_ratio >= MIN_WHITE_CONTRAST,
                "clipping={clipping} tick on fill was {fill_ratio:.2}"
            );
        }

        // Seek tooltip and waveform colors.
        assert!(
            contrast_ratio(tokens.tooltip_text, tokens.tooltip_background) >= MIN_WHITE_CONTRAST
        );
        assert!(contrast_ratio(tokens.waveform_unplayed, tokens.panel) >= MIN_WHITE_CONTRAST);
        assert!(contrast_ratio(tokens.accent, tokens.panel) >= MIN_WHITE_CONTRAST);
        assert!(contrast_ratio(tokens.secondary_text, tokens.panel) >= MIN_WHITE_CONTRAST);
    }

    #[test]
    fn dark_mode_control_bar_tokens_are_unchanged() {
        let tokens = ThemeTokens::DARK;
        assert!(tokens.dark_mode);
        assert_eq!(tokens.control_bar_base, Color32::from_rgb(0x26, 0x26, 0x26));
        assert_eq!(
            tokens.control_bar_neutral, GRADIENT_NEUTRAL_START,
            "dark neutral start must stay #333333"
        );
        assert_eq!(tokens.control_bar_rail, Color32::from_rgb(0x3c, 0x3c, 0x3c));
        assert_eq!(tokens.control_bar_fill, Color32::from_rgb(0x4f, 0xa3, 0xff));
        assert_eq!(
            tokens.tooltip_background,
            Color32::from_rgb(0x20, 0x20, 0x20)
        );
        assert_eq!(tokens.tooltip_text, Color32::from_rgb(0xe8, 0xe8, 0xe8));
        assert_eq!(
            tokens.waveform_unplayed,
            Color32::from_rgb(0x8a, 0x8a, 0x8a)
        );

        let raw = Color32::from_rgb(0xf5, 0xd0, 0x00);
        assert_eq!(control_bar_tint(raw, tokens), raw);
        let gradient = control_bar_gradient_image(raw, tokens.control_bar_base);
        assert_eq!(gradient.pixels[0], raw);
        assert_eq!(
            *gradient.pixels.last().expect("gradient pixel"),
            Color32::from_rgb(0x26, 0x26, 0x26)
        );
    }
}
