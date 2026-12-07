//! Deterministic local memory profiler and leak reproducer for `airjedi-agent`.
//!
//! Runs two scenarios under a counting `GlobalAlloc` so live heap bytes, peak
//! heap bytes, allocation counts, and internal store/tracker counters can be
//! measured in seconds without needing a live cluster or 30-hour soak:
//!
//! 1. **Real BEAST capture replay (`beast_30005_20260902_mlat.bin.gz`)** at
//!    simulated real-time wall-clock pace (0.5s ticks across ~30 minutes of
//!    captured readsb traffic, followed by 5 minutes of silence so all tracks
//!    expire). Reproduces the exact `readsb` startup `type=0x31 ts=0x0` burst
//!    seen on `wopr`.
//! 2. **Multi-hour synthetic track churn** (500 distinct aircraft flying and
//!    departing over ~10 simulated hours) to expose per-departed-track and
//!    long-horizon decoder/store leaks independent of clock jumps.
//!
//! Usage:
//!   cargo run -p airjedi-agent --example memory_profile
//!   cargo run -p airjedi-agent --example memory_profile -- --assert-bounded

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use adsb_client::{
    AircraftTracker, BeastFramer, Decoder, Frame, FrameType, Framer, Rs1090Decoder, TrackerConfig,
};
use airjedi_agent::ingest::{default_fixture_dir, make_observation, Contact, RECEIVER_LAT, RECEIVER_LON};
use airjedi_agent::live_ingest::{snapshot_contacts, LiveFeedDeduper};
use airjedi_agent::replicate_tracks::{
    sync_replicated_history, sync_replicated_tracks, MlatSet, TrackEntityMap,
};
use airjedi_core::{DisplayTrack, ObservationFreshness, ObservationIdentity, TimeSourceQuality};
use airjedi_fusion::sensor::SensorKind;
use airjedi_fusion::systems::{FusionSet, ObservationBuffer};
use airjedi_fusion::{
    FusionClock, FusionConfig, FusionPlugin, HistoryConfig, HistoryRecorder, TimelineStore, Track,
};
use bevy::prelude::*;
use chrono::{DateTime, Duration as ChronoDuration, Utc};

struct TrackingAllocator;

static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_BYTES: AtomicUsize = AtomicUsize::new(0);
static LIVE_ALLOCS: AtomicUsize = AtomicUsize::new(0);
static TOTAL_ALLOCS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for TrackingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let live = LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK_BYTES.fetch_max(live, Ordering::Relaxed);
            LIVE_ALLOCS.fetch_add(1, Ordering::Relaxed);
            TOTAL_ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        LIVE_ALLOCS.fetch_sub(1, Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            if new_size >= layout.size() {
                let diff = new_size - layout.size();
                let live = LIVE_BYTES.fetch_add(diff, Ordering::Relaxed) + diff;
                PEAK_BYTES.fetch_max(live, Ordering::Relaxed);
            } else {
                let diff = layout.size() - new_size;
                LIVE_BYTES.fetch_sub(diff, Ordering::Relaxed);
            }
            TOTAL_ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        new_ptr
    }
}

#[global_allocator]
static ALLOC: TrackingAllocator = TrackingAllocator;

fn heap_stats() -> (usize, usize, usize) {
    (
        LIVE_BYTES.load(Ordering::Relaxed),
        PEAK_BYTES.load(Ordering::Relaxed),
        LIVE_ALLOCS.load(Ordering::Relaxed),
    )
}

fn build_headless_agent_app(start_time: DateTime<Utc>) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);

    let mut config = FusionConfig::default();
    config.history = HistoryConfig::default();
    app.insert_resource(config);
    app.add_plugins(FusionPlugin)
        .insert_resource(FusionClock::fixed(start_time))
        .init_resource::<TrackEntityMap>()
        .init_resource::<MlatSet>()
        .add_systems(
            Update,
            (
                sync_replicated_tracks.after(FusionSet::Lifecycle),
                sync_replicated_history.after(sync_replicated_tracks),
            ),
        );
    app.finish();
    app.cleanup();
    app
}

