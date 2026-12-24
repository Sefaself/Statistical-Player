//! Full-width waveform seekbar block drawn under the control bar.
//!
//! The rebucketed waveform is rendered once into a white-on-transparent
//! texture and then drawn twice per frame with clip rectangles: unplayed gray
//! and played accent blue. While no waveform data is ready, a flat dim line is
//! drawn instead.

use std::time::{Duration, Instant};

use egui::{
    Color32, ColorImage, CornerRadius, Rect, Stroke, StrokeKind, TextureHandle, TextureOptions, Ui,
    Vec2, pos2,
};

use crate::audio::waveform::rebucket;
use crate::core::PlayerSnapshot;
use crate::ui::theme::ThemeTokens;

const BLOCK_HEIGHT: f32 = 84.0;
const BLOCK_CORNER: u8 = 12;
const WAVE_PADDING_X: f32 = 6.0;
const WAVE_PADDING_Y: f32 = 8.0;

const UNPLAYED_COLOR: Color32 = Color32::from_rgb(0x8a, 0x8a, 0x8a);
const PLAYED_COLOR: Color32 = Color32::from_rgb(0x4f, 0xa3, 0xff);
const DIM_LINE_COLOR: Color32 = Color32::from_rgba_premultiplied(0x50, 0x50, 0x50, 0x80);

/// How close the player snapshot must be to a seek target before the seekbar
/// switches from the pending target back to the snapshot position.
const SEEK_SETTLE_TOLERANCE_SECS: f64 = 0.25;

/// Safety net: stop showing a pending seek target after this long.
const SEEK_PENDING_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Default)]
struct RebucketCache {
    key: Option<(i64, usize)>,
    peaks: Vec<(i8, i8)>,
}

impl RebucketCache {
    fn get_or_update(&mut self, track_id: i64, source: &[(i8, i8)], width: usize) -> &[(i8, i8)] {
        let key = (track_id, width);
        if self.key != Some(key) {
            self.peaks = rebucket(source, width);
            self.key = Some(key);
        }
        &self.peaks
    }

    #[cfg(test)]
    fn key(&self) -> Option<(i64, usize)> {
        self.key
    }
}

/// X coordinate of the played/unplayed clip boundary inside `rect`.
fn played_clip_x(rect: Rect, fraction: f32) -> f32 {
    rect.left() + rect.width() * fraction.clamp(0.0, 1.0)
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
    pub track_id: Option<i64>,
    pub peaks: Option<Vec<(i8, i8)>>,
    texture: Option<TextureHandle>,
    texture_key: Option<(i64, usize)>,
    rebucket_cache: RebucketCache,
    pub seek_dragging: bool,
    pub seek_preview_secs: f64,
    pub seek_anchor: Option<Duration>,
    pub seek_pending: Option<(Duration, Instant)>,
}

impl Default for WaveformBarState {
    fn default() -> Self {
        Self {
            track_id: None,
            peaks: None,
            texture: None,
            texture_key: None,
            rebucket_cache: RebucketCache::default(),
            seek_dragging: false,
            seek_preview_secs: 0.0,
            seek_anchor: None,
            seek_pending: None,
        }
    }
}

impl WaveformBarState {
    /// Clears waveform data when the current track changes.
    pub fn begin_track(&mut self, track_id: Option<i64>) {
        if self.track_id != track_id {
            self.track_id = track_id;
            self.peaks = None;
            self.texture = None;
            self.texture_key = None;
            self.rebucket_cache = RebucketCache::default();
            self.seek_dragging = false;
            self.seek_preview_secs = 0.0;
            self.seek_anchor = None;
            self.seek_pending = None;
        }
    }

    /// Accepts waveform data for the current track.
    pub fn set_peaks(&mut self, track_id: i64, peaks: Vec<(i8, i8)>) {
        if self.track_id == Some(track_id) {
            self.peaks = Some(peaks);
            self.texture = None;
            self.texture_key = None;
            self.rebucket_cache = RebucketCache::default();
        }
    }

    /// Drops the pending seek once playback reflects it or the timeout expires.
    pub fn tick_seek_pending(&mut self, snapshot: &PlayerSnapshot) {
        if let Some((target, sent_at)) = self.seek_pending {
            let arrived = (snapshot.position.as_secs_f64() - target.as_secs_f64()).abs()
                <= SEEK_SETTLE_TOLERANCE_SECS;
            if arrived || sent_at.elapsed() >= SEEK_PENDING_TIMEOUT {
                self.seek_pending = None;
            }
        }
    }

