//! Main application shell and UI window management.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, unbounded};
use egui::{CentralPanel, RichText, containers::panel::Panel};

use crate::core::settings::{TARGET_FPS_OPTIONS, target_fps_choice};
use crate::core::{
    PlayerCommand, PlayerHandle, PlayerSnapshot, Session, Settings, ThemeSetting, TrackItem,
};
use crate::library::art::generate_album_thumbnails;
use crate::library::db::open_default_db;
use crate::library::query::{
    AlbumOrder, AlbumRow, RestoredQueue, load_album_rows, load_album_tracks, restore_session_tracks,
};
use crate::library::store::{ScanProgress, sync_library};
use crate::library::{LoaderEvent, load_folder, loader::is_supported_extension};
use crate::platform::tray::{TrayEvent, TrayHandle, WakeReason, format_tray_tooltip};
use crate::ui::control_bar::{ControlBarState, show_control_bar};
use crate::ui::coverflow::{CoverflowState, show_coverflow};
use crate::ui::debug_overlay::DebugOverlayState;
use crate::ui::fonts::GEIST_BOLD_FAMILY;
use crate::ui::frame_clock::FrameClock;
use crate::ui::icons;
use crate::ui::queue_table::{QueueTableState, show_queue_table};
use crate::ui::tabs::{TabsState, show_tabs_block};
use crate::ui::theme::{ThemeTokens, apply_theme_preference, configure_theming, system_theme_for};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FolderPickMode {
    OpenFolder,
    AddLibraryRoot,
}

const SETTINGS_SAVE_DEBOUNCE: Duration = Duration::from_millis(500);
const SETTINGS_WINDOW_SIZE: [f32; 2] = [440.0, 460.0];
const SETTINGS_FOLDER_LIST_MAX_HEIGHT: f32 = 140.0;

fn settings_viewport_builder() -> egui::ViewportBuilder {
    egui::ViewportBuilder::default()
        .with_title("settings")
        .with_inner_size(SETTINGS_WINDOW_SIZE)
        .with_min_inner_size(SETTINGS_WINDOW_SIZE)
        .with_max_inner_size(SETTINGS_WINDOW_SIZE)
        .with_resizable(false)
        .with_maximized(false)
        .with_fullscreen(false)
        .with_maximize_button(false)
}

/// Fill and outline colors for a settings theme button.
fn theme_option_colors(tokens: ThemeTokens, selected: bool) -> (egui::Color32, egui::Color32) {
    if selected {
        (tokens.raised, tokens.accent)
    } else {
        (tokens.panel, tokens.border)
    }
}

/// Draws one theme choice with a visible outline whether it is selected or not,
/// highlighting on hover without changing size.
fn theme_option_button(
    ui: &mut egui::Ui,
    tokens: ThemeTokens,
    selected: bool,
    text: &str,
) -> egui::Response {
    let (base_fill, base_stroke) = theme_option_colors(tokens, selected);
    let padding = ui.spacing().button_padding;
    let font_id = egui::TextStyle::Button.resolve(ui.style());
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font_id, tokens.primary_text);
    let desired_size = galley.size() + padding * 2.0;
    let (rect, response) = ui.allocate_exact_size(desired_size, egui::Sense::click());

    let fill = if response.is_pointer_button_down_on() || response.hovered() {
        tokens.raised
    } else {
        base_fill
    };
    let stroke = if selected {
        tokens.accent
    } else if response.hovered() {
        tokens.secondary_text
    } else {
        base_stroke
    };

    let corner = egui::CornerRadius::same(ThemeTokens::INNER_RADIUS);
    let painter = ui.painter();
    painter.rect_filled(rect, corner, fill);
    painter.rect_stroke(
        rect,
        corner,
        egui::Stroke::new(1.0, stroke),
        egui::StrokeKind::Inside,
    );
    painter.galley(
        rect.center() - galley.size() * 0.5,
        galley,
        tokens.primary_text,
    );

    response
}

fn settings_section_title(ui: &mut egui::Ui, tokens: ThemeTokens, text: &str) {
    ui.label(
        RichText::new(text)
            .family(egui::FontFamily::Name(GEIST_BOLD_FAMILY.into()))
            .size(18.0)
            .color(tokens.primary_text),
    );
}

/// Draws a settings row with its label on the left and control on the right,
/// vertically centered. The label truncates when the control needs the space.
fn settings_row<R>(
    ui: &mut egui::Ui,
    tokens: ThemeTokens,
    label: &str,
    add_control: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let result = add_control(ui);
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.add(
                    egui::Label::new(RichText::new(label).color(tokens.primary_text)).truncate(),
                );
            });
            result
        })
        .inner
    })
    .inner
}

enum LibraryScanEvent {
    InitialAlbums(Vec<AlbumRow>),
    Progress(ScanProgress),
    Done(Vec<AlbumRow>),
    Failed(String),
}

fn sync_window_title_theme(
    ctx: &egui::Context,
    active_theme: egui::Theme,
    last_theme: &mut Option<egui::Theme>,
    resend: &mut bool,
) {
    // On Windows the native title bar can miss the first theme update
    // because DWM applies it asynchronously. Apply it once, then
    // apply it again on the next scheduled frame so the title bar
    // always matches the app theme when the window opens or changes.
    let theme_changed = *last_theme != Some(active_theme);
    if theme_changed || *resend {
        ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(system_theme_for(
            active_theme,
        )));
        if theme_changed {
            *last_theme = Some(active_theme);
            *resend = true;
            ctx.request_repaint_after(Duration::from_millis(50));
        } else {
            *resend = false;
        }
    }
}

/// Action to take when the OS asks to close the main window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseAction {
    Quit,
    HideToTray,
    Minimize,
}

