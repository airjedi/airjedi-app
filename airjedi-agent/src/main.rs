//! Headless AirJedi fusion agent (design-b Phase 4).
//!
//! Runs the full ingest -> fusion -> display-projection pipeline with no
//! renderer (`MinimalPlugins`), then replicates the resulting `DisplayTrack`s to
//! thin clients over `bevy_replicon` + renet. The projection is the *same*
//! [`airjedi_fusion::derive_display_track`] the desktop app uses in fat mode, so
//! a thin client sees identical display state.
//!
//! Modes:
//! - `airjedi-agent`                    - server, fixture replay (default port 5599).
//! - `airjedi-agent --feed host:port`   - server, live BEAST feed instead of fixture.
//! - `airjedi-agent --port 6000`        - choose the listen port.
//! - `airjedi-agent --selftest`         - run the pipeline headless, print the
//!                                        projected DisplayTracks, and exit 0.
//! - `airjedi-agent --probe [--connect host:port] [--secs N]`
//!                                      - verification client: print replicated
//!                                        DisplayTracks from a running agent.
//! - `--fixture <dir>`                  - override the capture directory.
//! - `--history-retention-minutes N`    - retain N minutes of server history.
//! - `--history-sampling-seconds N`     - sample server history every N seconds.

use airjedi_agent::history_transport::{
    pump_history_transfers, receive_history_requests, HistoryTransferServer,
};
use airjedi_agent::ingest::{default_fixture_dir, load_scene, make_observation, Contact, Scene};
use airjedi_agent::live_ingest;
use airjedi_agent::replicate_tracks::{
    sync_replicated_history, sync_replicated_tracks, MlatSet, TrackEntityMap,
};

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use airjedi_core::{
    DisplayEstimate, DisplayTrack, ObservationIdentity, PositionSource, SensorContributions,
    TrackId,
};
use airjedi_fusion::sensor::SensorKind;
use airjedi_fusion::systems::{FusionSet, ObservationBuffer};
use airjedi_fusion::{
    FusionConfig, FusionPlugin, HistoryConfig, HistoryRecorder, TimelineStore, Track,
};
use airjedi_net::{create_client, create_server, register_replicated, DEFAULT_PORT};
use bevy::app::ScheduleRunnerPlugin;
use bevy::prelude::*;
use bevy::state::app::StatesPlugin;
use bevy_replicon::prelude::{RepliconChannels, RepliconPlugins};
use bevy_replicon_renet::RepliconRenetPlugins;

/// Where the agent gets observations from.
enum Ingest {
    /// Deterministic replay of the correlated capture (demo / offline).
    Fixture(Scene),
    /// A live BEAST feed at `host:port`.
    Live(String),
}

/// Chosen listen port, so the `Startup` server-setup system can read it.
#[derive(Resource)]
struct ServerPort(u16);

#[derive(Resource)]
struct ServerPublicAddr(SocketAddr);

/// Throttle for draining the live-feed snapshot into fusion observations.
#[derive(Resource)]
struct LiveFeedTimer(Timer);

/// Periodic counters for diagnosing growth in the long-running agent.
#[derive(Resource)]
struct DiagnosticsTimer(Timer);

/// The replay scene as a resource, re-emitted on a timer to keep tracks alive.
#[derive(Resource)]
struct ReplayFeed {
    adsb: Vec<Contact>,
    mlat: Vec<Contact>,
    timer: Timer,
    primed: bool,
    sequence: u64,
}

