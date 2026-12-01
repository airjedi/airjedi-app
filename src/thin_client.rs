//! Thin-client mode (design-b Phase 4): render a headless fusion agent's output.
//!
//! Instead of running fusion in-process (fat mode, [`crate::fusion_integration`]),
//! the app connects to an agent over `bevy_replicon` + renet and receives the
//! serializable [`DisplayTrack`] components the agent projects. This module
//! *hydrates* each replicated `DisplayTrack` into the app's existing aircraft
//! visual (adds `Aircraft` + `Transform` + model + `InterpolationState` + trails
//! + picking), so every always-on renderer (camera, view3d, trails, labels,
//! list panel, picking) drives it exactly as in fat mode. The UI cannot tell
//! which mode it is in - that is the whole point of the display boundary.
//!
//! Visuals are attached to the replicated entity itself, so when the agent drops
//! a track and replicon despawns the entity, the visual goes with it - no
//! separate cleanup. Positioning is handled by `AircraftPlugin`'s
//! `interpolate_aircraft_positions` + the camera/view3d transform writers (all
//! always on); we only keep `InterpolationState` fed, since the fat-mode
//! `predicting` sync does not run here.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use bevy::prelude::*;
use bevy_replicon::prelude::{ClientState, RepliconChannels, RepliconPlugins};
use bevy_replicon_renet::{netcode::NetcodeClientTransport, RenetClient, RepliconRenetPlugins};

use airjedi_core::{
    DisplayEstimate, DisplayTrack, DisplayTrail, SensorContributions, TrackId, TrackStatus,
};
use airjedi_net::{
    create_client, register_replicated, ClientHistoryStore, HistoryClientMessage,
    HistoryLoadingState, HistoryRequestPriority, DEFAULT_PORT,
};

use crate::adsb::sync::AircraftModelRegistry;
use crate::aircraft::components::{AuthoritativeHistory, HistoryMaterialized};
use crate::aircraft::history_chart::{
    ChartTransferProgress, HistoryChartActions, HistoryChartLoading, HistoryChartState,
};
use crate::aircraft::interpolation::update_interpolation_on_adsb;
use crate::aircraft::picking::{on_aircraft_click, on_aircraft_hover, on_aircraft_out};
use crate::aircraft::{
    AircraftListState, AircraftTypeDatabase, CameraFollowState, InterpolationState, SessionClock,
    TrailConfig, TrailHistory, TrailRenderer,
};
use crate::config::AppConfig;
use crate::fusion_integration::estimated_track::EstimatedTrackConfig;
use crate::fusion_integration::multi_sensor_debug::{sensor_color, MultiSensorDebugConfig};
use crate::geo::CoordinateConverter;
use crate::statusbar::ThinClientStatus;
use crate::tiles::LocalOrigin;
use crate::Aircraft;

/// The resolved agent address the client connects to.
#[derive(Resource, Clone, Copy)]
struct ThinAgentAddr(SocketAddr);

/// Throttles reconnect attempts while the client is disconnected.
#[derive(Resource)]
struct ReconnectBackoff(Timer);

#[derive(Resource, Default)]
struct SelectedHistoryTrack(Option<TrackId>);

fn agent_mode_enabled(app_config: Option<Res<AppConfig>>) -> bool {
    app_config.is_some_and(|c| c.agent.enabled)
}

/// Registers the replication client and the `DisplayTrack` -> visual hydrator.
pub struct ThinClientPlugin {
    agent_addr: String,
}

impl ThinClientPlugin {
    #[must_use]
    pub fn new(agent_addr: String) -> Self {
        Self { agent_addr }
    }
}

impl Plugin for ThinClientPlugin {
    fn build(&self, app: &mut App) {
        let addr = parse_agent_addr(&self.agent_addr);

        app.add_plugins((RepliconPlugins, RepliconRenetPlugins));
        register_replicated(app);

        // Ensure overlay configs exist even if FusionIntegrationPlugin isn't added.
        if !app.world().contains_resource::<EstimatedTrackConfig>() {
            app.insert_resource(EstimatedTrackConfig::default())
                .register_type::<EstimatedTrackConfig>();
        }
        if !app.world().contains_resource::<MultiSensorDebugConfig>() {
            app.insert_resource(MultiSensorDebugConfig::default())
                .register_type::<MultiSensorDebugConfig>();
        }

        app.insert_resource(ThinAgentAddr(addr))
            .insert_resource(ThinClientStatus::default())
            .init_resource::<ClientHistoryStore>()
            .init_resource::<SelectedHistoryTrack>()
            .insert_resource(ReconnectBackoff(Timer::from_seconds(
                2.0,
                TimerMode::Repeating,
            )))
            .add_systems(Startup, connect_to_agent)
            .add_systems(
                Update,
                enforce_safe_trail_renderers
                    .after(crate::config::sync_config_to_render_states)
                    .run_if(agent_mode_enabled),
            )
            .add_systems(
                Update,
                (
                    manage_connection,
                    update_thin_status,
                    ingest_history_previews.run_if(agent_mode_enabled),
                    receive_history_messages.run_if(agent_mode_enabled),
                    request_history_transfers.run_if(agent_mode_enabled),
                    hydrate_new_tracks.run_if(agent_mode_enabled),
                    update_hydrated_tracks.run_if(agent_mode_enabled),
                    materialize_client_history.run_if(agent_mode_enabled),
                    sync_thin_history_chart.run_if(agent_mode_enabled),
                )
                    .chain(),
            )
            .add_systems(
                Update,
                (draw_estimated_cones, draw_sensor_contributions)
                    .after(crate::aircraft::interpolation::interpolate_aircraft_positions)
                    .run_if(agent_mode_enabled),
            );
    }
}

