//! Secondary ("Companion") display support for projecting any AirJedi `DockPane`
//! fullscreen onto an auxiliary mini display (such as a Tobenone USB-C mini display
//! dock) while keeping the primary AirJedi window visible and interactive.
//!
//! Architecture:
//! - Discovers connected Bevy `Monitor` entities and (on macOS) enriches them with
//!   CoreGraphics EDID `vendor:product` IDs so displays that report generic names
//!   like `"Display"` (e.g. Tobenone `48f4:5211`) are matched reliably.
//! - Spawns a borderless fullscreen secondary `Window` + dedicated `Camera2d`
//!   bound to a custom `EguiMultipassSchedule` (`CompanionEguiPass`).
//! - Renders the projected `DockPane` via `dock::render_dock_pane`, sharing live
//!   ECS resources with zero IPC.

use bevy::{
    camera::{visibility::RenderLayers, RenderTarget},
    ecs::schedule::ScheduleLabel,
    prelude::*,
    window::{
        Monitor, PresentMode, PrimaryMonitor, WindowLevel, WindowMode, WindowPosition, WindowRef,
        WindowResolution,
    },
};
use bevy_egui::{egui, EguiContext, EguiMultipassSchedule};
use std::ops::DerefMut;

use crate::config::{self, AppConfig, CompanionDisplayConfig, CompanionProjectionMode};
use crate::dock::{self, CachedThemeColors, DockPane};
use crate::theme::{self, AppTheme};

// =============================================================================
// Schedule & Marker Components
// =============================================================================

/// Custom `bevy_egui` multipass schedule for the companion display window.
#[derive(ScheduleLabel, Clone, Debug, PartialEq, Eq, Hash)]
pub struct CompanionEguiPass;

/// Marker component for the spawned companion `Window` entity.
#[derive(Component)]
pub struct CompanionWindow;

/// Marker component for the companion window's dedicated UI `Camera2d` entity.
#[derive(Component)]
pub struct CompanionEguiCamera;

// =============================================================================
// Detected Monitor Info & Resource State
// =============================================================================

#[derive(Clone, Debug, PartialEq)]
pub struct DetectedMonitor {
    pub entity: Entity,
    pub display_name: String,
    pub physical_width: u32,
    pub physical_height: u32,
    pub physical_position: IVec2,
    pub scale_factor: f64,
    pub is_primary: bool,
    /// Lowercase `"vvvv:pppp"` EDID vendor:product identifier (macOS CoreGraphics).
    pub edid_key: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CompanionAction {
    Project(DockPane),
    Close,
}

/// Runtime state for the companion display subsystem.
#[derive(Resource, Default)]
pub struct CompanionDisplayState {
    pub available_monitors: Vec<DetectedMonitor>,
    pub matched_monitor: Option<DetectedMonitor>,
    pub window_entity: Option<Entity>,
    pub camera_entity: Option<Entity>,
    pub projected_pane: Option<DockPane>,
    pending_action: Option<CompanionAction>,
    /// Tracks whether we've already auto-connected (or been manually closed)
    /// during the current plug-in session, preventing unwanted auto-reopen.
    auto_connected_this_plug: bool,
    /// Entity of the companion camera whose egui fonts have been initialized.
    initialized_camera: Option<Entity>,
    /// Last applied theme name on the companion context.
    last_theme_name: String,
    /// Last monitor entity the companion window was spawned on.
    active_monitor_entity: Option<Entity>,
}

impl CompanionDisplayState {
    pub fn is_window_open(&self) -> bool {
        self.window_entity.is_some()
    }

    pub fn has_target_display(&self) -> bool {
        self.matched_monitor.is_some()
    }

    pub fn request_project(&mut self, pane: DockPane) {
        if pane.is_projectable() {
            self.pending_action = Some(CompanionAction::Project(pane));
        }
    }

    pub fn request_close(&mut self) {
        self.pending_action = Some(CompanionAction::Close);
    }
}

// =============================================================================
// macOS CoreGraphics EDID Lookup
// =============================================================================

#[cfg(target_os = "macos")]
mod macos_edid {
    type CGDirectDisplayID = u32;
    type CGError = i32;

    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    struct CGSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGGetOnlineDisplayList(
            max_displays: u32,
            online_displays: *mut CGDirectDisplayID,
            display_count: *mut u32,
        ) -> CGError;
        fn CGDisplayVendorNumber(display: CGDirectDisplayID) -> u32;
        fn CGDisplayModelNumber(display: CGDirectDisplayID) -> u32;
        fn CGDisplayBounds(display: CGDirectDisplayID) -> CGRect;
        fn CGDisplayIsMain(display: CGDirectDisplayID) -> bool;
    }

