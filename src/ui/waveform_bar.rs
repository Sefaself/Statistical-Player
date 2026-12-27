//! Full-width waveform seekbar block drawn under the control bar.
//!
//! The rebucketed waveform is rendered once into a white-on-transparent
//! texture and then drawn twice per frame with clip rectangles: unplayed gray
//! and played accent blue. While no waveform data is ready, a flat dim line is
//! drawn instead.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use egui::{
    Color32, ColorImage, CornerRadius, FontFamily, FontId, Painter, Rect, Sense, Stroke,
    StrokeKind, TextureHandle, TextureOptions, Ui, Vec2, pos2,
};

use crate::audio::waveform::rebucket;
use crate::core::{PlaybackState, PlayerCommand, PlayerHandle, PlayerSnapshot};
use crate::ui::fonts::GEIST_LIGHT_FAMILY;
use crate::ui::theme::ThemeTokens;

const BLOCK_HEIGHT: f32 = 84.0;
const BLOCK_CORNER: u8 = ThemeTokens::OUTER_RADIUS;
const WAVE_PADDING_X: f32 = 8.0;
const WAVE_PADDING_Y: f32 = 8.0;

const DIM_LINE_COLOR: Color32 = Color32::from_rgba_premultiplied(0x50, 0x50, 0x50, 0x80);

/// How close the player snapshot must be to a seek target before the seekbar
/// switches from the pending target back to the snapshot position.
const SEEK_SETTLE_TOLERANCE_SECS: f64 = 0.25;

/// Safety net: stop showing a pending seek target after this long.
const SEEK_PENDING_TIMEOUT: Duration = Duration::from_secs(1);

/// Converts a logical point size to physical texture pixels.
fn physical_pixels(logical: f32, pixels_per_point: f32) -> usize {
    (logical * pixels_per_point).round().max(1.0) as usize
}

#[derive(Default)]
struct RebucketCache {
    /// Path, logical width, and `pixels_per_point` bits.
    key: Option<(PathBuf, usize, u32)>,
    peaks: Vec<(i8, i8)>,
}

impl RebucketCache {
    fn get_or_update(
        &mut self,
        path: &Path,
        source: &[(i8, i8)],
        width: usize,
        pixels_per_point: f32,
    ) -> &[(i8, i8)] {
        let scale_bits = pixels_per_point.to_bits();
        let same = self
            .key
            .as_ref()
            .is_some_and(|(key_path, key_width, key_scale)| {
                key_path == path && *key_width == width && *key_scale == scale_bits
            });
        if !same {
            let physical_width = physical_pixels(width as f32, pixels_per_point);
            self.peaks = rebucket(source, physical_width);
            self.key = Some((path.to_path_buf(), width, scale_bits));
        }
        &self.peaks
    }

    #[cfg(test)]
    fn key(&self) -> Option<(PathBuf, usize, u32)> {
        self.key.clone()
    }
}

/// X coordinate of the played/unplayed clip boundary inside `rect`.
fn played_clip_x(rect: Rect, fraction: f32) -> f32 {
    rect.left() + rect.width() * fraction.clamp(0.0, 1.0)
}

fn format_mss(secs: f64) -> String {
    let total = secs.max(0.0).floor() as u64;
    format!("{}:{:02}", total / 60, total % 60)
}