fn main() {
    let args: Vec<String> = std::env::args().collect();

    // `--probe` is a standalone verification client: connect to a running agent
    // and print the DisplayTracks it replicates. No fixture needed.
    if args.iter().any(|a| a == "--probe") {
        let connect = flag_value(&args, "--connect")
            .and_then(|s| {
                s.parse::<SocketAddr>().ok().or_else(|| {
                    use std::net::ToSocketAddrs;

                    s.to_socket_addrs().ok().and_then(|mut addrs| addrs.next())
                })
            })
            .unwrap_or_else(|| SocketAddr::from((Ipv4Addr::LOCALHOST, DEFAULT_PORT)));
        let secs = flag_value(&args, "--secs")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(10);
        run_probe(connect, secs);
    }

    let selftest = args.iter().any(|a| a == "--selftest");
    let port = flag_value(&args, "--port")
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(DEFAULT_PORT);
    let history_config = history_config(&args);

    // A live BEAST feed replaces fixture replay and needs no capture files.
    if let Some(feed_addr) = flag_value(&args, "--feed") {
        eprintln!("[agent] live BEAST ingest from {feed_addr}");
        run_server(Ingest::Live(feed_addr), port, history_config);
    }

    let dir = flag_value(&args, "--fixture")
        .map(PathBuf::from)
        .unwrap_or_else(default_fixture_dir);

    let scene = match load_scene(&dir) {
        Ok(scene) => scene,
        Err(e) => {
            eprintln!(
                "[agent] failed to load fixture scene from {}: {e}",
                dir.display()
            );
            std::process::exit(1);
        }
    };
    eprintln!(
        "[agent] scene loaded: {} adsb, {} mlat contacts ({} mlat-tagged icaos)",
        scene.adsb.len(),
        scene.mlat.len(),
        scene.mlat_set.len()
    );

    if selftest {
        run_selftest(scene);
    } else {
        run_server(Ingest::Fixture(scene), port, history_config);
    }
}

fn flag_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn history_config(args: &[String]) -> HistoryConfig {
    let mut config = HistoryConfig::default();
    if let Some(minutes) =
        flag_value(args, "--history-retention-minutes").and_then(|value| value.parse::<u64>().ok())
    {
        config.retention = Duration::from_secs(minutes.max(1) * 60);
    }
    if let Some(seconds) =
        flag_value(args, "--history-sampling-seconds").and_then(|value| value.parse::<u64>().ok())
    {
        config.sampling_interval = Duration::from_secs(seconds.max(1));
    }
    config.max_samples_per_track = config
        .retention
        .as_secs()
        .div_ceil(config.sampling_interval.as_secs())
        .saturating_add(1) as usize;
    config
}

/// Add the fusion engine + the agent-side projection to `app`.
fn add_fusion_and_projection(app: &mut App, mlat_set: std::collections::HashSet<u32>) {
    if !app.world().contains_resource::<FusionConfig>() {
        app.insert_resource(FusionConfig::default());
    }
    app.add_plugins(FusionPlugin)
        .init_resource::<TrackEntityMap>()
        .init_resource::<HistoryTransferServer>()
        .insert_resource(MlatSet(mlat_set))
        .add_systems(
            Update,
            (
                sync_replicated_tracks.after(FusionSet::Lifecycle),
                sync_replicated_history.after(sync_replicated_tracks),
            ),
        );
}

/// Push the whole scene into the observation buffer at the current instant.
fn push_scene(app: &mut App, scene: &Scene, include_adsb: bool, replay_sequence: u64) {
    let mut buffer = app.world_mut().resource_mut::<ObservationBuffer>();
    if include_adsb {
        for c in &scene.adsb {
            buffer.observations.push(make_replay_observation(
                c,
                SensorKind::AdsbReceiver,
                replay_sequence,
            ));
        }
    }
    for c in &scene.mlat {
        buffer.observations.push(make_replay_observation(
            c,
            SensorKind::MlatNetwork,
            replay_sequence,
        ));
    }
}

fn make_replay_observation(
    contact: &Contact,
    kind: SensorKind,
    replay_sequence: u64,
) -> airjedi_fusion::SensorObservation {
    let mut observation = make_observation(contact, kind);
    let Some(original) = observation.metadata.observation_id else {
        return observation;
    };
    let identity = ObservationIdentity {
        frame_sequence: replay_sequence
            .wrapping_mul(1_000_000)
            .wrapping_add(original.frame_sequence),
        payload_index: original.payload_index,
    };
    observation.metadata.observation_id = Some(identity);
    observation.metadata.position_freshness =
        observation
            .metadata
            .position_freshness
            .map(|mut freshness| {
                freshness.identity = identity;
                freshness
            });
    observation.metadata.altitude_freshness =
        observation
            .metadata
            .altitude_freshness
            .map(|mut freshness| {
                freshness.identity = identity;
                freshness
            });
    observation.metadata.velocity_freshness =
        observation
            .metadata
            .velocity_freshness
            .map(|mut freshness| {
                freshness.identity = identity;
                freshness
            });
    observation
}