/// Mesh-strip trails are currently unstable for high-churn replicated entities
/// in thin mode (Bevy 0.19 can emit slab allocator use-after-free errors).
/// Force both trail renderers to Gizmo in thin mode so replicated aircraft keep
/// moving reliably.
fn enforce_safe_trail_renderers(
    mut app_config: ResMut<AppConfig>,
    mut trail_config: Option<ResMut<TrailConfig>>,
    mut warned: Local<bool>,
) {
    let mut forced = false;
    if app_config.trails.renderer_2d == TrailRenderer::MeshStrip {
        app_config.trails.renderer_2d = TrailRenderer::Gizmo;
        forced = true;
    }
    if app_config.trails.renderer_3d == TrailRenderer::MeshStrip {
        app_config.trails.renderer_3d = TrailRenderer::Gizmo;
        forced = true;
    }

    if !forced {
        return;
    }

    if let Some(ref mut trail_config) = trail_config {
        trail_config.renderer_2d = app_config.trails.renderer_2d;
        trail_config.renderer_3d = app_config.trails.renderer_3d;
    }

    if !*warned {
        warn!(
            "thin mode forced trail renderer from MeshStrip to Gizmo to avoid render-world instability"
        );
        *warned = true;
    }
}

/// Resolve the agent address from `AIRJEDI_THIN_AGENT`. Accepts `host:port` or
/// `IP:PORT` (DNS names resolved), a bare `IP` or `host` (default port), else
/// falls back to localhost.
fn parse_agent_addr(s: &str) -> SocketAddr {
    use std::net::ToSocketAddrs;

    // "host:port" / "ip:port", resolving DNS names.
    if let Ok(mut addrs) = s.to_socket_addrs() {
        if let Some(addr) = addrs.next() {
            return addr;
        }
    }
    // Bare IP -> default port.
    if let Ok(ip) = s.parse::<IpAddr>() {
        return SocketAddr::new(ip, DEFAULT_PORT);
    }
    // Bare hostname -> resolve with the default port.
    if let Ok(mut addrs) = (s, DEFAULT_PORT).to_socket_addrs() {
        if let Some(addr) = addrs.next() {
            return addr;
        }
    }
    warn!("could not resolve AIRJEDI_THIN_AGENT '{s}'; using 127.0.0.1:{DEFAULT_PORT}");
    SocketAddr::from((Ipv4Addr::LOCALHOST, DEFAULT_PORT))
}

fn connect_to_agent(
    mut commands: Commands,
    channels: Res<RepliconChannels>,
    app_config: Option<Res<AppConfig>>,
    mut addr: ResMut<ThinAgentAddr>,
) {
    let Some(config) = app_config else {
        return;
    };
    addr.0 = parse_agent_addr(&config.agent.endpoint);
    if !config.agent.enabled {
        return;
    }

    match create_client(&channels, addr.0) {
        Ok((client, transport)) => {
            commands.insert_resource(client);
            commands.insert_resource(transport);
            info!("thin client connecting to agent at {}", addr.0);
        }
        Err(e) => error!("thin client failed to connect to {}: {e}", addr.0),
    }
}

