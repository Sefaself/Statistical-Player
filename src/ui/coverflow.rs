//! Flat coverflow strip for browsing albums and launching playback.
//!
//! Displays square album sleeves in a 250 px tall full-width card with
//! eased 250 ms scrolling, off-UI-thread thumbnail decoding, and a 96-texture LRU cache.

use crate::library::query::AlbumRow;
use crate::ui::theme::ThemeTokens;
use crossbeam_channel::{Receiver, Sender, unbounded};
use egui::{
    Align2, Color32, ColorImage, CornerRadius, Event, FontId, Key, MouseWheelUnit, Pos2, Rect,
    Sense, Stroke, TextureHandle, TextureOptions, Vec2,
};
use image::ImageReader;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Instant;

const COVERFLOW_HEIGHT: f32 = 250.0;
const CONTAINER_RADIUS: f32 = 16.0;
const CENTER_SLEEVE_SIZE: f32 = 172.0;
const SIDE_SLEEVE_SIZE: f32 = 136.0;
const SLEEVE_STEP_X: f32 = 156.0;
const SLEEVE_RADIUS: f32 = 8.0;
const SPRING_OMEGA: f32 = 22.0;
const PREFETCH_MARGIN: isize = 6;
const MAX_LRU_TEXTURES: usize = 96;
const TRACKPAD_STEP_THRESHOLD: f32 = 40.0;

/// Accumulates scroll deltas and emits at most one discrete step when
/// `threshold` is reached, resetting the remainder.
pub fn accumulate_scroll_step(accum: &mut f32, delta: f32, threshold: f32) -> isize {
    if delta == 0.0 || threshold <= 0.0 {
        return 0;
    }
    *accum += delta;
    if *accum >= threshold {
        *accum = 0.0;
        1
    } else if *accum <= -threshold {
        *accum = 0.0;
        -1
    } else {
        0
    }
}

/// Selects the dominant wheel axis for coverflow scrolling.
///
/// Vertical scrolling keeps its existing sign; horizontal scrolling is kept
/// un-negated so scrolling right moves forward (right) through albums.
pub fn coverflow_wheel_axis(delta: Vec2) -> f32 {
    if delta.y.abs() >= delta.x.abs() {
        delta.y
    } else {
        delta.x
    }
}

pub struct CoverflowState {
    target_index: usize,
    visual_pos: f32,
    velocity: f32,
    last_anim_time: Option<Instant>,
    scroll_accum: f32,
    last_click: Option<(i64, Pos2, Instant)>,
    textures: HashMap<String, (u64, TextureHandle)>,
    lru_tick: u64,
    in_flight: HashSet<String>,
    failed: HashSet<String>,
    req_tx: Option<Sender<String>>,
    res_rx: Option<Receiver<(String, Option<ColorImage>)>>,
    cache_dir: Option<PathBuf>,
}

impl Default for CoverflowState {
    fn default() -> Self {
        Self::new(crate::core::Settings::cache_dir())
    }
}

impl CoverflowState {
    pub fn new(cache_dir: Option<PathBuf>) -> Self {
        Self {
            target_index: 0,
            visual_pos: 0.0,
            velocity: 0.0,
            last_anim_time: None,
            scroll_accum: 0.0,
            last_click: None,
            textures: HashMap::new(),
            lru_tick: 0,
            in_flight: HashSet::new(),
            failed: HashSet::new(),
            req_tx: None,
            res_rx: None,
            cache_dir,
        }
    }

    fn ensure_worker(&mut self, ctx: &egui::Context) {
        if self.req_tx.is_some() {
            return;
        }
        let Some(cache_dir) = self.cache_dir.clone() else {
            return;
        };
        let (req_tx, req_rx) = unbounded::<String>();
        let (res_tx, res_rx) = unbounded::<(String, Option<ColorImage>)>();
        let ctx_clone = ctx.clone();

        std::thread::Builder::new()
            .name("coverflow-tex-loader".to_string())
            .spawn(move || {
                let art_dir = cache_dir.join("art");
                while let Ok(key) = req_rx.recv() {
                    let path = art_dir.join(format!("{key}.jpg"));
                    let color_img = ImageReader::open(&path)
                        .ok()
                        .and_then(|r| r.with_guessed_format().ok())
                        .and_then(|r| r.decode().ok())
                        .map(|img| {
                            let rgba = img.to_rgba8();
                            let size = [rgba.width() as usize, rgba.height() as usize];
                            ColorImage::from_rgba_unmultiplied(size, rgba.as_raw())
                        });
                    if res_tx.send((key, color_img)).is_err() {
                        break;
                    }
                    ctx_clone.request_repaint();
                }
            })
            .ok();

        self.req_tx = Some(req_tx);
        self.res_rx = Some(res_rx);
    }

