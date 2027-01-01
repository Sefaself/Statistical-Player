//! Cross-platform system tray integration (Windows via `tray-icon`, Linux via `ksni`).
//!
//! Playback actions (`PlayPause`, `Previous`, `Next`) are forwarded directly to the
//! player core channel from the tray callback so they work immediately even when the
//! window is hidden. Window visibility (`ToggleWindow`) and `Quit` wake the UI via
//! the provided callback.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
#[cfg(any(target_os = "windows", target_os = "linux", test))]
use std::sync::atomic::Ordering;

use crossbeam_channel::{Receiver, Sender, unbounded};

use crate::core::{PlayerCommand, TrackItem};

/// UI-level events emitted by the system tray icon or menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    /// Left-click on tray icon or "Show / Hide" menu item.
    ToggleWindow,
    /// Explicit Quit selected from the tray menu.
    Quit,
}

/// Formats the tray tooltip as `"artist - title"` per ROADMAP section 15.
pub fn format_tray_tooltip(track: Option<&TrackItem>) -> String {
    let Some(track) = track else {
        return "Statistical Player".to_string();
    };
    let artist = track.artist.trim();
    let title = track.title.trim();
    match (artist.is_empty(), title.is_empty()) {
        (false, false) => format!("{artist} - {title}"),
        (true, false) => title.to_string(),
        (false, true) => artist.to_string(),
        (true, true) => "Statistical Player".to_string(),
    }
}

/// Label for the tray menu's show/hide window action.
pub fn show_hide_label(window_visible: bool) -> &'static str {
    if window_visible {
        "Hide window"
    } else {
        "Show window"
    }
}

/// Label for the tray menu's play/pause action.
pub fn play_pause_label(is_playing: bool) -> &'static str {
    if is_playing { "Pause" } else { "Play" }
}

/// Generates a simple 32×32 RGBA icon (accent rounded square with white play triangle).
///
/// Used on Windows and Linux so the tray icon works without bundling extra image files.
#[cfg(any(target_os = "windows", target_os = "linux", test))]
pub fn build_tray_icon_rgba() -> (Vec<u8>, u32, u32) {
    let size = 32_u32;
    let mut rgba = vec![0_u8; (size * size * 4) as usize];

    let min = 2.0_f32;
    let max = 29.0_f32;
    let radius = 6.0_f32;

    for y in 0..size {
        for x in 0..size {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;

            // Signed distance to a rounded square centered in the 32x32 canvas.
            let dx = (px - (min + max) * 0.5).abs() - ((max - min) * 0.5 - radius);
            let dy = (py - (min + max) * 0.5).abs() - ((max - min) * 0.5 - radius);
            let outside = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt();
            let inside = dx.max(dy).min(0.0);
            if outside + inside > radius {
                continue;
            }

            // Simple right-pointing play triangle.
            let in_triangle = if (12.0..=22.5).contains(&px) {
                let t = (px - 12.0) / (22.5 - 12.0);
                let half_h = 7.0 * (1.0 - t);
                (py - 16.0).abs() <= half_h
            } else {
                false
            };

            let idx = ((y * size + x) * 4) as usize;
            if in_triangle {
                rgba[idx] = 0xFF;
                rgba[idx + 1] = 0xFF;
                rgba[idx + 2] = 0xFF;
                rgba[idx + 3] = 0xFF;
            } else {
                // Brand accent blue (#4FA3FF).
                rgba[idx] = 0x4F;
                rgba[idx + 1] = 0xA3;
                rgba[idx + 2] = 0xFF;
                rgba[idx + 3] = 0xFF;
            }
        }
    }

    (rgba, size, size)
}

/// Converts RGBA pixel bytes to ARGB32 network byte order for Linux `ksni`.
#[cfg(any(target_os = "linux", test))]
fn rgba_to_argb(rgba: &[u8]) -> Vec<u8> {
    let mut argb = Vec::with_capacity(rgba.len());
    for pixel in rgba.as_chunks::<4>().0 {
        argb.push(pixel[3]); // A
        argb.push(pixel[0]); // R
        argb.push(pixel[1]); // G
        argb.push(pixel[2]); // B
    }
    argb
}