/// Re-dial the agent when the connection drops, or tear down / reconnect when
/// `app_config.agent.enabled` or `app_config.agent.endpoint` changes at runtime.
fn manage_connection(
    app_config: Option<Res<AppConfig>>,
    client: Option<Res<RenetClient>>,
    state: Res<State<ClientState>>,
    time: Res<Time>,
    mut backoff: ResMut<ReconnectBackoff>,
    channels: Res<RepliconChannels>,
    mut addr: ResMut<ThinAgentAddr>,
    replicated_entities: Query<Entity, With<DisplayTrack>>,
    local_visuals: Query<Entity, (With<Aircraft>, Without<DisplayTrack>)>,
    fusion_tracks: Query<Entity, With<airjedi_fusion::Track>>,
    mut history_store: ResMut<ClientHistoryStore>,
    mut commands: Commands,
    mut connection_attempted: Local<bool>,
    mut was_enabled: Local<bool>,
    mut prev_endpoint: Local<String>,
) {
    let (agent_enabled, endpoint_str) = app_config
        .as_ref()
        .map(|c| (c.agent.enabled, c.agent.endpoint.as_str()))
        .unwrap_or((false, ""));

    // Handle transition from enabled -> disabled: tear down client + replicated entities.
    if !agent_enabled {
        if *was_enabled || client.is_some() {
            if client.is_some() {
                commands.remove_resource::<RenetClient>();
                commands.remove_resource::<NetcodeClientTransport>();
                info!("thin client disconnected (agent connection disabled)");
            }
            for entity in &replicated_entities {
                commands.entity(entity).despawn();
            }
            *history_store = ClientHistoryStore::default();
            *connection_attempted = false;
            *was_enabled = false;
        }
        return;
    }

    // Handle transition from disabled -> enabled: clean up any local fusion entities
    // and connect immediately.
    let endpoint_changed = !prev_endpoint.is_empty() && *prev_endpoint != endpoint_str;
    if !*was_enabled {
        *was_enabled = true;
        *prev_endpoint = endpoint_str.to_string();
        addr.0 = parse_agent_addr(endpoint_str);
        for entity in &local_visuals {
            commands.entity(entity).despawn();
        }
        for entity in &fusion_tracks {
            commands.entity(entity).despawn();
        }
        *history_store = ClientHistoryStore::default();
        if client.is_none() {
            match create_client(&channels, addr.0) {
                Ok((new_client, transport)) => {
                    commands.insert_resource(new_client);
                    commands.insert_resource(transport);
                    info!("thin client connecting to agent at {}", addr.0);
                }
                Err(e) => warn!("thin client connect failed: {e}"),
            }
        }
        return;
    }

    // Handle endpoint change while agent is enabled: tear down old client so the
    // next frame connects to the new address.
    if endpoint_changed {
        *prev_endpoint = endpoint_str.to_string();
        addr.0 = parse_agent_addr(endpoint_str);
        if client.is_some() {
            commands.remove_resource::<RenetClient>();
            commands.remove_resource::<NetcodeClientTransport>();
        }
        for entity in &replicated_entities {
            commands.entity(entity).despawn();
        }
        *history_store = ClientHistoryStore::default();
        *connection_attempted = false;
        info!("thin client switching agent endpoint to {}", addr.0);
        return;
    }

    let client_state = *state.get();

    // Step 1: disconnected but the stale client is still present - remove it so
    // the next insert reads as a brand-new connection, and despawn the now-stale
    // replicated aircraft so a reconnect repopulates cleanly instead of doubling.
    if client.is_some() {
        match client_state {
            ClientState::Disconnected
                if should_discard_client(client_state, *connection_attempted) =>
            {
                commands.remove_resource::<RenetClient>();
                commands.remove_resource::<NetcodeClientTransport>();
                for entity in &replicated_entities {
                    commands.entity(entity).despawn();
                }
                *connection_attempted = false;
                return;
            }
            ClientState::Disconnected => {
                // Replicon starts Disconnected. Its backend requests Connecting
                // during PreUpdate, with that state applied on the next frame.
                // Preserve the fresh client long enough to send its first packet.
                return;
            }
            ClientState::Connecting | ClientState::Connected => {
                *connection_attempted = true;
                backoff.0.reset();
                return;
            }
        }
    }

    *connection_attempted = false;

    // Step 2: no client - (re)connect once the backoff elapses.
    backoff.0.tick(time.delta());
    if !backoff.0.just_finished() {
        return;
    }
    match create_client(&channels, addr.0) {
        Ok((client, transport)) => {
            commands.insert_resource(client);
            commands.insert_resource(transport);
            info!("thin client reconnecting to agent at {}", addr.0);
        }
        Err(e) => warn!("thin client reconnect failed: {e}"),
    }
}

fn should_discard_client(state: ClientState, connection_attempted: bool) -> bool {
    state == ClientState::Disconnected && connection_attempted
}

/// Publish agent-connection status + replicated aircraft count for the status bar.
fn update_thin_status(
    app_config: Option<Res<AppConfig>>,
    state: Res<State<ClientState>>,
    aircraft: Query<(), With<Aircraft>>,
    history: Res<ClientHistoryStore>,
    mut status: ResMut<ThinClientStatus>,
) {
    let active = app_config.is_some_and(|c| c.agent.enabled);
    status.active = active;
    if !active {
        status.connected = false;
        status.aircraft = 0;
        status.history_tracks = 0;
        status.history_active_requests = 0;
        status.history_received_chunks = 0;
        status.history_total_chunks = 0;
        return;
    }
    status.connected = *state.get() == ClientState::Connected;
    status.aircraft = aircraft.iter().count();
    let diagnostics = history.diagnostics();
    status.history_tracks = diagnostics.tracks;
    status.history_active_requests = diagnostics.active_requests;
    status.history_received_chunks = diagnostics.received_chunks;
    status.history_total_chunks = diagnostics.total_chunks;
}

/// Build the app's `Aircraft` view from a replicated `DisplayTrack`.
fn aircraft_from_display(dt: &DisplayTrack) -> Aircraft {
    Aircraft {
        icao: dt.icao.clone(),
        callsign: dt.callsign.clone(),
        latitude: dt.latitude,
        longitude: dt.longitude,
        altitude: dt.altitude_ft,
        heading: dt.heading,
        velocity: dt.velocity_kts,
        vertical_rate: dt.vertical_rate,
        roll_angle: dt.roll_angle,
        track_angle_rate: dt.track_angle_rate,
        roll_last_seen: if dt.roll_angle.is_some() || dt.track_angle_rate.is_some() {
            Some(dt.last_seen)
        } else {
            None
        },
        squawk: dt.squawk.clone(),
        is_on_ground: dt.is_on_ground,
        alert: dt.alert,
        emergency: dt.emergency,
        spi: dt.spi,
        last_seen: dt.last_seen,
    }
}

