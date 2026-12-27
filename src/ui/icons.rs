//! Phosphor Regular icon codepoints and fixed-size icon button helpers.
//!
//! All codepoints are taken directly from `assets/fonts/phosphor/style.css`.

use egui::{Color32, FontFamily, FontId, Response, RichText, Ui, Vec2};

use crate::ui::fonts::PHOSPHOR_FONT_FAMILY;

pub const STOP: char = '\u{e46c}';
pub const RESTART: char = '\u{e038}';
pub const PREVIOUS: char = '\u{e5a4}';
pub const PLAY: char = '\u{e3d0}';
pub const PAUSE: char = '\u{e39e}';
pub const NEXT: char = '\u{e5a6}';
pub const SHUFFLE: char = '\u{e422}';
pub const REPEAT: char = '\u{e3f6}';
pub const REPEAT_ONCE: char = '\u{e3f8}';
pub const VOLUME_HIGH: char = '\u{e44a}';
pub const VOLUME_MUTED: char = '\u{e45a}';
pub const SETTINGS: char = '\u{e270}';
pub const MAGNIFYING_GLASS: char = '\u{e30c}';
pub const MUSIC_NOTE: char = '\u{e33e}';

/// Creates `RichText` rendering a Phosphor icon glyph at `size` and `color`.
pub fn icon_text(icon: char, size: f32, color: Color32) -> RichText {
    RichText::new(icon)
        .font(FontId::new(
            size,
            FontFamily::Name(PHOSPHOR_FONT_FAMILY.into()),
        ))
        .color(color)
}

/// Renders a fixed-size icon button with a hover tooltip.
pub fn icon_button(
    ui: &mut Ui,
    icon: char,
    button_size: Vec2,
    icon_size: f32,
    color: Color32,
    tooltip: &str,
) -> Response {
    ui.add_sized(
        button_size,
        egui::Button::new(icon_text(icon, icon_size, color)),
    )
    .on_hover_text(tooltip)
}