/// Decides whether a close request exits, hides to the system tray, or minimizes.
///
/// Minimizing when no tray host is available guarantees the window is never left
/// hidden and unreachable.
pub fn resolve_close_action(
    quitting: bool,
    keep_playing_in_background: bool,
    tray_available: bool,
) -> CloseAction {
    if quitting || !keep_playing_in_background {
        CloseAction::Quit
    } else if tray_available {
        CloseAction::HideToTray
    } else {
        CloseAction::Minimize
    }
}

pub struct StatisticalPlayerApp {
    settings: Settings,
    settings_open: bool,
    main_title_theme: Option<egui::Theme>,
    main_title_theme_resend: bool,
    settings_title_theme: Option<egui::Theme>,
    settings_title_theme_resend: bool,
    settings_dirty: bool,
    settings_save_deadline: Option<Instant>,
    player: PlayerHandle,
    snapshot: Arc<PlayerSnapshot>,
    control_bar: ControlBarState,
    coverflow: CoverflowState,
    debug_overlay: DebugOverlayState,
    frame_clock: FrameClock,
    ui_tracks: Vec<TrackItem>,
    is_loading: bool,
    display_core_queue: bool,
    queue_generation: u64,
    queue_table: QueueTableState,
    tabs: TabsState,
    folder_pick_rx: Option<Receiver<Option<PathBuf>>>,
    folder_pick_mode: Option<FolderPickMode>,
    loader_rx: Option<Receiver<LoaderEvent>>,
    loader_handle: Option<std::thread::JoinHandle<()>>,
    albums: Vec<AlbumRow>,
    is_scanning_library: bool,
    scan_progress: Option<ScanProgress>,
    scan_rx: Option<Receiver<LibraryScanEvent>>,
    scan_handle: Option<std::thread::JoinHandle<()>>,
    restore_rx: Option<Receiver<RestoredQueue>>,
    restore_handle: Option<std::thread::JoinHandle<()>>,
    pending_coverflow_album_id: Option<i64>,
    last_reported_coverflow_album_id: Option<i64>,
    window_visible: Arc<AtomicBool>,
    window_hidden: Arc<AtomicBool>,
    quitting: bool,
    tray: TrayHandle,
    /// macOS: a Dock click can bring the hidden window back. Always false elsewhere.
    dock_reopen: bool,
    #[cfg(target_os = "linux")]
    no_tray_notice_shown: bool,
}