fn load_beast_frames() -> Vec<(f64, Frame)> {
    let path = default_fixture_dir().join("beast_30005_20260902_mlat.bin.gz");
    let file = std::fs::File::open(&path)
        .unwrap_or_else(|e| panic!("open fixture {}: {e}", path.display()));
    let mut gz = flate2::read::GzDecoder::new(file);
    let mut raw = Vec::new();
    gz.read_to_end(&mut raw).expect("gunzip fixture");

    let mut framer = BeastFramer::new();
    framer.feed(&raw);

    // Assign each frame a monotonic arrival offset in seconds using the first
    // non-zero Mode-S timestamp as t=0, while preserving the raw frames
    // (including the initial 5 type=0x31 ts=0x0 readsb frames) untouched.
    let mut frames = Vec::new();
    let mut base_tick: Option<u64> = None;
    let mut last_offset_s = 0.0f64;
    while let Some(frame) = framer.next_frame() {
        let offset_s = match (frame.frame_type, frame.timestamp) {
            (FrameType::ModeSShort | FrameType::ModeSLong, Some(ts)) if ts > 0 => {
                let base = *base_tick.get_or_insert(ts);
                let delta = ts.wrapping_sub(base) & ((1u64 << 48) - 1);
                let secs = delta as f64 / 12_000_000.0;
                last_offset_s = secs;
                secs
            }
            _ => last_offset_s,
        };
        frames.push((offset_s, frame));
    }
    frames
}

