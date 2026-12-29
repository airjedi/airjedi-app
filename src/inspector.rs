/// ECS Inspector pane rendered inside the dock.
///
/// This is a small, typed replacement for `bevy-inspector-egui`. It edits the
/// handful of resources the app actually needs to poke at during development
/// and shows high-level world counts. Keeping it in-tree removes the external
/// inspector dependency that previously pinned the workspace to an older egui.
///
/// For deeper inspection (arbitrary resources/components), use the Bevy Remote
/// Protocol already exposed by the `brp` feature.
use bevy::prelude::*;
use bevy_egui::egui;

use crate::debug_panel::DebugPanelState;
use crate::map::{MapState, ZoomState};
use crate::view3d::View3DState;

/// Resource controlling inspector visibility.
#[derive(Resource, Default)]
pub struct InspectorState {
    pub open: bool,
}

/// Render inspector content into a bare `egui::Ui`.
///
/// Intentionally typed rather than reflection-driven: the old generic inspector
/// pulled in `bevy-inspector-egui`, which lagged the egui releases this app
/// needs and blocked dependency upgrades.
pub fn render_inspector_pane_content(world: &mut World, ui: &mut egui::Ui) {
    ui.heading("Inspector");
    ui.separator();

    egui::CollapsingHeader::new("Map State")
        .default_open(true)
        .show(ui, |ui| {
            let mut map = world.resource_mut::<MapState>();
            ui.label("Latitude");
            ui.add(egui::DragValue::new(&mut map.latitude).speed(0.0001));
            ui.end_row();
            ui.label("Longitude");
            ui.add(egui::DragValue::new(&mut map.longitude).speed(0.0001));
            ui.end_row();
            ui.label(format!("Zoom level: {:?}", map.zoom_level));
        });

    ui.separator();

    egui::CollapsingHeader::new("Zoom State")
        .default_open(true)
        .show(ui, |ui| {
            let mut zoom = world.resource_mut::<ZoomState>();
            let (min_zoom, max_zoom) = (zoom.min_zoom, zoom.max_zoom);
            ui.label("Camera zoom");
            ui.add(
                egui::DragValue::new(&mut zoom.camera_zoom)
                    .speed(0.01)
                    .range(min_zoom..=max_zoom),
            );
            ui.end_row();
            ui.label("Min zoom");
            ui.add(egui::DragValue::new(&mut zoom.min_zoom).speed(0.01));
            ui.end_row();
            ui.label("Max zoom");
            ui.add(egui::DragValue::new(&mut zoom.max_zoom).speed(0.01));
        });

    ui.separator();

    egui::CollapsingHeader::new("3D View State")
        .default_open(false)
        .show(ui, |ui| {
            let mut view = world.resource_mut::<View3DState>();
            ui.label(format!("Mode: {:?}", view.mode));
            ui.label(format!("Transition: {:?}", view.transition));
            ui.end_row();
            ui.label("Camera pitch");
            ui.add(egui::DragValue::new(&mut view.camera_pitch).speed(0.1));
            ui.end_row();
            ui.label("Camera altitude");
            ui.add(egui::DragValue::new(&mut view.camera_altitude).speed(10.0));
            ui.end_row();
            ui.label("Camera yaw");
            ui.add(egui::DragValue::new(&mut view.camera_yaw).speed(0.1));
            ui.end_row();
            ui.label("Altitude scale");
            ui.add(egui::DragValue::new(&mut view.altitude_scale).speed(0.1));
            ui.end_row();
            ui.label("Visibility range");
            ui.add(egui::DragValue::new(&mut view.visibility_range).speed(10.0));
            ui.end_row();
            ui.label("Atmosphere enabled");
            ui.checkbox(&mut view.atmosphere_enabled, "");
        });

    ui.separator();

    egui::CollapsingHeader::new("Debug Metrics")
        .default_open(true)
        .show(ui, |ui| {
            let debug = world.resource::<DebugPanelState>();
            ui.label(format!("Aircraft: {}", debug.aircraft_count));
            ui.label(format!("Messages processed: {}", debug.messages_processed));
            ui.label(format!("Positions rejected: {}", debug.positions_rejected));
            ui.label(format!("Message rate: {:.2}/s", debug.message_rate));
            ui.label(format!("FPS: {:.1}", debug.fps));
        });

    ui.separator();

    let entity_count = world.entities().len();
    let resource_count = world.iter_resources().count();
    ui.label(format!("Entities: {entity_count}"));
    ui.label(format!("Resources: {resource_count}"));
    ui.label("Use BRP for deeper inspection (bevy_brp_mcp).");
}