/// Routes a tray menu/icon click directly to the player core (for playback)
/// or UI event channel (for window show/hide and quit), waking the UI.
#[cfg(any(target_os = "windows", target_os = "linux", test))]
fn dispatch_tray_action(
    action: TrayAction,
    cmd_tx: &Sender<PlayerCommand>,
    ui_tx: &Sender<TrayEvent>,
    window_hidden: &AtomicBool,
    wake_ui: &dyn Fn(WakeReason),
) {
    match action {
        TrayAction::ToggleWindow => {
            let reason = if window_hidden.load(Ordering::Relaxed) {
                WakeReason::ShowWindow
            } else {
                WakeReason::Event
            };
            let _ = ui_tx.send(TrayEvent::ToggleWindow);
            wake_ui(reason);
        }
        TrayAction::PlayPause => {
            let _ = cmd_tx.send(PlayerCommand::TogglePlayPause);
        }
        TrayAction::Previous => {
            let _ = cmd_tx.send(PlayerCommand::Previous);
        }
        TrayAction::Next => {
            let _ = cmd_tx.send(PlayerCommand::Next);
        }
        TrayAction::Quit => {
            let _ = ui_tx.send(TrayEvent::Quit);
            wake_ui(WakeReason::Quit);
        }
    }
}

/// Internal action enum shared between Windows/Linux backends and unit tests.
#[cfg(any(target_os = "windows", target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrayAction {
    ToggleWindow,
    PlayPause,
    Previous,
    Next,
    Quit,
}

/// Tells the UI wake callback how urgently a hidden window must react.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeReason {
    /// Generic tray event requiring a UI frame (e.g. hiding a visible window).
    Event,
    /// Show and focus a hidden window.
    ShowWindow,
    /// Request an immediate close/quit so `on_exit` runs even while hidden.
    Quit,
}

/// Handle to the active platform tray icon (if supported and a tray host exists).
pub struct TrayHandle {
    available: bool,
    event_rx: Receiver<TrayEvent>,
    last_tooltip: String,
    last_is_playing: bool,
    last_window_visible: bool,
    inner: PlatformTray,
}

impl TrayHandle {
    /// Creates and registers the platform tray icon.
    ///
    /// On macOS (no Dock reopen hook exposed by eframe/winit) or on Linux without
    /// a running StatusNotifierWatcher, `is_available()` returns `false` so the
    /// caller can minimize instead of hiding to an unreachable state.
    pub fn new(
        cmd_tx: Sender<PlayerCommand>,
        window_hidden: Arc<AtomicBool>,
        wake_ui: Arc<dyn Fn(WakeReason) + Send + Sync>,
    ) -> Self {
        let (event_tx, event_rx) = unbounded();
        let (available, inner) = PlatformTray::start(cmd_tx, event_tx, window_hidden, wake_ui);

        Self {
            available,
            event_rx,
            last_tooltip: "Statistical Player".to_string(),
            last_is_playing: false,
            last_window_visible: true,
            inner,
        }
    }

    /// Returns `true` if a system tray host is active and can restore a hidden window.
    pub fn is_available(&self) -> bool {
        self.available
    }

    /// Polls for any pending UI-level tray events (`ToggleWindow`, `Quit`).
    pub fn try_recv_event(&self) -> Option<TrayEvent> {
        self.event_rx.try_recv().ok()
    }

    /// Updates the tray tooltip and dynamic menu labels when any value changes.
    pub fn update(&mut self, tooltip: &str, is_playing: bool, window_visible: bool) {
        if !self.available {
            return;
        }
        let tooltip_changed = self.last_tooltip != tooltip;
        let state_changed =
            self.last_is_playing != is_playing || self.last_window_visible != window_visible;
        if !tooltip_changed && !state_changed {
            return;
        }

        if tooltip_changed {
            self.last_tooltip = tooltip.to_string();
        }
        self.last_is_playing = is_playing;
        self.last_window_visible = window_visible;

        self.inner.update(
            if tooltip_changed { Some(tooltip) } else { None },
            is_playing,
            window_visible,
        );
    }
}

// ---------------------------------------------------------------------------
// Windows implementation using `tray-icon`
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
struct PlatformTray {
    tray_icon: Option<tray_icon::TrayIcon>,
    toggle_item: Option<tray_icon::menu::MenuItem>,
    play_pause_item: Option<tray_icon::menu::MenuItem>,
}