impl StatisticalPlayerApp {
    pub fn new(cc: &eframe::CreationContext, mut settings: Settings, player: PlayerHandle) -> Self {
        // Normalize the configured frame-rate target once at startup.
        settings.target_fps = target_fps_choice(settings.target_fps);

        // Register custom fonts
        crate::ui::fonts::configure_fonts(&cc.egui_ctx);

        // Configure theme tokens and preference
        configure_theming(&cc.egui_ctx, settings.theme);

        let snapshot = player.snapshot();

        if let Some(session_path) = Session::default_path() {
            let _ = player.send(PlayerCommand::EnableSessionSaving(session_path));
        }

        let window_hidden = Arc::new(AtomicBool::new(false));
        let tray_ctx = cc.egui_ctx.clone();
        let tray_wake: Arc<dyn Fn(WakeReason) + Send + Sync> = Arc::new(move |reason| {
            match reason {
                WakeReason::Event => {}
                WakeReason::ShowWindow => {
                    tray_ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    tray_ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    tray_ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                WakeReason::Quit => {
                    tray_ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            tray_ctx.request_repaint();
        });
        #[cfg(target_os = "macos")]
        let dock_reopen = {
            let wake = Arc::clone(&tray_wake);
            let hidden = Arc::clone(&window_hidden);
            crate::platform::macos::install_dock_reopen(Box::new(move || {
                hidden.store(false, Ordering::Relaxed);
                wake(WakeReason::ShowWindow);
            }))
        };
        #[cfg(not(target_os = "macos"))]
        let dock_reopen = false;

        let tray = TrayHandle::new(
            player.command_sender(),
            Arc::clone(&window_hidden),
            tray_wake,
        );

        let mut app = Self {
            settings,
            settings_open: false,
            main_title_theme: None,
            main_title_theme_resend: false,
            settings_title_theme: None,
            settings_title_theme_resend: false,
            settings_dirty: false,
            settings_save_deadline: None,
            player,
            snapshot,
            control_bar: ControlBarState::default(),
            coverflow: CoverflowState::default(),
            debug_overlay: DebugOverlayState::default(),
            frame_clock: FrameClock::default(),
            ui_tracks: Vec::new(),
            is_loading: false,
            display_core_queue: false,
            queue_generation: 0,
            queue_table: QueueTableState::default(),
            tabs: TabsState::new(),
            folder_pick_rx: None,
            folder_pick_mode: None,
            loader_rx: None,
            loader_handle: None,
            albums: Vec::new(),
            is_scanning_library: false,
            scan_progress: None,
            scan_rx: None,
            scan_handle: None,
            restore_rx: None,
            restore_handle: None,
            pending_coverflow_album_id: None,
            last_reported_coverflow_album_id: None,
            window_visible: Arc::new(AtomicBool::new(true)),
            window_hidden,
            quitting: false,
            tray,
            dock_reopen,
            #[cfg(target_os = "linux")]
            no_tray_notice_shown: false,
        };

        app.start_library_scan(&cc.egui_ctx);
        app.start_session_restore(&cc.egui_ctx);

        app
    }

    fn mark_settings_dirty(&mut self) {
        self.settings_dirty = true;
        self.settings_save_deadline = Some(Instant::now() + SETTINGS_SAVE_DEBOUNCE);
    }

    fn flush_settings_if_due(&mut self, ctx: &egui::Context) {
        if !self.settings_dirty {
            return;
        }
        if let Some(deadline) = self.settings_save_deadline {
            let now = Instant::now();
            if now < deadline {
                ctx.request_repaint_after(deadline - now);
                return;
            }
        }
        if let Err(err) = self.settings.save() {
            tracing::warn!("Failed to save settings: {err}");
        }
        self.settings_dirty = false;
        self.settings_save_deadline = None;
    }

    fn show_settings_window(&mut self, ctx: &egui::Context, _tokens: ThemeTokens) {
        if !self.settings_open {
            self.settings_title_theme = None;
            self.settings_title_theme_resend = false;
            return;
        }
        ctx.show_viewport_immediate(
            egui::ViewportId::from_hash_of("settings"),
            settings_viewport_builder(),
            |ui, _class| {
                if ui.ctx().input(|i| i.viewport().close_requested()) {
                    self.settings_open = false;
                }
                // The settings window is fixed size. Windows can still maximize
                // or snap it through OS shortcuts, so undo that if it happens.
                let (fullscreen, maximized, inner_size) = ui.ctx().input(|i| {
                    let viewport = i.viewport();
                    (
                        viewport.fullscreen == Some(true),
                        viewport.maximized == Some(true),
                        viewport.inner_rect.map(|rect| rect.size()),
                    )
                });
                if fullscreen {
                    ui.ctx()
                        .send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                }
                if maximized {
                    ui.ctx()
                        .send_viewport_cmd(egui::ViewportCommand::Maximized(false));
                } else if let Some(size) = inner_size {
                    let fixed = egui::vec2(SETTINGS_WINDOW_SIZE[0], SETTINGS_WINDOW_SIZE[1]);
                    if (size.x - fixed.x).abs() > 1.0 || (size.y - fixed.y).abs() > 1.0 {
                        ui.ctx()
                            .send_viewport_cmd(egui::ViewportCommand::InnerSize(fixed));
                    }
                }
                let active_theme = ui.ctx().theme();
                sync_window_title_theme(
                    ui.ctx(),
                    active_theme,
                    &mut self.settings_title_theme,
                    &mut self.settings_title_theme_resend,
                );
                let tokens = ThemeTokens::for_theme(active_theme);
                egui::CentralPanel::default().show(ui, |ui| {
                    self.settings_window_contents(ui, tokens);
                });
            },
        );
    }

    fn settings_window_contents(&mut self, ui: &mut egui::Ui, tokens: ThemeTokens) {
        settings_section_title(ui, tokens, "library");
        if self.settings.library_roots.is_empty() {
            ui.label(
                RichText::new("no library folders added")
                    .size(12.0)
                    .color(tokens.secondary_text),
            );
        } else {
            let mut remove_root = None;
            let library_busy = self.is_scanning_library;
            egui::ScrollArea::vertical()
                .auto_shrink([false, true])
                .max_height(SETTINGS_FOLDER_LIST_MAX_HEIGHT)
                .show(ui, |ui| {
                    for (index, root) in self.settings.library_roots.iter().enumerate() {
                        let path = root.display().to_string();
                        let clicked = settings_row(ui, tokens, &path, |ui| {
                            ui.add_enabled(!library_busy, egui::Button::new("remove"))
                                .clicked()
                        });
                        if clicked {
                            remove_root = Some(index);
                        }
                    }
                });
            if let Some(index) = remove_root {
                self.settings.library_roots.remove(index);
                self.mark_settings_dirty();
                self.start_library_scan(ui.ctx());
            }
        }

        let library_busy = self.is_scanning_library;
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!library_busy, egui::Button::new("add folder"))
                .clicked()
            {
                self.start_folder_picker(FolderPickMode::AddLibraryRoot, ui.ctx());
            }
            if ui
                .add_enabled(!library_busy, egui::Button::new("rescan"))
                .clicked()
            {
                self.start_library_scan(ui.ctx());
            }
        });

        if self.is_scanning_library {
            let msg = match self.scan_progress {
                Some(p) if p.files_total > 0 => {
                    format!("scanning {}/{}...", p.files_scanned, p.files_total)
                }
                _ => "scanning library...".to_string(),
            };
            ui.label(RichText::new(msg).size(12.0).color(tokens.secondary_text));
        }

        ui.separator();
        settings_section_title(ui, tokens, "playback");

        let mut keep_playing = self.settings.keep_playing_in_background;
        if settings_row(ui, tokens, "keep playing in the background", |ui| {
            ui.scope(|ui| {
                // Ensure the checkbox box has a visible border when not hovered.
                ui.style_mut().visuals.widgets.inactive.bg_stroke =
                    egui::Stroke::new(1.0, tokens.border);
                ui.add(egui::Checkbox::without_text(&mut keep_playing))
                    .changed()
            })
            .inner
        }) {
            self.settings.keep_playing_in_background = keep_playing;
            self.mark_settings_dirty();
        }

        let mut follow = self.settings.follow_playing_track;
        if settings_row(ui, tokens, "follow playing track", |ui| {
            ui.scope(|ui| {
                // Ensure the checkbox box has a visible border when not hovered.
                ui.style_mut().visuals.widgets.inactive.bg_stroke =
                    egui::Stroke::new(1.0, tokens.border);
                ui.add(egui::Checkbox::without_text(&mut follow)).changed()
            })
            .inner
        }) {
            self.settings.follow_playing_track = follow;
            self.mark_settings_dirty();
        }

        let normalized_fps = target_fps_choice(self.settings.target_fps);
        if normalized_fps != self.settings.target_fps {
            self.settings.target_fps = normalized_fps;
            self.mark_settings_dirty();
        }
        let mut target_fps = self.settings.target_fps;
        settings_row(ui, tokens, "target fps", |ui| {
            egui::ComboBox::from_id_salt("settings_target_fps")
                .selected_text(format!("{target_fps} fps"))
                .show_ui(ui, |ui| {
                    for option in TARGET_FPS_OPTIONS {
                        ui.selectable_value(&mut target_fps, option, format!("{option} fps"));
                    }
                });
        });
        if target_fps != self.settings.target_fps {
            self.settings.target_fps = target_fps;
            self.mark_settings_dirty();
        }

        ui.separator();
        settings_section_title(ui, tokens, "appearance");

        let mut theme = self.settings.theme;
        settings_row(ui, tokens, "theme", |ui| {
            // Right-to-left layout, so add options in reverse to display
            // them as system, dark, light from left to right.
            for (value, label) in [
                (ThemeSetting::Light, "light"),
                (ThemeSetting::Dark, "dark"),
                (ThemeSetting::System, "system"),
            ] {
                if theme_option_button(ui, tokens, theme == value, label).clicked()
                    && theme != value
                {
                    theme = value;
                }
            }
        });
        if theme != self.settings.theme {
            self.settings.theme = theme;
            apply_theme_preference(ui.ctx(), theme);
            self.mark_settings_dirty();
        }
    }

