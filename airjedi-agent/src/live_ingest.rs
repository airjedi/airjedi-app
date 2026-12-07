//! Live BEAST ingest for the agent.
//!
//! A background thread connects to a dump1090/readsb BEAST feed (port 30005),
//! decodes it with the same adsb-client path the fixture replay uses, and keeps
//! a shared snapshot of positioned contacts. A Bevy system (in `main`) drains
//! that snapshot into fusion observations. Reconnects automatically on error so
//! the agent survives feed hiccups.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use adsb_client::{BeastFramer, Decoder, Framer, Rs1090Decoder, TrackerConfig};
use airjedi_core::ObservationIdentity;
use airjedi_fusion::sensor::SensorKind;
use airjedi_fusion::systems::ObservationBuffer;
use bevy::prelude::*;
use chrono::Utc;

use crate::ingest::{make_observation, Contact, RECEIVER_LAT, RECEIVER_LON};

/// Latest positioned contacts from the live feed, updated by the reader thread.
#[derive(Resource, Clone, Default)]
pub struct LiveAircraft(pub Arc<Mutex<Vec<Contact>>>);

/// Tracks the last observation identity emitted per active ICAO so unchanged
/// cached contacts are not re-ingested after `TimelineStore` evicts them at
/// `hot_retention` (60s) while `AircraftTracker` still retains the aircraft
/// (120s timeout).
#[derive(Resource, Default, Debug)]
pub struct LiveFeedDeduper {
    last_emitted: HashMap<u32, ObservationIdentity>,
}

impl LiveFeedDeduper {
    /// Push only contacts whose observation identity changed since the last
    /// poll, and prune entries for aircraft no longer present in `contacts`.
    pub fn push_fresh_contacts(&mut self, contacts: &[Contact], buffer: &mut ObservationBuffer) {
        let mut active = HashSet::with_capacity(contacts.len());
        for c in contacts {
            active.insert(c.icao);
            let obs = make_observation(c, SensorKind::AdsbReceiver);
            if let Some(id) = obs.metadata.observation_id {
                if self.last_emitted.get(&c.icao) == Some(&id) {
                    continue;
                }
                self.last_emitted.insert(c.icao, id);
            }
            buffer.observations.push(obs);
        }
        self.last_emitted.retain(|icao, _| active.contains(icao));
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.last_emitted.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.last_emitted.is_empty()
    }
}

/// Extract positioned contacts from an `AircraftTracker` snapshot.
#[must_use]
pub fn snapshot_contacts(tracker: &adsb_client::AircraftTracker) -> Vec<Contact> {
    tracker
        .get_aircraft()
        .iter()
        .filter_map(|a| {
            let (lat, lon) = (a.latitude?, a.longitude?);
            Some(Contact {
                icao: a.icao.0,
                lat,
                lon,
                alt_ft: a.altitude,
                track: a.track,
                vel_kts: a.velocity,
                vertical_rate: a.vertical_rate,
                airspeed_kts: a.airspeed,
                callsign: a.callsign.clone(),
                squawk: a.squawk.clone(),
                is_on_ground: a.is_on_ground,
                alert: a.alert,
                emergency: a.emergency,
                spi: a.spi,
                roll_angle: a.roll_angle.map(|v| v as f32),
                track_angle_rate: a.track_angle_rate.map(|v| v as f32),
                observation_time: a
                    .position_observation_time
                    .unwrap_or(a.last_observation_time),
                receipt_time: a.last_seen,
                time_source: a.position_time_source.unwrap_or(a.last_time_source),
                observation_id: a.position_observation_id.unwrap_or(a.last_observation_id),
                position_freshness: a.position_freshness,
                altitude_freshness: a.altitude_freshness,
                velocity_freshness: a.velocity_freshness,
            })
        })
        .collect()
}

/// Spawn the reader thread. `addr` is `host:port` for a BEAST feed.
pub fn spawn_beast_reader(addr: String, shared: Arc<Mutex<Vec<Contact>>>) {
    std::thread::spawn(move || {
        loop {
            match TcpStream::connect(&addr) {
                Ok(stream) => {
                    info!("live ingest connected to {addr}");
                    run_reader(stream, &shared);
                    warn!("live ingest disconnected from {addr}; reconnecting in 3s");
                }
                Err(e) => {
                    warn!("live ingest connect to {addr} failed: {e}; retrying in 3s");
                }
            }
            // Drop stale contacts while disconnected so the client doesn't show ghosts.
            if let Ok(mut guard) = shared.lock() {
                guard.clear();
            }
            std::thread::sleep(Duration::from_secs(3));
        }
    });
}

