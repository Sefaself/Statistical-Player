//! Center tabs block: pill tab strip and active tab content.
//!
//! Only the info tab exists for now. Its playback statistics are read from
//! SQLite on a background worker thread when the shown track or its play count
//! changes, never on the UI thread.

use std::path::PathBuf;

use crossbeam_channel::{Receiver, Sender, unbounded};
use egui::{
    Align, CornerRadius, FontFamily, FontId, Label, Layout, Margin, RichText, ScrollArea, Sense,
    Stroke, StrokeKind, Ui, Vec2,
};
use time::{OffsetDateTime, UtcOffset};

use crate::core::{PlaybackState, PlayerSnapshot, TrackItem};
use crate::library::db::open_default_db;
use crate::library::query::{TrackInfoStats, load_track_info_stats};
use crate::ui::control_bar::format_track_line;
use crate::ui::fonts::GEIST_BOLD_FAMILY;
use crate::ui::theme::ThemeTokens;

const TAB_LABEL: &str = "info";
const TAB_HEIGHT: f32 = 32.0;
const TAB_FONT_SIZE: f32 = 13.0;
const TAB_PADDING_X: f32 = 16.0;
const TAB_GROUP_RADIUS: u8 = 20;

const ROW_HEIGHT: f32 = 18.0;
const LABEL_WIDTH: f32 = 88.0;
const LABEL_FONT_SIZE: f32 = 12.0;
const VALUE_FONT_SIZE: f32 = 13.0;
const EMPTY_VALUE: &str = "—";

/// Persistent state for the tabs block.
#[derive(Default)]
pub struct TabsState {
    info: InfoState,
}

