//! Center tabs block: pill tab strip and active tab content.
//!
//! The `info` tab shows the current track's cover and basic metadata. The
//! `properties` tab shows the full field list, including playback statistics
//! read from SQLite and file metadata on a background worker thread, never on
//! the UI thread, and only when the shown track or its play count changes.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crossbeam_channel::{Receiver, Sender, unbounded};
use egui::{
    Align, Align2, Color32, ColorImage, CornerRadius, FontFamily, FontId, Label, Layout, Margin,
    RichText, ScrollArea, Sense, Stroke, StrokeKind, TextureHandle, TextureOptions, Ui, Vec2,
    text::{LayoutJob, TextFormat},
};
use time::{OffsetDateTime, UtcOffset};

use crate::core::{PlaybackState, PlayerSnapshot, Settings, TrackItem};
use crate::library::art::load_track_cover_full_rgba;
use crate::library::db::open_default_db;
use crate::library::query::{TrackInfoStats, load_track_info_stats};
use crate::ui::control_bar::format_track_line;
use crate::ui::fonts::{GEIST_BOLD_FAMILY, PHOSPHOR_FONT_FAMILY};
use crate::ui::icons;
use crate::ui::theme::ThemeTokens;

const TAB_HEIGHT: f32 = 32.0;
const TAB_FONT_SIZE: f32 = 13.0;
const TAB_PADDING_X: f32 = 16.0;
const TAB_GROUP_RADIUS: u8 = 20;

const ROW_HEIGHT: f32 = 18.0;
const LABEL_WIDTH: f32 = 88.0;
const LABEL_FONT_SIZE: f32 = 12.0;
const VALUE_FONT_SIZE: f32 = 13.0;
const EMPTY_VALUE: &str = "—";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Tab {
    #[default]
    Info,
    Properties,
}

impl Tab {
    fn label(self) -> &'static str {
        match self {
            Tab::Info => "info",
            Tab::Properties => "properties",
        }
    }

    fn id_salt(self) -> &'static str {
        match self {
            Tab::Info => "info_tab_scroll",
            Tab::Properties => "properties_tab_scroll",
        }
    }
}

/// Persistent state for the tabs block.
#[derive(Default)]
pub struct TabsState {
    active: Tab,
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
    cover_key: Option<String>,
    want_cover: bool,
}

struct InfoResponse {
    generation: u64,
    result: InfoResult,
    cover: Option<ColorImage>,
}

#[derive(Default)]
struct InfoState {
    key: Option<InfoKey>,
    generation: u64,
    result: Option<InfoResult>,
    cover_texture: Option<TextureHandle>,
    req_tx: Option<Sender<InfoRequest>>,
    res_rx: Option<Receiver<InfoResponse>>,
}

fn system_time_ms(time: SystemTime) -> Option<i64> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
}

/// Longest side of the info tab cover texture.
const MAX_INFO_COVER_PX: u32 = 1024;