/// Attach the full aircraft visual to each newly replicated `DisplayTrack`.
fn hydrate_new_tracks(
    mut commands: Commands,
    new_tracks: Query<(Entity, &DisplayTrack, Option<&TrailHistory>)>,
    model_registry: Option<Res<AircraftModelRegistry>>,
    type_db: Option<Res<AircraftTypeDatabase>>,
    local_origin: Res<LocalOrigin>,
    time: Res<Time<Real>>,
) {
    let Some(model_registry) = model_registry else {
        return;
    };
    let now = time.elapsed_secs_f64();
    let converter = CoordinateConverter::new(&local_origin);

    for (entity, dt, trail) in &new_tracks {
        if trail.is_some() {
            continue;
        }
        let type_info = type_db.as_ref().and_then(|db| db.lookup(&dt.icao));
        let type_code = type_info.as_ref().and_then(|i| i.type_code.clone());
        let registration = type_info.as_ref().and_then(|i| i.registration.clone());

        let model_handle = model_registry.get_model(type_code.as_deref());
        let correction = model_registry.get_correction(type_code.as_deref());

        let display_name = dt
            .callsign
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or(registration.as_deref())
            .unwrap_or(&dt.icao);

        let pos = converter.latlon_to_world(dt.latitude, dt.longitude);

        let mut entity_commands = commands.entity(entity);
        entity_commands.insert((
            Name::new(format!("Aircraft: {display_name}")),
            WorldAssetRoot(model_handle),
            Transform::from_xyz(pos.x, pos.y, crate::constants::AIRCRAFT_Z_LAYER),
            Pickable::default(),
            aircraft_from_display(dt),
            AuthoritativeHistory,
            HistoryMaterialized::default(),
            TrailHistory::default(),
            InterpolationState::new(
                dt.latitude,
                dt.longitude,
                dt.altitude_ft,
                dt.heading,
                dt.velocity_kts,
                dt.vertical_rate,
                dt.is_on_ground,
                now,
            ),
        ));
        if let Some(corr) = correction {
            entity_commands.insert(corr);
        }
        entity_commands
            .observe(on_aircraft_click)
            .observe(on_aircraft_hover)
            .observe(on_aircraft_out);
    }
}

fn ingest_history_previews(
    previews: Query<&DisplayTrail, Changed<DisplayTrail>>,
    mut store: ResMut<ClientHistoryStore>,
) {
    for preview in &previews {
        store.install_preview(preview);
    }
}

fn receive_history_messages(
    mut messages: MessageReader<airjedi_net::HistoryServerMessage>,
    mut store: ResMut<ClientHistoryStore>,
) {
    for message in messages.read() {
        store.apply(message);
    }
}

fn request_history_transfers(
    state: Res<State<ClientState>>,
    list_state: Res<AircraftListState>,
    tracks: Query<(&DisplayTrack, Option<&DisplayTrail>)>,
    mut selected: ResMut<SelectedHistoryTrack>,
    mut store: ResMut<ClientHistoryStore>,
    mut messages: MessageWriter<HistoryClientMessage>,
    mut chart_actions: ResMut<HistoryChartActions>,
) {
    if *state.get() != ClientState::Connected {
        store.invalidate_active_requests();
        return;
    }

    let live_tracks: std::collections::HashSet<TrackId> = tracks
        .iter()
        .map(|(track, _)| track.track_id.clone())
        .collect();
    let mut retained_tracks = live_tracks;
    // Keep the selected read model while the replicated entity is between
    // connections. The entity can arrive on a later frame than its preview.
    if let Some(track_id) = selected.0.clone() {
        retained_tracks.insert(track_id);
    }
    for cancel in store.retain_tracks(&retained_tracks) {
        messages.write(HistoryClientMessage::Cancel(cancel));
    }

    let selected_track = list_state.selected_icao.as_ref().and_then(|icao| {
        tracks
            .iter()
            .find(|(track, _)| &track.icao == icao)
            .map(|(track, _)| track.track_id.clone())
    });

    if selected.0 != selected_track {
        if let Some(previous) = selected.0.as_ref() {
            if let Some(cancel) = store.cancel_request(previous) {
                messages.write(HistoryClientMessage::Cancel(cancel));
            }
        }
        selected.0 = selected_track.clone();
    }

    if let Some(track_id) = selected_track.as_ref() {
        if chart_actions.retry.as_ref() == Some(track_id) {
            send_request_plan(
                store.retry(track_id, HistoryRequestPriority::Selected),
                &mut messages,
            );
            chart_actions.retry = None;
        }
        send_request_plan(
            store.prepare_request(track_id, HistoryRequestPriority::Selected),
            &mut messages,
        );
    }

    for cancel in store.release_completed_background_requests() {
        messages.write(HistoryClientMessage::Cancel(cancel));
    }

    let mut background_count = store.active_request_count_for(HistoryRequestPriority::Background);
    let mut candidates: Vec<(String, TrackId)> = tracks
        .iter()
        .filter_map(|(track, preview)| {
            if selected_track.as_ref() == Some(&track.track_id) || preview.is_none() {
                return None;
            }
            Some((track.track_id.0.to_string(), track.track_id.clone()))
        })
        .collect();
    candidates.sort_by(|left, right| left.0.cmp(&right.0));
    for (_, track_id) in candidates {
        if background_count >= 2 {
            break;
        }
        let plan = store.prepare_request(&track_id, HistoryRequestPriority::Background);
        if plan.request.is_some() {
            background_count += 1;
        }
        send_request_plan(plan, &mut messages);
    }
}