impl TabsState {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Track shown in the info tab: the playing track, or the selected queue row
/// (the current queue index) when playback is stopped.
pub fn info_track(snapshot: &PlayerSnapshot) -> Option<&TrackItem> {
    match snapshot.state {
        PlaybackState::Stopped => snapshot
            .current_index
            .and_then(|idx| snapshot.queue.get(idx)),
        PlaybackState::Loading | PlaybackState::Playing | PlaybackState::Paused => {
            snapshot.current_track()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InfoKey {
    path: PathBuf,
    play_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InfoResult {
    Stats(TrackInfoStats),
    NotInLibrary,
    Unavailable,
}

struct InfoRequest {
    generation: u64,
    path: PathBuf,
}

struct InfoResponse {
    generation: u64,
    result: InfoResult,
}

#[derive(Default)]
struct InfoState {
    key: Option<InfoKey>,
    generation: u64,
    result: Option<InfoResult>,
    req_tx: Option<Sender<InfoRequest>>,
    res_rx: Option<Receiver<InfoResponse>>,
}

impl InfoState {
    fn spawn_worker(&mut self, ctx: &egui::Context) {
        let (req_tx, req_rx) = unbounded::<InfoRequest>();
        let (res_tx, res_rx) = unbounded::<InfoResponse>();
        let ctx_clone = ctx.clone();

        std::thread::Builder::new()
            .name("info-stats-reader".to_string())
            .spawn(move || {
                let conn = match open_default_db() {
                    Ok(conn) => Some(conn),
                    Err(err) => {
                        tracing::warn!("Info tab failed to open library database: {err:#}");
                        None
                    }
                };
                while let Ok(req) = req_rx.recv() {
                    let result = match conn.as_ref() {
                        Some(conn) => match load_track_info_stats(conn, &req.path) {
                            Ok(Some(stats)) => InfoResult::Stats(stats),
                            Ok(None) => InfoResult::NotInLibrary,
                            Err(err) => {
                                tracing::warn!(
                                    "Info tab failed to read stats for {}: {err}",
                                    req.path.display()
                                );
                                InfoResult::Unavailable
                            }
                        },
                        None => InfoResult::Unavailable,
                    };
                    if res_tx
                        .send(InfoResponse {
                            generation: req.generation,
                            result,
                        })
                        .is_err()
                    {
                        break;
                    }
                    ctx_clone.request_repaint();
                }
            })
            .ok();

        self.req_tx = Some(req_tx);
        self.res_rx = Some(res_rx);
    }

    /// Requests fresh stats only when the shown track or its play count changed.
    fn sync(&mut self, snapshot: &PlayerSnapshot, ctx: &egui::Context) {
        let new_key = info_track(snapshot).map(|track| InfoKey {
            path: track.path.clone(),
            play_count: track.play_count,
        });
        if self.key != new_key {
            self.key = new_key;
            self.generation = self.generation.wrapping_add(1);
            self.result = None;
            if let Some(key) = self.key.clone() {
                if self.req_tx.is_none() {
                    self.spawn_worker(ctx);
                }
                let request = InfoRequest {
                    generation: self.generation,
                    path: key.path,
                };
                let sent = self
                    .req_tx
                    .as_ref()
                    .is_some_and(|tx| tx.send(request).is_ok());
                if !sent {
                    self.result = Some(InfoResult::Unavailable);
                }
            }
        }

        if let Some(rx) = self.res_rx.take() {
            while let Ok(resp) = rx.try_recv() {
                if resp.generation == self.generation {
                    self.result = Some(resp.result);
                }
            }
            self.res_rx = Some(rx);
        }
    }
}

/// Formats a sample rate such as `44.1 kHz` or `48 kHz`.
fn format_sample_rate(hz: u32) -> Option<String> {
    if hz == 0 {
        return None;
    }
    let mut value = format!("{:.3}", hz as f64 / 1000.0);
    while value.ends_with('0') {
        value.pop();
    }
    if value.ends_with('.') {
        value.pop();
    }
    Some(format!("{value} kHz"))
}

/// Formats the info tab's format value: codec line plus sample rate.
pub fn format_details(track: &TrackItem) -> String {
    let line = format_track_line(track);
    let rate = format_sample_rate(track.sample_rate);
    match (line.is_empty(), rate) {
        (true, None) => EMPTY_VALUE.to_string(),
        (true, Some(rate)) => rate,
        (false, None) => line,
        (false, Some(rate)) => format!("{line} · {rate}"),
    }
}

fn format_played(count: u32) -> String {
    if count == 1 {
        "1 time".to_string()
    } else {
        format!("{count} times")
    }
}

/// Formats Unix milliseconds in local time as `YYYY-MM-DD HH:MM:SS`.
pub fn format_local_timestamp(ms: i64) -> String {
    let Ok(utc) = OffsetDateTime::from_unix_timestamp(ms.div_euclid(1000)) else {
        return EMPTY_VALUE.to_string();
    };
    let offset = UtcOffset::local_offset_at(utc).unwrap_or(UtcOffset::UTC);
    format_timestamp_with_offset(ms, offset)
}

fn format_timestamp_with_offset(ms: i64, offset: UtcOffset) -> String {
    let Ok(utc) = OffsetDateTime::from_unix_timestamp(ms.div_euclid(1000)) else {
        return EMPTY_VALUE.to_string();
    };
    let dt = utc.to_offset(offset);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        dt.year(),
        u8::from(dt.month()),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    )
}

fn format_optional_timestamp(ms: Option<i64>) -> String {
    ms.map(format_local_timestamp)
        .unwrap_or_else(|| EMPTY_VALUE.to_string())
}

/// Renders the whole center tabs block: pill tab group and info pane.
pub fn show_tabs_block(
    ui: &mut Ui,
    snapshot: &PlayerSnapshot,
    state: &mut TabsState,
    tokens: ThemeTokens,
) {
    state.info.sync(snapshot, ui.ctx());

    // Pill tab group. Only the info tab exists; no dead tabs are shown.
    egui::Frame::new()
        .fill(tokens.inset)
        .corner_radius(CornerRadius::same(TAB_GROUP_RADIUS))
        .inner_margin(Margin::symmetric(3, 2))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let font = FontId::new(TAB_FONT_SIZE, FontFamily::Name(GEIST_BOLD_FAMILY.into()));
                let galley =
                    ui.painter()
                        .layout_no_wrap(TAB_LABEL.to_string(), font, tokens.primary_text);
                let size = Vec2::new(galley.size().x + TAB_PADDING_X * 2.0, TAB_HEIGHT);
                let (rect, _resp) = ui.allocate_exact_size(size, Sense::hover());
                let radius = CornerRadius::same((TAB_HEIGHT * 0.5) as u8);
                ui.painter().rect_filled(rect, radius, tokens.raised);
                ui.painter().rect_stroke(
                    rect,
                    radius,
                    Stroke::new(1.0, tokens.border),
                    StrokeKind::Inside,
                );
                ui.painter().galley(
                    rect.center() - galley.size() * 0.5,
                    galley,
                    tokens.primary_text,
                );
            });
        });