fn draw_time_tooltip(painter: &Painter, wave_rect: Rect, x: f32, secs: f64, tokens: ThemeTokens) {
    let font = FontId::new(11.0, FontFamily::Name(GEIST_LIGHT_FAMILY.into()));
    let galley = painter.layout_no_wrap(format_mss(secs), font.clone(), tokens.tooltip_text);
    // Keep the box a fixed size for all m:ss/mm:ss values so hovering does not
    // make the tooltip jitter as the digits change.
    let reference_width = painter
        .layout_no_wrap("00:00".to_owned(), font, tokens.tooltip_text)
        .size()
        .x;
    let text_size = galley.size();
    let padding = Vec2::new(6.0, 3.0);
    let box_size = Vec2::new(
        reference_width.max(text_size.x) + padding.x * 2.0,
        text_size.y + padding.y * 2.0,
    );
    let half_width = box_size.x * 0.5;
    let center_x = if wave_rect.width() >= half_width * 2.0 {
        x.clamp(
            wave_rect.left() + half_width,
            wave_rect.right() - half_width,
        )
    } else {
        wave_rect.center().x
    };
    let rect = Rect::from_center_size(
        pos2(center_x, wave_rect.top() + box_size.y * 0.5 + 2.0),
        box_size,
    );
    painter.rect_filled(rect, CornerRadius::same(4), tokens.tooltip_background);
    painter.galley(
        pos2(
            rect.center().x - text_size.x * 0.5,
            rect.center().y - text_size.y * 0.5,
        ),
        galley,
        tokens.tooltip_text,
    );
}

/// Draws one column of the mirrored waveform from its min/max bucket.
fn render_waveform_image(peaks: &[(i8, i8)], width: usize, height: usize) -> ColorImage {
    let width = width.max(1);
    let height = height.max(1);
    let mut pixels = vec![Color32::TRANSPARENT; width * height];
    let center = (height as f32 - 1.0) * 0.5;
    let radius = (height as f32 * 0.5 - 1.0).max(1.0);

    for (x, &(lo, hi)) in peaks.iter().take(width).enumerate() {
        let extent = ((lo as f32).abs().max((hi as f32).abs()) / 127.0).clamp(0.0, 1.0);
        if extent <= 0.0 {
            continue;
        }
        let half = (extent * radius).max(0.5);
        let y_start = (center - half).floor().clamp(0.0, height as f32 - 1.0) as usize;
        let y_end = (center + half).ceil().clamp(0.0, height as f32 - 1.0) as usize;
        for y in y_start..=y_end {
            pixels[y * width + x] = Color32::WHITE;
        }
    }

    ColorImage::new([width, height], pixels)
}

/// Persistent UI state for the waveform seekbar.
pub struct WaveformBarState {
    pub track_path: Option<PathBuf>,
    pub peaks: Option<Vec<(i8, i8)>>,
    texture: Option<TextureHandle>,
    /// Path, logical width, and `pixels_per_point` bits.
    texture_key: Option<(PathBuf, usize, u32)>,
    rebucket_cache: RebucketCache,
    pub seek_dragging: bool,
    pub seek_preview_secs: f64,
    pub seek_pending: Option<(Duration, Instant)>,
}

impl Default for WaveformBarState {
    fn default() -> Self {
        Self {
            track_path: None,
            peaks: None,
            texture: None,
            texture_key: None,
            rebucket_cache: RebucketCache::default(),
            seek_dragging: false,
            seek_preview_secs: 0.0,
            seek_pending: None,
        }
    }
}

impl WaveformBarState {
    /// Clears waveform data when the current track path changes.
    pub fn begin_track(&mut self, track_path: Option<PathBuf>) {
        if self.track_path != track_path {
            self.track_path = track_path;
            self.peaks = None;
            self.texture = None;
            self.texture_key = None;
            self.rebucket_cache = RebucketCache::default();
            self.seek_dragging = false;
            self.seek_preview_secs = 0.0;
            self.seek_pending = None;
        }
    }

    /// Accepts waveform data for the current track path.
    pub fn set_peaks(&mut self, track_path: &Path, peaks: Vec<(i8, i8)>) {
        if self.track_path.as_deref() == Some(track_path) {
            self.peaks = Some(peaks);
            self.texture = None;
            self.texture_key = None;
            self.rebucket_cache = RebucketCache::default();
        }
    }

