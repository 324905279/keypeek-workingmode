use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use super::app_core::KeyPeekAppCore;
use crate::overlay_host::OverlayHost;
use crate::settings::SettingsStore;
use keypeek_protocol::connection_manager::{ConnectOutcome, ConnectionEvent};
use keypeek_protocol::{DiscoveredDevice, Keyboard, UiWake};
use web_time::Instant;

/// Background clear color for desktop: transparent overlay or dimmed backdrop.
pub fn clear_color(is_any_window_open: bool) -> egui::Rgba {
    if is_any_window_open {
        egui::Rgba::from_black_alpha(0.65)
    } else {
        egui::Rgba::TRANSPARENT
    }
}

/// Top-level coordinator for desktop execution: multi-windowing, system tray,
/// mouse passthrough, and native file dialogs.
pub struct DesktopOverlayApp {
    pub(super) settings_requested: Arc<AtomicBool>,
    pub(super) working_mode_toggle_requested: Arc<AtomicBool>,
    pub core: KeyPeekAppCore,
    pub(super) file_dialog: egui_file_dialog::FileDialog,
    pub(super) mouse_passthrough: Option<bool>,
    working_mode_enabled: bool,
    last_key_press_count: usize,
    last_working_keypress: Option<Instant>,
}

pub type DesktopApp = DesktopOverlayApp;
pub type OverlayApp = DesktopOverlayApp;

impl std::ops::Deref for DesktopOverlayApp {
    type Target = KeyPeekAppCore;

    fn deref(&self) -> &Self::Target {
        &self.core
    }
}

impl std::ops::DerefMut for DesktopOverlayApp {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.core
    }
}

impl DesktopOverlayApp {
    pub fn new(
        settings_requested: Arc<AtomicBool>,
        working_mode_toggle_requested: Arc<AtomicBool>,
        ui_wake: UiWake,
        settings_store: Arc<dyn SettingsStore>,
        available_devices: Vec<DiscoveredDevice>,
    ) -> Self {
        let core = KeyPeekAppCore::new(ui_wake, settings_store, available_devices, true);
        let working_mode_enabled = core.settings.active.working_mode;
        Self {
            settings_requested,
            working_mode_toggle_requested,
            core,
            file_dialog: egui_file_dialog::FileDialog::new(),
            mouse_passthrough: None,
            working_mode_enabled,
            last_key_press_count: 0,
            last_working_keypress: None,
        }
    }

    /// Background color before egui paints.
    pub fn clear_color(&self) -> egui::Rgba {
        clear_color(self.is_any_window_open())
    }

    /// Initiates connection for the currently selected device in connection_mgr.
    pub fn connect_from_ui(&mut self) {
        if self.core.connect_selected_device() == ConnectOutcome::RequiresLayoutFile {
            self.pick_layout_file();
        }
    }

    /// Disconnects the active keyboard connection, tears down protocol session,
    /// and closes the keymap editor.
    pub fn disconnect_from_ui(&mut self) {
        self.core.disconnect_from_ui();
    }

    pub(super) fn get_anchor_params(&self) -> (egui::Align2, egui::Vec2) {
        self.settings
            .active
            .position
            .anchor_and_offset(self.settings.active.margin as f32)
    }

    pub(super) fn overlay_visible(&self) -> bool {
        if self.settings.active.working_mode {
            self.is_any_window_open() || self.working_mode_opacity(Instant::now()) > 0.0
        } else {
            self.core.is_overlay_visible()
        }
    }

    fn sync_working_mode_state(&mut self) {
        let enabled = self.settings.active.working_mode;
        if enabled != self.working_mode_enabled {
            self.working_mode_enabled = enabled;
            self.last_working_keypress = None;
            if let Some(keyboard) = self.connection_mgr.connected_keyboard() {
                self.last_key_press_count = keyboard.key_press_count();
            }
        }
    }

    fn set_working_mode(&mut self, enabled: bool) {
        self.settings.active.working_mode = enabled;
        self.settings.draft.working_mode = enabled;
        self.sync_working_mode_state();
        self.persist_settings();
    }

    fn working_mode_opacity(&self, now: Instant) -> f32 {
        if !self.settings.active.working_mode {
            return 1.0;
        }
        if self.is_any_window_open() {
            return 1.0;
        }
        let Some(last_press) = self.last_working_keypress else {
            return 0.0;
        };
        working_mode_opacity_at(
            now.saturating_duration_since(last_press),
            self.settings.active.working_fade_delay_secs,
            self.settings.active.working_fade_duration_secs,
        )
    }

    fn schedule_working_mode_repaint(&self, ctx: &egui::Context) {
        if self.is_any_window_open() || !self.settings.active.working_mode {
            self.core.schedule_overlay_repaint(ctx);
            return;
        }
        let Some(last_press) = self.last_working_keypress else {
            return;
        };
        let now = Instant::now();
        let fade_start = last_press
            + std::time::Duration::from_secs(self.settings.active.working_fade_delay_secs as u64);
        if now < fade_start {
            ctx.request_repaint_after(fade_start - now);
            return;
        }
        let duration = self.settings.active.working_fade_duration_secs;
        let fade_end = fade_start + std::time::Duration::from_secs(duration as u64);
        if duration > 0 && now < fade_end {
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
        }
    }

    /// Opens the native file dialog to pick a layout file.
    pub(super) fn pick_layout_file(&mut self) {
        self.file_dialog.pick_file();
    }