#[cfg(target_os = "windows")]
impl PlatformTray {
    fn start(
        cmd_tx: Sender<PlayerCommand>,
        ui_tx: Sender<TrayEvent>,
        window_hidden: Arc<AtomicBool>,
        wake_ui: Arc<dyn Fn(WakeReason) + Send + Sync>,
    ) -> (bool, Self) {
        use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
        use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

        let (rgba, width, height) = build_tray_icon_rgba();
        let icon = match Icon::from_rgba(rgba, width, height) {
            Ok(i) => i,
            Err(err) => {
                tracing::warn!("Failed to build Windows tray icon: {err}");
                return (
                    false,
                    Self {
                        tray_icon: None,
                        toggle_item: None,
                        play_pause_item: None,
                    },
                );
            }
        };

        let menu = Menu::new();
        let toggle_item = MenuItem::new(show_hide_label(true), true, None);
        let play_pause_item = MenuItem::new(play_pause_label(false), true, None);
        let prev_item = MenuItem::new("Previous", true, None);
        let next_item = MenuItem::new("Next", true, None);
        let quit_item = MenuItem::new("Quit", true, None);

        let sep1 = PredefinedMenuItem::separator();
        let sep2 = PredefinedMenuItem::separator();
        if let Err(err) = menu.append_items(&[
            &toggle_item,
            &sep1,
            &play_pause_item,
            &prev_item,
            &next_item,
            &sep2,
            &quit_item,
        ]) {
            tracing::warn!("Failed to populate Windows tray menu: {err}");
            return (
                false,
                Self {
                    tray_icon: None,
                    toggle_item: None,
                    play_pause_item: None,
                },
            );
        }

        let toggle_id = toggle_item.id().clone();
        let play_pause_id = play_pause_item.id().clone();
        let prev_id = prev_item.id().clone();
        let next_id = next_item.id().clone();
        let quit_id = quit_item.id().clone();

        let tray_icon = match TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("Statistical Player")
            .with_icon(icon)
            .with_menu_on_left_click(false)
            .build()
        {
            Ok(t) => t,
            Err(err) => {
                tracing::warn!("Failed to create Windows tray icon: {err}");
                return (
                    false,
                    Self {
                        tray_icon: None,
                        toggle_item: None,
                        play_pause_item: None,
                    },
                );
            }
        };

        // Wake the UI immediately on left-click release so hidden windows respond without polling.
        let click_cmd_tx = cmd_tx.clone();
        let click_ui_tx = ui_tx.clone();
        let click_hidden = Arc::clone(&window_hidden);
        let click_wake = Arc::clone(&wake_ui);
        TrayIconEvent::set_event_handler(Some(move |event| {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            ) {
                dispatch_tray_action(
                    TrayAction::ToggleWindow,
                    &click_cmd_tx,
                    &click_ui_tx,
                    &click_hidden,
                    &*click_wake,
                );
            }
        }));

        MenuEvent::set_event_handler(Some(Arc::new(move |event| {
            let action = if event.id == toggle_id {
                Some(TrayAction::ToggleWindow)
            } else if event.id == play_pause_id {
                Some(TrayAction::PlayPause)
            } else if event.id == prev_id {
                Some(TrayAction::Previous)
            } else if event.id == next_id {
                Some(TrayAction::Next)
            } else if event.id == quit_id {
                Some(TrayAction::Quit)
            } else {
                None
            };
            if let Some(action) = action {
                dispatch_tray_action(action, &cmd_tx, &ui_tx, &window_hidden, &*wake_ui);
            }
        })));

        tracing::info!("Windows system tray initialized");
        (
            true,
            Self {
                tray_icon: Some(tray_icon),
                toggle_item: Some(toggle_item),
                play_pause_item: Some(play_pause_item),
            },
        )
    }

    fn update(&mut self, tooltip: Option<&str>, is_playing: bool, window_visible: bool) {
        if let Some(tooltip) = tooltip
            && let Some(ref tray_icon) = self.tray_icon
            && let Err(err) = tray_icon.set_tooltip(Some(tooltip))
        {
            tracing::debug!("Failed to update Windows tray tooltip: {err}");
        }
        if let Some(ref item) = self.toggle_item {
            item.set_text(show_hide_label(window_visible));
        }
        if let Some(ref item) = self.play_pause_item {
            item.set_text(play_pause_label(is_playing));
        }
    }
}

// ---------------------------------------------------------------------------
// Linux implementation using `ksni` (StatusNotifierItem, no tokio)
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
struct LinuxTrayState {
    tooltip: String,
    is_playing: bool,
    window_visible: bool,
    icon_argb: Vec<u8>,
    cmd_tx: Sender<PlayerCommand>,
    ui_tx: Sender<TrayEvent>,
    window_hidden: Arc<AtomicBool>,
    wake_ui: Arc<dyn Fn(WakeReason) + Send + Sync>,
}