    /// Drops the pending seek once playback reflects it or the timeout expires.
    /// Returns true when a pending seek was cleared this frame.
    pub fn tick_seek_pending(&mut self, snapshot: &PlayerSnapshot) -> bool {
        if let Some((target, sent_at)) = self.seek_pending {
            let arrived = (snapshot.position.as_secs_f64() - target.as_secs_f64()).abs()
                <= SEEK_SETTLE_TOLERANCE_SECS;
            if arrived || sent_at.elapsed() >= SEEK_PENDING_TIMEOUT {
                self.seek_pending = None;
                return true;
            }
        }
        false
    }

    /// Position in source time shown by the waveform playhead and time readout.
    pub fn current_position_secs(&self, playback_position_secs: f64) -> f64 {
        if self.seek_dragging {
            self.seek_preview_secs
        } else if let Some((target, _)) = self.seek_pending {
            target.as_secs_f64()
        } else {
            playback_position_secs
        }
    }

    /// Draws the full-width waveform block. No animation is requested here.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        player: &PlayerHandle,
        snapshot: &PlayerSnapshot,
        playback_position_secs: f64,
        tokens: ThemeTokens,
    ) {
        let duration_secs = snapshot.duration.as_secs_f64();
        let can_seek = duration_secs > 0.0 && snapshot.current_track().is_some();
        let sense = if can_seek {
            Sense::click_and_drag()
        } else {
            Sense::hover()
        };
        let (block_rect, response) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), BLOCK_HEIGHT), sense);
        let painter = ui.painter();
        let block_bg = tokens.panel;
        let border = tokens.border;
        let corner = CornerRadius::same(BLOCK_CORNER);
        painter.rect_filled(block_rect, corner, block_bg);
        painter.rect_stroke(
            block_rect,
            corner,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );

        let wave_rect = block_rect.shrink2(Vec2::new(WAVE_PADDING_X, WAVE_PADDING_Y));
        if wave_rect.width() <= 1.0 || wave_rect.height() <= 1.0 {
            return;
        }
        let width = wave_rect.width().floor().max(1.0) as usize;
        let height = wave_rect.height().floor().max(1.0) as usize;
        let pixels_per_point = ui.ctx().pixels_per_point();
        let scale_bits = pixels_per_point.to_bits();
        let physical_width = physical_pixels(width as f32, pixels_per_point);
        let physical_height = physical_pixels(height as f32, pixels_per_point);

        let pointer_to_secs = |x: f32| -> f64 {
            let fraction = ((x - wave_rect.left()) / wave_rect.width()).clamp(0.0, 1.0);
            fraction as f64 * duration_secs
        };

        if can_seek {
            let current_secs = self.current_position_secs(playback_position_secs).max(0.0);
            if response.drag_started() {
                self.seek_dragging = true;
                self.seek_pending = None;
                self.seek_preview_secs = response
                    .interact_pointer_pos()
                    .map_or(current_secs, |pos| pointer_to_secs(pos.x));
            }

            if response.dragged() {
                self.seek_dragging = true;
                if let Some(pos) = response.interact_pointer_pos() {
                    self.seek_preview_secs = pointer_to_secs(pos.x);
                }
            } else if response.drag_stopped() {
                let was_dragging = self.seek_dragging;
                self.seek_dragging = false;
                if let Some(pos) = response.interact_pointer_pos() {
                    self.seek_preview_secs = pointer_to_secs(pos.x);
                }
                self.seek_preview_secs = self.seek_preview_secs.clamp(0.0, duration_secs);
                let target = Duration::from_secs_f64(self.seek_preview_secs);
                if was_dragging {
                    let _ = player.send(PlayerCommand::Seek(target));
                    if snapshot.state != PlaybackState::Stopped {
                        self.seek_pending = Some((target, Instant::now()));
                    }
                }
            } else if response.clicked()
                && let Some(pos) = response
                    .interact_pointer_pos()
                    .or_else(|| response.hover_pos())
            {
                let target_secs = pointer_to_secs(pos.x).clamp(0.0, duration_secs);
                let target = Duration::from_secs_f64(target_secs);
                self.seek_preview_secs = target_secs;
                let _ = player.send(PlayerCommand::Seek(target));
                if snapshot.state != PlaybackState::Stopped {
                    self.seek_pending = Some((target, Instant::now()));
                }
            }
        }

        let position_secs = self.current_position_secs(playback_position_secs);
        let played_fraction = if duration_secs > 0.0 {
            (position_secs / duration_secs).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        let played_x = played_clip_x(wave_rect, played_fraction);

        if let (Some(track_path), Some(peaks)) = (self.track_path.as_deref(), self.peaks.as_deref())
        {
            let needs_texture = self.texture.is_none()
                || !self
                    .texture_key
                    .as_ref()
                    .is_some_and(|(key_path, key_width, key_scale)| {
                        key_path == track_path && *key_width == width && *key_scale == scale_bits
                    });
            if needs_texture {
                let image = {
                    let rebucketed = self.rebucket_cache.get_or_update(
                        track_path,
                        peaks,
                        width,
                        pixels_per_point,
                    );
                    render_waveform_image(rebucketed, physical_width, physical_height)
                };
                self.texture = Some(ui.ctx().load_texture(
                    "statistical_player_waveform",
                    image,
                    TextureOptions::NEAREST,
                ));
                self.texture_key = Some((track_path.to_path_buf(), width, scale_bits));
            }

            if let Some(texture) = self.texture.as_ref() {
                let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                let unplayed = Rect::from_min_max(pos2(played_x, wave_rect.top()), wave_rect.max);
                if unplayed.width() > 0.0 {
                    painter.with_clip_rect(unplayed.intersect(wave_rect)).image(
                        texture.id(),
                        wave_rect,
                        uv,
                        tokens.waveform_unplayed,
                    );
                }
                let played = Rect::from_min_max(wave_rect.min, pos2(played_x, wave_rect.max.y));
                if played.width() > 0.0 {
                    painter.with_clip_rect(played.intersect(wave_rect)).image(
                        texture.id(),
                        wave_rect,
                        uv,
                        tokens.accent,
                    );
                }
            }
        } else {
            let center_y = wave_rect.center().y;
            let line_color = if tokens.dark_mode {
                DIM_LINE_COLOR
            } else {
                tokens.secondary_text
            };
            painter.line_segment(
                [
                    pos2(wave_rect.left(), center_y),
                    pos2(wave_rect.right(), center_y),
                ],
                Stroke::new(1.5, line_color),
            );
        }

        if !self.seek_dragging && duration_secs > 0.0 && snapshot.current_track().is_some() {
            painter.line_segment(
                [
                    pos2(played_x, wave_rect.top()),
                    pos2(played_x, wave_rect.bottom()),
                ],
                Stroke::new(1.5, tokens.primary_text),
            );
        }

        let hover_line = if can_seek && !self.seek_dragging {
            response
                .hover_pos()
                .filter(|pos| block_rect.contains(*pos))
                .map(|pos| {
                    let x = pos.x.clamp(wave_rect.left(), wave_rect.right());
                    (x, pointer_to_secs(x))
                })
        } else {
            None
        };
        let preview_line = if self.seek_dragging && duration_secs > 0.0 {
            let secs = self.seek_preview_secs.clamp(0.0, duration_secs);
            Some((played_x, secs))
        } else {
            hover_line
        };

        if let Some((x, secs)) = preview_line {
            let line_color = if self.seek_dragging {
                if tokens.dark_mode {
                    Color32::WHITE
                } else {
                    tokens.accent
                }
            } else {
                tokens.secondary_text
            };
            painter.line_segment(
                [pos2(x, wave_rect.top()), pos2(x, wave_rect.bottom())],
                Stroke::new(1.0, line_color),
            );
            draw_time_tooltip(painter, wave_rect, x, secs, tokens);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: f32, right: f32) -> Rect {
        Rect::from_min_max(pos2(left, 10.0), pos2(right, 30.0))
    }

    #[test]
    fn played_fraction_maps_to_clip_x() {
        let r = rect(10.0, 110.0);
        assert_eq!(played_clip_x(r, 0.0), 10.0);
        assert_eq!(played_clip_x(r, 0.5), 60.0);
        assert_eq!(played_clip_x(r, 1.0), 110.0);
        assert_eq!(played_clip_x(r, -0.5), 10.0);
        assert_eq!(played_clip_x(r, 1.5), 110.0);
    }

    #[test]
    fn rebucket_cache_is_keyed_by_path_width_and_scale() {
        let mut cache = RebucketCache::default();
        let source = [(-10, 10), (0, 0)];
        let track_a = Path::new("a.flac");
        let track_b = Path::new("b.flac");
        let first = cache.get_or_update(track_a, &source, 4, 1.0).to_vec();
        assert_eq!(
            cache.key(),
            Some((track_a.to_path_buf(), 4, 1.0_f32.to_bits()))
        );
        assert_eq!(first, vec![(-10, 10), (-10, 10), (0, 0), (0, 0)]);

        // Same key reuses the cached peaks even if the source changes.
        let changed = [(5, 5), (5, 5)];
        let same = cache.get_or_update(track_a, &changed, 4, 1.0).to_vec();
        assert_eq!(same, first);
        assert_eq!(
            cache.key(),
            Some((track_a.to_path_buf(), 4, 1.0_f32.to_bits()))
        );

        // A new width recomputes.
        let stretched = cache.get_or_update(track_a, &changed, 3, 1.0).to_vec();
        assert_eq!(stretched, vec![(5, 5), (5, 5), (5, 5)]);
        assert_eq!(
            cache.key(),
            Some((track_a.to_path_buf(), 3, 1.0_f32.to_bits()))
        );

        // A new scale recomputes at the same logical width.
        let hidpi = cache.get_or_update(track_a, &changed, 3, 2.0).to_vec();
        assert_eq!(hidpi.len(), 6);
        assert_eq!(
            cache.key(),
            Some((track_a.to_path_buf(), 3, 2.0_f32.to_bits()))
        );

        // A new path recomputes even with the same width and scale.
        let other = cache.get_or_update(track_b, &changed, 3, 2.0).to_vec();
        assert_eq!(other, vec![(5, 5); 6]);
        assert_eq!(
            cache.key(),
            Some((track_b.to_path_buf(), 3, 2.0_f32.to_bits()))
        );
    }

    #[test]
    fn physical_pixels_scales_and_clamps() {
        assert_eq!(physical_pixels(100.0, 1.0), 100);
        assert_eq!(physical_pixels(100.0, 1.5), 150);
        assert_eq!(physical_pixels(101.0, 1.25), 126);
        assert_eq!(physical_pixels(0.0, 2.0), 1);
    }

    #[test]
    fn time_formats_as_m_ss() {
        assert_eq!(format_mss(0.0), "0:00");
        assert_eq!(format_mss(65.9), "1:05");
        assert_eq!(format_mss(600.0), "10:00");
    }

    #[test]
    fn pending_seek_overrides_playback_until_snapshot_arrives() {
        let snapshot = PlayerSnapshot {
            state: PlaybackState::Playing,
            position: Duration::from_secs(4),
            duration: Duration::from_secs(10),
            ..PlayerSnapshot::default()
        };
        let mut state = WaveformBarState::default();
        assert_eq!(state.current_position_secs(4.5), 4.5);

        state.seek_pending = Some((Duration::from_secs(7), Instant::now()));
        assert_eq!(state.current_position_secs(4.5), 7.0);
        assert!(!state.tick_seek_pending(&snapshot));

        let arrived = PlayerSnapshot {
            position: Duration::from_secs(7),
            ..snapshot
        };
        assert!(state.tick_seek_pending(&arrived));
        assert_eq!(state.current_position_secs(7.1), 7.1);
    }
}
