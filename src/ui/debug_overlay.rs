//! F12 debug overlay displaying frame timing, repaint rate, underruns, and playback position.
//!
//! Off by default; incurs zero rendering or repaint cost when hidden.

use std::time::{Duration, Instant};

use egui::{Align2, Area, Frame, Margin, Order, RichText, Stroke, Ui, vec2};

use crate::core::{PlayerHandle, PlayerSnapshot};
use crate::ui::theme::ThemeTokens;

/// Transient state for the F12 debug overlay.
#[derive(Debug)]
pub struct DebugOverlayState {
    pub visible: bool,
    last_frame_ms: f32,
    repaints_this_sec: u32,
    repaints_per_sec: u32,
    window_start: Instant,
}

impl Default for DebugOverlayState {
    fn default() -> Self {
        Self {
            visible: false,
            last_frame_ms: 0.0,
            repaints_this_sec: 0,
            repaints_per_sec: 0,
            window_start: Instant::now(),
        }
    }
}

impl DebugOverlayState {
    /// Records the completion time of the current UI frame (only when visible).
    pub fn record_frame_time(&mut self, elapsed: Duration) {
        if self.visible {
            self.last_frame_ms = elapsed.as_secs_f32() * 1000.0;
        }
    }

    /// Toggles visibility on F12 and draws the corner overlay when visible.
    pub fn update_and_draw(
        &mut self,
        ui: &Ui,
        player: &PlayerHandle,
        snapshot: &PlayerSnapshot,
        tokens: ThemeTokens,
    ) {
        if ui.ctx().input(|i| i.key_pressed(egui::Key::F12)) {
            self.visible = !self.visible;
            if self.visible {
                self.repaints_this_sec = 0;
                self.repaints_per_sec = 0;
                self.window_start = Instant::now();
            }
        }

        if !self.visible {
            return;
        }

        self.repaints_this_sec += 1;
        if self.window_start.elapsed() >= Duration::from_secs(1) {
            self.repaints_per_sec = self.repaints_this_sec;
            self.repaints_this_sec = 0;
            self.window_start = Instant::now();
        }

        // Refresh ~2x/sec while visible
        ui.ctx().request_repaint_after(Duration::from_millis(500));

        let status = player.status();
        let underruns = status.underruns();
        let pos = status.position();
        let dur = snapshot.duration;

        Area::new(ui.scope_id().with("debug_overlay"))
            .anchor(Align2::RIGHT_TOP, vec2(-12.0, 42.0))
            .order(Order::Foreground)
            .interactable(false)
            .show(ui.ctx(), |ui| {
                Frame::popup(ui.style())
                    .fill(tokens.raised.gamma_multiply(0.95))
                    .stroke(Stroke::new(1.0, tokens.accent))
                    .inner_margin(Margin::same(10))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new("Debug Overlay (F12)")
                                .strong()
                                .size(12.0)
                                .color(tokens.accent),
                        );
                        ui.separator();
                        ui.label(
                            RichText::new(format!("Frame time:    {:.2} ms", self.last_frame_ms))
                                .monospace()
                                .size(11.0)
                                .color(tokens.primary_text),
                        );
                        ui.label(
                            RichText::new(format!("Repaints/sec:  {}", self.repaints_per_sec))
                                .monospace()
                                .size(11.0)
                                .color(tokens.primary_text),
                        );
                        ui.label(
                            RichText::new(format!("Underruns:     {}", underruns))
                                .monospace()
                                .size(11.0)
                                .color(tokens.primary_text),
                        );
                        ui.label(
                            RichText::new(format!(
                                "Buffer fill:   {}%",
                                status.buffer_fill_percent()
                            ))
                            .monospace()
                            .size(11.0)
                            .color(tokens.primary_text),
                        );
                        ui.label(
                            RichText::new(format!(
                                "Device rate:   {} Hz",
                                status.device_sample_rate()
                            ))
                            .monospace()
                            .size(11.0)
                            .color(tokens.primary_text),
                        );
                        ui.label(
                            RichText::new(format!(
                                "Position:      {:.2} s / {:.2} s",
                                pos.as_secs_f64(),
                                dur.as_secs_f64()
                            ))
                            .monospace()
                            .size(11.0)
                            .color(tokens.primary_text),
                        );
                    });
            });
    }
}
