//! Application settings loading, saving, and persistence.
//!
//! Stores user preferences in the OS-standard config directory as `settings.toml`.

use anyhow::{Context, Result};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use tracing::{info, warn};

/// User theme preference: System, Dark, or Light.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ThemeSetting {
    #[default]
    System,
    Dark,
    Light,
}

/// Persistent user settings saved in `settings.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    /// Active theme setting.
    pub theme: ThemeSetting,
    /// Last window width in logical points.
    pub window_width: f32,
    /// Last window height in logical points.
    pub window_height: f32,
    /// Whether the main window was maximized (or fullscreen) when last closed.
    #[serde(default)]
    pub window_maximized: bool,
    /// Fraction of the central area width given to the left queue column (0.0..=1.0).
    #[serde(default = "default_queue_width_fraction")]
    pub queue_width_fraction: f32,
    /// Whether closing the main window leaves playback running in the background.
    pub keep_playing_in_background: bool,
    /// Target frame rate for live visualizers (15, 30, or 60).
    pub visualizer_fps: u32,
    /// Target frame rate for playback UI repaints (default 60).
    #[serde(default = "default_target_fps")]
    pub target_fps: u32,
    /// Battery saver mode for laptops (15 fps cap, paused spectrogram).
    pub battery_saver: bool,
    /// Whether the queue scrolls to follow the currently playing track.
    #[serde(default = "default_follow_playing_track")]
    pub follow_playing_track: bool,
    /// Configured library root paths.
    #[serde(default)]
    pub library_roots: Vec<PathBuf>,
    /// Last opened folder from Phase 1. Kept for backward compatibility; ignored on startup.
    #[serde(default)]
    pub last_opened_folder: Option<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: ThemeSetting::System,
            window_width: 1360.0,
            window_height: 720.0,
            window_maximized: false,
            queue_width_fraction: default_queue_width_fraction(),
            keep_playing_in_background: true,
            visualizer_fps: 30,
            target_fps: default_target_fps(),
            battery_saver: false,
            follow_playing_track: true,
            library_roots: Vec::new(),
            last_opened_folder: None,
        }
    }
}

fn default_follow_playing_track() -> bool {
    true
}

fn default_target_fps() -> u32 {
    60
}

fn default_queue_width_fraction() -> f32 {
    0.40
}

/// Selectable playback UI frame-rate targets.
pub const TARGET_FPS_OPTIONS: [u32; 5] = [10, 20, 30, 60, 120];

/// Maps any stored frame-rate value to the nearest selectable target.
pub fn target_fps_choice(fps: u32) -> u32 {
    TARGET_FPS_OPTIONS
        .iter()
        .copied()
        .min_by_key(|option| option.abs_diff(fps))
        .unwrap_or(60)
}

impl Settings {
    /// Returns project directory resolver (`directories::ProjectDirs`).
    pub fn project_dirs() -> Option<ProjectDirs> {
        ProjectDirs::from("com", "statistical-player", "StatisticalPlayer")
    }

    /// Path to `settings.toml` in the OS config directory.
    pub fn config_path() -> Option<PathBuf> {
        Self::project_dirs().map(|dirs| dirs.config_dir().join("settings.toml"))
    }

    /// Path to data directory (where database and logs reside).
    pub fn data_dir() -> Option<PathBuf> {
        Self::project_dirs().map(|dirs| dirs.data_dir().to_path_buf())
    }

    /// Path to cache directory (where cover thumbnails reside).
    pub fn cache_dir() -> Option<PathBuf> {
        Self::project_dirs().map(|dirs| dirs.cache_dir().to_path_buf())
    }

    /// Load settings from disk, falling back to defaults if not found or corrupted.
    pub fn load() -> Self {
        let Some(path) = Self::config_path() else {
            warn!("Could not determine OS config directory; using default settings");
            return Self::default();
        };

        if !path.exists() {
            info!(
                "No settings file found at {}; using defaults",
                path.display()
            );
            return Self::default();
        }

        match fs::read_to_string(&path) {
            Ok(content) => match toml::from_str::<Self>(&content) {
                Ok(settings) => {
                    info!("Loaded settings from {}", path.display());
                    settings
                }
                Err(err) => {
                    warn!(
                        "Failed to parse {}: {}; using default settings",
                        path.display(),
                        err
                    );
                    Self::default()
                }
            },
            Err(err) => {
                warn!(
                    "Failed to read {}: {}; using default settings",
                    path.display(),
                    err
                );
                Self::default()
            }
        }
    }