    #[derive(Clone, Debug)]
    pub struct MacDisplayInfo {
        pub edid_key: String,
        pub logical_origin: (f64, f64),
        pub logical_size: (f64, f64),
        pub is_main: bool,
    }

    pub fn query_online_displays() -> Vec<MacDisplayInfo> {
        let mut ids = [0u32; 16];
        let mut count: u32 = 0;
        let err = unsafe { CGGetOnlineDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
        if err != 0 {
            return Vec::new();
        }
        let n = (count as usize).min(ids.len());
        let mut out = Vec::with_capacity(n);
        for &id in &ids[..n] {
            let vendor = unsafe { CGDisplayVendorNumber(id) };
            let model = unsafe { CGDisplayModelNumber(id) };
            let bounds = unsafe { CGDisplayBounds(id) };
            let is_main = unsafe { CGDisplayIsMain(id) };
            out.push(MacDisplayInfo {
                edid_key: format!("{:04x}:{:04x}", vendor, model),
                logical_origin: (bounds.origin.x, bounds.origin.y),
                logical_size: (bounds.size.width, bounds.size.height),
                is_main,
            });
        }
        out
    }

    /// Match a Bevy `Monitor` to the best CoreGraphics display entry by primary flag,
    /// logical resolution, and position proximity.
    pub fn match_edid_for_monitor(
        displays: &[MacDisplayInfo],
        physical_width: u32,
        physical_height: u32,
        physical_position: bevy::math::IVec2,
        scale_factor: f64,
        is_primary: bool,
    ) -> Option<String> {
        let scale = if scale_factor > 0.0 { scale_factor } else { 1.0 };
        let log_w = physical_width as f64 / scale;
        let log_h = physical_height as f64 / scale;
        let log_x = physical_position.x as f64 / scale;
        let log_y = physical_position.y as f64 / scale;

        let mut best: Option<(f64, &MacDisplayInfo)> = None;
        for d in displays {
            if d.is_main != is_primary {
                continue;
            }
            let dw = (d.logical_size.0 - log_w).abs();
            let dh = (d.logical_size.1 - log_h).abs();
            // Allow small rounding tolerance; also check physical size directly
            // in case winit reported physical pixels on a 1x display.
            let size_ok = (dw <= 4.0 && dh <= 4.0)
                || ((d.logical_size.0 - physical_width as f64).abs() <= 4.0
                    && (d.logical_size.1 - physical_height as f64).abs() <= 4.0);
            if !size_ok {
                continue;
            }
            let dist = (d.logical_origin.0 - log_x).hypot(d.logical_origin.1 - log_y);
            if best.is_none_or(|(best_dist, _)| dist < best_dist) {
                best = Some((dist, d));
            }
        }
        best.map(|(_, d)| d.edid_key.clone())
    }
}

// =============================================================================
// Monitor Selection Logic
// =============================================================================

/// Pick the best non-primary target monitor matching `config`.
pub fn select_target_monitor(
    monitors: &[DetectedMonitor],
    config: &CompanionDisplayConfig,
) -> Option<DetectedMonitor> {
    let secondaries: Vec<&DetectedMonitor> = monitors.iter().filter(|m| !m.is_primary).collect();
    if secondaries.is_empty() {
        return None;
    }

    // 1. Exact EDID match (case-insensitive)
    if let Some(ref wanted_edid) = config.target_edid {
        let wanted = wanted_edid.trim().to_ascii_lowercase();
        if !wanted.is_empty() {
            if let Some(found) = secondaries.iter().find(|m| {
                m.edid_key
                    .as_deref()
                    .is_some_and(|e| e.eq_ignore_ascii_case(&wanted))
            }) {
                return Some((*found).clone());
            }
        }
    }

    // 2. Substring match on display name (case-insensitive)
    if let Some(ref wanted_name) = config.target_name {
        let wanted = wanted_name.trim().to_ascii_lowercase();
        if !wanted.is_empty() {
            if let Some(found) = secondaries
                .iter()
                .find(|m| m.display_name.to_ascii_lowercase().contains(&wanted))
            {
                return Some((*found).clone());
            }
        }
    }

    // 3. Auto fallback when neither EDID nor name filter is set
    if config.target_edid.is_none() && config.target_name.is_none() {
        return secondaries.first().map(|m| (*m).clone());
    }

    None
}

// =============================================================================
// Bevy Plugin & Systems
// =============================================================================

pub struct CompanionDisplayPlugin;

impl Plugin for CompanionDisplayPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<CompanionDisplayState>()
            .add_systems(Update, (poll_monitors, sync_companion_window).chain())
            .add_systems(CompanionEguiPass, render_companion_ui);
    }
}

