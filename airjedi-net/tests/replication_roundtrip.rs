//! Proves the design-b thin-mode wire end to end: a server `App` spawns a
//! `Replicated` `DisplayTrack`, a client `App` connects over renet loopback, and
//! the exact component (with its `PositionSource`) arrives in the client `World`.
//!
//! This isolates the transport from fusion - fusion timing is covered by the
//! tier-4 test; here we verify replication + `DisplayTrack` serialization only.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use airjedi_core::{
    AltitudeReference, DisplayHistorySample, DisplayTrack, DisplayTrail, HeadingReference,
    HistoryCoverage, HistorySessionId, PositionSource, TrackId, TrackStatus, VerticalRateReference,
};
use airjedi_net::{create_client, create_server, register_replicated};
use bevy::prelude::*;
use bevy::state::app::StatesPlugin;
use bevy_replicon::prelude::*;
use bevy_replicon_renet::RepliconRenetPlugins;
use chrono::{Duration as ChronoDuration, Utc};

// A distinct port so the test never collides with a running agent (DEFAULT_PORT).
const TEST_PORT: u16 = 5601;
const UPDATE_TEST_PORT: u16 = 5602;
const MATURE_TRAIL_TEST_PORT: u16 = 5604;

#[derive(Resource)]
struct TestPort(u16);

fn sample_track() -> DisplayTrack {
    DisplayTrack {
        track_id: TrackId::new(),
        icao: "ae5e13".to_string(),
        callsign: Some("N123AB".to_string()),
        latitude: 38.1234,
        longitude: -97.5678,
        altitude_ft: Some(30_000),
        position_freshness: None,
        altitude_freshness: None,
        velocity_freshness: None,
        altitude_reference: airjedi_core::AltitudeReference::Barometric,
        heading: Some(270.0),
        heading_reference: airjedi_core::HeadingReference::GroundTrack,
        velocity_kts: Some(420.0),
        airspeed_kts: None,
        vertical_rate: Some(0),
        vertical_rate_reference: airjedi_core::VerticalRateReference::FeetPerMinute,
        roll_angle: None,
        track_angle_rate: None,
        squawk: Some("1200".to_string()),
        is_on_ground: Some(false),
        alert: Some(false),
        emergency: Some(false),
        spi: Some(false),
        last_seen: Utc::now(),
        status: TrackStatus::Confirmed,
        position_source: Some(PositionSource::Mlat),
        h_uncertainty_m: Some(250.0),
        predicting: true,
        filter_type: "IMM".to_string(),
        mode_probabilities: Some(vec![0.7, 0.3]),
        dominant_mode: Some(0),
        observation_count: 12,
        provenance: airjedi_core::DisplayProvenance::default(),
    }
}

fn sample_trail() -> DisplayTrail {
    let timestamp = Utc::now();
    DisplayTrail {
        session_id: HistorySessionId::nil(),
        track_id: TrackId::new(),
        server_time: timestamp,
        history_revision: 7,
        coverage: HistoryCoverage {
            first_seen: Some(timestamp),
            retained_from: Some(timestamp),
            retained_to: Some(timestamp),
            retained_sample_count: 1,
            retained_duration: ChronoDuration::zero(),
            sampling_interval: ChronoDuration::seconds(2),
            truncation_reason: None,
        },
        samples: vec![DisplayHistorySample {
            sample_sequence: 3,
            state_time: timestamp,
            latitude: 38.1234,
            longitude: -97.5678,
            altitude_ft: Some(30_000),
            altitude_reference: AltitudeReference::Barometric,
            ground_speed_kts: Some(420.0),
            heading: Some(270.0),
            heading_reference: HeadingReference::GroundTrack,
            vertical_rate: Some(0),
            vertical_rate_reference: VerticalRateReference::FeetPerMinute,
            position_source: Some(PositionSource::Mlat),
            status: TrackStatus::Confirmed,
            estimated: false,
            provenance: airjedi_core::DisplayProvenance::default(),
            segment_id: 0,
            break_reason: None,
        }],
        preview_window: ChronoDuration::minutes(5),
        preview_truncated: false,
        sample_sequence_start: Some(3),
        sample_sequence_end: Some(3),
    }
}

fn base_app() -> App {
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        StatesPlugin,
        RepliconPlugins,
        RepliconRenetPlugins,
    ));
    register_replicated(&mut app);
    app
}

fn setup_server(mut commands: Commands, channels: Res<RepliconChannels>, port: Res<TestPort>) {
    let (server, transport) = create_server(
        &channels,
        port.0,
        SocketAddr::from((Ipv4Addr::LOCALHOST, port.0)),
    )
    .expect("server transport should start");
    commands.insert_resource(server);
    commands.insert_resource(transport);
    commands.spawn((Replicated, sample_track(), sample_trail()));
}