/// Headless pipeline check: feed the scene, project, print the DisplayTracks,
/// assert the MLAT source tag survives, and exit.
fn run_selftest(scene: Scene) -> ! {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    add_fusion_and_projection(&mut app, scene.mlat_set.clone());

    // Confirm passes (ADS-B + MLAT), then a few MLAT-only passes, mirroring the
    // tier-4 test's warm-up so tracks reach a stable status.
    for pass in 1..=3 {
        push_scene(&mut app, &scene, true, pass);
        app.update();
    }
    for pass in 4..=7 {
        push_scene(&mut app, &scene, false, pass);
        app.update();
    }
    for _ in 0..3 {
        app.update();
    }

    let world = app.world_mut();
    let mut q = world.query::<&DisplayTrack>();
    let tracks: Vec<DisplayTrack> = q.iter(world).cloned().collect();
    let total = tracks.len();
    let mlat: Vec<&DisplayTrack> = tracks
        .iter()
        .filter(|t| t.position_source == Some(PositionSource::Mlat))
        .collect();

    println!("[selftest] projected DisplayTracks: {total}");
    println!("[selftest] mlat-tagged: {}", mlat.len());
    for t in &mlat {
        println!(
            "  mlat icao={} status={:?} filter={} lat={:.3} lon={:.3} alt_ft={:?}",
            t.icao, t.status, t.filter_type, t.latitude, t.longitude, t.altitude_ft
        );
    }

    assert!(total >= 20, "expected many display tracks, got {total}");
    assert!(
        !mlat.is_empty(),
        "expected at least one MLAT-tagged display track"
    );
    for t in &tracks {
        assert!(t.latitude.is_finite() && t.longitude.is_finite());
        assert!(!t.icao.is_empty());
    }
    println!("[selftest] OK");
    std::process::exit(0);
}

/// Run the replicating server: fusion agent + renet transport, ticked ~60 Hz.
fn run_server(ingest: Ingest, port: u16, history_config: HistoryConfig) -> ! {
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins.set(ScheduleRunnerPlugin::run_loop(Duration::from_millis(16))),
        StatesPlugin,
        bevy::log::LogPlugin::default(),
        RepliconPlugins,
        RepliconRenetPlugins,
    ));

    register_replicated(&mut app);

    // MLAT source tagging is a property of the correlated fixture; a raw BEAST
    // feed carries no MLAT type, so live tracks tag as ADS-B.
    let mlat_set = match &ingest {
        Ingest::Fixture(scene) => scene.mlat_set.clone(),
        Ingest::Live(_) => Default::default(),
    };
    let mut fusion_config = FusionConfig::default();
    fusion_config.history = history_config;
    app.insert_resource(fusion_config);
    add_fusion_and_projection(&mut app, mlat_set);
    app.add_systems(
        Update,
        (
            receive_history_requests.after(FusionSet::Lifecycle),
            pump_history_transfers.after(sync_replicated_history),
        ),
    );

    match ingest {
        Ingest::Fixture(scene) => {
            app.insert_resource(ReplayFeed {
                adsb: scene.adsb,
                mlat: scene.mlat,
                timer: Timer::from_seconds(1.0, TimerMode::Repeating),
                primed: false,
                sequence: 0,
            })
            .insert_resource(DiagnosticsTimer(Timer::from_seconds(
                30.0,
                TimerMode::Repeating,
            )))
            .add_systems(Update, feed_observations.before(FusionSet::Drain));
            info!("airjedi-agent starting on udp/{port} (fixture replay)");
        }
        Ingest::Live(addr) => {
            let shared = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            live_ingest::spawn_beast_reader(addr.clone(), shared.clone());
            app.insert_resource(live_ingest::LiveAircraft(shared))
                .init_resource::<live_ingest::LiveFeedDeduper>()
                .insert_resource(LiveFeedTimer(Timer::from_seconds(
                    0.5,
                    TimerMode::Repeating,
                )))
                .insert_resource(DiagnosticsTimer(Timer::from_seconds(
                    30.0,
                    TimerMode::Repeating,
                )))
                .add_systems(Update, feed_live_observations.before(FusionSet::Drain));
            info!("airjedi-agent starting on udp/{port} (live BEAST feed {addr})");
        }
    }

    app.insert_resource(ServerPort(port))
        .insert_resource(ServerPublicAddr(public_addr(port)))
        .add_systems(Startup, setup_server)
        .add_systems(Update, log_diagnostics);

    app.run();
    unreachable!("ScheduleRunnerPlugin loop never returns")
}