/// Refresh the list of connected Bevy `Monitor` entities and match the configured
/// companion display. Runs periodically (~2 Hz) and whenever monitors change.
fn poll_monitors(
    monitors: Query<(Entity, &Monitor, Option<&PrimaryMonitor>)>,
    changed_monitors: Query<(), Or<(Added<Monitor>, Changed<Monitor>)>>,
    mut removed_monitors: RemovedComponents<Monitor>,
    app_config: Res<AppConfig>,
    mut state: ResMut<CompanionDisplayState>,
    time: Res<Time>,
    mut timer: Local<f32>,
) {
    *timer += time.delta_secs();
    let monitors_changed = !changed_monitors.is_empty() || removed_monitors.read().next().is_some();
    let config_changed = app_config.is_changed();
    if !monitors_changed && !config_changed && *timer < 0.5 && !state.available_monitors.is_empty() {
        return;
    }
    *timer = 0.0;

    #[cfg(target_os = "macos")]
    let mac_displays = macos_edid::query_online_displays();

    let mut detected = Vec::new();
    for (entity, mon, primary) in monitors.iter() {
        let is_primary = primary.is_some();
        #[cfg(target_os = "macos")]
        let edid_key = macos_edid::match_edid_for_monitor(
            &mac_displays,
            mon.physical_width,
            mon.physical_height,
            mon.physical_position,
            mon.scale_factor,
            is_primary,
        );
        #[cfg(not(target_os = "macos"))]
        let edid_key: Option<String> = None;

        detected.push(DetectedMonitor {
            entity,
            display_name: mon
                .name
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "Display".to_string()),
            physical_width: mon.physical_width,
            physical_height: mon.physical_height,
            physical_position: mon.physical_position,
            scale_factor: mon.scale_factor,
            is_primary,
            edid_key,
        });
    }

    let matched = select_target_monitor(&detected, &app_config.companion_display);

    if matched.as_ref().map(|m| m.entity) != state.matched_monitor.as_ref().map(|m| m.entity) {
        if let Some(ref m) = matched {
            info!(
                "Companion display detected: {} ({}x{}, EDID {:?})",
                m.display_name, m.physical_width, m.physical_height, m.edid_key
            );
        } else if state.matched_monitor.is_some() {
            info!("Companion display disconnected");
        }
    }

    state.available_monitors = detected;
    state.matched_monitor = matched;
}