    ui.add_space(2.0);

    let remaining_h = ui.available_height().max(0.0);
    if remaining_h <= 0.0 {
        return;
    }
    const PANE_MARGIN: f32 = 2.0;
    let pane_h = (remaining_h - PANE_MARGIN * 2.0).max(0.0);
    egui::Frame::new()
        .fill(tokens.window_background)
        .corner_radius(CornerRadius::same(ThemeTokens::INNER_RADIUS))
        .stroke(Stroke::new(1.0, tokens.border))
        .inner_margin(Margin::same(PANE_MARGIN as i8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            if pane_h > 0.0 {
                ScrollArea::vertical()
                    .id_salt("info_tab_scroll")
                    .max_height(pane_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        show_info_contents(ui, snapshot, &state.info, tokens);
                    });
            }
        });
}

fn show_info_contents(
    ui: &mut Ui,
    snapshot: &PlayerSnapshot,
    info: &InfoState,
    tokens: ThemeTokens,
) {
    let Some(track) = info_track(snapshot) else {
        ui.label(
            RichText::new("nothing playing")
                .size(VALUE_FONT_SIZE)
                .color(tokens.quiet_text),
        );
        return;
    };

    let stats = match info.result.as_ref() {
        Some(InfoResult::Stats(stats)) => Some(stats),
        _ => None,
    };
    let played_count = stats.map(|s| s.play_count).or(match info.result.as_ref() {
        Some(InfoResult::NotInLibrary) => Some(track.play_count),
        _ => None,
    });

    ui.spacing_mut().item_spacing.y = 0.0;
    info_row(ui, tokens, "title", &track.title);
    info_row(ui, tokens, "artist", &track.artist);
    info_row(ui, tokens, "album", &track.album);
    info_row(
        ui,
        tokens,
        "year",
        &track
            .year
            .map(|y| y.to_string())
            .unwrap_or_else(|| EMPTY_VALUE.to_string()),
    );
    info_row(ui, tokens, "format", &format_details(track));
    info_row(ui, tokens, "path", &track.path.display().to_string());
    info_row(
        ui,
        tokens,
        "played",
        &played_count
            .map(format_played)
            .unwrap_or_else(|| EMPTY_VALUE.to_string()),
    );
    info_row(
        ui,
        tokens,
        "first played",
        &format_optional_timestamp(stats.and_then(|s| s.first_played_ms)),
    );
    info_row(
        ui,
        tokens,
        "last played",
        &format_optional_timestamp(stats.and_then(|s| s.last_played_ms)),
    );
    info_row(
        ui,
        tokens,
        "added",
        &stats
            .map(|s| format_local_timestamp(s.added_at_ms))
            .unwrap_or_else(|| EMPTY_VALUE.to_string()),
    );
}