fn public_addr(port: u16) -> SocketAddr {
    std::env::var("AIRJEDI_AGENT_PUBLIC_ADDR")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

fn log_diagnostics(
    time: Res<Time>,
    timer: Option<ResMut<DiagnosticsTimer>>,
    buffer: Res<ObservationBuffer>,
    store: Res<TimelineStore>,
    tracks: Query<&Track>,
    displays: Query<(), With<DisplayTrack>>,
    estimates: Query<&DisplayEstimate>,
    contributions: Query<&SensorContributions>,
    entity_map: Res<TrackEntityMap>,
    history: Res<HistoryRecorder>,
    transfers: Res<HistoryTransferServer>,
    live: Option<Res<live_ingest::LiveAircraft>>,
) {
    let Some(mut timer) = timer else {
        return;
    };
    timer.0.tick(time.delta());
    if !timer.0.just_finished() {
        return;
    }

    let live_contacts = live
        .as_ref()
        .and_then(|live| live.0.lock().ok().map(|contacts| contacts.len()));
    let estimate_samples: usize = estimates
        .iter()
        .map(|estimate| estimate.samples.len())
        .sum();
    let sensor_sources: usize = contributions.iter().map(|value| value.sources.len()).sum();
    let store_diag = store.diagnostics();
    let history_diag = history.diagnostics();
    let transfer_diag = transfers.diagnostics();

    info!(
        "agent diag: rss_bytes={:?} live_contacts={live_contacts:?} observation_buffer={} stored_observations={} store_associated={} store_unassociated={} store_track_buckets={} store_seen={} tracks={} display_entities={} entity_map={} estimate_samples={} sensor_sources={} history_tracks={} retained_samples={} retained_sample_bytes={} history_operations={} operation_bytes={} truncation_events={} pending_transfers={} transfer_clients={} selected_transfers={} background_transfers={} snapshot_samples={} snapshot_bytes={} buffered_operations={} retries={} cancellations={} rejected_requests={} revision_gaps={} session_invalidations={} snapshot_truncations={} completed_snapshots={} last_sync_latency_ms={:?}",
        process_rss_bytes(),
        buffer.observations.len(),
        store.total_observation_count(),
        store_diag.associated_observations,
        store_diag.unassociated_observations,
        store_diag.track_buckets,
        store_diag.seen_observations,
        tracks.iter().count(),
        displays.iter().count(),
        entity_map.0.len(),
        estimate_samples,
        sensor_sources,
        history_diag.track_count,
        history_diag.retained_samples,
        history_diag.retained_sample_bytes,
        history_diag.operation_count,
        history_diag.operation_bytes,
        history_diag.truncation_events,
        transfer_diag.pending_transfers,
        transfer_diag.active_clients,
        transfer_diag.selected_transfers,
        transfer_diag.background_transfers,
        transfer_diag.snapshot_samples,
        transfer_diag.snapshot_bytes,
        transfer_diag.buffered_operations,
        transfer_diag.retries,
        transfer_diag.cancellations,
        transfer_diag.rejected_requests,
        transfer_diag.revision_gaps,
        transfer_diag.session_invalidations,
        transfer_diag.snapshot_truncations,
        transfer_diag.completed_snapshots,
        transfer_diag.last_sync_latency_ms,
    );
}

fn process_rss_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let line = status.lines().find(|line| line.starts_with("VmRSS:"))?;
        let kib = line.split_whitespace().nth(1)?.parse::<u64>().ok()?;
        return Some(kib * 1024);
    }

    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Drain the live-feed snapshot into fusion observations on a timer.
fn feed_live_observations(
    time: Res<Time>,
    mut timer: ResMut<LiveFeedTimer>,
    live: Res<live_ingest::LiveAircraft>,
    mut deduper: ResMut<live_ingest::LiveFeedDeduper>,
    mut buffer: ResMut<ObservationBuffer>,
) {
    timer.0.tick(time.delta());
    if !timer.0.just_finished() {
        return;
    }
    if let Ok(contacts) = live.0.lock() {
        deduper.push_fresh_contacts(&contacts, &mut buffer);
    }
}

/// The agent address the probe client connects to.
#[derive(Resource)]
struct ProbeTarget(SocketAddr);

#[derive(Resource, Default)]
struct ProbeMotionStats {
    previous_positions: HashMap<TrackId, (f64, f64)>,
}