fn run_beast_replay_profile(assert_bounded: bool) -> bool {
    println!("=== Scenario A: Real readsb BEAST capture replay (30m live + 5m quiet) ===");
    let frames = load_beast_frames();
    let duration_s = frames.last().map_or(0.0, |(t, _)| *t);
    println!(
        "Loaded {} frames spanning {:.1}s of real readsb traffic",
        frames.len(),
        duration_s
    );

    let start_time = DateTime::from_timestamp(1_765_000_000, 0).unwrap();
    let mut app = build_headless_agent_app(start_time);

    let mut decoder = Rs1090Decoder::new();
    decoder.set_reference_position(RECEIVER_LAT, RECEIVER_LON);
    let mut tracker = AircraftTracker::new(TrackerConfig {
        center: Some((RECEIVER_LAT, RECEIVER_LON)),
        max_distance_miles: 450.0,
        aircraft_timeout_secs: 120,
        position_history_secs: 0,
        event_channel_capacity: 1024,
    });
    let mut deduper = LiveFeedDeduper::default();

    println!(
        "{:>7} {:>10} {:>10} {:>10} {:>7} {:>7} {:>6} {:>7} {:>8} {:>9} {:>9}",
        "sim_s",
        "heap_kb",
        "peak_kb",
        "stored_obs",
        "buckets",
        "seen",
        "tracks",
        "disp",
        "pos_hist",
        "ret_samp",
        "hist_ops"
    );

    let mut frame_idx = 0usize;
    let total_sim_s = duration_s.ceil() as i64 + 300; // +5m quiet cooldown
    let step_ms = 500i64;
    let mut next_cleanup_ms = 5_000i64;
    let mut next_report_ms = 60_000i64;
    let mut peak_stored_obs = 0usize;
    let mut peak_pos_hist = 0usize;

    let mut sim_ms = 0i64;
    while sim_ms <= total_sim_s * 1000 {
        let now = start_time + ChronoDuration::milliseconds(sim_ms);
        let sim_s_f = sim_ms as f64 / 1000.0;

        while frame_idx < frames.len() && frames[frame_idx].0 <= sim_s_f {
            let (frame_s, ref frame) = frames[frame_idx];
            let receipt = start_time + ChronoDuration::microseconds((frame_s * 1_000_000.0) as i64);
            for msg in decoder.decode_at(frame, receipt) {
                tracker.process_decoded_message(msg);
            }
            frame_idx += 1;
        }

        if sim_ms >= next_cleanup_ms {
            tracker.cleanup_stale_at(now);
            next_cleanup_ms += 5_000;
        }

        let contacts = snapshot_contacts(&tracker);
        {
            let mut buffer = app.world_mut().resource_mut::<ObservationBuffer>();
            deduper.push_fresh_contacts(&contacts, &mut buffer);
        }
        app.world_mut()
            .resource_mut::<FusionClock>()
            .advance_to(now, step_ms as f64 / 1000.0);
        app.update();

        let stored_obs = app
            .world()
            .resource::<TimelineStore>()
            .total_observation_count();
        peak_stored_obs = peak_stored_obs.max(stored_obs);
        peak_pos_hist = peak_pos_hist.max(tracker.position_history_len());

        if sim_ms >= next_report_ms {
            let (live_b, peak_b, _) = heap_stats();
            let store_diag = app.world().resource::<TimelineStore>().diagnostics();
            let tracks = {
                let w = app.world_mut();
                w.query::<&Track>().iter(w).count()
            };
            let displays = {
                let w = app.world_mut();
                w.query::<&DisplayTrack>().iter(w).count()
            };
            let hist = app.world().resource::<HistoryRecorder>().diagnostics();
            println!(
                "{:>7} {:>10} {:>10} {:>10} {:>7} {:>7} {:>6} {:>7} {:>8} {:>9} {:>9}",
                sim_ms / 1000,
                live_b / 1024,
                peak_b / 1024,
                stored_obs,
                store_diag.track_buckets,
                store_diag.seen_observations,
                tracks,
                displays,
                tracker.position_history_len(),
                hist.retained_samples,
                hist.operation_count,
            );
            next_report_ms += 180_000;
        }

        sim_ms += step_ms;
    }

    let final_store = app.world().resource::<TimelineStore>().diagnostics();
    let final_stored_obs = app
        .world()
        .resource::<TimelineStore>()
        .total_observation_count();
    let final_tracks = {
        let w = app.world_mut();
        w.query::<&Track>().iter(w).count()
    };
    let (final_heap_b, _, _) = heap_stats();
    println!(
        "Scenario A summary: peak_stored_obs={peak_stored_obs} final_stored_obs={final_stored_obs} final_buckets={} final_seen={} final_tracks={final_tracks} peak_pos_hist={peak_pos_hist} final_heap_kb={}",
        final_store.track_buckets,
        final_store.seen_observations,
        final_heap_b / 1024
    );

    let ok = final_tracks == 0
        && final_stored_obs == 0
        && final_store.track_buckets == 0
        && final_store.seen_observations == 0
        && peak_pos_hist == 0
        && peak_stored_obs <= 4_000;
    if assert_bounded && !ok {
        eprintln!(
            "FAIL Scenario A: expected final_tracks==0, final_stored_obs==0, final_buckets==0, final_seen==0, peak_pos_hist==0, peak_stored_obs<=4000; got tracks={final_tracks} final_obs={final_stored_obs} buckets={} seen={} peak_pos_hist={peak_pos_hist} peak_obs={peak_stored_obs}",
            final_store.track_buckets,
            final_store.seen_observations,
        );
    }
    ok
}