fn sync_thin_history_chart(
    list_state: Res<AircraftListState>,
    tracks: Query<&DisplayTrack>,
    store: Res<ClientHistoryStore>,
    mut chart: ResMut<HistoryChartState>,
) {
    let selected = list_state.selected_icao.as_ref().and_then(|icao| {
        tracks
            .iter()
            .find(|track| &track.icao == icao)
            .map(|track| track.track_id.clone())
    });
    chart.select(selected.clone());

    let Some(track_id) = selected else {
        return;
    };
    let Some(history) = store.track(&track_id) else {
        chart.set_waiting();
        return;
    };
    let loading = match history.loading {
        HistoryLoadingState::Preview => HistoryChartLoading::Preview,
        HistoryLoadingState::Loading => HistoryChartLoading::Loading,
        HistoryLoadingState::Partial => HistoryChartLoading::Partial,
        HistoryLoadingState::Complete => HistoryChartLoading::Complete,
        HistoryLoadingState::RetryableError => HistoryChartLoading::RetryableError,
    };
    let transfer = history.transfer.map(|progress| ChartTransferProgress {
        received_chunks: progress.received_chunks,
        total_chunks: progress.total_chunks,
        received_samples: progress.received_samples,
        expected_samples: progress.expected_samples,
    });
    chart.set_history(
        history.session_id,
        history.server_time,
        history.history_revision,
        history.coverage.clone(),
        loading,
        transfer,
        &history.samples,
    );
}

fn send_request_plan(
    plan: airjedi_net::HistoryRequestPlan,
    messages: &mut MessageWriter<HistoryClientMessage>,
) {
    if let Some(cancel) = plan.cancel {
        messages.write(HistoryClientMessage::Cancel(cancel));
    }
    if let Some(request) = plan.request {
        messages.write(HistoryClientMessage::Request(request));
    }
}

/// Materialize either the selected full history or the bounded preview. The
/// component remains present while assets are loading, so hydration retries on
/// a later frame instead of losing the already received samples.
fn materialize_client_history(
    list_state: Res<AircraftListState>,
    store: Res<ClientHistoryStore>,
    clock: Res<SessionClock>,
    mut commands: Commands,
    mut visuals: Query<(
        Entity,
        &DisplayTrack,
        &DisplayTrail,
        &mut TrailHistory,
        Option<&HistoryMaterialized>,
    )>,
) {
    for (entity, track, preview, mut trail, marker) in &mut visuals {
        let selected = list_state.selected_icao.as_ref() == Some(&track.icao);
        // Only switch the visual trail to ClientHistoryStore once the active
        // Selected request has completed its fresh server snapshot. Swapping
        // while `Loading` (or on a stale background snapshot) would overwrite
        // live DisplayTrack points appended since connect.
        let full_history = (selected && store.has_completed_selected_stream(&track.track_id))
            .then(|| store.track(&track.track_id))
            .flatten();

        if let Some(history) = full_history {
            let unchanged = marker.is_some_and(|marker| {
                marker.session_id == Some(history.session_id)
                    && marker.revision == history.history_revision
                    && marker.full
                    && marker.sample_count == history.samples.len()
            });
            if unchanged {
                continue;
            }
            trail.replace_from_samples(&history.samples, history.server_time, &clock);
            commands.entity(entity).insert(HistoryMaterialized {
                session_id: Some(history.session_id),
                revision: history.history_revision,
                full: true,
                sample_count: history.samples.len(),
            });
        } else {
            // `DisplayTrail` is replicated once on initial sync. Once materialized
            // for this session (whether as preview or after a selected full-history
            // load), do not revert the trail back to the initial snapshot when a
            // track is deselected; live `DisplayTrack` updates keep it moving.
            let already_materialized = marker.is_some_and(|marker| {
                marker.session_id == Some(preview.session_id)
                    && (marker.full
                        || (marker.revision == preview.history_revision
                            && marker.sample_count == preview.samples.len()))
            });
            if already_materialized {
                continue;
            }
            trail.replace_from_display(preview, &clock);
            commands.entity(entity).insert(HistoryMaterialized {
                session_id: Some(preview.session_id),
                revision: preview.history_revision,
                full: false,
                sample_count: preview.samples.len(),
            });
        }
    }
}

/// Push each replicated `DisplayTrack` change into its `Aircraft` view and
/// refresh the interpolation baseline (mirrors the fat-mode render bridge).
/// For tracks not actively streaming authoritative `Selected` history
/// operations, also extend `TrailHistory` at the 2-second sampling cadence.
fn update_hydrated_tracks(
    mut query: Query<
        (
            &DisplayTrack,
            &mut Aircraft,
            Option<&mut InterpolationState>,
            Option<&mut TrailHistory>,
            Option<&HistoryMaterialized>,
        ),
        Changed<DisplayTrack>,
    >,
    store: Res<ClientHistoryStore>,
    clock: Res<SessionClock>,
    trail_config: Res<TrailConfig>,
    time: Res<Time<Real>>,
) {
    let now = time.elapsed_secs_f64();
    for (dt, mut aircraft, interp, trail, materialized) in &mut query {
        let position_changed = (dt.latitude - aircraft.latitude).abs() > f64::EPSILON
            || (dt.longitude - aircraft.longitude).abs() > f64::EPSILON;

        aircraft.latitude = dt.latitude;
        aircraft.longitude = dt.longitude;
        aircraft.altitude = dt.altitude_ft;
        aircraft.heading = dt.heading;
        aircraft.velocity = dt.velocity_kts;
        aircraft.vertical_rate = dt.vertical_rate;
        aircraft.roll_angle = dt.roll_angle;
        aircraft.track_angle_rate = dt.track_angle_rate;
        if dt.roll_angle.is_some() || dt.track_angle_rate.is_some() {
            aircraft.roll_last_seen = Some(dt.last_seen);
        }
        aircraft.squawk = dt.squawk.clone();
        aircraft.is_on_ground = dt.is_on_ground;
        aircraft.alert = dt.alert;
        aircraft.emergency = dt.emergency;
        aircraft.spi = dt.spi;
        aircraft.last_seen = dt.last_seen;

        if position_changed {
            if let Some(mut interp) = interp {
                update_interpolation_on_adsb(
                    &mut interp,
                    dt.latitude,
                    dt.longitude,
                    dt.altitude_ft,
                    dt.heading,
                    dt.velocity_kts,
                    dt.vertical_rate,
                    dt.is_on_ground,
                    now,
                );
            }
        }

        let has_selected_stream = store.has_completed_selected_stream(&dt.track_id);
        if !has_selected_stream && materialized.is_some_and(|m| m.session_id.is_some()) {
            if let Some(mut trail) = trail {
                trail.append_from_display_track(dt, &clock, trail_config.max_age_seconds);
            }
        }
    }
}