    fn drain_loaded_textures(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.res_rx.take() else {
            return;
        };
        while let Ok((key, maybe_img)) = rx.try_recv() {
            self.in_flight.remove(&key);
            if let Some(img) = maybe_img {
                self.lru_tick = self.lru_tick.wrapping_add(1);
                let handle = ctx.load_texture(format!("cover_{key}"), img, TextureOptions::LINEAR);
                self.textures.insert(key, (self.lru_tick, handle));
                self.evict_if_needed();
            } else {
                self.failed.insert(key);
            }
        }
        self.res_rx = Some(rx);
    }

    fn evict_if_needed(&mut self) {
        while self.textures.len() > MAX_LRU_TEXTURES {
            let oldest_key = self
                .textures
                .iter()
                .min_by_key(|(_, (tick, _))| *tick)
                .map(|(k, _)| k.clone());
            if let Some(k) = oldest_key {
                self.textures.remove(&k);
            } else {
                break;
            }
        }
    }

    fn request_texture(&mut self, key: &str, ctx: &egui::Context) -> Option<TextureHandle> {
        if let Some((tick, handle)) = self.textures.get_mut(key) {
            self.lru_tick = self.lru_tick.wrapping_add(1);
            *tick = self.lru_tick;
            return Some(handle.clone());
        }

        if !self.in_flight.contains(key) && !self.failed.contains(key) {
            self.ensure_worker(ctx);
            if let Some(ref tx) = self.req_tx
                && tx.send(key.to_string()).is_ok()
            {
                self.in_flight.insert(key.to_string());
            }
        }
        None
    }

    pub fn selected_album_id(&self, albums: &[AlbumRow]) -> Option<i64> {
        albums.get(self.target_index).map(|a| a.id)
    }

    pub fn select_index_immediate(&mut self, index: usize) {
        self.target_index = index;
        self.visual_pos = index as f32;
        self.velocity = 0.0;
        self.last_anim_time = None;
    }

    fn set_target(&mut self, new_target: usize, max_idx: usize) {
        let clamped = new_target.min(max_idx);
        if clamped != self.target_index {
            self.target_index = clamped;
            if self.last_anim_time.is_none() {
                self.last_anim_time = Some(Instant::now());
            }
        }
    }

    fn update_animation(&mut self, ctx: &egui::Context) {
        let Some(prev) = self.last_anim_time else {
            return;
        };
        let now = Instant::now();
        let dt = now.duration_since(prev).as_secs_f32().clamp(0.001, 0.05);
        self.last_anim_time = Some(now);

        let target = self.target_index as f32;
        let x = self.visual_pos - target;
        let v = self.velocity;
        let exp = (-SPRING_OMEGA * dt).exp();
        let next_x = (x + (v + SPRING_OMEGA * x) * dt) * exp;
        let next_v = (v - (v + SPRING_OMEGA * x) * SPRING_OMEGA * dt) * exp;

        if next_x.abs() < 0.001 && next_v.abs() < 0.01 {
            self.visual_pos = target;
            self.velocity = 0.0;
            self.last_anim_time = None;
        } else {
            self.visual_pos = target + next_x;
            self.velocity = next_v;
            ctx.request_repaint();
        }
    }
}

fn placeholder_color(album: &AlbumRow) -> Color32 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in album.title.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash ^= album.id as u64;
    let r = 55 + ((hash & 0x7f) as u8 / 2);
    let g = 55 + (((hash >> 8) & 0x7f) as u8 / 2);
    let b = 65 + (((hash >> 16) & 0x7f) as u8 / 2);
    Color32::from_rgb(r, g, b)
}

fn draw_placeholder(painter: &egui::Painter, rect: Rect, album: &AlbumRow) {
    let bg = placeholder_color(album);
    painter.rect_filled(rect, CornerRadius::same(SLEEVE_RADIUS as u8), bg);
    let letter = album
        .title
        .chars()
        .find(|c| !c.is_whitespace())
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".to_string());
    let font_size = (rect.height() * 0.36).max(18.0);
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        letter,
        FontId::proportional(font_size),
        Color32::from_rgb(240, 240, 245),
    );
}