    fn start_session_restore(&mut self, ctx: &egui::Context) {
        let (tx, rx) = unbounded();
        let ctx_clone = ctx.clone();

        self.restore_rx = Some(rx);
        self.restore_handle = std::thread::Builder::new()
            .name("session-restore".to_string())
            .spawn(move || {
                let session = Session::load();
                let start = std::time::Instant::now();
                let conn = if session.queue.is_empty() {
                    None
                } else {
                    open_default_db().ok()
                };
                let restored = restore_session_tracks(conn.as_ref(), &session);
                tracing::info!(
                    "Restored {} tracks ({} dropped) in {:?}",
                    restored.tracks.len(),
                    restored.dropped,
                    start.elapsed()
                );
                let _ = tx.send(restored);
                ctx_clone.request_repaint();
            })
            .ok();
    }

    fn apply_pending_coverflow_selection(&mut self) {
        let Some(target_album_id) = self.pending_coverflow_album_id else {
            return;
        };
        if let Some(idx) = self.albums.iter().position(|a| a.id == target_album_id) {
            self.coverflow.select_index_immediate(idx);
            self.pending_coverflow_album_id = None;
            self.last_reported_coverflow_album_id = Some(target_album_id);
        }
    }

    fn sync_ui_session(&mut self) {
        let coverflow_album_id = self
            .coverflow
            .selected_album_id(&self.albums)
            .or(self.pending_coverflow_album_id);
        if coverflow_album_id != self.last_reported_coverflow_album_id {
            self.last_reported_coverflow_album_id = coverflow_album_id;
            let _ = self.player.send(PlayerCommand::UpdateUiSession {
                coverflow_album_id,
                queue_scroll_offset: self.queue_table.scroll_offset(),
            });
        }
    }

    fn start_folder_picker(&mut self, mode: FolderPickMode, ctx: &egui::Context) {
        if self.folder_pick_rx.is_some() {
            return;
        }
        let (tx, rx) = unbounded();
        let ctx_clone = ctx.clone();
        std::thread::Builder::new()
            .name("folder-picker".to_string())
            .spawn(move || {
                let picked = rfd::FileDialog::new().pick_folder();
                let _ = tx.send(picked);
                ctx_clone.request_repaint();
            })
            .ok();
        self.folder_pick_rx = Some(rx);
        self.folder_pick_mode = Some(mode);
    }

    fn start_library_scan(&mut self, ctx: &egui::Context) {
        if self.is_scanning_library {
            return;
        }
        let roots = self.settings.library_roots.clone();
        let (tx, rx) = unbounded();
        let ctx_clone = ctx.clone();
        let visible = Arc::clone(&self.window_visible);

        let wake = move || {
            if visible.load(Ordering::Relaxed) {
                ctx_clone.request_repaint();
            }
        };

        self.is_scanning_library = true;
        self.scan_progress = None;
        self.scan_rx = Some(rx);

        let handle = std::thread::Builder::new()
            .name("library-sync".to_string())
            .spawn(move || {
                let mut conn = match open_default_db() {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = tx.send(LibraryScanEvent::Failed(e.to_string()));
                        wake();
                        return;
                    }
                };

                if let Ok(initial) = load_album_rows(&conn, AlbumOrder::Alphabetical) {
                    let _ = tx.send(LibraryScanEvent::InitialAlbums(initial));
                    wake();
                }

                let tx_prog = tx.clone();
                let wake_prog = wake.clone();
                if let Err(e) = sync_library(&mut conn, &roots, |p| {
                    let _ = tx_prog.send(LibraryScanEvent::Progress(p));
                    wake_prog();
                }) {
                    let _ = tx.send(LibraryScanEvent::Failed(e.to_string()));
                    wake();
                    return;
                }

                if let Some(cache_dir) = Settings::cache_dir() {
                    let missing_ids: Vec<i64> =
                        match conn.prepare("SELECT id FROM albums WHERE cover_key IS NULL") {
                            Ok(mut stmt) => stmt
                                .query_map([], |row| row.get(0))
                                .into_iter()
                                .flatten()
                                .filter_map(|r| r.ok())
                                .collect(),
                            Err(_) => Vec::new(),
                        };
                    if !missing_ids.is_empty() {
                        let _ = generate_album_thumbnails(&mut conn, &missing_ids, &cache_dir);
                    }
                }

                match load_album_rows(&conn, AlbumOrder::Alphabetical) {
                    Ok(albums) => {
                        let _ = tx.send(LibraryScanEvent::Done(albums));
                    }
                    Err(e) => {
                        let _ = tx.send(LibraryScanEvent::Failed(e.to_string()));
                    }
                }
                wake();
            })
            .ok();