fn info_row(ui: &mut Ui, tokens: ThemeTokens, label: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;

        ui.allocate_ui_with_layout(
            Vec2::new(LABEL_WIDTH, ROW_HEIGHT),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.set_min_size(Vec2::new(LABEL_WIDTH, ROW_HEIGHT));
                ui.add(
                    Label::new(
                        RichText::new(label)
                            .size(LABEL_FONT_SIZE)
                            .color(tokens.secondary_text),
                    )
                    .truncate(),
                );
            },
        );

        let value_width = ui.available_width().max(0.0);
        let value_font = FontId::new(VALUE_FONT_SIZE, FontFamily::Proportional);
        let text_width = ui
            .painter()
            .layout_no_wrap(value.to_owned(), value_font, tokens.primary_text)
            .size()
            .x;
        let truncated = text_width > value_width;

        let response = ui
            .allocate_ui_with_layout(
                Vec2::new(value_width, ROW_HEIGHT),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.set_min_size(Vec2::new(value_width, ROW_HEIGHT));
                    ui.add(
                        Label::new(
                            RichText::new(value)
                                .size(VALUE_FONT_SIZE)
                                .color(tokens.primary_text),
                        )
                        .truncate(),
                    )
                },
            )
            .inner;

        if truncated {
            response.on_hover_text(value);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    // 2026-10-05 20:36:33 UTC
    const OCT_5_2026_203633_UTC: i64 = 1_791_232_593;
    // 2026-12-31 23:30:00 UTC
    const DEC_31_2026_233000_UTC: i64 = 1_798_759_800;

    fn track(id: u64, title: &str) -> TrackItem {
        TrackItem {
            id,
            title: title.to_string(),
            ..TrackItem::simple(id, PathBuf::from(format!("/music/{title}.flac")))
        }
    }

    #[test]
    fn info_track_follows_current_index_when_stopped_and_playing() {
        let mut queue = vec![track(1, "one"), track(2, "two")];
        queue[0].duration = Duration::from_secs(10);

        let playing = PlayerSnapshot {
            state: PlaybackState::Playing,
            queue: queue.clone(),
            current_index: Some(1),
            ..PlayerSnapshot::default()
        };
        assert_eq!(info_track(&playing).map(|t| t.title.as_str()), Some("two"));

        let stopped = PlayerSnapshot {
            state: PlaybackState::Stopped,
            queue,
            current_index: Some(0),
            ..PlayerSnapshot::default()
        };
        assert_eq!(info_track(&stopped).map(|t| t.title.as_str()), Some("one"));

        let stopped_empty = PlayerSnapshot {
            state: PlaybackState::Stopped,
            current_index: None,
            ..PlayerSnapshot::default()
        };
        assert!(info_track(&stopped_empty).is_none());
    }

    #[test]
    fn format_details_combines_codec_line_and_sample_rate() {
        let mut flac = track(1, "song");
        flac.codec = "FLAC".to_string();
        flac.bit_depth = Some(24);
        flac.sample_rate = 96_000;
        assert_eq!(format_details(&flac), "FLAC 24-bit · 96 kHz");

        let mut aac = track(2, "song");
        aac.codec = "AAC".to_string();
        aac.bitrate_kbps = Some(256);
        aac.sample_rate = 44_100;
        assert_eq!(format_details(&aac), "AAC 256 kbps · 44.1 kHz");

        let empty = track(3, "song");
        assert_eq!(format_details(&empty), EMPTY_VALUE);
    }

    #[test]
    fn timestamps_format_in_the_given_offset() {
        let ms = OCT_5_2026_203633_UTC * 1000 + 999;
        let utc = UtcOffset::UTC;
        assert_eq!(format_timestamp_with_offset(ms, utc), "2026-10-05 20:36:33");

        // UTC+2 shifts both the time and the calendar day boundary correctly.
        let plus_two = UtcOffset::from_hms(2, 0, 0).unwrap();
        assert_eq!(
            format_timestamp_with_offset(ms, plus_two),
            "2026-10-05 22:36:33"
        );

        let late = DEC_31_2026_233000_UTC * 1000;
        assert_eq!(
            format_timestamp_with_offset(late, plus_two),
            "2027-01-01 01:30:00"
        );
    }

    #[test]
    fn played_count_is_singular_for_one() {
        assert_eq!(format_played(0), "0 times");
        assert_eq!(format_played(1), "1 time");
        assert_eq!(format_played(4), "4 times");
    }
}