fn run_track_churn_profile(assert_bounded: bool) -> bool {
    println!("\n=== Scenario B: 10-hour synthetic track churn (500 departed tracks) ===");
    let start_time = DateTime::from_timestamp(1_765_100_000, 0).unwrap();
    let mut app = build_headless_agent_app(start_time);

    let mut now = start_time;
    let mut seq = 1u64;
    let mut heap_after_200 = 0usize;
    let mut heap_after_500 = 0usize;

    // 500 sequential flights (batches of 5 concurrent aircraft, each active 60s,
    // followed by 240s gap so tracks go Coasting -> Lost -> despawned).
    // By batch 39 (200 departed tracks), the bounded 4,096-entry HistoryRecorder
    // operation log is already saturated; comparing batch 39 -> batch 99 isolates
    // true steady-state per-track retention leaks.
    for batch in 0..100u32 {
        for tick in 0..60u32 {
            now += ChronoDuration::seconds(1);
            {
                let mut buffer = app.world_mut().resource_mut::<ObservationBuffer>();
                for slot in 0..5u32 {
                    let icao = 0xA00000 + batch * 5 + slot;
                    seq += 1;
                    let freshness = ObservationFreshness {
                        observation_time: now,
                        receipt_time: now,
                        time_source: TimeSourceQuality::ReceiverClock,
                        identity: ObservationIdentity {
                            frame_sequence: seq,
                            payload_index: 0,
                        },
                    };
                    let c = Contact {
                        icao,
                        lat: 37.5 + f64::from(slot) * 0.1 + f64::from(tick) * 0.0005,
                        lon: -97.3 + f64::from(tick) * 0.0005,
                        alt_ft: Some(30_000),
                        track: Some(45.0),
                        vel_kts: Some(420.0),
                        vertical_rate: Some(0),
                        airspeed_kts: None,
                        callsign: Some(format!("TST{batch:02}{slot}")),
                        squawk: Some("1200".to_string()),
                        is_on_ground: Some(false),
                        alert: Some(false),
                        emergency: Some(false),
                        spi: Some(false),
                        roll_angle: None,
                        track_angle_rate: None,
                        observation_time: now,
                        receipt_time: now,
                        time_source: TimeSourceQuality::ReceiverClock,
                        observation_id: freshness.identity,
                        position_freshness: Some(freshness),
                        altitude_freshness: Some(freshness),
                        velocity_freshness: Some(freshness),
                    };
                    buffer
                        .observations
                        .push(make_observation(&c, SensorKind::AdsbReceiver));
                }
            }
            app.world_mut()
                .resource_mut::<FusionClock>()
                .advance_to(now, 1.0);
            app.update();
        }

        // Advance 240s in 5s steps so FixedWing tracks (15+60+120=195s) expire & despawn.
        for _ in 0..48 {
            now += ChronoDuration::seconds(5);
            app.world_mut()
                .resource_mut::<FusionClock>()
                .advance_to(now, 5.0);
            app.update();
        }

        if batch == 39 || batch == 99 {
            let live_b = heap_stats().0;
            let store_diag = app.world().resource::<TimelineStore>().diagnostics();
            let hist = app.world().resource::<HistoryRecorder>().diagnostics();
            let departed = (batch + 1) * 5;
            println!(
                "After {departed:3} departed tracks: heap_kb={} stored_obs={} buckets={} seen={} hist_ops={} hist_op_kb={}",
                live_b / 1024,
                store_diag.associated_observations + store_diag.unassociated_observations,
                store_diag.track_buckets,
                store_diag.seen_observations,
                hist.operation_count,
                hist.operation_bytes / 1024,
            );
            if batch == 39 {
                heap_after_200 = live_b;
            } else {
                heap_after_500 = live_b;
            }
        }
    }

    let growth_kb = heap_after_500.saturating_sub(heap_after_200) / 1024;
    println!("Scenario B steady-state heap growth (200 -> 500 departed tracks): +{growth_kb} KB");
    let ok = growth_kb < 256;
    if assert_bounded && !ok {
        eprintln!(
            "FAIL Scenario B: heap grew by +{growth_kb} KB across 300 steady-state departed tracks (expected < 256 KB)"
        );
    }
    let _ = Duration::from_secs(0);
    ok
}

fn main() {
    let assert_bounded = std::env::args().any(|a| a == "--assert-bounded");
    let a_ok = run_beast_replay_profile(assert_bounded);
    let b_ok = run_track_churn_profile(assert_bounded);
    if assert_bounded && !(a_ok && b_ok) {
        std::process::exit(1);
    }
}
