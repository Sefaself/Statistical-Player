//! Virtualized queue table displaying loaded or queued tracks.

use std::time::{Duration, Instant};

use egui::{Align, Layout, RichText, Sense, Ui};
use egui_extras::{Column, TableBuilder};

use crate::core::TrackItem;
use crate::ui::icons;
use crate::ui::theme::ThemeTokens;

const ROW_HEIGHT: f32 = 24.0;
const MANUAL_SCROLL_GUARD: Duration = Duration::from_secs(5);
const SCROLL_EPSILON: f32 = 0.5;
const MIN_FLEX_COL_WIDTH: f32 = 48.0;
const DEFAULT_TITLE_FRACTION: f32 = 0.5;
const FIXED_COLUMNS_WIDTH: f32 = 24.0 + 32.0 + 42.0 + 54.0 + 44.0;

/// Persistent scroll and column split state for the queue table across frames.
#[derive(Default)]
pub struct QueueTableState {
    last_queue_generation: Option<u64>,
    last_current_index: Option<usize>,
    last_scroll_offset: Option<f32>,
    pending_scroll_offset: Option<f32>,
    last_manual_scroll: Option<Instant>,
    last_available_width: Option<f32>,
    title_fraction: Option<f32>,
}

/// Splits the remaining queue width between `title` and `artist` so they can
/// resize against each other without ever pushing `year` or `length` off-screen.
fn split_flex_columns(
    available_width: f32,
    item_spacing_x: f32,
    title_fraction: f32,
) -> (f32, f32) {
    let spacing = item_spacing_x * 6.0; // 6 gaps between 7 columns
    let flex_total =
        (available_width - FIXED_COLUMNS_WIDTH - spacing).max(MIN_FLEX_COL_WIDTH * 2.0);
    let min_fraction = MIN_FLEX_COL_WIDTH / flex_total;
    let clamped = title_fraction.clamp(min_fraction, 1.0 - min_fraction);
    let title_w = flex_total * clamped;
    let artist_w = flex_total - title_w;
    (title_w, artist_w)
}

impl QueueTableState {
    /// Queues a vertical scroll offset to apply on the next render (e.g. after session restore).
    pub fn set_pending_scroll_offset(&mut self, offset: f32) {
        self.pending_scroll_offset = Some(offset.max(0.0));
    }

    /// Returns the last observed vertical scroll offset in logical points.
    pub fn scroll_offset(&self) -> f32 {
        self.last_scroll_offset.unwrap_or(0.0)
    }

    fn queue_was_replaced(&mut self, queue_generation: u64) -> bool {
        let replaced = self.last_queue_generation != Some(queue_generation);
        self.last_queue_generation = Some(queue_generation);
        replaced
    }
}

fn should_skip_follow(last_manual_scroll: Option<Instant>, now: Instant, guard: Duration) -> bool {
    last_manual_scroll.is_some_and(|last| now.saturating_duration_since(last) < guard)
}

fn format_length(d: Duration) -> String {
    let total_secs = d.as_secs();
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    format!("{mins}:{secs:02}")
}