fn setup_client(mut commands: Commands, channels: Res<RepliconChannels>, port: Res<TestPort>) {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port.0));
    let (client, transport) =
        create_client(&channels, addr).expect("client transport should start");
    commands.insert_resource(client);
    commands.insert_resource(transport);
}

#[derive(Resource, Default)]
struct ChangedTrackSamples(Vec<f64>);

fn record_changed_tracks(
    changed: Query<&DisplayTrack, Changed<DisplayTrack>>,
    mut samples: ResMut<ChangedTrackSamples>,
) {
    for track in &changed {
        samples.0.push(track.latitude);
    }
}

#[test]
fn display_track_replicates_agent_to_client() {
    let mut server = base_app();
    server.insert_resource(TestPort(TEST_PORT));
    server.add_systems(Startup, setup_server);
    // Driving an App with update() by hand skips run()'s implicit finish/cleanup,
    // which is where plugins (incl. replicon channel setup) complete. Do it here
    // so the RenetServer is built with the full channel set.
    server.finish();
    server.cleanup();

    let mut client = base_app();
    client.insert_resource(TestPort(TEST_PORT));
    client.add_systems(Startup, setup_client);
    client.finish();
    client.cleanup();

    // Pump both apps over real localhost UDP until the client receives the track
    // (netcode handshake + replication), or time out.
    let mut received = 0usize;
    for _ in 0..800 {
        server.update();
        client.update();
        std::thread::sleep(Duration::from_millis(8));
        received = client
            .world_mut()
            .query::<&DisplayTrack>()
            .iter(client.world())
            .count();
        if received >= 1 {
            break;
        }
    }

    assert!(
        received >= 1,
        "client never received the replicated DisplayTrack"
    );

    let world = client.world_mut();
    let mut q = world.query::<&DisplayTrack>();
    let dt = q
        .iter(world)
        .next()
        .expect("replicated DisplayTrack present");
    assert_eq!(dt.icao, "ae5e13", "icao should round-trip");
    assert_eq!(
        dt.position_source,
        Some(PositionSource::Mlat),
        "position source should round-trip across the wire"
    );
    assert_eq!(dt.status, TrackStatus::Confirmed);
    assert_eq!(dt.filter_type, "IMM");
    assert!((dt.latitude - 38.1234).abs() < 1e-9);

    let world = client.world_mut();
    let mut trail_query = world.query::<&DisplayTrail>();
    let trail = trail_query
        .iter(world)
        .next()
        .expect("replicated DisplayTrail present");
    assert_eq!(trail.history_revision, 7);
    assert_eq!(trail.samples[0].sample_sequence, 3);
    assert_eq!(trail.samples[0].state_time, trail.server_time);
}

#[test]
fn display_track_updates_replicate_after_initial_spawn() {
    let mut server = base_app();
    server.insert_resource(TestPort(UPDATE_TEST_PORT));
    server.add_systems(Startup, setup_server);
    server.finish();
    server.cleanup();

    let mut client = base_app();
    client.insert_resource(TestPort(UPDATE_TEST_PORT));
    client.add_systems(Startup, setup_client);
    client.init_resource::<ChangedTrackSamples>();
    client.add_systems(Update, record_changed_tracks);
    client.finish();
    client.cleanup();

    // Wait for initial spawn replication.
    let mut initial_received = false;
    for _ in 0..800 {
        server.update();
        client.update();
        std::thread::sleep(Duration::from_millis(8));
        let received = client
            .world_mut()
            .query::<&DisplayTrack>()
            .iter(client.world())
            .count();
        if received >= 1 {
            initial_received = true;
            break;
        }
    }
    assert!(
        initial_received,
        "client never received initial replicated DisplayTrack"
    );

    // Mutate the authoritative server component in-place.
    {
        let world = server.world_mut();
        let mut q = world.query::<&mut DisplayTrack>();
        let mut dt = q
            .iter_mut(world)
            .next()
            .expect("server replicated DisplayTrack missing");
        dt.latitude = 40.25;
        dt.longitude = -98.75;
        dt.velocity_kts = Some(515.0);
    }

    // Wait for the updated state to reach the client.
    let mut updated = false;
    for _ in 0..800 {
        server.update();
        client.update();
        std::thread::sleep(Duration::from_millis(8));

        let world = client.world_mut();
        let mut q = world.query::<&DisplayTrack>();
        if let Some(dt) = q.iter(world).next() {
            let location_matches =
                (dt.latitude - 40.25).abs() < 1e-9 && (dt.longitude - (-98.75)).abs() < 1e-9;
            if location_matches && dt.velocity_kts == Some(515.0) {
                updated = true;
                break;
            }
        }
    }

    assert!(
        updated,
        "client never received replicated DisplayTrack updates"
    );

    let changed_samples = &client.world().resource::<ChangedTrackSamples>().0;
    assert!(
        changed_samples
            .iter()
            .any(|lat| (*lat - 40.25).abs() < 1e-9),
        "replicon-applied component updates should satisfy Changed<DisplayTrack> on the client"
    );
}