    /// Sets OS mouse passthrough mode based on current window state.
    pub(super) fn sync_mouse_passthrough(&mut self, host: &mut dyn OverlayHost) {
        let mouse_passthrough = !self.is_any_window_open();
        if self.mouse_passthrough == Some(mouse_passthrough) {
            return;
        }

        host.set_passthrough(mouse_passthrough);
        self.mouse_passthrough = Some(mouse_passthrough);
    }

    /// Updates state, handles background tasks, and processes input before drawing.
    pub fn update(&mut self, ctx: &egui::Context, host: &mut dyn OverlayHost) {
        if self.settings_requested.swap(false, Ordering::Relaxed) {
            self.core.ui.settings_visible = true;
        }
        if self
            .working_mode_toggle_requested
            .swap(false, Ordering::Relaxed)
        {
            self.set_working_mode(!self.settings.active.working_mode);
        }
        self.sync_working_mode_state();

        if let Some(ConnectionEvent::RequiresLayoutFile(_)) = self.core.update_connection(ctx) {
            self.pick_layout_file();
        }
        if let Some(keyboard) = self.connection_mgr.connected_keyboard() {
            let key_press_count = keyboard.key_press_count();
            if key_press_count > self.last_key_press_count && self.settings.active.working_mode {
                self.last_working_keypress = Some(Instant::now());
            }
            self.last_key_press_count = key_press_count;
        } else {
            self.last_key_press_count = 0;
        }

        self.file_dialog.update(ctx);

        if let Some(path) = self.file_dialog.take_picked() {
            self.core
                .connection_mgr
                .set_layout_file_path(path.to_string_lossy().to_string());
            self.connect_from_ui();
        } else if self.file_dialog.state() == &egui_file_dialog::DialogState::Cancelled
            && self.core.connection_mgr.state().is_requires_layout_file()
        {
            self.core.connection_mgr.disconnect();
        }

        self.sync_mouse_passthrough(host);
    }

    /// Shows a modal dialog with `message` and an OK button that clears `slot`.
    fn message_window(ctx: &egui::Context, title: &str, slot: &mut Option<String>) {
        let Some(message) = slot.clone() else {
            return;
        };
        egui::Window::new(title)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(message);
                ui.add_space(10.0);
                if ui.button("OK").clicked() {
                    *slot = None;
                }
            });
    }

    /// Renders the overlay in an egui Window.
    pub fn draw_overlay_window(&mut self, ctx: &egui::Context, keyboard: &Keyboard, visible: bool) {
        let anchor_params = self.get_anchor_params();
        let mut window_open = visible;
        let hit_test_enabled = self.is_any_window_open();
        let size = self.core.settings.active.size as f32;
        let opacity = self.working_mode_opacity(Instant::now());
        let fade_out = !self.settings.active.working_mode;

        egui::Window::new("KeyPeek")
            .open(&mut window_open)
            .auto_sized()
            .interactable(hit_test_enabled)
            .anchor(anchor_params.0, anchor_params.1)
            .frame(egui::Frame::NONE.fill(egui::Color32::TRANSPARENT))
            .fade_out(fade_out)
            .title_bar(false)
            .show(ctx, |ui| {
                self.core
                    .overlay_view(keyboard, size, hit_test_enabled)
                    .with_opacity(opacity)
                    .show(ui);
            });
    }

    /// Renders desktop windows: overlay, key editor, settings, and notices.
    pub fn render(&mut self, ctx: &egui::Context, host: &mut dyn OverlayHost) {
        let connected = self.core.connection_mgr.connected_pair();
        if let Some((keyboard, profile)) = &connected {
            self.draw_overlay_window(ctx, keyboard, self.overlay_visible());
            self.core
                .draw_editor_window(ctx, keyboard, profile.as_ref());
        }

        if self.ui.settings_visible {
            self.draw_settings_window(ctx, host);
        }

        Self::message_window(ctx, "Error", &mut self.core.ui.settings_error);
        Self::message_window(ctx, "Notice", &mut self.core.ui.settings_warning);
    }

    /// Primary entry point called by the desktop platform runner.
    pub fn ui(&mut self, ctx: &egui::Context, host: &mut dyn OverlayHost) {
        self.update(ctx, host);
        self.render(ctx, host);
        self.schedule_working_mode_repaint(ctx);
    }
}

fn working_mode_opacity_at(
    elapsed: std::time::Duration,
    fade_delay_secs: u32,
    fade_secs: u32,
) -> f32 {
    let elapsed = elapsed.as_secs_f32();
    let fade_delay = fade_delay_secs as f32;
    if elapsed <= fade_delay {
        return 0.8;
    }
    let fade_duration = fade_secs as f32;
    if fade_duration == 0.0 {
        return 0.0;
    }
    (0.8 * (1.0 - (elapsed - fade_delay) / fade_duration)).clamp(0.0, 0.8)
}

#[cfg(test)]
mod tests {
    use super::working_mode_opacity_at;
    use std::time::Duration;

    #[test]
    fn opacity_stays_at_eighty_percent_then_fades_linearly() {
        assert_eq!(working_mode_opacity_at(Duration::ZERO, 10, 5), 0.8);
        assert_eq!(working_mode_opacity_at(Duration::from_secs(10), 10, 5), 0.8);
        assert!(
            (working_mode_opacity_at(Duration::from_millis(12_500), 10, 5) - 0.4).abs() < 0.001
        );
        assert_eq!(working_mode_opacity_at(Duration::from_secs(15), 10, 5), 0.0);
    }

    #[test]
    fn zero_fade_duration_hides_immediately_after_delay() {
        assert_eq!(working_mode_opacity_at(Duration::from_secs(3), 3, 0), 0.8);
        assert_eq!(
            working_mode_opacity_at(Duration::from_millis(3001), 3, 0),
            0.0
        );
    }
}