/// Run a thin verification client: connect to a running agent, then print the
/// replicated DisplayTracks once per second for `secs` seconds, and exit.
fn run_probe(connect: SocketAddr, secs: u64) -> ! {
    eprintln!("[probe] connecting to agent at {connect} for {secs}s");
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        StatesPlugin,
        bevy::log::LogPlugin::default(),
        RepliconPlugins,
        RepliconRenetPlugins,
    ));
    register_replicated(&mut app);
    app.insert_resource(ProbeTarget(connect));
    app.init_resource::<ProbeMotionStats>();
    app.add_systems(Startup, setup_probe_client);
    // Manual update loop: do run()'s implicit finish/cleanup ourselves.
    app.finish();
    app.cleanup();

    let start = Instant::now();
    let mut next_report = Duration::from_secs(1);
    let deadline = Duration::from_secs(secs);
    loop {
        app.update();
        std::thread::sleep(Duration::from_millis(16));
        if start.elapsed() >= next_report {
            report_probe(&mut app);
            next_report += Duration::from_secs(1);
        }
        if start.elapsed() >= deadline {
            break;
        }
    }
    println!("[probe] final snapshot:");
    report_probe(&mut app);
    std::process::exit(0);
}

fn setup_probe_client(
    mut commands: Commands,
    channels: Res<RepliconChannels>,
    target: Res<ProbeTarget>,
) {
    match create_client(&channels, target.0) {
        Ok((client, transport)) => {
            commands.insert_resource(client);
            commands.insert_resource(transport);
            info!("probe client connecting to {}", target.0);
        }
        Err(e) => error!("failed to start probe client: {e}"),
    }
}

fn report_probe(app: &mut App) {
    let world = app.world_mut();

    let mut tq = world.query::<&DisplayTrack>();
    let tracks: Vec<DisplayTrack> = tq.iter(world).cloned().collect();
    let mlat = tracks
        .iter()
        .filter(|t| t.position_source == Some(PositionSource::Mlat))
        .count();

    let mut eq = world.query::<&DisplayEstimate>();
    let estimates_with_samples = eq.iter(world).filter(|e| !e.samples.is_empty()).count();

    let mut sq = world.query::<&SensorContributions>();
    let sensor_sources: usize = sq.iter(world).map(|c| c.sources.len()).sum();

    let moved_tracks = {
        let mut stats = world.resource_mut::<ProbeMotionStats>();
        let mut moved = 0usize;
        for track in &tracks {
            let key = track.track_id.clone();
            let position = (track.latitude, track.longitude);
            if let Some((prev_lat, prev_lon)) = stats.previous_positions.get(&key) {
                // ~1.1m at equator - avoids floating noise while still detecting
                // real motion.
                let lat_changed = (position.0 - prev_lat).abs() > 1.0e-5;
                let lon_changed = (position.1 - prev_lon).abs() > 1.0e-5;
                if lat_changed || lon_changed {
                    moved = moved.saturating_add(1);
                }
            }
            stats.previous_positions.insert(key, position);
        }
        moved
    };

    println!(
        "[probe] DisplayTracks: {} (mlat {mlat}) | moved since last: {moved_tracks} | estimates w/ samples: {estimates_with_samples} | sensor reports: {sensor_sources}",
        tracks.len(),
    );

    if let Ok(raw_watch) = std::env::var("AIRJEDI_PROBE_WATCH") {
        let watch: Vec<String> = raw_watch
            .split(',')
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(|token| token.to_ascii_uppercase())
            .collect();
        if !watch.is_empty() {
            let now = chrono::Utc::now();
            let mut matched = 0usize;
            for t in &tracks {
                let callsign_upper = t.callsign.as_ref().map(|c| c.trim().to_ascii_uppercase());
                let icao_upper = t.icao.to_ascii_uppercase();
                let hit = watch.iter().any(|needle| {
                    callsign_upper.as_deref() == Some(needle.as_str()) || icao_upper == *needle
                });
                if !hit {
                    continue;
                }

                matched = matched.saturating_add(1);
                let age_s = (now - t.last_seen).num_milliseconds() as f64 / 1000.0;
                println!(
                    "[probe-watch] needle={:?} callsign={:?} icao={} track_id={} status={:?} lat={:.5} lon={:.5} vel_kts={:?} age_s={:.1}",
                    watch,
                    t.callsign,
                    t.icao,
                    t.track_id.0,
                    t.status,
                    t.latitude,
                    t.longitude,
                    t.velocity_kts,
                    age_s,
                );
            }
            if matched == 0 {
                println!("[probe-watch] no tracks matched {:?}", watch);
            }
        }
    }

    for t in tracks
        .iter()
        .filter(|t| t.position_source == Some(PositionSource::Mlat))
    {
        println!(
            "  mlat icao={} status={:?} filter={} lat={:.3} lon={:.3}",
            t.icao, t.status, t.filter_type, t.latitude, t.longitude
        );
    }
}