/// Loads the track's embedded cover, falling back to the cached album cover.
fn load_cover_image(track_path: &Path, cover_key: Option<&str>) -> Option<ColorImage> {
    let cache_dir = Settings::cache_dir()?;
    let (width, height, rgba) = load_track_cover_full_rgba(track_path).or_else(|| {
        let key = cover_key?;
        let img = image::open(cache_dir.join("art").join(format!("{key}.jpg"))).ok()?;
        let rgba = img.to_rgba8();
        Some((rgba.width(), rgba.height(), rgba.into_raw()))
    })?;
    let mut img = image::RgbaImage::from_raw(width, height, rgba)?;
    // Large scans (3000 px and up) cost tens of MB each and are never shown that big.
    if width.max(height) > MAX_INFO_COVER_PX {
        img = image::DynamicImage::ImageRgba8(img)
            .thumbnail(MAX_INFO_COVER_PX, MAX_INFO_COVER_PX)
            .into_rgba8();
    }
    Some(ColorImage::from_rgba_unmultiplied(
        [img.width() as usize, img.height() as usize],
        img.as_raw(),
    ))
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
                            Ok(Some(mut stats)) => {
                                if let Ok(meta) = std::fs::metadata(&req.path) {
                                    stats.file_size = meta.len();
                                    if let Some(ms) = meta.modified().ok().and_then(system_time_ms)
                                    {
                                        stats.modified_ms = ms;
                                    }
                                    stats.created_ms = meta.created().ok().and_then(system_time_ms);
                                }
                                InfoResult::Stats(stats)
                            }
                            Ok(None) => InfoResult::NotInLibrary,
                            Err(err) => {
                                tracing::warn!(
                                    "Properties tab failed to read stats for {}: {err}",
                                    req.path.display()
                                );
                                InfoResult::Unavailable
                            }
                        },
                        None => InfoResult::Unavailable,
                    };
                    let cover = if req.want_cover {
                        load_cover_image(&req.path, req.cover_key.as_deref())
                    } else {
                        None
                    };
                    if res_tx
                        .send(InfoResponse {
                            generation: req.generation,
                            result,
                            cover,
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
        let track = info_track(snapshot);
        let new_key = track.map(|track| InfoKey {
            path: track.path.clone(),
            play_count: track.play_count,
        });
        if self.key != new_key {
            let path_changed = match (&self.key, &new_key) {
                (Some(old), Some(new)) => old.path != new.path,
                (None, Some(_)) | (Some(_), None) => true,
                (None, None) => false,
            };
            self.key = new_key;
            self.generation = self.generation.wrapping_add(1);
            self.result = None;
            if path_changed {
                self.cover_texture = None;
            }
            if let Some(key) = self.key.clone() {
                if self.req_tx.is_none() {
                    self.spawn_worker(ctx);
                }
                let request = InfoRequest {
                    generation: self.generation,
                    path: key.path,
                    cover_key: track.and_then(|t| t.cover_key.clone()),
                    want_cover: path_changed,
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
                    if let Some(image) = resp.cover {
                        self.cover_texture = Some(ctx.load_texture(
                            format!("info_cover_{}", self.generation),
                            image,
                            TextureOptions::LINEAR,
                        ));
                    }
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

/// Formats a byte count such as `512 bytes`, `24.5 KB` or `34.5 MB`.
pub fn format_file_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let value = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} bytes")
    } else if value < MB {
        format!("{:.1} KB", value / KB)
    } else if value < GB {
        format!("{:.1} MB", value / MB)
    } else {
        format!("{:.2} GB", value / GB)
    }
}

/// Renders the whole center tabs block: pill tab group and active pane.
pub fn show_tabs_block(
    ui: &mut Ui,
    snapshot: &PlayerSnapshot,
    state: &mut TabsState,
    tokens: ThemeTokens,
) {
    state.info.sync(snapshot, ui.ctx());

    // Pill tab group: info first, then properties. No dead tabs are shown.
    egui::Frame::new()
        .fill(tokens.inset)
        .corner_radius(CornerRadius::same(TAB_GROUP_RADIUS))
        .inner_margin(Margin::symmetric(3, 2))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let radius = CornerRadius::same((TAB_HEIGHT * 0.5) as u8);
                for tab in [Tab::Info, Tab::Properties] {
                    let selected = state.active == tab;
                    let text_color = if selected {
                        tokens.primary_text
                    } else {
                        tokens.quiet_text
                    };
                    let font =
                        FontId::new(TAB_FONT_SIZE, FontFamily::Name(GEIST_BOLD_FAMILY.into()));
                    let galley =
                        ui.painter()
                            .layout_no_wrap(tab.label().to_string(), font, text_color);
                    let size = Vec2::new(galley.size().x + TAB_PADDING_X * 2.0, TAB_HEIGHT);
                    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
                    if resp.clicked() {
                        state.active = tab;
                    }
                    if resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if selected {
                        ui.painter().rect_filled(rect, radius, tokens.raised);
                        ui.painter().rect_stroke(
                            rect,
                            radius,
                            Stroke::new(1.0, tokens.border),
                            StrokeKind::Inside,
                        );
                    }
                    ui.painter()
                        .galley(rect.center() - galley.size() * 0.5, galley, text_color);
                }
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
        .fill(tokens.panel)
        .corner_radius(CornerRadius::same(ThemeTokens::INNER_RADIUS))
        .stroke(Stroke::new(1.0, tokens.border))
        .inner_margin(Margin::same(PANE_MARGIN as i8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            if pane_h > 0.0 {
                ScrollArea::vertical()
                    .id_salt(state.active.id_salt())
                    .max_height(pane_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| match state.active {
                        Tab::Info => show_info_tab(ui, snapshot, &state.info, pane_h, tokens),
                        Tab::Properties => show_properties_tab(ui, snapshot, &state.info, tokens),
                    });
            }
        });
}

fn info_line_job(
    text: &str,
    size: f32,
    family: FontFamily,
    color: Color32,
    wrap_width: f32,
) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.wrap.max_width = wrap_width;
    job.append(
        text,
        0.0,
        TextFormat {
            font_id: FontId::new(size, family),
            color,
            ..Default::default()
        },
    );
    job
}

fn info_text_block_height(
    ui: &Ui,
    lines: &[(&str, f32, FontFamily, Color32)],
    wrap_width: f32,
    scale: f32,
    gap: f32,
) -> f32 {
    let mut height = 0.0;
    for (index, (text, base_size, family, color)) in lines.iter().enumerate() {
        let job = info_line_job(text, base_size * scale, family.clone(), *color, wrap_width);
        height += ui.painter().layout_job(job).size().y;
        if index + 1 < lines.len() {
            height += gap * scale;
        }
    }
    height
}

fn show_info_tab(
    ui: &mut Ui,
    snapshot: &PlayerSnapshot,
    info: &InfoState,
    pane_h: f32,
    tokens: ThemeTokens,
) {
    const MARGIN: f32 = 12.0;
    const GAP: f32 = 8.0;
    egui::Frame::new()
        .inner_margin(Margin::same(MARGIN as i8))
        .show(ui, |ui| {
            let Some(track) = info_track(snapshot) else {
                ui.label(
                    RichText::new("nothing playing")
                        .size(VALUE_FONT_SIZE)
                        .color(tokens.quiet_text),
                );
                return;
            };

            let content_w = ui.available_width().max(0.0);
            let content_h = (pane_h - MARGIN * 2.0).max(0.0);
            let min_text_w = (content_w * 0.32).clamp(160.0, 420.0);
            let max_cover_w = (content_w - GAP - min_text_w).max(0.0);
            let cover_size = content_h.min(max_cover_w);
            let text_w = (content_w - cover_size - GAP).max(0.0);

            let (rect, _) = ui.allocate_exact_size(Vec2::splat(cover_size), Sense::hover());
            if let Some(texture) = &info.cover_texture {
                egui::Image::new(texture)
                    .corner_radius(CornerRadius::same(10))
                    .paint_at(ui, rect);
            } else {
                let painter = ui.painter();
                let corner = CornerRadius::same(10);
                painter.rect_filled(rect, corner, tokens.inset);
                painter.rect_stroke(
                    rect,
                    corner,
                    Stroke::new(1.0, tokens.border),
                    StrokeKind::Inside,
                );
                if cover_size >= 80.0 {
                    painter.text(
                        rect.center(),
                        Align2::CENTER_CENTER,
                        icons::MUSIC_NOTE,
                        FontId::new(28.0, FontFamily::Name(PHOSPHOR_FONT_FAMILY.into())),
                        tokens.quiet_text,
                    );
                }
            }

            let stats = match info.result.as_ref() {
                Some(InfoResult::Stats(stats)) => Some(stats),
                _ => None,
            };
            let played_count = stats.map(|s| s.play_count).unwrap_or(track.play_count);
            let year = track
                .year
                .map(|y| y.to_string())
                .unwrap_or_else(|| EMPTY_VALUE.to_string());
            let played = format!("played {}", format_played(played_count));
            let bold = FontFamily::Name(GEIST_BOLD_FAMILY.into());
            let proportional = FontFamily::Proportional;
            let lines = [
                (
                    track.title.as_str(),
                    22.0,
                    bold.clone(),
                    tokens.primary_text,
                ),
                (
                    track.artist.as_str(),
                    15.0,
                    proportional.clone(),
                    tokens.secondary_text,
                ),
                (
                    track.album.as_str(),
                    14.0,
                    proportional.clone(),
                    tokens.primary_text,
                ),
                (year.as_str(), 13.0, proportional.clone(), tokens.quiet_text),
                (played.as_str(), 13.0, proportional, tokens.secondary_text),
            ];

            const MAX_TEXT_SCALE: f32 = 1.5;
            let mut lo = 0.5_f32;
            let mut hi = MAX_TEXT_SCALE;
            for _ in 0..10 {
                let mid = (lo + hi) * 0.5;
                if info_text_block_height(ui, &lines, text_w, mid, 4.0) <= content_h {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            let scale = lo;

            // Place the text block to the right of the cover.
            let text_pos = egui::pos2(rect.right() + GAP, rect.top());
            let mut text_ui = ui.new_child(
                egui::UiBuilder::new()
                    .id_salt("info_tab_text")
                    .max_rect(egui::Rect::from_min_size(
                        text_pos,
                        Vec2::new(text_w, content_h),
                    ))
                    .layout(Layout::top_down(Align::Min)),
            );
            text_ui.set_max_width(text_w);
            text_ui.spacing_mut().item_spacing.y = 4.0 * scale;
            for (text, base_size, family, color) in &lines {
                text_ui.add(
                    Label::new(
                        RichText::new(*text)
                            .size(base_size * scale)
                            .family(family.clone())
                            .color(*color),
                    )
                    .wrap(),
                );
            }
        });
}

fn show_properties_tab(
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
        "size",
        &stats
            .map(|s| format_file_size(s.file_size))
            .unwrap_or_else(|| EMPTY_VALUE.to_string()),
    );
    info_row(
        ui,
        tokens,
        "modified",
        &stats
            .map(|s| format_local_timestamp(s.modified_ms))
            .unwrap_or_else(|| EMPTY_VALUE.to_string()),
    );
    info_row(
        ui,
        tokens,
        "created",
        &format_optional_timestamp(stats.and_then(|s| s.created_ms)),
    );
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

    #[test]
    fn file_size_formats_human_readable_units() {
        assert_eq!(format_file_size(512), "512 bytes");
        assert_eq!(format_file_size(1536), "1.5 KB");
        assert_eq!(format_file_size(36_216_832), "34.5 MB");
        assert_eq!(format_file_size(2 * 1024 * 1024 * 1024), "2.00 GB");
    }
}