/// Spawn, switch, or despawn the companion window in response to user actions
/// and display hot-plug events.
fn sync_companion_window(
    mut commands: Commands,
    mut state: ResMut<CompanionDisplayState>,
    app_config: Res<AppConfig>,
    theme: Res<AppTheme>,
    companion_windows: Query<(), With<CompanionWindow>>,
    mut startup_frames: Local<u32>,
) {
    // Wait until the primary window has completed its initial reveal (frame 3)
    if *startup_frames < 6 {
        *startup_frames += 1;
        return;
    }

    // Reconcile if the companion window was closed externally by the OS
    if let Some(win_entity) = state.window_entity {
        if companion_windows.get(win_entity).is_err() {
            if let Some(cam) = state.camera_entity.take() {
                commands.entity(cam).despawn();
            }
            state.window_entity = None;
            state.active_monitor_entity = None;
            state.initialized_camera = None;
            state.auto_connected_this_plug = true;
            info!("Companion window closed externally");
        }
    }

    let Some(target_monitor) = state.matched_monitor.clone() else {
        // Target display is unplugged: despawn companion window cleanly and
        // allow auto-connect again on the next plug-in.
        if let Some(cam) = state.camera_entity.take() {
            commands.entity(cam).despawn();
        }
        if let Some(win) = state.window_entity.take() {
            commands.entity(win).despawn();
        }
        state.active_monitor_entity = None;
        state.initialized_camera = None;
        state.auto_connected_this_plug = false;
        state.pending_action = None;
        return;
    };

    // Process explicit user action (Project or Close)
    if let Some(action) = state.pending_action.take() {
        match action {
            CompanionAction::Close => {
                if let Some(cam) = state.camera_entity.take() {
                    commands.entity(cam).despawn();
                }
                if let Some(win) = state.window_entity.take() {
                    commands.entity(win).despawn();
                }
                state.projected_pane = None;
                state.active_monitor_entity = None;
                state.initialized_camera = None;
                state.auto_connected_this_plug = true;
                info!("Companion display projection closed");
                return;
            }
            CompanionAction::Project(pane) => {
                state.projected_pane = Some(pane);
                state.auto_connected_this_plug = true;
                if state.window_entity.is_none()
                    || state.active_monitor_entity != Some(target_monitor.entity)
                {
                    spawn_companion_window(&mut commands, &mut state, &target_monitor, &theme);
                }
                return;
            }
        }
    }

    // If the target monitor changed while open (e.g. user picked a different monitor in Settings)
    if state.window_entity.is_some()
        && state.active_monitor_entity != Some(target_monitor.entity)
    {
        spawn_companion_window(&mut commands, &mut state, &target_monitor, &theme);
        return;
    }

    // Auto-connect on plug-in if configured and a last projected pane exists
    if !state.is_window_open()
        && !state.auto_connected_this_plug
        && app_config.companion_display.auto_connect
    {
        if let Some(pane) = app_config
            .companion_display
            .projected_pane
            .filter(|p| p.is_projectable())
        {
            state.projected_pane = Some(pane);
            state.auto_connected_this_plug = true;
            spawn_companion_window(&mut commands, &mut state, &target_monitor, &theme);
        }
    }
}

fn spawn_companion_window(
    commands: &mut Commands,
    state: &mut CompanionDisplayState,
    monitor: &DetectedMonitor,
    theme: &AppTheme,
) {
    // Despawn any previous companion window/camera first
    if let Some(cam) = state.camera_entity.take() {
        commands.entity(cam).despawn();
    }
    if let Some(win) = state.window_entity.take() {
        commands.entity(win).despawn();
    }

    // Use a borderless, undecorated windowed surface sized and positioned directly
    // to the target monitor's bounds instead of `WindowMode::BorderlessFullscreen`.
    // On macOS, winit's `BorderlessFullscreen` calls `NSWindow::toggleFullScreen`,
    // which creates a macOS Space on the active/main display and interferes with
    // the primary AirJedi window.
    let scale = if monitor.scale_factor > 0.0 {
        monitor.scale_factor
    } else {
        1.0
    };
    let logical_w = ((monitor.physical_width as f64) / scale).round().max(1.0) as u32;
    let logical_h = ((monitor.physical_height as f64) / scale).round().max(1.0) as u32;

    let win_entity = commands
        .spawn((
            Name::new("Companion Display Window"),
            CompanionWindow,
            Window {
                title: "AirJedi Companion".to_string(),
                mode: WindowMode::Windowed,
                position: WindowPosition::At(monitor.physical_position),
                resolution: WindowResolution::new(logical_w, logical_h),
                decorations: false,
                resizable: false,
                has_shadow: false,
                titlebar_shown: false,
                titlebar_transparent: true,
                titlebar_show_title: false,
                titlebar_show_buttons: false,
                window_level: WindowLevel::AlwaysOnTop,
                present_mode: PresentMode::AutoVsync,
                focused: false,
                ..default()
            },
        ))
        .id();

    let cam_entity = commands
        .spawn((
            Name::new("Companion UI Camera"),
            CompanionEguiCamera,
            Camera2d,
            Camera {
                order: 0,
                clear_color: ClearColorConfig::Custom(theme.bg_primary()),
                ..default()
            },
            RenderTarget::Window(WindowRef::Entity(win_entity)),
            EguiMultipassSchedule::new(CompanionEguiPass),
            // Empty render layer so map/3D world entities never render here
            RenderLayers::layer(12),
        ))
        .id();

    state.window_entity = Some(win_entity);
    state.camera_entity = Some(cam_entity);
    state.active_monitor_entity = Some(monitor.entity);
    state.initialized_camera = None;

    info!(
        "Spawned companion window on {} ({}x{}, pos {:?}, scale {:.2}) showing {:?}",
        monitor.display_name,
        monitor.physical_width,
        monitor.physical_height,
        monitor.physical_position,
        scale,
        state.projected_pane
    );
}