/// Read+decode until the stream ends or errors, refreshing `shared` ~2 Hz.
fn run_reader(mut stream: TcpStream, shared: &Arc<Mutex<Vec<Contact>>>) {
    let mut framer = BeastFramer::new();
    let mut decoder = Rs1090Decoder::new();
    decoder.set_reference_position(RECEIVER_LAT, RECEIVER_LON);
    let mut tracker = adsb_client::AircraftTracker::new(TrackerConfig {
        center: Some((RECEIVER_LAT, RECEIVER_LON)),
        max_distance_miles: 450.0,
        aircraft_timeout_secs: 120,
        // History is owned authoritatively by `airjedi_fusion::HistoryRecorder`;
        // the live reader never reads `Aircraft::position_history`.
        position_history_secs: 0,
        event_channel_capacity: 1024,
    });

    let mut buf = [0u8; 8192];
    let mut last_snapshot = Instant::now();
    let mut last_log = Instant::now();
    let mut last_cleanup = Instant::now();
    let mut frames: u64 = 0;
    let mut msgs: u64 = 0;
    let mut bytes: u64 = 0;
    loop {
        let n = match stream.read(&mut buf) {
            Ok(0) => return, // clean EOF
            Ok(n) => n,
            Err(_) => return, // treat any error as disconnect -> reconnect
        };
        bytes += n as u64;
        framer.feed(&buf[..n]);
        while let Some(frame) = framer.next_frame() {
            frames += 1;
            let receipt_time = Utc::now();
            for msg in decoder.decode_at(&frame, receipt_time) {
                msgs += 1;
                tracker.process_decoded_message(msg);
            }
        }
        if last_cleanup.elapsed() >= Duration::from_secs(5) {
            tracker.cleanup_stale();
            last_cleanup = Instant::now();
        }
        if last_log.elapsed() >= Duration::from_secs(30) {
            info!(
                "live ingest diag: bytes={bytes} frames={frames} msgs={msgs} aircraft={} positioned={} position_history={} known_icao={} decoder_states={}",
                tracker.len(),
                tracker.positioned_len(),
                tracker.position_history_len(),
                decoder.known_icao_len(),
                decoder.aircraft_state_len(),
            );
            last_log = Instant::now();
        }
        if last_snapshot.elapsed() >= Duration::from_millis(500) {
            let contacts = snapshot_contacts(&tracker);
            if let Ok(mut guard) = shared.lock() {
                *guard = contacts;
            }
            last_snapshot = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use airjedi_core::{ObservationFreshness, TimeSourceQuality};
    use chrono::DateTime;

    fn sample_contact(icao: u32, frame_sequence: u64) -> Contact {
        let t = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let identity = ObservationIdentity {
            frame_sequence,
            payload_index: 0,
        };
        let freshness = ObservationFreshness {
            observation_time: t,
            receipt_time: t,
            time_source: TimeSourceQuality::ReceiverClock,
            identity,
        };
        Contact {
            icao,
            lat: 37.5,
            lon: -97.3,
            alt_ft: Some(30_000),
            track: Some(90.0),
            vel_kts: Some(400.0),
            vertical_rate: None,
            airspeed_kts: None,
            callsign: None,
            squawk: None,
            is_on_ground: Some(false),
            alert: None,
            emergency: None,
            spi: None,
            roll_angle: None,
            track_angle_rate: None,
            observation_time: t,
            receipt_time: t,
            time_source: TimeSourceQuality::ReceiverClock,
            observation_id: identity,
            position_freshness: Some(freshness),
            altitude_freshness: Some(freshness),
            velocity_freshness: Some(freshness),
        }
    }

    #[test]
    fn live_feed_deduper_skips_unchanged_contacts_and_prunes_departed() {
        let mut deduper = LiveFeedDeduper::default();
        let mut buffer = ObservationBuffer::default();
        let c1 = sample_contact(0xA1B2C3, 10);

        deduper.push_fresh_contacts(std::slice::from_ref(&c1), &mut buffer);
        assert_eq!(buffer.observations.len(), 1);
        assert_eq!(deduper.len(), 1);

        // Same contact polled again (even after TimelineStore eviction) is skipped.
        buffer.observations.clear();
        deduper.push_fresh_contacts(std::slice::from_ref(&c1), &mut buffer);
        assert!(buffer.observations.is_empty());

        // New observation identity is emitted.
        let c2 = sample_contact(0xA1B2C3, 11);
        deduper.push_fresh_contacts(&[c2], &mut buffer);
        assert_eq!(buffer.observations.len(), 1);

        // Departed aircraft is pruned from deduper state.
        buffer.observations.clear();
        deduper.push_fresh_contacts(&[], &mut buffer);
        assert!(deduper.is_empty());
    }
}