fn setup_server(
    mut commands: Commands,
    channels: Res<RepliconChannels>,
    port: Res<ServerPort>,
    public_addr: Res<ServerPublicAddr>,
) {
    match create_server(&channels, port.0, public_addr.0) {
        Ok((server, transport)) => {
            commands.insert_resource(server);
            commands.insert_resource(transport);
            info!("airjedi-agent listening for thin clients on udp/{}", port.0);
        }
        Err(e) => {
            error!("failed to start server transport on udp/{}: {e}", port.0);
        }
    }
}

fn feed_observations(
    time: Res<Time>,
    mut feed: ResMut<ReplayFeed>,
    mut buffer: ResMut<ObservationBuffer>,
) {
    feed.timer.tick(time.delta());
    let should_feed = !feed.primed || feed.timer.just_finished();
    if !should_feed {
        return;
    }
    feed.primed = true;
    feed.sequence = feed.sequence.wrapping_add(1);

    for c in &feed.adsb {
        buffer.observations.push(make_replay_observation(
            c,
            SensorKind::AdsbReceiver,
            feed.sequence,
        ));
    }
    for c in &feed.mlat {
        buffer.observations.push(make_replay_observation(
            c,
            SensorKind::MlatNetwork,
            feed.sequence,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use airjedi_fusion::store::observation_key;

    #[test]
    fn replay_sequence_rewrites_observation_identity() {
        let scene = load_scene(&default_fixture_dir()).expect("fixture scene should load");
        let contact = scene
            .adsb
            .first()
            .or_else(|| scene.mlat.first())
            .expect("fixture scene should include at least one contact");

        let first = make_replay_observation(contact, SensorKind::AdsbReceiver, 1);
        let second = make_replay_observation(contact, SensorKind::AdsbReceiver, 2);

        let first_key = observation_key(&first).expect("replay observation should carry identity");
        let second_key =
            observation_key(&second).expect("replay observation should carry identity");

        assert_ne!(
            first_key.identity, second_key.identity,
            "replay sequence must produce unique observation identities across ticks"
        );
    }

    #[test]
    fn fixture_replay_produces_tracks_in_server_like_app() {
        let scene = load_scene(&default_fixture_dir()).expect("fixture scene should load");

        let mut app = App::new();
        app.add_plugins((
            MinimalPlugins,
            StatesPlugin,
            RepliconPlugins,
            RepliconRenetPlugins,
        ));
        register_replicated(&mut app);

        let mut fusion_config = FusionConfig::default();
        fusion_config.history = HistoryConfig::default();
        app.insert_resource(fusion_config);
        add_fusion_and_projection(&mut app, scene.mlat_set.clone());

        app.insert_resource(ReplayFeed {
            adsb: scene.adsb,
            mlat: scene.mlat,
            timer: Timer::from_seconds(0.05, TimerMode::Repeating),
            primed: false,
            sequence: 0,
        })
        .insert_resource(ServerPort(0))
        .insert_resource(ServerPublicAddr(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))))
        .add_systems(Startup, setup_server)
        .add_systems(Update, feed_observations.before(FusionSet::Drain));

        app.finish();
        app.cleanup();

        for _ in 0..300 {
            app.update();
            std::thread::sleep(Duration::from_millis(5));
        }

        let track_count = {
            let world = app.world_mut();
            let mut query = world.query::<&Track>();
            query.iter(world).count()
        };
        let display_count = {
            let world = app.world_mut();
            let mut query = world.query::<&DisplayTrack>();
            query.iter(world).count()
        };
        let recorder = app.world().resource::<HistoryRecorder>();
        let diagnostics = recorder.diagnostics();

        assert!(
            track_count > 0,
            "fixture replay should spawn tracks in server-like app"
        );
        assert!(
            display_count > 0,
            "track projection should spawn replicated DisplayTrack entities"
        );
        assert!(
            diagnostics.track_count > 0,
            "history recorder should observe active tracks"
        );
    }
}