#[cfg(target_os = "linux")]
impl ksni::Tray for LinuxTrayState {
    fn id(&self) -> String {
        "statistical-player".to_string()
    }

    fn title(&self) -> String {
        "Statistical Player".to_string()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        vec![ksni::Icon {
            width: 32,
            height: 32,
            data: self.icon_argb.clone(),
        }]
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: self.tooltip.clone(),
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32, _xdg_token: Option<String>) {
        dispatch_tray_action(
            TrayAction::ToggleWindow,
            &self.cmd_tx,
            &self.ui_tx,
            &self.window_hidden,
            &*self.wake_ui,
        );
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::StandardItem;

        vec![
            StandardItem {
                label: show_hide_label(self.window_visible).to_string(),
                activate: Box::new(|this: &mut Self, _| {
                    dispatch_tray_action(
                        TrayAction::ToggleWindow,
                        &this.cmd_tx,
                        &this.ui_tx,
                        &this.window_hidden,
                        &*this.wake_ui,
                    );
                }),
                ..Default::default()
            }
            .into(),
            ksni::MenuItem::Separator,
            StandardItem {
                label: play_pause_label(self.is_playing).to_string(),
                activate: Box::new(|this: &mut Self, _| {
                    dispatch_tray_action(
                        TrayAction::PlayPause,
                        &this.cmd_tx,
                        &this.ui_tx,
                        &this.window_hidden,
                        &*this.wake_ui,
                    );
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Previous".to_string(),
                activate: Box::new(|this: &mut Self, _| {
                    dispatch_tray_action(
                        TrayAction::Previous,
                        &this.cmd_tx,
                        &this.ui_tx,
                        &this.window_hidden,
                        &*this.wake_ui,
                    );
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Next".to_string(),
                activate: Box::new(|this: &mut Self, _| {
                    dispatch_tray_action(
                        TrayAction::Next,
                        &this.cmd_tx,
                        &this.ui_tx,
                        &this.window_hidden,
                        &*this.wake_ui,
                    );
                }),
                ..Default::default()
            }
            .into(),
            ksni::MenuItem::Separator,
            StandardItem {
                label: "Quit".to_string(),
                activate: Box::new(|this: &mut Self, _| {
                    dispatch_tray_action(
                        TrayAction::Quit,
                        &this.cmd_tx,
                        &this.ui_tx,
                        &this.window_hidden,
                        &*this.wake_ui,
                    );
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

#[cfg(target_os = "linux")]
struct PlatformTray {
    handle: Option<ksni::blocking::Handle<LinuxTrayState>>,
}

#[cfg(target_os = "linux")]
impl PlatformTray {
    fn start(
        cmd_tx: Sender<PlayerCommand>,
        ui_tx: Sender<TrayEvent>,
        window_hidden: Arc<AtomicBool>,
        wake_ui: Arc<dyn Fn(WakeReason) + Send + Sync>,
    ) -> (bool, Self) {
        use ksni::blocking::TrayMethods;

        let (rgba, _, _) = build_tray_icon_rgba();
        let tray = LinuxTrayState {
            tooltip: "Statistical Player".to_string(),
            is_playing: false,
            window_visible: true,
            icon_argb: rgba_to_argb(&rgba),
            cmd_tx,
            ui_tx,
            window_hidden,
            wake_ui,
        };

        match tray.spawn() {
            Ok(handle) => {
                tracing::info!("Linux StatusNotifierItem tray initialized");
                (
                    true,
                    Self {
                        handle: Some(handle),
                    },
                )
            }
            Err(err) => {
                tracing::warn!(
                    "No system tray host available on Linux ({err}); closing will minimize instead"
                );
                (false, Self { handle: None })
            }
        }
    }

    fn update(&mut self, tooltip: Option<&str>, is_playing: bool, window_visible: bool) {
        if let Some(ref handle) = self.handle {
            let owned_tooltip = tooltip.map(|t| t.to_string());
            handle.update(move |state: &mut LinuxTrayState| {
                if let Some(t) = owned_tooltip {
                    state.tooltip = t;
                }
                state.is_playing = is_playing;
                state.window_visible = window_visible;
            });
        }
    }
}

// ---------------------------------------------------------------------------
// macOS and other targets: minimize on close when Dock reopen is unavailable
// ---------------------------------------------------------------------------

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
struct PlatformTray;

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
impl PlatformTray {
    fn start(
        _cmd_tx: Sender<PlayerCommand>,
        _ui_tx: Sender<TrayEvent>,
        _window_hidden: Arc<AtomicBool>,
        _wake_ui: Arc<dyn Fn(WakeReason) + Send + Sync>,
    ) -> (bool, Self) {
        tracing::info!(
            "Dock reopen event is not exposed by eframe/winit on this platform; closing will minimize instead of hiding"
        );
        (false, Self)
    }

    fn update(&mut self, _tooltip: Option<&str>, _is_playing: bool, _window_visible: bool) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Mutex;

    #[test]
    fn tooltip_formats_artist_and_title_with_fallbacks() {
        assert_eq!(format_tray_tooltip(None), "Statistical Player");

        let mut track = TrackItem::simple(1, PathBuf::from("/music/song.flac"));
        track.artist = "Radiohead".to_string();
        track.title = "Reckoner".to_string();
        assert_eq!(format_tray_tooltip(Some(&track)), "Radiohead - Reckoner");

        track.artist = "   ".to_string();
        assert_eq!(format_tray_tooltip(Some(&track)), "Reckoner");

        track.artist = "Radiohead".to_string();
        track.title = String::new();
        assert_eq!(format_tray_tooltip(Some(&track)), "Radiohead");

        track.artist = String::new();
        assert_eq!(format_tray_tooltip(Some(&track)), "Statistical Player");
    }

    #[test]
    fn menu_labels_reflect_state() {
        assert_eq!(show_hide_label(true), "Hide window");
        assert_eq!(show_hide_label(false), "Show window");
        assert_eq!(play_pause_label(true), "Pause");
        assert_eq!(play_pause_label(false), "Play");
    }

    #[test]
    fn tray_icon_has_expected_rgba_and_argb_sizes() {
        let (rgba, width, height) = build_tray_icon_rgba();
        assert_eq!((width, height), (32, 32));
        assert_eq!(rgba.len(), 32 * 32 * 4);
        assert!(rgba.as_chunks::<4>().0.iter().any(|px| px[3] == 0xFF));

        let argb = rgba_to_argb(&[0x11, 0x22, 0x33, 0xAA]);
        assert_eq!(argb, vec![0xAA, 0x11, 0x22, 0x33]);
    }

    #[test]
    fn tray_dispatch_routes_playback_to_core_and_wakes_hidden_window() {
        let (cmd_tx, cmd_rx) = unbounded();
        let (ui_tx, ui_rx) = unbounded();
        let hidden = AtomicBool::new(false);
        let wakes = Arc::new(Mutex::new(Vec::new()));
        let wakes_clone = Arc::clone(&wakes);
        let wake = move |reason: WakeReason| {
            wakes_clone.lock().unwrap().push(reason);
        };

        // Playback commands go straight to player core without needing a UI wake.
        dispatch_tray_action(TrayAction::PlayPause, &cmd_tx, &ui_tx, &hidden, &wake);
        dispatch_tray_action(TrayAction::Previous, &cmd_tx, &ui_tx, &hidden, &wake);
        dispatch_tray_action(TrayAction::Next, &cmd_tx, &ui_tx, &hidden, &wake);
        assert!(matches!(
            cmd_rx.try_recv(),
            Ok(PlayerCommand::TogglePlayPause)
        ));
        assert!(matches!(cmd_rx.try_recv(), Ok(PlayerCommand::Previous)));
        assert!(matches!(cmd_rx.try_recv(), Ok(PlayerCommand::Next)));
        assert!(wakes.lock().unwrap().is_empty());

        // Toggling a visible window emits Event wake; toggling a hidden window emits ShowWindow.
        dispatch_tray_action(TrayAction::ToggleWindow, &cmd_tx, &ui_tx, &hidden, &wake);
        assert_eq!(ui_rx.try_recv(), Ok(TrayEvent::ToggleWindow));
        hidden.store(true, Ordering::Relaxed);
        dispatch_tray_action(TrayAction::ToggleWindow, &cmd_tx, &ui_tx, &hidden, &wake);
        assert_eq!(ui_rx.try_recv(), Ok(TrayEvent::ToggleWindow));

        // Quit emits Quit wake so hidden windows still exit cleanly.
        dispatch_tray_action(TrayAction::Quit, &cmd_tx, &ui_tx, &hidden, &wake);
        assert_eq!(ui_rx.try_recv(), Ok(TrayEvent::Quit));

        assert_eq!(
            *wakes.lock().unwrap(),
            vec![WakeReason::Event, WakeReason::ShowWindow, WakeReason::Quit]
        );
    }
}