        self.scan_handle = handle;
    }

    fn start_loading_folder(&mut self, folder: PathBuf, ctx: &egui::Context) {
        self.ui_tracks.clear();
        self.is_loading = true;
        self.display_core_queue = false;
        self.queue_generation += 1;

        let (raw_tx, raw_rx) = unbounded::<LoaderEvent>();
        let (ui_tx, ui_rx) = unbounded::<LoaderEvent>();
        let ctx_clone = ctx.clone();

        // Forwarder thread wakes egui only when loader events arrive, keeping loader.rs egui-free
        std::thread::Builder::new()
            .name("loader-ui-wake".to_string())
            .spawn(move || {
                while let Ok(ev) = raw_rx.recv() {
                    let is_done = matches!(ev, LoaderEvent::Done { .. });
                    if ui_tx.send(ev).is_err() {
                        break;
                    }
                    ctx_clone.request_repaint();
                    if is_done {
                        break;
                    }
                }
            })
            .ok();

        let handle = load_folder(folder, raw_tx);
        self.loader_rx = Some(ui_rx);
        self.loader_handle = Some(handle);
    }

    fn show_main_window(&mut self, ctx: &egui::Context) {
        self.window_hidden.store(false, Ordering::Relaxed);
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    fn hide_main_window(&mut self, ctx: &egui::Context) {
        self.window_hidden.store(true, Ordering::Relaxed);
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
    }

    fn request_quit(&mut self, ctx: &egui::Context) {
        self.quitting = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn handle_tray_and_close_events(&mut self, ctx: &egui::Context) {
        while let Some(event) = self.tray.try_recv_event() {
            match event {
                TrayEvent::ToggleWindow => {
                    if self.window_hidden.load(Ordering::Relaxed) {
                        self.show_main_window(ctx);
                    } else {
                        self.hide_main_window(ctx);
                    }
                }
                TrayEvent::Quit => {
                    self.request_quit(ctx);
                }
            }
        }

        // Ctrl+Q (Windows/Linux) or Cmd+Q (macOS) always performs a real quit.
        let quit_shortcut =
            ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Q));
        if quit_shortcut {
            self.request_quit(ctx);
        }

        // Cmd+W closes the window on macOS, the same as the red button.
        if cfg!(target_os = "macos")
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::W))
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        if ctx.input(|i| i.viewport().close_requested()) {
            match resolve_close_action(
                self.quitting,
                self.settings.keep_playing_in_background,
                self.tray.is_available() || self.dock_reopen,
            ) {
                CloseAction::Quit => {}
                CloseAction::HideToTray => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                    self.hide_main_window(ctx);
                }
                CloseAction::Minimize => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                    #[cfg(target_os = "linux")]
                    if !self.no_tray_notice_shown {
                        self.no_tray_notice_shown = true;
                        tracing::info!(
                            "No system tray host detected on Linux; minimized instead of hiding"
                        );
                    }
                }
            }
        }
    }

    fn sync_tray(&mut self) {
        let tooltip = format_tray_tooltip(self.snapshot.current_track());
        let is_playing = self.snapshot.state == crate::core::PlaybackState::Playing;
        let visible = !self.window_hidden.load(Ordering::Relaxed);
        self.tray.update(&tooltip, is_playing, visible);
    }

    fn poll_background_events(&mut self, ctx: &egui::Context) {
        // 1. Poll native folder picker result
        if let Some(ref rx) = self.folder_pick_rx
            && let Ok(picked_opt) = rx.try_recv()
        {
            self.folder_pick_rx = None;
            let mode = self.folder_pick_mode.take();
            if let Some(folder) = picked_opt {
                match mode {
                    Some(FolderPickMode::AddLibraryRoot) => {
                        if !self.settings.library_roots.contains(&folder) {
                            self.settings.library_roots.push(folder);
                            self.mark_settings_dirty();
                        }
                        self.start_library_scan(ctx);
                    }
                    Some(FolderPickMode::OpenFolder) | None => {
                        self.start_loading_folder(folder, ctx);
                    }
                }
            }
        }

        // 1b. Poll background library sync events
        let mut scan_finished = false;
        let mut albums_updated = false;
        if let Some(ref rx) = self.scan_rx {
            while let Ok(ev) = rx.try_recv() {
                match ev {
                    LibraryScanEvent::InitialAlbums(albums) => {
                        self.albums = albums;
                        albums_updated = true;
                    }
                    LibraryScanEvent::Progress(p) => {
                        self.scan_progress = Some(p);
                    }
                    LibraryScanEvent::Done(albums) => {
                        self.albums = albums;
                        albums_updated = true;
                        self.is_scanning_library = false;
                        self.scan_progress = None;
                        scan_finished = true;
                    }
                    LibraryScanEvent::Failed(err) => {
                        tracing::warn!("Library scan failed: {err}");
                        self.is_scanning_library = false;
                        self.scan_progress = None;
                        scan_finished = true;
                    }
                }
            }
        }
        if albums_updated {
            self.apply_pending_coverflow_selection();
        }
        if scan_finished {
            self.scan_rx = None;
            if let Some(h) = self.scan_handle.take() {
                let _ = h.join();
            }
        }

        // 2. Poll progressive folder loader batches
        let mut finished = false;
        if let Some(ref rx) = self.loader_rx {
            while let Ok(ev) = rx.try_recv() {
                match ev {
                    LoaderEvent::Batch(mut batch) => {
                        self.ui_tracks.append(&mut batch);
                    }
                    LoaderEvent::Done { tracks, .. } => {
                        self.ui_tracks = tracks;
                        self.is_loading = false;
                        finished = true;
                    }
                }
            }
        }
        if finished {
            self.loader_rx = None;
            if let Some(h) = self.loader_handle.take() {
                let _ = h.join();
            }
        }

        // 3. Poll background session restore result
        if let Some(ref rx) = self.restore_rx
            && let Ok(restored) = rx.try_recv()
        {
            self.restore_rx = None;
            if let Some(h) = self.restore_handle.take() {
                let _ = h.join();
            }
            if self.pending_coverflow_album_id.is_none() && restored.coverflow_album_id.is_some() {
                self.pending_coverflow_album_id = restored.coverflow_album_id;
                self.apply_pending_coverflow_selection();
            }
            // Do not overwrite a queue the user already started loading/playing.
            let user_has_queue = self.loader_rx.is_some()
                || !self.ui_tracks.is_empty()
                || self.display_core_queue
                || !self.snapshot.queue.is_empty();
            if !user_has_queue && !restored.tracks.is_empty() {
                if restored.queue_scroll_offset > 0.0 {
                    self.queue_table
                        .set_pending_scroll_offset(restored.queue_scroll_offset);
                }
                let _ = self.player.send(PlayerCommand::RestoreQueue {
                    queue: restored.tracks,
                    current_index: restored.current_index,
                });
                self.display_core_queue = true;
                self.queue_generation += 1;
            }
        }
    }
}

