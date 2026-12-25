//! Bottom transport control bar with fixed-center transport buttons,
//! truncated now-playing metadata, waveform seekbar, volume/mute control,
//! and time readout.

use std::time::Duration;

use egui::{
    Align, Align2, Color32, ColorImage, CornerRadius, FontFamily, FontId, Id, Layout, Painter,
    Rect, RichText, Slider, TextureHandle, TextureOptions, Ui, UiBuilder, Vec2, epaint::RectShape,
    pos2,
};

use crate::core::{
    PlaybackState, PlayerCommand, PlayerHandle, PlayerSnapshot, RepeatMode, TrackItem,
};
use crate::library::db::default_db_path;
use crate::library::waveform_store::{WaveformEvent, WaveformJob, WaveformWorker};
use crate::ui::fonts::{GEIST_BOLD_FAMILY, GEIST_LIGHT_FAMILY};
use crate::ui::frame_clock::FrameTime;
use crate::ui::icons;
use crate::ui::playback_clock::PlaybackClock;
use crate::ui::theme::ThemeTokens;
use crate::ui::vu::VuBallistics;
use crate::ui::waveform_bar::WaveformBarState;

/// UI-local transient state for the control bar (waveform work, mute memory).
pub struct ControlBarState {
    pub waveform_worker: Option<WaveformWorker>,
    pub waveform_generation: u64,
    pub waveform: WaveformBarState,
    pub playback_clock: PlaybackClock,
    pub muted: bool,
    pub pre_mute_volume: f32,
    pub vu_l: VuBallistics,
    pub vu_r: VuBallistics,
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
    let gradient = ui.ctx().load_texture_cached(
        "statistical_player_vu_gradient",
        Id::unique("statistical_player_vu_gradient"),
        vu_gradient_image(tokens.accent),
        TextureOptions::LINEAR,
    );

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
        if level > 0.0 {
            draw_gradient_fill(painter, rail, level, &gradient, tokens.accent);
        }

        let hold = vu.peak_hold_fraction();
        if hold > 0.0 {
            let tick_x = (bar_left + bar_width * hold).clamp(bar_left, bar_left + bar_width - 2.0);
            let tick_color = if clipping {
                tokens.accent
            } else {
                tokens.primary_text
            };
            let tick = Rect::from_min_size(pos2(tick_x, top), Vec2::new(2.0, VU_BAR_HEIGHT));
            painter.rect_filled(tick, CornerRadius::same(1), tick_color);
        }
    }
}

/// Renders the bottom control bar:
/// - Top row: fixed-width left now-playing cell (title, artist, format line),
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

    // Row 1: 3-cell fixed layout (Left: Now playing, Center: Transport buttons, Right: Volume + Time)
    let row_height = 54.0_f32;
    let avail_rect = ui
        .allocate_space(Vec2::new(ui.available_width(), row_height))
        .1;

    let gap = 8.0_f32;
    let control_size = Vec2::new(35.0, 35.0);
    let button_spacing = 6.0_f32;
    // Eight buttons with seven gaps; buttons stay centered in the window.
    let center_w = 8.0 * control_size.x + 7.0 * button_spacing;
    let right_w = 205.0_f32;
    let icon_size = 18.0_f32;

    let slider_rail_bg = if ui.visuals().dark_mode {
        Color32::from_rgb(0x3c, 0x3c, 0x3c)
    } else {
        Color32::from_rgb(0xd0, 0xd4, 0xdc)
    };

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

    // 1. Left cell: Title, Artist, Format line (truncated with ellipsis, no wrap)
    if left_rect.width() > 8.0 {
        let mut left_ui = ui.new_child(
            UiBuilder::new()
                .max_rect(left_rect)
                .layout(Layout::top_down(Align::Min)),
        );
        left_ui.set_clip_rect(left_rect);
        left_ui.spacing_mut().item_spacing.y = 1.0;

        if let Some(track) = snapshot.current_track() {
            left_ui.add(
                egui::Label::new(
                    RichText::new(&track.title)
                        .family(FontFamily::Name(GEIST_BOLD_FAMILY.into()))
                        .size(16.0)
                        .color(tokens.primary_text),
                )
                .truncate(),
            );
            left_ui.add(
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
                left_ui.add(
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
            left_ui.add(
                egui::Label::new(
                    RichText::new("Nothing playing")
                        .italics()
                        .color(tokens.secondary_text),
                )
                .truncate(),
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
            "Stop",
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
            "Restart track",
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
            "Previous track",
        )
        .clicked()
        {
            let _ = player.send(PlayerCommand::Previous);
        }

        let (play_icon, play_tooltip) = if snapshot.state == PlaybackState::Playing {
            (icons::PAUSE, "Pause")
        } else {
            (icons::PLAY, "Play")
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
            "Next track",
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
            "Randomize upcoming queue",
        )
        .clicked()
        {
            let _ = player.send(PlayerCommand::RandomizeQueue);
        }

        let (repeat_icon, repeat_color, repeat_tooltip) = match snapshot.repeat_mode {
            RepeatMode::Off => (icons::REPEAT, tokens.secondary_text, "Repeat: Off"),
            RepeatMode::Queue => (icons::REPEAT, tokens.accent, "Repeat: Queue"),
            RepeatMode::Track => (icons::REPEAT_ONCE, tokens.accent, "Repeat: Track"),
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
            "Settings",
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
        right_ui.label(
            RichText::new(format!("{pos_str} / {dur_str}"))
                .monospace()
                .size(12.0)
                .color(tokens.primary_text),
        );

        let mut vol = if state.muted { 0.0 } else { snapshot.volume };
        right_ui.scope(|ui| {
            ui.visuals_mut().widgets.inactive.bg_fill = slider_rail_bg;
            ui.spacing_mut().slider_width = 68.0;
            let vol_resp = ui.add(
                Slider::new(&mut vol, 0.0..=1.0)
                    .show_value(false)
                    .trailing_fill(true),
            );
            if vol_resp.changed() {
                state.muted = vol <= 0.0001;
                if !state.muted {
                    state.pre_mute_volume = vol;
                }
                let _ = player.send(PlayerCommand::SetVolume(vol));
            }
        });

        let (mute_icon, mute_color, mute_tip) = if state.muted || snapshot.volume <= 0.0001 {
            (icons::VOLUME_MUTED, tokens.secondary_text, "Unmute")
        } else {
            (icons::VOLUME_HIGH, tokens.primary_text, "Mute")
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
    ui.add_space(2.0);
    state
        .waveform
        .show(ui, player, snapshot, playback_secs, tokens);

    settings_clicked
}

#[cfg(test)]
mod tests {
    use super::{
        VU_GRADIENT_START_MIX, VU_GRADIENT_TEXELS, format_track_line, gradient_uv, mix_color,
    };
    use crate::core::TrackItem;
    use egui::Color32;
    use std::path::PathBuf;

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
}