// --- thin-mode overlay drawers (replicated DisplayEstimate / SensorContributions) ---
//
// These mirror the fat FusionIntegrationPlugin drawers, but read the replicated
// components straight off the aircraft entity (thin mode puts DisplayTrack,
// DisplayEstimate, SensorContributions, and Aircraft all on one entity - no
// FusionTrackLink join). The forward sampling and per-sensor collection already
// ran agent-side; the client only draws.

fn cone_center_color(maneuver_prob: f32, alpha: f32) -> Color {
    let r = maneuver_prob;
    let g = 0.85 * (1.0 - maneuver_prob) + 0.65 * maneuver_prob;
    let b = 1.0 * (1.0 - maneuver_prob);
    Color::srgba(r, g, b, alpha)
}

fn cone_boundary_color(maneuver_prob: f32, alpha: f32) -> Color {
    let r = 0.3 * (1.0 - maneuver_prob) + 1.0 * maneuver_prob;
    let g = 0.7 * (1.0 - maneuver_prob) + 0.55 * maneuver_prob;
    let b = 1.0 * (1.0 - maneuver_prob) + 0.1 * maneuver_prob;
    Color::srgba(r, g, b, alpha)
}

/// Draw the forward-prediction cone for the selected/followed aircraft from its
/// replicated `DisplayEstimate` (mirrors `draw_estimated_track_cones`).
fn draw_estimated_cones(
    mut gizmos: Gizmos,
    config: Res<EstimatedTrackConfig>,
    app_config: Res<AppConfig>,
    list_state: Res<AircraftListState>,
    follow_state: Res<CameraFollowState>,
    local_origin: Res<LocalOrigin>,
    tracks: Query<(
        &DisplayEstimate,
        &DisplayTrack,
        &Aircraft,
        Option<&InterpolationState>,
    )>,
) {
    if !config.enabled {
        return;
    }
    let Some(target) = follow_state
        .following_icao
        .as_ref()
        .or(list_state.selected_icao.as_ref())
    else {
        return;
    };
    let Some((estimate, track, aircraft, interp)) =
        tracks.iter().find(|(_, _, a, _)| &a.icao == target)
    else {
        return;
    };
    if estimate.samples.is_empty() {
        return;
    }

    let (vis_lat, vis_lon) = if app_config.interpolation_enabled {
        interp
            .map(|i| (i.display_lat, i.display_lon))
            .unwrap_or((aircraft.latitude, aircraft.longitude))
    } else {
        (aircraft.latitude, aircraft.longitude)
    };

    let is_coasting = track.status == TrackStatus::Coasting;
    let maneuver_prob = estimate.maneuver_prob;
    let converter = CoordinateConverter::new(&local_origin);
    let start = converter.latlon_to_world(vis_lat, vis_lon);
    let horizon = estimate
        .samples
        .last()
        .map(|s| s.time_ahead)
        .unwrap_or(1.0)
        .max(1e-3);

    let mut prev_center = start;
    let mut prev_left = start;
    let mut prev_right = start;
    let n = estimate.samples.len();
    for (i, s) in estimate.samples.iter().enumerate() {
        let t_frac = s.time_ahead / horizon;
        let alpha_fade = (1.0 - t_frac * t_frac * 0.7).max(0.1);
        let pos = converter.latlon_to_world(s.lat, s.lon);
        let radius = s.h_uncertainty_m as f32;
        let hr = (s.heading_deg as f64).to_radians();
        let dir = Vec2::new(hr.sin() as f32, hr.cos() as f32);
        if dir == Vec2::ZERO {
            prev_center = pos;
            continue;
        }
        let perp = Vec2::new(-dir.y, dir.x);
        let left = pos + perp * radius;
        let right = pos - perp * radius;

        let ca = if is_coasting { 0.55 } else { 0.75 };
        let center = if is_coasting {
            Color::srgba(1.0, 0.55, 0.1, ca * alpha_fade)
        } else {
            cone_center_color(maneuver_prob, ca * alpha_fade)
        };
        let boundary = if is_coasting {
            Color::srgba(1.0, 0.4, 0.1, 0.35 * alpha_fade)
        } else {
            cone_boundary_color(maneuver_prob, 0.45 * alpha_fade)
        };
        let cross = cone_boundary_color(maneuver_prob, 0.12 * alpha_fade);

        gizmos.line_2d(prev_center, pos, center);
        gizmos.line_2d(prev_left, left, boundary);
        gizmos.line_2d(prev_right, right, boundary);
        gizmos.line_2d(left, right, cross);

        if i == n - 1 {
            gizmos.circle_2d(
                pos,
                radius.max(200.0),
                cone_center_color(maneuver_prob, 0.55),
            );
        }

        prev_center = pos;
        prev_left = left;
        prev_right = right;
    }
}