/// Renders the flat coverflow strip. Returns `Some(album_id)` when the user
/// double-clicks the center sleeve or presses Enter to play that album.
pub fn show_coverflow(
    ui: &mut egui::Ui,
    albums: &[AlbumRow],
    state: &mut CoverflowState,
    tokens: ThemeTokens,
) -> Option<i64> {
    let ctx = ui.ctx().clone();
    state.drain_loaded_textures(&ctx);

    if albums.is_empty() {
        return None;
    }

    let max_idx = albums.len() - 1;
    if state.target_index > max_idx {
        state.target_index = max_idx;
        state.visual_pos = max_idx as f32;
        state.velocity = 0.0;
        state.last_anim_time = None;
    }

    let mut activate_album_id: Option<i64> = None;

    let frame = egui::Frame::NONE
        .fill(tokens.panel)
        .corner_radius(CornerRadius::same(CONTAINER_RADIUS as u8))
        .stroke(Stroke::new(1.0, tokens.raised))
        .inner_margin(egui::Margin::symmetric(0, 10));

    frame.show(ui, |ui| {
        let avail_w = ui.available_width();
        let (strip_rect, _strip_resp) =
            ui.allocate_exact_size(Vec2::new(avail_w, COVERFLOW_HEIGHT - 20.0), Sense::click());

        // Mouse wheel scrolling anywhere over the whole coverflow block
        let pointer_in_block = ui.rect_contains_pointer(strip_rect);
        if pointer_in_block {
            let events = ui.input(|i| i.events.clone());
            let mut wheel_steps: isize = 0;
            for ev in events {
                if let Event::MouseWheel { unit, delta, .. } = ev {
                    let axis_delta = coverflow_wheel_axis(delta);
                    if axis_delta == 0.0 {
                        continue;
                    }
                    match unit {
                        MouseWheelUnit::Line | MouseWheelUnit::Page => {
                            state.scroll_accum = 0.0;
                            wheel_steps += if axis_delta > 0.0 { -1 } else { 1 };
                        }
                        MouseWheelUnit::Point => {
                            let step = accumulate_scroll_step(
                                &mut state.scroll_accum,
                                -axis_delta,
                                TRACKPAD_STEP_THRESHOLD,
                            );
                            wheel_steps += step;
                        }
                    }
                }
            }
            if wheel_steps != 0 {
                let next = (state.target_index as isize + wheel_steps).clamp(0, max_idx as isize);
                state.set_target(next as usize, max_idx);
            }
        }

        // Keyboard navigation when not typing into a text field
        if !ui.ctx().egui_wants_keyboard_input() {
            if ui.input(|i| i.key_pressed(Key::ArrowLeft)) && state.target_index > 0 {
                state.set_target(state.target_index - 1, max_idx);
            } else if ui.input(|i| i.key_pressed(Key::ArrowRight)) && state.target_index < max_idx {
                state.set_target(state.target_index + 1, max_idx);
            } else if ui.input(|i| i.key_pressed(Key::Home)) {
                state.set_target(0, max_idx);
            } else if ui.input(|i| i.key_pressed(Key::End)) {
                state.set_target(max_idx, max_idx);
            } else if ui.input(|i| i.key_pressed(Key::Enter)) {
                activate_album_id = Some(albums[state.target_index].id);
            }
        }

        state.update_animation(&ctx);

        let center_x = strip_rect.center().x;
        let sleeve_center_y = strip_rect.top() + 94.0;
        let visible_half = ((avail_w * 0.5) / SLEEVE_STEP_X).ceil() as isize + 1;
        let center_idx = state.visual_pos.round() as isize;
        let start_idx = (center_idx - visible_half).max(0) as usize;
        let end_idx = ((center_idx + visible_half).min(max_idx as isize)).max(0) as usize;

        // Prefetch textures for visible range +- 6
        let prefetch_start = (center_idx - visible_half - PREFETCH_MARGIN).max(0) as usize;
        let prefetch_end =
            ((center_idx + visible_half + PREFETCH_MARGIN).min(max_idx as isize)).max(0) as usize;
        for album in &albums[prefetch_start..=prefetch_end] {
            if let Some(ref key) = album.cover_key {
                let _ = state.request_texture(key, &ctx);
            }
        }

        // Draw outer sleeves first, center sleeve last
        let mut draw_order: Vec<usize> = (start_idx..=end_idx).collect();
        draw_order.sort_by(|&a, &b| {
            let da = (a as f32 - state.visual_pos).abs();
            let db = (b as f32 - state.visual_pos).abs();
            db.total_cmp(&da)
        });

        let clip_rect = strip_rect;
        let mut clicked_side: Option<usize> = None;

        // If the user double-clicked at nearly the same pointer position as click 1,
        // activate the album from click 1 even if the spring already started sliding it.
        if pointer_in_block
            && ui.input(|i| {
                i.pointer
                    .button_double_clicked(egui::PointerButton::Primary)
            })
            && let Some((clicked_id, clicked_pos, clicked_at)) = state.last_click
            && clicked_at.elapsed() < std::time::Duration::from_millis(450)
            && ui.input(|i| {
                i.pointer
                    .interact_pos()
                    .is_some_and(|p| p.distance(clicked_pos) <= 10.0)
            })
        {
            activate_album_id = Some(clicked_id);
            state.last_click = None;
        }

        ui.scope_builder(egui::UiBuilder::new(), |ui| {
            ui.set_clip_rect(clip_rect);
            let clipped_painter = ui.painter().clone();

            for idx in draw_order {
                let offset = idx as f32 - state.visual_pos;
                let dist = offset.abs();
                let size = if dist < 1.0 {
                    CENTER_SLEEVE_SIZE + (SIDE_SLEEVE_SIZE - CENTER_SLEEVE_SIZE) * dist
                } else {
                    SIDE_SLEEVE_SIZE
                };
                let cx = center_x + offset * SLEEVE_STEP_X;
                let rect =
                    Rect::from_center_size(Pos2::new(cx, sleeve_center_y), Vec2::splat(size));
                if !rect.intersects(clip_rect) {
                    continue;
                }

                let album = &albums[idx];
                let interact_rect = rect.intersect(clip_rect);
                let resp = ui.interact(
                    interact_rect,
                    ui.scope_id().with(("sleeve", idx)),
                    Sense::click(),
                );
                if resp.clicked() && activate_album_id.is_none() {
                    if let Some(pos) = resp.interact_pointer_pos() {
                        state.last_click = Some((album.id, pos, Instant::now()));
                    }
                    if idx != state.target_index {
                        clicked_side = Some(idx);
                    }
                }

                if let Some(ref key) = album.cover_key
                    && let Some(ref tex) = state.request_texture(key, &ctx)
                {
                    egui::Image::new(tex)
                        .corner_radius(CornerRadius::same(SLEEVE_RADIUS as u8))
                        .paint_at(ui, rect);
                } else {
                    draw_placeholder(&clipped_painter, rect, album);
                }

                let is_active = dist < 0.5;
                let border = if is_active {
                    Stroke::new(2.0, tokens.accent)
                } else {
                    Stroke::new(1.0, tokens.raised)
                };
                clipped_painter.rect_stroke(
                    rect,
                    CornerRadius::same(SLEEVE_RADIUS as u8),
                    border,
                    egui::StrokeKind::Outside,
                );
            }
        });

        if let Some(side_idx) = clicked_side {
            state.set_target(side_idx, max_idx);
        }

        let active_idx = (state.visual_pos.round() as isize).clamp(0, max_idx as isize) as usize;
        // Caption under the center sleeve (derived from visual_pos)
        let selected = &albums[active_idx];
        let title_y = sleeve_center_y + CENTER_SLEEVE_SIZE * 0.5 + 14.0;
        let caption_painter = ui.painter_at(strip_rect);
        caption_painter.text(
            Pos2::new(center_x, title_y),
            Align2::CENTER_TOP,
            &selected.title,
            FontId::proportional(14.0),
            tokens.primary_text,
        );
        if let Some(ref artist) = selected.artist {
            caption_painter.text(
                Pos2::new(center_x, title_y + 18.0),
                Align2::CENTER_TOP,
                artist,
                FontId::proportional(12.0),
                tokens.secondary_text,
            );
        }
    });

    activate_album_id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_accumulator_emits_one_step_per_threshold_and_resets_remainder() {
        let mut accum = 0.0;
        assert_eq!(accumulate_scroll_step(&mut accum, 15.0, 40.0), 0);
        assert_eq!(accumulate_scroll_step(&mut accum, 20.0, 40.0), 0);
        // Reaches 55.0 >= 40.0 -> emits 1 and resets remainder to 0.0
        assert_eq!(accumulate_scroll_step(&mut accum, 20.0, 40.0), 1);
        assert_eq!(accum, 0.0);

        // Next small delta does not carry over the old 15.0 remainder
        assert_eq!(accumulate_scroll_step(&mut accum, 30.0, 40.0), 0);
        assert_eq!(accumulate_scroll_step(&mut accum, -75.0, 40.0), -1);
        assert_eq!(accum, 0.0);
    }

    #[test]
    fn horizontal_scroll_axis_is_not_inverted_and_vertical_is_unchanged() {
        assert_eq!(coverflow_wheel_axis(Vec2::new(0.0, 10.0)), 10.0);
        assert_eq!(coverflow_wheel_axis(Vec2::new(0.0, -10.0)), -10.0);
        assert_eq!(coverflow_wheel_axis(Vec2::new(10.0, 0.0)), 10.0);
        assert_eq!(coverflow_wheel_axis(Vec2::new(-10.0, 0.0)), -10.0);
        // Dominant axis wins when both are non-zero.
        assert_eq!(coverflow_wheel_axis(Vec2::new(3.0, -8.0)), -8.0);
        assert_eq!(coverflow_wheel_axis(Vec2::new(-9.0, 2.0)), -9.0);
    }

    #[test]
    fn select_index_immediate_jumps_without_animation() {
        let mut state = CoverflowState::new(None);
        state.select_index_immediate(5);
        assert_eq!(state.target_index, 5);
        assert_eq!(state.visual_pos, 5.0);
        assert_eq!(state.velocity, 0.0);
        assert!(state.last_anim_time.is_none());
    }
}
