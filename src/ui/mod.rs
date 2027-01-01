//! UI module: themes, fonts, components, panels, and eframe application.

pub mod app;
pub mod control_bar;
pub mod coverflow;
pub mod debug_overlay;
pub mod fonts;
pub mod frame_clock;
pub mod icons;
pub mod playback_clock;
pub mod queue_table;
pub mod tabs;
pub mod theme;
pub mod vu;
pub mod waveform_bar;

pub use app::StatisticalPlayerApp;
pub use theme::{ThemeTokens, apply_theme_preference, configure_theming};