// =============================================================================
// Companion Window egui Render System (Exclusive World Access)
// =============================================================================

/// Renders the projected `DockPane` fullscreen inside the companion display window.
pub fn render_companion_ui(world: &mut World) {
    // 1. Locate the companion camera's EguiContext
    let (cam_entity, mut egui_context) = {
        let mut q = world.query_filtered::<(Entity, &mut EguiContext), With<CompanionEguiCamera>>();
        let Ok((entity, mut ctx)) = q.single_mut(world) else {
            return;
        };
        (entity, ctx.deref_mut().clone())
    };

    // 2. Read theme, scale, header preference, and projected pane
    let (colors, theme_name, needs_fonts, needs_theme) = {
        let theme = world.resource::<AppTheme>();
        let state = world.resource::<CompanionDisplayState>();
        let needs_fonts = state.initialized_camera != Some(cam_entity);
        let needs_theme = needs_fonts || state.last_theme_name != theme.name();
        (
            CachedThemeColors::from_theme(theme),
            theme.name().to_string(),
            needs_fonts,
            needs_theme,
        )
    };

    if needs_fonts {
        theme::install_fonts(egui_context.get_mut());
    }
    if needs_theme {
        let theme = world.resource::<AppTheme>();
        theme::apply_theme_to_ctx(theme, egui_context.get_mut());
    }
    if needs_fonts || needs_theme {
        let mut state = world.resource_mut::<CompanionDisplayState>();
        state.initialized_camera = Some(cam_entity);
        state.last_theme_name = theme_name;
    }

    let (ui_scale, show_header, mode) = {
        let cfg = &world.resource::<AppConfig>().companion_display;
        (cfg.ui_scale.clamp(1.0, 3.0), cfg.show_header, cfg.mode)
    };
    egui_context.get_mut().set_zoom_factor(ui_scale);

    let projected_pane = world
        .resource::<CompanionDisplayState>()
        .projected_pane
        .unwrap_or(DockPane::Stats);

    // 3. Root viewport UI for egui 0.36 panel layout
    let ctx_clone = egui_context.get_mut().clone();
    let viewport_rect = ctx_clone.viewport_rect();
    let mut root_ui = egui::Ui::new(
        ctx_clone,
        egui::Id::new("companion_viewport"),
        egui::UiBuilder::new()
            .layer_id(egui::LayerId::background())
            .max_rect(viewport_rect),
    );

    // 4. Optional slim header bar on the companion display for quick switching & scaling
    let mut new_pane: Option<DockPane> = None;
    let mut new_scale: Option<f32> = None;
    let mut toggle_mode = false;
    let mut close_requested = false;

    if show_header {
        let header_frame = egui::Frame::NONE
            .fill(colors.bg_secondary)
            .inner_margin(egui::Margin::symmetric(8, 4));
        egui::Panel::top("companion_header")
            .frame(header_frame)
            .show_separator_line(false)
            .show(&mut root_ui, |ui| {
                ui.horizontal(|ui| {
                    // Quick pane switcher
                    egui::ComboBox::from_id_salt("companion_header_pane_picker")
                        .selected_text(projected_pane.display_name())
                        .show_ui(ui, |ui| {
                            for &pane in DockPane::PROJECTABLE {
                                if ui
                                    .selectable_label(pane == projected_pane, pane.display_name())
                                    .clicked()
                                {
                                    new_pane = Some(pane);
                                }
                            }
                        });

                    ui.separator();

                    // Move / Mirror toggle button
                    let mode_label = match mode {
                        CompanionProjectionMode::Move => "Move",
                        CompanionProjectionMode::Mirror => "Mirror",
                    };
                    if ui
                        .small_button(mode_label)
                        .on_hover_text("Toggle Move (pop-out) vs Mirror mode")
                        .clicked()
                    {
                        toggle_mode = true;
                    }

                    // Right-aligned scale & return controls
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .small_button("Return \u{00d7}")
                            .on_hover_text("Close companion display and return pane to main window")
                            .clicked()
                        {
                            close_requested = true;
                        }

                        if ui.small_button("+").on_hover_text("Increase scale").clicked() {
                            new_scale = Some((ui_scale + 0.15).clamp(1.0, 3.0));
                        }
                        ui.label(
                            egui::RichText::new(format!("{:.2}x", ui_scale))
                                .size(11.0)
                                .color(colors.text_dim),
                        );
                        if ui.small_button("\u{2212}").on_hover_text("Decrease scale").clicked() {
                            new_scale = Some((ui_scale - 0.15).clamp(1.0, 3.0));
                        }
                    });
                });
            });
    }

    // 5. Full-bleed projected pane content
    egui::CentralPanel::default()
        .frame(egui::Frame::NONE.fill(colors.bg_primary))
        .show(&mut root_ui, |ui| {
            dock::render_dock_pane(world, colors.bg_primary, projected_pane, ui);
        });

    // 5. Apply any header actions
    let mut config_dirty = false;
    if close_requested {
        world.resource_mut::<CompanionDisplayState>().request_close();
        world
            .resource_mut::<AppConfig>()
            .companion_display
            .projected_pane = None;
        config_dirty = true;
    } else if let Some(pane) = new_pane {
        world
            .resource_mut::<CompanionDisplayState>()
            .request_project(pane);
        world
            .resource_mut::<AppConfig>()
            .companion_display
            .projected_pane = Some(pane);
        config_dirty = true;
    }
    if let Some(scale) = new_scale {
        world.resource_mut::<AppConfig>().companion_display.ui_scale = scale;
        config_dirty = true;
    }
    if toggle_mode {
        let cd = &mut world.resource_mut::<AppConfig>().companion_display;
        cd.mode = match cd.mode {
            CompanionProjectionMode::Move => CompanionProjectionMode::Mirror,
            CompanionProjectionMode::Mirror => CompanionProjectionMode::Move,
        };
        config_dirty = true;
    }
    if config_dirty {
        let cfg = world.resource::<AppConfig>().clone();
        config::save_config(&cfg);
    }
}