    /// Save current settings to disk.
    pub fn save(&self) -> Result<()> {
        let path = Self::config_path()
            .context("Could not determine OS config directory to save settings")?;

        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create config dir {}", parent.display()))?;
        }

        let content =
            toml::to_string_pretty(self).context("Failed to serialize settings to TOML")?;

        fs::write(&path, content)
            .with_context(|| format!("Failed to write settings to {}", path.display()))?;

        info!("Saved settings to {}", path.display());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_fps_choice_maps_to_supported_options() {
        assert_eq!(TARGET_FPS_OPTIONS, [10, 20, 30, 60, 120]);
        for option in TARGET_FPS_OPTIONS {
            assert_eq!(target_fps_choice(option), option);
        }
        assert_eq!(target_fps_choice(0), 10);
        assert_eq!(target_fps_choice(5), 10);
        assert_eq!(target_fps_choice(15), 10);
        assert_eq!(target_fps_choice(16), 20);
        assert_eq!(target_fps_choice(25), 20);
        assert_eq!(target_fps_choice(26), 30);
        assert_eq!(target_fps_choice(45), 30);
        assert_eq!(target_fps_choice(46), 60);
        assert_eq!(target_fps_choice(90), 60);
        assert_eq!(target_fps_choice(91), 120);
        assert_eq!(target_fps_choice(240), 120);
        for fps in 0..=240 {
            assert!(TARGET_FPS_OPTIONS.contains(&target_fps_choice(fps)));
        }
    }

    #[test]
    fn default_settings_serialize_and_deserialize() {
        let settings = Settings::default();
        let toml_str = toml::to_string(&settings).expect("serialization failed");
        let decoded: Settings = toml::from_str(&toml_str).expect("deserialization failed");

        assert_eq!(decoded.theme, ThemeSetting::System);
        assert_eq!(decoded.window_width, 1360.0);
        assert_eq!(decoded.window_height, 720.0);
        assert!(decoded.keep_playing_in_background);
        assert_eq!(decoded.visualizer_fps, 30);
        assert_eq!(decoded.target_fps, 60);
        assert!(decoded.follow_playing_track);
        assert!(!decoded.window_maximized);
        assert!((decoded.queue_width_fraction - 0.40).abs() < 1.0e-5);
    }

    #[test]
    fn old_settings_without_target_fps_deserialize_to_60() {
        let old_toml = r#"
theme = "dark"
window_width = 1024.0
window_height = 680.0
keep_playing_in_background = true
visualizer_fps = 30
battery_saver = false
"#;
        let decoded: Settings = toml::from_str(old_toml).expect("deserialization failed");
        assert_eq!(decoded.target_fps, 60);
    }

    #[test]
    fn old_settings_without_library_roots_deserialize_with_empty_vec() {
        let old_toml = r#"
theme = "dark"
window_width = 1024.0
window_height = 680.0
keep_playing_in_background = true
visualizer_fps = 30
battery_saver = false
"#;
        let decoded: Settings = toml::from_str(old_toml).expect("deserialization failed");
        assert!(decoded.library_roots.is_empty());
        assert_eq!(decoded.theme, ThemeSetting::Dark);
    }

    #[test]
    fn old_settings_without_follow_playing_track_deserialize_to_true() {
        let old_toml = r#"
theme = "dark"
window_width = 1024.0
window_height = 680.0
keep_playing_in_background = true
visualizer_fps = 30
battery_saver = false
"#;
        let decoded: Settings = toml::from_str(old_toml).expect("deserialization failed");
        assert!(decoded.follow_playing_track);
    }

    #[test]
    fn settings_without_or_with_last_opened_folder_deserialize() {
        let without = r#"
theme = "dark"
window_width = 1024.0
window_height = 680.0
keep_playing_in_background = true
visualizer_fps = 30
battery_saver = false
"#;
        let decoded: Settings = toml::from_str(without).expect("deserialize without field");
        assert_eq!(decoded.last_opened_folder, None);

        let with = r#"
theme = "dark"
window_width = 1024.0
window_height = 680.0
keep_playing_in_background = true
visualizer_fps = 30
battery_saver = false
last_opened_folder = "/old/music"
"#;
        let decoded_with: Settings = toml::from_str(with).expect("deserialize with field");
        assert_eq!(
            decoded_with.last_opened_folder,
            Some(PathBuf::from("/old/music"))
        );
    }
}