#[test]
fn mature_trail_updates_do_not_starve_live_track_updates_and_late_joiners_get_latest_trail() {
    use airjedi_core::{
        DisplayProvenance, DisplayValueSource, FieldFreshness, FieldProvenance, RawOverride,
    };

    let mut server = base_app();
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, MATURE_TRAIL_TEST_PORT));
    let (network, transport) = create_server(
        server.world().resource::<RepliconChannels>(),
        addr.port(),
        addr,
    )
    .expect("server transport should start");
    server.insert_resource(network).insert_resource(transport);
    server.finish();
    server.cleanup();

    let mut track = sample_track();
    let mut trail = sample_trail();
    trail.track_id = track.track_id.clone();
    trail.samples = (0..150)
        .map(|i| {
            let mut s = trail.samples[0].clone();
            s.sample_sequence = i as u64;
            s.state_time = track.last_seen - ChronoDuration::seconds(2 * (150 - i) as i64);
            let field = FieldProvenance {
                source: DisplayValueSource::RawObservation,
                freshness: FieldFreshness::Fresh,
                raw_override: RawOverride::Applied,
                observation_time: Some(s.state_time),
                receipt_time: Some(s.state_time),
                sensor_id: Some("adsb:live".to_string()),
                ..FieldProvenance::unknown()
            };
            s.provenance = DisplayProvenance {
                position: field.clone(),
                altitude: field.clone(),
                ground_speed: field.clone(),
                heading: field.clone(),
                vertical_rate: field,
                ..DisplayProvenance::default()
            };
            s
        })
        .collect();
    trail.coverage.retained_sample_count = 150;
    let server_entity = server
        .world_mut()
        .spawn((Replicated, track.clone(), trail.clone()))
        .id();

    let mut first_client = base_app();
    let (c1, t1) =
        create_client(first_client.world().resource::<RepliconChannels>(), addr).unwrap();
    first_client.insert_resource(c1).insert_resource(t1);
    first_client.finish();
    first_client.cleanup();

    // Wait for initial mature track + 150-sample trail on first client.
    let mut initial_arrived = false;
    for _ in 0..400 {
        server.update();
        first_client.update();
        std::thread::sleep(Duration::from_millis(8));
        if first_client
            .world_mut()
            .query::<&DisplayTrail>()
            .iter(first_client.world())
            .any(|t| t.track_id == track.track_id && t.samples.len() == 150)
        {
            initial_arrived = true;
            break;
        }
    }
    assert!(initial_arrived, "initial mature trail must arrive on connect");

    // Mutate both DisplayTrack and DisplayTrail on the server entity.
    track.latitude = 41.5;
    track.last_seen += ChronoDuration::seconds(2);
    trail.history_revision += 1;
    trail.server_time = track.last_seen;
    server
        .world_mut()
        .entity_mut(server_entity)
        .insert((track.clone(), trail.clone()));

    let mut track_updated = false;
    for _ in 0..250 {
        server.update();
        first_client.update();
        std::thread::sleep(Duration::from_millis(8));
        if first_client
            .world_mut()
            .query::<&DisplayTrack>()
            .iter(first_client.world())
            .any(|dt| dt.track_id == track.track_id && (dt.latitude - 41.5).abs() < 1e-9)
        {
            track_updated = true;
            break;
        }
    }
    assert!(
        track_updated,
        "live DisplayTrack updates must still arrive after mature DisplayTrail mutations"
    );

    // A second late-joining client connecting after the update must still
    // receive the latest DisplayTrail revision from the server.
    let mut second_client = base_app();
    let (c2, t2) =
        create_client(second_client.world().resource::<RepliconChannels>(), addr).unwrap();
    second_client.insert_resource(c2).insert_resource(t2);
    second_client.finish();
    second_client.cleanup();

    let mut late_joiner_got_latest_trail = false;
    for _ in 0..400 {
        server.update();
        first_client.update();
        second_client.update();
        std::thread::sleep(Duration::from_millis(8));
        if second_client
            .world_mut()
            .query::<&DisplayTrail>()
            .iter(second_client.world())
            .any(|t| {
                t.track_id == track.track_id
                    && t.history_revision == trail.history_revision
                    && t.samples.len() == 150
            })
        {
            late_joiner_got_latest_trail = true;
            break;
        }
    }
    assert!(
        late_joiner_got_latest_trail,
        "late-joining clients must receive the latest DisplayTrail revision"
    );
}