/// Renders the virtualized track queue table.
///
/// Returns `Some(index)` if the user double-clicked a row.
pub fn show_queue_table(
    ui: &mut Ui,
    tracks: &[TrackItem],
    current_index: Option<usize>,
    queue_generation: u64,
    follow_playing_track: bool,
    state: &mut QueueTableState,
    tokens: ThemeTokens,
) -> Option<usize> {
    let mut double_clicked_row = None;
    let now = Instant::now();
    let reset_scroll = state.queue_was_replaced(queue_generation);
    let mut scroll_to_playing = None;

    if reset_scroll {
        state.last_current_index = current_index;
        state.last_manual_scroll = None;
    } else if state.last_current_index != current_index {
        if follow_playing_track
            && let Some(index) = current_index
            && index < tracks.len()
            && !should_skip_follow(state.last_manual_scroll, now, MANUAL_SCROLL_GUARD)
        {
            scroll_to_playing = Some(index);
        }
        state.last_current_index = current_index;
    }

    let available_width = ui.available_width();
    let item_spacing_x = ui.spacing().item_spacing.x;
    let width_changed = state
        .last_available_width
        .is_some_and(|previous| (previous - available_width).abs() > 0.5);
    state.last_available_width = Some(available_width);

    let title_fraction = state.title_fraction.unwrap_or(DEFAULT_TITLE_FRACTION);
    let (title_w, artist_w) = split_flex_columns(available_width, item_spacing_x, title_fraction);
    let flex_total = title_w + artist_w;

    let mut builder = TableBuilder::new(ui)
        .striped(true)
        .resizable(false)
        .sense(Sense::click())
        .animate_scrolling(false)
        .cell_layout(Layout::left_to_right(Align::Center))
        .column(Column::exact(24.0)) // Playing marker
        .column(Column::exact(32.0)) // Track #
        .column(Column::exact(title_w).clip(true)) // Title
        .column(Column::exact(artist_w).clip(true)) // Artist
        .column(Column::exact(42.0)) // Year
        .column(Column::exact(54.0)) // Length
        .column(Column::exact(44.0)); // Plays
    if width_changed {
        // Recompute columns from the new width instead of keeping stale widths
        // from before the window was resized.
        builder.reset();
    }

    if reset_scroll {
        let offset = state.pending_scroll_offset.take().unwrap_or(0.0);
        builder = builder.vertical_scroll_offset(offset);
    } else if let Some(offset) = state.pending_scroll_offset.take() {
        builder = builder.vertical_scroll_offset(offset);
    } else if let Some(index) = scroll_to_playing {
        builder = builder.scroll_to_row(index, None);
    }

    let output = builder
        .header(24.0, |mut header| {
            header.col(|ui| {
                ui.label(RichText::new("").strong().color(tokens.secondary_text));
            });
            header.col(|ui| {
                ui.label(RichText::new("#").strong().color(tokens.secondary_text));
            });
            header.col(|ui| {
                ui.label(RichText::new("title").strong().color(tokens.secondary_text));
                // Drag handle on the seam between title and artist so resizing
                // title trades width with artist instead of overflowing the panel.
                let col_rect = ui.max_rect();
                let handle_rect = egui::Rect::from_center_size(
                    egui::pos2(col_rect.right(), col_rect.center().y),
                    egui::vec2(8.0, col_rect.height()),
                );
                let handle_resp = ui.interact(
                    handle_rect,
                    ui.scope_id().with("title_artist_split"),
                    Sense::drag(),
                );
                if handle_resp.hovered() || handle_resp.dragged() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                }
                if handle_resp.dragged() && flex_total > 0.0 {
                    let delta = handle_resp.drag_delta().x;
                    let new_title_w = (title_w + delta)
                        .clamp(MIN_FLEX_COL_WIDTH, flex_total - MIN_FLEX_COL_WIDTH);
                    state.title_fraction = Some(new_title_w / flex_total);
                }
            });
            header.col(|ui| {
                ui.label(
                    RichText::new("artist")
                        .strong()
                        .color(tokens.secondary_text),
                );
            });
            header.col(|ui| {
                ui.label(RichText::new("year").strong().color(tokens.secondary_text));
            });
            header.col(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new("length")
                            .strong()
                            .color(tokens.secondary_text),
                    );
                });
            });
            header.col(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new("plays").strong().color(tokens.secondary_text));
                });
            });
        })
        .body(|body| {
            body.rows(ROW_HEIGHT, tracks.len(), |mut row| {
                let row_idx = row.index();
                let track = &tracks[row_idx];
                let is_playing = current_index == Some(row_idx);

                row.set_selected(is_playing);

                let text_color = if is_playing {
                    tokens.accent
                } else {
                    tokens.primary_text
                };
                let sub_color = if is_playing {
                    tokens.accent
                } else {
                    tokens.secondary_text
                };

                row.col(|ui| {
                    if is_playing {
                        ui.label(icons::icon_text(icons::PLAY, 14.0, tokens.accent));
                    }
                });
                row.col(|ui| {
                    let trk_str = track.track_no.map(|n| n.to_string()).unwrap_or_default();
                    ui.label(RichText::new(trk_str).color(sub_color));
                });
                row.col(|ui| {
                    let mut text = RichText::new(&track.title).color(text_color);
                    if is_playing {
                        text = text.strong();
                    }
                    ui.label(text);
                });
                row.col(|ui| {
                    ui.label(RichText::new(&track.artist).color(sub_color));
                });
                row.col(|ui| {
                    let year_str = track.year.map(|y| y.to_string()).unwrap_or_default();
                    ui.label(RichText::new(year_str).color(sub_color));
                });
                row.col(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new(format_length(track.duration)).color(sub_color));
                    });
                });
                row.col(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let plays_str = if track.play_count > 0 {
                            track.play_count.to_string()
                        } else {
                            String::new()
                        };
                        ui.label(RichText::new(plays_str).color(sub_color));
                    });
                });

                if row.response().double_clicked() {
                    double_clicked_row = Some(row_idx);
                }
            });
        });

    let offset_y = output.state.clamped_offset().y;
    if reset_scroll || scroll_to_playing.is_some() {
        state.last_scroll_offset = Some(offset_y);
    } else if let Some(previous_offset) = state.last_scroll_offset {
        if (offset_y - previous_offset).abs() > SCROLL_EPSILON {
            state.last_manual_scroll = Some(now);
        }
        state.last_scroll_offset = Some(offset_y);
    } else {
        state.last_scroll_offset = Some(offset_y);
    }

    double_clicked_row
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_generation_change_resets_scroll_once() {
        let mut state = QueueTableState::default();

        assert!(state.queue_was_replaced(1));
        assert!(!state.queue_was_replaced(1));
        assert!(state.queue_was_replaced(2));
        assert!(!state.queue_was_replaced(2));
    }

    #[test]
    fn manual_scroll_guard_blocks_follow_for_five_seconds() {
        let start = Instant::now();
        let guard = Duration::from_secs(5);

        assert!(!should_skip_follow(None, start, guard));
        assert!(should_skip_follow(Some(start), start, guard));
        assert!(should_skip_follow(
            Some(start),
            start + Duration::from_millis(4999),
            guard
        ));
        assert!(!should_skip_follow(
            Some(start),
            start + Duration::from_secs(5),
            guard
        ));
    }

    #[test]
    fn pending_scroll_offset_is_clamped_and_consumed() {
        let mut state = QueueTableState::default();
        state.set_pending_scroll_offset(-12.0);
        assert_eq!(state.pending_scroll_offset, Some(0.0));
        state.set_pending_scroll_offset(320.5);
        assert_eq!(state.pending_scroll_offset.take(), Some(320.5));
        assert_eq!(state.pending_scroll_offset, None);
    }

    #[test]
    fn split_flex_columns_never_overflows_or_collapses() {
        let available = 440.0;
        let spacing_x = 8.0;
        let expected_total = available - FIXED_COLUMNS_WIDTH - spacing_x * 6.0;

        for fraction in [-1.0, 0.0, 0.25, 0.5, 0.75, 1.0, 2.0] {
            let (title_w, artist_w) = split_flex_columns(available, spacing_x, fraction);
            assert!(title_w >= MIN_FLEX_COL_WIDTH);
            assert!(artist_w >= MIN_FLEX_COL_WIDTH);
            assert!((title_w + artist_w - expected_total).abs() < 1.0e-3);
        }
    }
}