    /// Position in source time shown by the waveform playhead and time readout.
    pub fn current_position_secs(&self, snapshot: &PlayerSnapshot) -> f64 {
        if self.seek_dragging {
            self.seek_preview_secs
        } else if let Some((target, _)) = self.seek_pending {
            target.as_secs_f64()
        } else {
            snapshot.position.as_secs_f64()
        }
    }

    /// Draws the full-width waveform block. No animation is requested here.
    pub fn show(&mut self, ui: &mut Ui, snapshot: &PlayerSnapshot, tokens: ThemeTokens) {
        let (_, block_rect) = ui.allocate_space(Vec2::new(ui.available_width(), BLOCK_HEIGHT));
        let painter = ui.painter();
        let block_bg = if ui.visuals().dark_mode {
            Color32::from_rgb(0x2a, 0x2a, 0x2a)
        } else {
            Color32::from_rgb(0xe8, 0xea, 0xef)
        };
        let border = if ui.visuals().dark_mode {
            Color32::from_rgb(0x46, 0x46, 0x46)
        } else {
            Color32::from_rgb(0xc4, 0xc8, 0xd0)
        };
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

        let duration_secs = snapshot.duration.as_secs_f64();
        let position_secs = self.current_position_secs(snapshot);
        let played_fraction = if duration_secs > 0.0 {
            (position_secs / duration_secs).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        let played_x = played_clip_x(wave_rect, played_fraction);

        if let (Some(track_id), Some(peaks)) = (self.track_id, self.peaks.as_deref()) {
            let key = (track_id, width);
            if self.texture.is_none() || self.texture_key != Some(key) {
                let image = {
                    let rebucketed = self.rebucket_cache.get_or_update(track_id, peaks, width);
                    render_waveform_image(rebucketed, width, height)
                };
                self.texture = Some(ui.ctx().load_texture(
                    "statistical_player_waveform",
                    image,
                    TextureOptions::LINEAR,
                ));
                self.texture_key = Some(key);
            }

            if let Some(texture) = self.texture.as_ref() {
                let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                let unplayed = Rect::from_min_max(pos2(played_x, wave_rect.top()), wave_rect.max);
                if unplayed.width() > 0.0 {
                    painter.with_clip_rect(unplayed.intersect(wave_rect)).image(
                        texture.id(),
                        wave_rect,
                        uv,
                        UNPLAYED_COLOR,
                    );
                }
                let played = Rect::from_min_max(wave_rect.min, pos2(played_x, wave_rect.max.y));
                if played.width() > 0.0 {
                    painter.with_clip_rect(played.intersect(wave_rect)).image(
                        texture.id(),
                        wave_rect,
                        uv,
                        PLAYED_COLOR,
                    );
                }
            }
        } else {
            let center_y = wave_rect.center().y;
            painter.line_segment(
                [
                    pos2(wave_rect.left(), center_y),
                    pos2(wave_rect.right(), center_y),
                ],
                Stroke::new(1.5, DIM_LINE_COLOR),
            );
        }

        if duration_secs > 0.0 && snapshot.current_track().is_some() {
            painter.line_segment(
                [
                    pos2(played_x, wave_rect.top()),
                    pos2(played_x, wave_rect.bottom()),
                ],
                Stroke::new(1.5, tokens.primary_text),
            );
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
    fn rebucket_cache_is_keyed_by_track_and_width() {
        let mut cache = RebucketCache::default();
        let source = [(-10, 10), (0, 0)];
        let first = cache.get_or_update(1, &source, 4).to_vec();
        assert_eq!(cache.key(), Some((1, 4)));
        assert_eq!(first, vec![(-10, 10), (-10, 10), (0, 0), (0, 0)]);

        // Same key reuses the cached peaks even if the source changes.
        let changed = [(5, 5), (5, 5)];
        let same = cache.get_or_update(1, &changed, 4).to_vec();
        assert_eq!(same, first);
        assert_eq!(cache.key(), Some((1, 4)));

        // A new width recomputes.
        let stretched = cache.get_or_update(1, &changed, 3).to_vec();
        assert_eq!(stretched, vec![(5, 5), (5, 5), (5, 5)]);
        assert_eq!(cache.key(), Some((1, 3)));

        // A new track recomputes even with the same width.
        let other = cache.get_or_update(2, &changed, 3).to_vec();
        assert_eq!(other, vec![(5, 5), (5, 5), (5, 5)]);
        assert_eq!(cache.key(), Some((2, 3)));
    }
}
