//! Bottom transport control bar with fixed-center transport buttons,
//! truncated now-playing metadata, seek slider, volume/mute control, and time readout.

use std::time::{Duration, Instant};

use egui::{Align, Layout, Rect, RichText, Slider, Ui, UiBuilder, Vec2, pos2};

use crate::core::{
    PlaybackState, PlayerCommand, PlayerHandle, PlayerSnapshot, RepeatMode, TrackItem,
};
use crate::ui::theme::ThemeTokens;

/// UI-local transient state for the control bar (seek drag preview & mute memory).
#[derive(Debug, Clone)]
pub struct ControlBarState {
    pub seek_dragging: bool,
    pub seek_preview_secs: f64,
    pub last_seek_sent: Option<Instant>,
    pub muted: bool,
    pub pre_mute_volume: f32,
}

impl Default for ControlBarState {
    fn default() -> Self {
        Self {
            seek_dragging: false,
            seek_preview_secs: 0.0,
            last_seek_sent: None,
            muted: false,
            pre_mute_volume: 1.0,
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

/// Renders the bottom control bar:
/// - Top row: fixed-width left now-playing cell (title, artist, format line),
///   horizontally centered transport buttons, fixed-width right volume + time cell.
/// - Bottom row: full-width seek slider.
pub fn show_control_bar(
    ui: &mut Ui,
    player: &PlayerHandle,
    snapshot: &PlayerSnapshot,
    state: &mut ControlBarState,
    tokens: ThemeTokens,
) {
    let total_dur_secs = snapshot.duration.as_secs_f64();
    let current_pos_secs = if state.seek_dragging {
        state.seek_preview_secs
    } else {
        snapshot.position.as_secs_f64()
    };

    // Row 1: 3-cell fixed layout (Left: Now playing, Center: Transport buttons, Right: Volume + Time)
    let row_height = 54.0_f32;
    let avail_rect = ui
        .allocate_space(Vec2::new(ui.available_width(), row_height))
        .1;

    let gap = 8.0_f32;
    let center_w = 440.0_f32;
    let right_w = 200.0_f32;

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
                        .strong()
                        .color(tokens.primary_text),
                )
                .truncate(),
            );
            left_ui.add(
                egui::Label::new(
                    RichText::new(&track.artist)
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

    // 2. Center cell: Transport buttons (fixed position, centered)
    {
        let mut center_ui = ui.new_child(
            UiBuilder::new()
                .max_rect(center_rect)
                .layout(Layout::left_to_right(Align::Center)),
        );
        center_ui.spacing_mut().item_spacing.x = 4.0;
        center_ui.spacing_mut().button_padding = Vec2::new(6.0, 4.0);

        if center_ui.button("Restart").clicked() {
            let _ = player.send(PlayerCommand::Restart);
        }
        if center_ui.button("Previous").clicked() {
            let _ = player.send(PlayerCommand::Previous);
        }
        if center_ui.button("Stop").clicked() {
            let _ = player.send(PlayerCommand::Stop);
        }

        let play_pause_label = if snapshot.state == PlaybackState::Playing {
            "Pause"
        } else {
            "Play"
        };
        if center_ui
            .add_sized([50.0, 24.0], egui::Button::new(play_pause_label))
            .clicked()
        {
            let _ = player.send(PlayerCommand::TogglePlayPause);
        }

        if center_ui.button("Next").clicked() {
            let _ = player.send(PlayerCommand::Next);
        }
        if center_ui.button("Randomize").clicked() {
            let _ = player.send(PlayerCommand::RandomizeQueue);
        }

        let repeat_label = match snapshot.repeat_mode {
            RepeatMode::Off => "Repeat: Off",
            RepeatMode::Queue => "Repeat: Queue",
            RepeatMode::Track => "Repeat: Track",
        };
        if center_ui
            .add_sized([94.0, 24.0], egui::Button::new(repeat_label))
            .clicked()
        {
            let _ = player.send(PlayerCommand::SetRepeat(snapshot.repeat_mode.cycle()));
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

        let pos_str = format_time(Duration::from_secs_f64(current_pos_secs.max(0.0)));
        let dur_str = format_time(snapshot.duration);
        right_ui.label(
            RichText::new(format!("{pos_str} / {dur_str}"))
                .monospace()
                .size(12.0)
                .color(tokens.primary_text),
        );

        let mut vol = if state.muted { 0.0 } else { snapshot.volume };
        right_ui.spacing_mut().slider_width = 68.0;
        let vol_resp = right_ui.add(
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

        let mute_icon = if state.muted || snapshot.volume <= 0.0001 {
            "🔇"
        } else {
            "🔊"
        };
        if right_ui
            .add_sized([26.0, 22.0], egui::Button::new(mute_icon))
            .on_hover_text("Toggle mute")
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

    // Row 2: Full-width Seek slider under the buttons
    ui.add_space(2.0);
    let can_seek = total_dur_secs > 0.0 && snapshot.current_track().is_some();
    let max_secs = if can_seek { total_dur_secs } else { 1.0 };
    let mut slider_val = if can_seek {
        current_pos_secs.clamp(0.0, max_secs)
    } else {
        0.0
    };

    ui.add_enabled_ui(can_seek, |ui| {
        ui.spacing_mut().slider_width = ui.available_width();
        let seek_resp = ui.add(
            Slider::new(&mut slider_val, 0.0..=max_secs)
                .show_value(false)
                .trailing_fill(true),
        );

        if seek_resp.drag_started() {
            state.seek_dragging = true;
            state.seek_preview_secs = slider_val;
        }

        if seek_resp.dragged() {
            state.seek_dragging = true;
            state.seek_preview_secs = slider_val;

            let should_send = state
                .last_seek_sent
                .map(|t| t.elapsed() >= Duration::from_millis(100))
                .unwrap_or(true);
            if should_send {
                let _ = player.send(PlayerCommand::Seek(Duration::from_secs_f64(slider_val)));
                state.last_seek_sent = Some(Instant::now());
            }
        } else if seek_resp.drag_stopped() {
            state.seek_dragging = false;
            state.seek_preview_secs = slider_val;
            let _ = player.send(PlayerCommand::Seek(Duration::from_secs_f64(slider_val)));
            state.last_seek_sent = Some(Instant::now());
        } else if seek_resp.changed() {
            // Single click jump on the slider track
            state.seek_preview_secs = slider_val;
            let _ = player.send(PlayerCommand::Seek(Duration::from_secs_f64(slider_val)));
            state.last_seek_sent = Some(Instant::now());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::format_track_line;
    use crate::core::TrackItem;
    use std::path::PathBuf;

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