/// Draw per-sensor markers + lines to the fused position, for tracks with 2+
/// contributing sensors (mirrors `draw_multi_sensor_sources`).
fn draw_sensor_contributions(
    mut gizmos: Gizmos,
    config: Res<MultiSensorDebugConfig>,
    list_state: Res<AircraftListState>,
    follow_state: Res<CameraFollowState>,
    local_origin: Res<LocalOrigin>,
    tracks: Query<(&SensorContributions, &Aircraft)>,
) {
    if !config.enabled {
        return;
    }
    let selected = follow_state
        .following_icao
        .as_ref()
        .or(list_state.selected_icao.as_ref());
    if !config.show_all_aircraft && selected.is_none() {
        return;
    }

    let converter = CoordinateConverter::new(&local_origin);
    for (contrib, aircraft) in &tracks {
        if !config.show_all_aircraft && Some(&aircraft.icao) != selected {
            continue;
        }
        if contrib.sources.len() < 2 {
            continue;
        }
        let fused = converter.latlon_to_world(aircraft.latitude, aircraft.longitude);
        for report in &contrib.sources {
            let pos = converter.latlon_to_world(report.lat, report.lon);
            let color = sensor_color(&report.sensor_id, 0.85);
            gizmos.circle_2d(pos, 30.0, color);
            gizmos.line_2d(pos, fused, color.with_alpha(0.35));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use airjedi_core::{
        AltitudeReference, DisplayHistorySample, DisplayProvenance, HeadingReference,
        HistoryCoverage, HistorySessionId, TrackStatus, VerticalRateReference,
    };

    #[test]
    fn initial_disconnected_state_keeps_fresh_client_for_first_handshake() {
        assert!(!should_discard_client(ClientState::Disconnected, false));
    }

    #[test]
    fn disconnected_state_after_connection_attempt_discards_stale_client() {
        assert!(should_discard_client(ClientState::Disconnected, true));
    }

    #[test]
    fn connecting_and_connected_clients_are_not_discarded() {
        assert!(!should_discard_client(ClientState::Connecting, true));
        assert!(!should_discard_client(ClientState::Connected, true));
    }

    #[test]
    fn selected_history_cache_survives_connected_frame_before_track_replication() {
        let track_id = TrackId::new();
        let preview = DisplayTrail {
            session_id: HistorySessionId::nil(),
            track_id: track_id.clone(),
            server_time: chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            history_revision: 1,
            coverage: HistoryCoverage::default(),
            samples: vec![DisplayHistorySample {
                sample_sequence: 1,
                state_time: chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
                latitude: 37.0,
                longitude: -97.0,
                altitude_ft: Some(30_000),
                altitude_reference: AltitudeReference::Barometric,
                ground_speed_kts: Some(400.0),
                heading: Some(90.0),
                heading_reference: HeadingReference::GroundTrack,
                vertical_rate: None,
                vertical_rate_reference: VerticalRateReference::Unknown,
                position_source: None,
                status: TrackStatus::Confirmed,
                estimated: false,
                provenance: DisplayProvenance::default(),
                segment_id: 0,
                break_reason: None,
            }],
            preview_window: chrono::Duration::minutes(5),
            preview_truncated: false,
            sample_sequence_start: None,
            sample_sequence_end: None,
        };
        let mut store = ClientHistoryStore::default();
        assert_eq!(
            store.install_preview(&preview),
            airjedi_net::HistoryApplyResult::Applied
        );
        assert!(store
            .prepare_request(&track_id, HistoryRequestPriority::Selected)
            .request
            .is_some());

        let mut app = App::new();
        app.insert_resource(State::new(ClientState::Connected))
            .insert_resource(AircraftListState {
                selected_icao: Some("PROBE01".to_string()),
                ..AircraftListState::default()
            })
            .insert_resource(SelectedHistoryTrack(Some(track_id.clone())))
            .insert_resource(store)
            .init_resource::<HistoryChartActions>()
            .add_message::<HistoryClientMessage>()
            .add_systems(Update, request_history_transfers);

        app.update();

        assert!(
            app.world()
                .resource::<ClientHistoryStore>()
                .track(&track_id)
                .filter(|history| history.samples.len() == 1)
                .is_some(),
            "one Connected frame without replicated tracks must not discard selected cached history"
        );
    }

    #[test]
    fn thin_mode_forces_mesh_strip_trails_to_gizmo() {
        let mut app = App::new();

        let mut app_config = AppConfig::default();
        app_config.trails.renderer_2d = TrailRenderer::MeshStrip;
        app_config.trails.renderer_3d = TrailRenderer::MeshStrip;

        let mut trail_config = TrailConfig::default();
        trail_config.renderer_2d = TrailRenderer::MeshStrip;
        trail_config.renderer_3d = TrailRenderer::MeshStrip;

        app.insert_resource(app_config)
            .insert_resource(trail_config)
            .add_systems(Update, enforce_safe_trail_renderers);

        app.update();

        let app_config = app.world().resource::<AppConfig>();
        let trail_config = app.world().resource::<TrailConfig>();

        assert_eq!(app_config.trails.renderer_2d, TrailRenderer::Gizmo);
        assert_eq!(app_config.trails.renderer_3d, TrailRenderer::Gizmo);
        assert_eq!(trail_config.renderer_2d, TrailRenderer::Gizmo);
        assert_eq!(trail_config.renderer_3d, TrailRenderer::Gizmo);
    }

    #[test]
    fn live_display_track_updates_extend_unselected_trail_without_reverting() {
        let track_id = TrackId::new();
        let session_id = HistorySessionId::nil();
        let t0 = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let dt = DisplayTrack {
            track_id: track_id.clone(),
            icao: "A1B2C3".to_string(),
            callsign: Some("TEST01".to_string()),
            latitude: 37.0,
            longitude: -97.0,
            altitude_ft: Some(30_000),
            position_freshness: None,
            altitude_freshness: None,
            velocity_freshness: None,
            altitude_reference: AltitudeReference::Barometric,
            heading: Some(90.0),
            heading_reference: HeadingReference::GroundTrack,
            velocity_kts: Some(400.0),
            airspeed_kts: None,
            vertical_rate: Some(0),
            vertical_rate_reference: VerticalRateReference::FeetPerMinute,
            roll_angle: None,
            track_angle_rate: None,
            squawk: Some("1200".to_string()),
            is_on_ground: Some(false),
            alert: Some(false),
            emergency: Some(false),
            spi: Some(false),
            last_seen: t0,
            status: TrackStatus::Confirmed,
            position_source: None,
            h_uncertainty_m: None,
            predicting: false,
            filter_type: "IMM".to_string(),
            mode_probabilities: None,
            dominant_mode: None,
            observation_count: 1,
            provenance: DisplayProvenance::default(),
        };
        let preview = DisplayTrail {
            session_id,
            track_id: track_id.clone(),
            server_time: t0,
            history_revision: 1,
            coverage: HistoryCoverage::default(),
            samples: vec![DisplayHistorySample {
                sample_sequence: 1,
                state_time: t0,
                latitude: 37.0,
                longitude: -97.0,
                altitude_ft: Some(30_000),
                altitude_reference: AltitudeReference::Barometric,
                ground_speed_kts: Some(400.0),
                heading: Some(90.0),
                heading_reference: HeadingReference::GroundTrack,
                vertical_rate: Some(0),
                vertical_rate_reference: VerticalRateReference::FeetPerMinute,
                position_source: None,
                status: TrackStatus::Confirmed,
                estimated: false,
                provenance: DisplayProvenance::default(),
                segment_id: 0,
                break_reason: None,
            }],
            preview_window: chrono::Duration::minutes(5),
            preview_truncated: false,
            sample_sequence_start: Some(1),
            sample_sequence_end: Some(1),
        };

        let mut app = App::new();
        app.init_resource::<AircraftListState>()
            .init_resource::<ClientHistoryStore>()
            .init_resource::<SessionClock>()
            .init_resource::<TrailConfig>()
            .insert_resource(Time::<Real>::default())
            .add_systems(
                Update,
                (update_hydrated_tracks, materialize_client_history).chain(),
            );

        let entity = app
            .world_mut()
            .spawn((
                dt.clone(),
                preview,
                aircraft_from_display(&dt),
                TrailHistory::default(),
                HistoryMaterialized::default(),
            ))
            .id();

        // Frame 1 materializes the initial DisplayTrail preview.
        app.update();
        assert_eq!(app.world().get::<TrailHistory>(entity).unwrap().points.len(), 1);

        // Frame 2 receives a live DisplayTrack update 3 seconds later.
        {
            let mut track = app.world_mut().get_mut::<DisplayTrack>(entity).unwrap();
            track.latitude = 37.05;
            track.last_seen = t0 + chrono::Duration::seconds(3);
        }
        app.update();

        let trail = app.world().get::<TrailHistory>(entity).unwrap();
        assert_eq!(
            trail.points.len(),
            2,
            "live DisplayTrack update must extend TrailHistory for non-selected tracks"
        );
        assert!((trail.points.back().unwrap().lat - 37.05).abs() < 1e-9);

        // Frame 3: running materialize_client_history again must not revert the
        // live-extended trail back to the 1-sample initial preview.
        app.update();
        assert_eq!(app.world().get::<TrailHistory>(entity).unwrap().points.len(), 2);

        // Frame 4: user clicks/selects the aircraft, triggering a Selected
        // history request (loading = Loading, not yet complete). The live point
        // appended since connect must NOT disappear while waiting for the
        // server snapshot.
        {
            let preview = app.world().get::<DisplayTrail>(entity).unwrap().clone();
            let mut store = app.world_mut().resource_mut::<ClientHistoryStore>();
            store.install_preview(&preview);
            let plan = store.prepare_request(&track_id, HistoryRequestPriority::Selected);
            assert!(plan.request.is_some());
        }
        app.world_mut()
            .resource_mut::<AircraftListState>()
            .selected_icao = Some("A1B2C3".to_string());
        app.update();

        let trail = app.world().get::<TrailHistory>(entity).unwrap();
        assert_eq!(
            trail.points.len(),
            2,
            "selecting an aircraft must not wipe live trail points while snapshot is Loading"
        );
        assert!((trail.points.back().unwrap().lat - 37.05).abs() < 1e-9);
    }
}