impl eframe::App for StatisticalPlayerApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let frame_started = Instant::now();
        let frame = self
            .frame_clock
            .begin(frame_started, self.settings.target_fps);
        let (is_minimized, is_maximized, is_fullscreen, inner_size) = ui.ctx().input(|i| {
            let viewport = i.viewport();
            (
                viewport.minimized.unwrap_or(false),
                viewport.maximized.unwrap_or(false),
                viewport.fullscreen.unwrap_or(false),
                viewport.inner_rect.map(|r| r.size()),
            )
        });
        let is_hidden = self.window_hidden.load(Ordering::Relaxed);
        let is_visible = !is_minimized && !is_hidden;
        self.window_visible.store(is_visible, Ordering::Relaxed);

        self.handle_tray_and_close_events(ui.ctx());

        if is_visible {
            let expanded = is_maximized || is_fullscreen;
            if self.settings.window_maximized != expanded {
                self.settings.window_maximized = expanded;
                self.mark_settings_dirty();
            }
            if !expanded
                && let Some(size) = inner_size
                && size.x >= 960.0
                && size.y >= 600.0
                && ((size.x - self.settings.window_width).abs() > 1.0
                    || (size.y - self.settings.window_height).abs() > 1.0)
            {
                self.settings.window_width = size.x;
                self.settings.window_height = size.y;
                self.mark_settings_dirty();
            }
        }

        // Poll loader/picker channels and read latest snapshot (no request_repaint here!)
        self.poll_background_events(ui.ctx());

        // Handle drag-and-drop files/folders
        let (dropped_files, is_hovering_files) = ui
            .ctx()
            .input(|i| (i.raw.dropped_files.clone(), !i.raw.hovered_files.is_empty()));
        if !dropped_files.is_empty() {
            for file in &dropped_files {
                let path = file.path();
                if path.is_dir() {
                    self.start_loading_folder(path.to_path_buf(), ui.ctx());
                    break;
                } else if path.is_file()
                    && is_supported_extension(path)
                    && let Some(parent) = path.parent()
                    && parent.is_dir()
                {
                    self.start_loading_folder(parent.to_path_buf(), ui.ctx());
                    break;
                }
            }
        }

        let latest = self.player.snapshot();
        if latest.version != self.snapshot.version {
            self.snapshot = latest;
        }
        self.sync_tray();

        let current_theme = ui.ctx().theme();
        sync_window_title_theme(
            ui.ctx(),
            current_theme,
            &mut self.main_title_theme,
            &mut self.main_title_theme_resend,
        );
        let tokens = ThemeTokens::for_theme(current_theme);
        let gutter = ThemeTokens::GUTTER as i8;
        let block_frame = |tokens: ThemeTokens| {
            egui::Frame::new()
                .fill(tokens.panel)
                .stroke(egui::Stroke::new(1.0, tokens.border))
                .corner_radius(egui::CornerRadius::same(ThemeTokens::OUTER_RADIUS))
                .inner_margin(egui::Margin::same(10))
        };

        // Top bar: App title, Open folder button, library status, and disabled search pill
        Panel::top("top_panel")
            .frame(
                egui::Frame::new()
                    .fill(tokens.window_background)
                    .inner_margin(egui::Margin::symmetric(gutter, 8)),
            )
            .show(ui, |ui| {
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new("statistical player")
                            .family(egui::FontFamily::Name(
                                crate::ui::fonts::GEIST_BOLD_FAMILY.into(),
                            ))
                            .size(22.0)
                            .color(tokens.primary_text),
                    );

                    ui.add_space(12.0);
                    if ui.button("open folder").clicked() {
                        self.start_folder_picker(FolderPickMode::OpenFolder, ui.ctx());
                    }

                    if self.is_scanning_library {
                        let msg = match self.scan_progress {
                            Some(p) if p.files_total > 0 => {
                                format!("scanning {}/{}...", p.files_scanned, p.files_total)
                            }
                            _ => "scanning library...".to_string(),
                        };
                        ui.label(RichText::new(msg).size(12.0).color(tokens.secondary_text));
                    } else if !self.albums.is_empty() {
                        ui.label(
                            RichText::new(format!("{} albums", self.albums.len()))
                                .size(12.0)
                                .color(tokens.secondary_text),
                        );
                    }

                    if self.is_loading {
                        ui.label(
                            RichText::new(format!("Loading {} tracks...", self.ui_tracks.len()))
                                .size(12.0)
                                .color(tokens.secondary_text),
                        );
                    }

                    ui.add_space(12.0);
                    egui::Frame::new()
                        .fill(tokens.panel)
                        .stroke(egui::Stroke::new(1.0, tokens.border))
                        .corner_radius(egui::CornerRadius::same(22))
                        .inner_margin(egui::Margin::symmetric(14, 6))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                ui.label(icons::icon_text(
                                    icons::MAGNIFYING_GLASS,
                                    14.0,
                                    tokens.quiet_text,
                                ));
                                ui.label(
                                    RichText::new("search nothing (WIP)")
                                        .family(egui::FontFamily::Name(
                                            crate::ui::fonts::GEIST_THIN_ITALIC_FAMILY.into(),
                                        ))
                                        .size(15.0)
                                        .color(tokens.quiet_text),
                                );
                            });
                        });
                });
            });

        // Bottom control bar + waveform seekbar (each is its own rounded block)
        Panel::bottom("bottom_bar")
            .min_size(156.0)
            .show_separator_line(false)
            .frame(
                egui::Frame::new()
                    .fill(tokens.window_background)
                    .inner_margin(egui::Margin {
                        left: gutter,
                        right: gutter,
                        top: 0,
                        bottom: gutter,
                    }),
            )
            .show(ui, |ui| {
                if show_control_bar(
                    ui,
                    &self.player,
                    &self.snapshot,
                    &mut self.control_bar,
                    frame,
                    tokens,
                ) {
                    self.settings_open = true;
                }
            });

        // Central content area: left column = queue, right column = coverflow (top) + reserved (bottom)
        CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(tokens.window_background)
                    .inner_margin(egui::Margin::same(gutter)),
            )
            .show(ui, |ui| {
                let total_rect = ui.available_rect_before_wrap();
                let total_size = total_rect.size();
                const MIN_LEFT_WIDTH: f32 = 320.0;
                const MIN_RIGHT_WIDTH: f32 = 360.0;
                let usable_w = (total_size.x - ThemeTokens::GUTTER).max(0.0);
                let max_left_w = (usable_w - MIN_RIGHT_WIDTH).max(MIN_LEFT_WIDTH);
                let mut left_w =
                    (usable_w * self.settings.queue_width_fraction).clamp(MIN_LEFT_WIDTH, max_left_w);

                // Draggable splitter in the gutter between the queue panel and the right column.
                let splitter_rect = egui::Rect::from_min_size(
                    egui::pos2(total_rect.left() + left_w, total_rect.top()),
                    egui::vec2(ThemeTokens::GUTTER, total_size.y),
                );
                let splitter_resp = ui.interact(
                    splitter_rect,
                    ui.scope_id().with("queue_right_splitter"),
                    egui::Sense::drag(),
                );
                if splitter_resp.hovered() || splitter_resp.dragged() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                    let grip_color = if splitter_resp.dragged() {
                        tokens.accent
                    } else {
                        tokens.border
                    };
                    let grip_x = splitter_rect.center().x;
                    ui.painter().line_segment(
                        [
                            egui::pos2(grip_x, splitter_rect.top() + 12.0),
                            egui::pos2(grip_x, splitter_rect.bottom() - 12.0),
                        ],
                        egui::Stroke::new(2.0, grip_color),
                    );
                }
                if splitter_resp.dragged() && usable_w > 0.0 {
                    left_w = (left_w + splitter_resp.drag_delta().x)
                        .clamp(MIN_LEFT_WIDTH, max_left_w);
                    self.settings.queue_width_fraction = left_w / usable_w;
                    self.mark_settings_dirty();
                }

                let right_w = (usable_w - left_w).max(0.0);
                let left_rect =
                    egui::Rect::from_min_size(total_rect.min, egui::vec2(left_w, total_size.y));
                let right_rect = egui::Rect::from_min_size(
                    egui::pos2(
                        total_rect.left() + left_w + ThemeTokens::GUTTER,
                        total_rect.top(),
                    ),
                    egui::vec2(right_w, total_size.y),
                );
                let base_clip_rect = ui.clip_rect();

                // Use fixed-size child columns and clip them. The queue table has its own
                // minimum column widths; without clipping it would widen the left column and
                // push the coverflow past the right edge of small windows.
                let mut left_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt("central_left_column")
                        .max_rect(left_rect)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                );
                left_ui.set_clip_rect(left_rect.intersect(base_clip_rect));

                // Left column: Queue block
                let tracks_to_show = if self.display_core_queue {
                    &self.snapshot.queue
                } else {
                    &self.ui_tracks
                };

                block_frame(tokens).show(&mut left_ui, |ui| {
                    ui.set_min_size(ui.available_size());
                    if tracks_to_show.is_empty() && !self.is_loading {
                        if self.albums.is_empty() {
                            ui.centered_and_justified(|ui| {
                                ui.label(
                                    RichText::new(
                                        "click \"open folder\" to load music, or add a library folder in settings.",
                                    )
                                    .size(14.0)
                                    .color(tokens.secondary_text),
                                );
                            });
                        }
                        return;
                    }

                    let playing_index = if self.display_core_queue {
                        self.snapshot.current_index
                    } else {
                        None
                    };

                    if let Some(clicked_row) = show_queue_table(
                        ui,
                        tracks_to_show,
                        playing_index,
                        self.queue_generation,
                        self.settings.follow_playing_track,
                        &mut self.queue_table,
                        tokens,
                    ) {
                        if !self.display_core_queue {
                            let _ = self
                                .player
                                .send(PlayerCommand::ReplaceQueue(self.ui_tracks.clone()));
                            if clicked_row != 0 {
                                let _ = self.player.send(PlayerCommand::PlayIndex(clicked_row));
                            }
                            self.display_core_queue = true;
                        } else {
                            let _ = self.player.send(PlayerCommand::PlayIndex(clicked_row));
                        }
                    }
                });

                // Right column: Coverflow (top, single rounded box) + reserved block (bottom)
                if right_w > 0.0 {
                    let mut right_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .id_salt("central_right_column")
                            .max_rect(right_rect)
                            .layout(egui::Layout::top_down(egui::Align::Min)),
                    );
                    right_ui.set_clip_rect(right_rect.intersect(base_clip_rect));
                    right_ui.spacing_mut().item_spacing.y = ThemeTokens::GUTTER;

                    if !self.albums.is_empty() {
                        if let Some(album_id) = show_coverflow(
                            &mut right_ui,
                            &self.albums,
                            &mut self.coverflow,
                            tokens,
                        ) && let Ok(conn) = open_default_db()
                            && let Ok(tracks) = load_album_tracks(&conn, album_id)
                            && !tracks.is_empty()
                        {
                            let _ = self.player.send(PlayerCommand::ReplaceQueue(tracks));
                            self.display_core_queue = true;
                            self.queue_generation += 1;
                        }
                        self.sync_ui_session();
                    }

                    // Bottom-right block: pill tab group and active tab content
                    let remaining_h = right_ui.available_height().max(0.0);
                    if remaining_h > 0.0 {
                        egui::Frame::new()
                            .fill(tokens.panel)
                            .stroke(egui::Stroke::new(1.0, tokens.border))
                            .corner_radius(egui::CornerRadius::same(ThemeTokens::OUTER_RADIUS))
                            .inner_margin(egui::Margin::same(6))
                            .show(&mut right_ui, |ui| {
                                ui.set_min_size(egui::vec2(
                                    ui.available_width(),
                                    (remaining_h - 14.0).max(0.0),
                                ));
                                show_tabs_block(ui, &self.snapshot, &mut self.tabs, tokens);
                            });
                    }
                }

                ui.advance_cursor_after_rect(total_rect);
            });

        if is_hovering_files {
            egui::Area::new(ui.scope_id().with("drag_drop_hint"))
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                .order(egui::Order::Foreground)
                .interactable(false)
                .show(ui.ctx(), |ui| {
                    egui::Frame::popup(ui.style())
                        .fill(tokens.raised)
                        .stroke(egui::Stroke::new(2.0, tokens.accent))
                        .inner_margin(egui::Margin::same(20))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new("Drop folder or audio file to open")
                                    .size(16.0)
                                    .strong()
                                    .color(tokens.primary_text),
                            );
                        });
                });
        }

        self.show_settings_window(ui.ctx(), tokens);

        self.debug_overlay
            .record_frame_time(frame_started.elapsed());
        self.debug_overlay
            .update_and_draw(ui, &self.player, &self.snapshot, tokens);
        self.flush_settings_if_due(ui.ctx());

        // Single visualization cadence: playback animations (VU, seekbar and
        // future visualizers) all run from this shared frame clock.
        let vu_active =
            !self.control_bar.vu_l.is_at_floor() || !self.control_bar.vu_r.is_at_floor();
        let is_playing = self.snapshot.state == crate::core::PlaybackState::Playing;
        let animations_active = is_visible && (is_playing || vu_active);
        self.frame_clock
            .schedule_next(ui.ctx(), frame_started, frame, animations_active);
    }

    fn on_exit(&mut self) {
        let coverflow_album_id = self
            .coverflow
            .selected_album_id(&self.albums)
            .or(self.pending_coverflow_album_id);
        let _ = self.player.send(PlayerCommand::UpdateUiSession {
            coverflow_album_id,
            queue_scroll_offset: self.queue_table.scroll_offset(),
        });
        let _ = self.settings.save();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_window_is_fixed_size_without_resize_or_maximize() {
        let builder = settings_viewport_builder();
        let size = Some(egui::vec2(SETTINGS_WINDOW_SIZE[0], SETTINGS_WINDOW_SIZE[1]));
        assert_eq!(builder.inner_size, size);
        assert_eq!(builder.min_inner_size, size);
        assert_eq!(builder.max_inner_size, size);
        assert_eq!(builder.resizable, Some(false));
        assert_eq!(builder.maximized, Some(false));
        assert_eq!(builder.fullscreen, Some(false));
        assert_eq!(builder.maximize_button, Some(false));
    }

    #[test]
    fn unselected_theme_button_has_a_visible_outline() {
        for tokens in [ThemeTokens::DARK, ThemeTokens::LIGHT] {
            let (fill, stroke) = theme_option_colors(tokens, false);
            assert_eq!(fill, tokens.panel);
            assert_eq!(stroke, tokens.border);
            assert_ne!(fill, stroke);
            let (selected_fill, selected_stroke) = theme_option_colors(tokens, true);
            assert_eq!(selected_fill, tokens.raised);
            assert_eq!(selected_stroke, tokens.accent);
            assert_ne!(selected_fill, fill);
        }
    }

    #[test]
    fn close_action_hides_minimizes_or_quits_safely() {
        assert_eq!(resolve_close_action(true, true, true), CloseAction::Quit);
        assert_eq!(resolve_close_action(true, false, false), CloseAction::Quit);
        assert_eq!(resolve_close_action(false, false, true), CloseAction::Quit);
        assert_eq!(
            resolve_close_action(false, true, true),
            CloseAction::HideToTray
        );
        // Without a tray host (Linux without watcher or macOS without Dock reopen), minimize.
        assert_eq!(
            resolve_close_action(false, true, false),
            CloseAction::Minimize
        );
    }
}
