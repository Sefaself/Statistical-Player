//! Platform integration: media keys, system tray / Dock, power management.

#[cfg(target_os = "macos")]
pub mod macos;
pub mod media;
pub mod tray;
