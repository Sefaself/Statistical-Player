//! Font registration and typography configuration.
//!
//! Embeds Geist (Bold, Light, Thin Italic) and Phosphor Regular icons directly into the executable.

use egui::{FontData, FontDefinitions, FontFamily};
use std::sync::Arc;

/// Custom egui font family name for Phosphor icon glyphs.
pub const PHOSPHOR_FONT_FAMILY: &str = "phosphor";
/// Custom egui font family name for Geist Bold (logo, track title).
pub const GEIST_BOLD_FAMILY: &str = "geist-bold";
/// Custom egui font family name for Geist Light (regular text, artist subtext).
pub const GEIST_LIGHT_FAMILY: &str = "geist-light";
/// Custom egui font family name for Geist Thin Italic (search placeholder only).
pub const GEIST_THIN_ITALIC_FAMILY: &str = "geist-thin-italic";

pub fn configure_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    fonts.font_data.insert(
        "Geist-Bold".to_owned(),
        Arc::new(FontData::from_static(include_bytes!(
            "../../assets/fonts/Geist-Bold.ttf"
        ))),
    );

    fonts.font_data.insert(
        "Geist-Light".to_owned(),
        Arc::new(FontData::from_static(include_bytes!(
            "../../assets/fonts/Geist-Light.ttf"
        ))),
    );

    fonts.font_data.insert(
        "Geist-ThinItalic".to_owned(),
        Arc::new(FontData::from_static(include_bytes!(
            "../../assets/fonts/Geist-ThinItalic.ttf"
        ))),
    );

    fonts.font_data.insert(
        "Phosphor".to_owned(),
        Arc::new(FontData::from_static(include_bytes!(
            "../../assets/fonts/phosphor/Phosphor.ttf"
        ))),
    );

    // Prioritize Geist Light for default proportional text
    if let Some(prop) = fonts.families.get_mut(&FontFamily::Proportional) {
        prop.insert(0, "Geist-Light".to_owned());
    }

    // Register each Geist weight as its own font family
    fonts.families.insert(
        FontFamily::Name(GEIST_BOLD_FAMILY.into()),
        vec!["Geist-Bold".to_owned()],
    );
    fonts.families.insert(
        FontFamily::Name(GEIST_LIGHT_FAMILY.into()),
        vec!["Geist-Light".to_owned()],
    );
    fonts.families.insert(
        FontFamily::Name(GEIST_THIN_ITALIC_FAMILY.into()),
        vec!["Geist-ThinItalic".to_owned()],
    );

    // Register Phosphor as its own font family
    fonts.families.insert(
        FontFamily::Name(PHOSPHOR_FONT_FAMILY.into()),
        vec!["Phosphor".to_owned()],
    );

    ctx.set_fonts(fonts);
}