// =============================================================================
// Unit Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_monitor(
        id: u32,
        name: &str,
        w: u32,
        h: u32,
        is_primary: bool,
        edid: Option<&str>,
    ) -> DetectedMonitor {
        DetectedMonitor {
            entity: Entity::from_bits(id as u64 + 1),
            display_name: name.to_string(),
            physical_width: w,
            physical_height: h,
            physical_position: IVec2::ZERO,
            scale_factor: 1.0,
            is_primary,
            edid_key: edid.map(|s| s.to_string()),
        }
    }

    #[test]
    fn matches_tobenone_by_edid_even_with_generic_name() {
        let monitors = vec![
            fake_monitor(1, "C49RG9x", 5120, 1440, true, Some("4c2d:0f9c")),
            fake_monitor(2, "Display", 1920, 1080, false, Some("48f4:5211")),
        ];
        let cfg = CompanionDisplayConfig::default();
        let matched = select_target_monitor(&monitors, &cfg).expect("should match Tobenone EDID");
        assert_eq!(matched.edid_key.as_deref(), Some("48f4:5211"));
        assert!(!matched.is_primary);
    }

    #[test]
    fn never_selects_primary_monitor() {
        let monitors = vec![fake_monitor(
            1,
            "Display",
            1920,
            1080,
            true,
            Some("48f4:5211"),
        )];
        let cfg = CompanionDisplayConfig::default();
        assert!(select_target_monitor(&monitors, &cfg).is_none());
    }

    #[test]
    fn auto_mode_picks_first_secondary_when_no_filters() {
        let monitors = vec![
            fake_monitor(1, "Built-in", 3456, 2234, true, Some("0610:a040")),
            fake_monitor(2, "External", 1920, 1080, false, Some("1234:5678")),
        ];
        let cfg = CompanionDisplayConfig {
            target_edid: None,
            target_name: None,
            ..Default::default()
        };
        let matched = select_target_monitor(&monitors, &cfg).expect("should match first secondary");
        assert_eq!(matched.display_name, "External");
    }

    #[test]
    fn name_substring_fallback_works_case_insensitively() {
        let monitors = vec![
            fake_monitor(1, "Main", 5120, 1440, true, None),
            fake_monitor(2, "Tobenone Mini", 1920, 1080, false, None),
        ];
        let cfg = CompanionDisplayConfig {
            target_edid: None,
            target_name: Some("tobenone".to_string()),
            ..Default::default()
        };
        let matched = select_target_monitor(&monitors, &cfg).expect("should match by name");
        assert_eq!(matched.display_name, "Tobenone Mini");
    }
}
