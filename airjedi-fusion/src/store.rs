use crate::prelude_imports::*;
use crate::sensor::SensorObservation;
use crate::types::{TargetId, Timestamp, TrackId};
use airjedi_core::ObservationIdentity;
use std::collections::{HashMap, VecDeque};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct StoredObservation {
    pub observation: SensorObservation,
    pub associated_track: Option<TrackId>,
    pub store_index: usize,
}

/// Source-aware identity used to consume one decoded report exactly once.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ObservationKey {
    pub source_id: String,
    pub identity: ObservationIdentity,
}

#[must_use]
pub fn observation_key(observation: &SensorObservation) -> Option<ObservationKey> {
    observation
        .metadata
        .observation_id
        .map(|identity| ObservationKey {
            source_id: observation.sensor_id.id.clone(),
            identity,
        })
}

#[derive(Clone, Debug)]
pub struct StoreConfig {
    pub hot_retention: Duration,
    pub max_observations_per_track: usize,
    pub max_total_observations: usize,
}

impl Default for StoreConfig {
    fn default() -> Self {
        Self {
            hot_retention: Duration::from_secs(60),
            max_observations_per_track: 1000,
            max_total_observations: 50_000,
        }
    }
}

/// Bounded diagnostic counters for [`TimelineStore`] memory accounting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TimelineStoreDiagnostics {
    pub associated_observations: usize,
    pub unassociated_observations: usize,
    pub track_buckets: usize,
    pub seen_observations: usize,
}

fn is_observation_expired(observation: &SensorObservation, cutoff: Timestamp) -> bool {
    observation.timestamp < cutoff || observation.receipt_time < cutoff
}

#[derive(Debug, Resource)]
pub struct TimelineStore {
    by_track: HashMap<TrackId, VecDeque<StoredObservation>>,
    unassociated_obs: Vec<StoredObservation>,
    next_index: usize,
    config: StoreConfig,
    seen_observations: std::collections::HashSet<ObservationKey>,
}

impl TimelineStore {
    #[must_use]
    pub fn new(config: StoreConfig) -> Self {
        Self {
            by_track: HashMap::new(),
            unassociated_obs: Vec::new(),
            next_index: 0,
            config,
            seen_observations: std::collections::HashSet::new(),
        }
    }

    pub fn insert(&mut self, observation: SensorObservation) -> bool {
        if let Some(key) = observation_key(&observation) {
            if !self.seen_observations.insert(key) {
                return false;
            }
        }
        let stored = StoredObservation {
            observation,
            associated_track: None,
            store_index: self.next_index,
        };
        self.next_index += 1;
        self.unassociated_obs.push(stored);
        self.enforce_global_limit();
        true
    }

    pub fn associate(&mut self, unassociated_idx: usize, track_id: &TrackId) {
        if unassociated_idx >= self.unassociated_obs.len() {
            return;
        }
        let mut obs = self.unassociated_obs.remove(unassociated_idx);
        obs.associated_track = Some(track_id.clone());

        let evicted = {
            let buffer = self.by_track.entry(track_id.clone()).or_default();
            let evicted = if buffer.len() >= self.config.max_observations_per_track {
                buffer.pop_front()
            } else {
                None
            };
            buffer.push_back(obs);
            evicted
        };
        if let Some(evicted) = evicted {
            self.forget_observation(&evicted.observation);
        }
        self.enforce_global_limit();
    }

    /// Remove all stored observations for a despawned track and release its
    /// dedup keys and bucket allocation immediately.
    pub fn remove_track(&mut self, track_id: &TrackId) -> usize {
        let Some(buffer) = self.by_track.remove(track_id) else {
            return 0;
        };
        let removed = buffer.len();
        for stored in buffer {
            self.forget_observation(&stored.observation);
        }
        self.shrink_excess_capacity();
        removed
    }

    #[must_use]
    pub fn query_range(
        &self,
        track_id: &TrackId,
        from: Timestamp,
        to: Timestamp,
    ) -> Vec<&StoredObservation> {
        self.by_track
            .get(track_id)
            .map(|buf| {
                buf.iter()
                    .filter(|o| o.observation.timestamp >= from && o.observation.timestamp <= to)
                    .collect()
            })
            .unwrap_or_default()
    }

    #[must_use]
    pub fn latest_per_sensor(&self, track_id: &TrackId) -> HashMap<String, &StoredObservation> {
        let mut latest: HashMap<String, &StoredObservation> = HashMap::new();
        if let Some(buf) = self.by_track.get(track_id) {
            for obs in buf.iter().rev() {
                let key = obs.observation.sensor_id.id.clone();
                latest.entry(key).or_insert(obs);
            }
        }
        latest
    }

    /// Return observations already associated with a track plus observations
    /// still awaiting association that identify the same target. The latter is
    /// needed during the frame in which track initiation promotes a report.
    #[must_use]
    pub fn observations_for_track<'a>(
        &'a self,
        track_id: &TrackId,
        cooperative_ids: &[TargetId],
    ) -> Vec<&'a StoredObservation> {
        let mut observations: Vec<&StoredObservation> = self
            .by_track
            .get(track_id)
            .into_iter()
            .flat_map(|stored| stored.iter())
            .collect();

        observations.extend(self.unassociated_obs.iter().filter(|stored| {
            stored
                .observation
                .target_id
                .as_ref()
                .is_some_and(|target| cooperative_ids.iter().any(|id| id == target))
        }));
        observations
    }

    #[must_use]
    pub fn unassociated(&self) -> &[StoredObservation] {
        &self.unassociated_obs
    }

    #[must_use]
    pub fn associated_observations_for_track(&self, track_id: &TrackId) -> Vec<&StoredObservation> {
        self.by_track
            .get(track_id)
            .map(|observations| observations.iter().collect())
            .unwrap_or_default()
    }

    fn forget_observation(&mut self, observation: &SensorObservation) {
        if let Some(key) = observation_key(observation) {
            self.seen_observations.remove(&key);
        }
    }

    #[must_use]
    pub fn contains_observation_key(&self, key: &ObservationKey) -> bool {
        self.seen_observations.contains(key)
    }

    #[must_use]
    pub fn contains_store_index(&self, store_index: usize) -> bool {
        self.by_track.values().any(|buffer| {
            buffer
                .iter()
                .any(|stored| stored.store_index == store_index)
        }) || self
            .unassociated_obs
            .iter()
            .any(|stored| stored.store_index == store_index)
    }

    pub fn evict_old(&mut self, now: Timestamp) {
        let cutoff = now
            - chrono::Duration::from_std(self.config.hot_retention)
                .unwrap_or(chrono::Duration::seconds(60));

        let mut forgotten = Vec::new();
        for buffer in self.by_track.values_mut() {
            buffer.retain(|stored| {
                if is_observation_expired(&stored.observation, cutoff) {
                    if let Some(key) = observation_key(&stored.observation) {
                        forgotten.push(key);
                    }
                    false
                } else {
                    true
                }
            });
        }
        self.by_track.retain(|_, buffer| !buffer.is_empty());
        for key in forgotten {
            self.seen_observations.remove(&key);
        }

        let (old_unassociated, remaining): (Vec<_>, Vec<_>) = self
            .unassociated_obs
            .drain(..)
            .partition(|observation| is_observation_expired(&observation.observation, cutoff));
        self.unassociated_obs = remaining;
        for observation in old_unassociated {
            self.forget_observation(&observation.observation);
        }

        self.enforce_global_limit();
        self.shrink_excess_capacity();
    }

    pub fn evict_and_collect(&mut self, now: Timestamp) -> Vec<StoredObservation> {
        let cutoff = now
            - chrono::Duration::from_std(self.config.hot_retention)
                .unwrap_or(chrono::Duration::seconds(60));

        let mut evicted = Vec::new();

        let mut forgotten = Vec::new();
        for buffer in self.by_track.values_mut() {
            let mut kept = VecDeque::with_capacity(buffer.len());
            while let Some(obs) = buffer.pop_front() {
                if is_observation_expired(&obs.observation, cutoff) {
                    if let Some(key) = observation_key(&obs.observation) {
                        forgotten.push(key);
                    }
                    evicted.push(obs);
                } else {
                    kept.push_back(obs);
                }
            }
            *buffer = kept;
        }
        self.by_track.retain(|_, buffer| !buffer.is_empty());
        for key in forgotten {
            self.seen_observations.remove(&key);
        }

        let (old_unassociated, remaining): (Vec<_>, Vec<_>) = self
            .unassociated_obs
            .drain(..)
            .partition(|observation| is_observation_expired(&observation.observation, cutoff));
        self.unassociated_obs = remaining;
        for observation in &old_unassociated {
            self.forget_observation(&observation.observation);
        }
        evicted.extend(old_unassociated);

        self.enforce_global_limit();
        self.shrink_excess_capacity();
        evicted
    }

    fn enforce_global_limit(&mut self) {
        let limit = self.config.max_total_observations.max(1);
        let mut total = self.total_observation_count();
        if total <= limit {
            return;
        }

        // First trim excess unassociated observations (oldest first).
        if !self.unassociated_obs.is_empty() && total > limit {
            let drop_count = (total - limit).min(self.unassociated_obs.len());
            let dropped: Vec<_> = self.unassociated_obs.drain(..drop_count).collect();
            total -= dropped.len();
            for stored in dropped {
                self.forget_observation(&stored.observation);
            }
        }

        // Then evict oldest observations across track buckets until within cap.
        while total > limit {
            let oldest_track = self
                .by_track
                .iter()
                .filter_map(|(track_id, buffer)| {
                    buffer
                        .front()
                        .map(|stored| (track_id.clone(), stored.store_index))
                })
                .min_by_key(|(_, store_index)| *store_index)
                .map(|(track_id, _)| track_id);
            let Some(track_id) = oldest_track else {
                break;
            };
            let removed = self
                .by_track
                .get_mut(&track_id)
                .and_then(VecDeque::pop_front);
            if let Some(stored) = removed {
                total -= 1;
                self.forget_observation(&stored.observation);
                if self
                    .by_track
                    .get(&track_id)
                    .is_some_and(VecDeque::is_empty)
                {
                    self.by_track.remove(&track_id);
                }
            } else {
                break;
            }
        }
    }

    fn shrink_excess_capacity(&mut self) {
        if self.by_track.capacity() > 256 && self.by_track.len() * 4 < self.by_track.capacity() {
            self.by_track.shrink_to_fit();
        }
        if self.seen_observations.capacity() > 1024
            && self.seen_observations.len() * 4 < self.seen_observations.capacity()
        {
            self.seen_observations.shrink_to_fit();
        }
    }

    #[must_use]
    pub fn diagnostics(&self) -> TimelineStoreDiagnostics {
        let associated_observations: usize = self.by_track.values().map(VecDeque::len).sum();
        TimelineStoreDiagnostics {
            associated_observations,
            unassociated_observations: self.unassociated_obs.len(),
            track_buckets: self.by_track.len(),
            seen_observations: self.seen_observations.len(),
        }
    }

    #[must_use]
    pub fn track_observation_count(&self, track_id: &TrackId) -> usize {
        self.by_track.get(track_id).map_or(0, VecDeque::len)
    }

    #[must_use]
    pub fn total_observation_count(&self) -> usize {
        let associated: usize = self.by_track.values().map(VecDeque::len).sum();
        associated + self.unassociated_obs.len()
    }

    pub fn clear_unassociated(&mut self) {
        let observations = std::mem::take(&mut self.unassociated_obs);
        for observation in observations {
            self.forget_observation(&observation.observation);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coord::CoordinateFrame;
    use crate::sensor::*;
    use crate::types::*;
    use airjedi_core::ObservationIdentity;
    use chrono::Utc;
    use nalgebra::DMatrix;

    fn make_test_obs(sensor: &str) -> SensorObservation {
        SensorObservation {
            sensor_id: SensorId {
                id: sensor.to_string(),
                kind: SensorKind::AdsbReceiver,
                tier: FusionTier::Regional,
                coordinate_frame: CoordinateFrame::Wgs84,
            },
            timestamp: Utc::now(),
            receipt_time: Utc::now(),
            target_id: None,
            measurement: Measurement::PositionVelocity3D {
                lat_deg: 37.0,
                lon_deg: -97.0,
                alt_m: Some(10000.0),
                vel_north_mps: None,
                vel_east_mps: None,
                vel_down_mps: None,
                heading_deg: None,
            },
            covariance: ObservationCovariance {
                matrix: DMatrix::identity(3, 3),
            },
            classification_hint: None,
            metadata: ObservationMetadata::default(),
        }
    }

    fn make_identified_test_obs(frame_sequence: u64) -> SensorObservation {
        let timestamp = chrono::DateTime::from_timestamp(1_700_000_000 + frame_sequence as i64, 0)
            .expect("fixed test timestamp is valid");
        let mut observation = make_test_obs("adsb-history-probe");
        observation.timestamp = timestamp;
        observation.receipt_time = timestamp;
        observation.metadata.observation_id = Some(ObservationIdentity {
            frame_sequence,
            payload_index: 0,
        });
        observation
    }

    #[test]
    fn insert_and_retrieve_unassociated() {
        let mut store = TimelineStore::new(StoreConfig::default());
        store.insert(make_test_obs("s1"));
        store.insert(make_test_obs("s2"));
        assert_eq!(store.unassociated().len(), 2);
        assert_eq!(store.total_observation_count(), 2);
    }

    #[test]
    fn associate_moves_to_track() {
        let mut store = TimelineStore::new(StoreConfig::default());
        store.insert(make_test_obs("s1"));
        assert_eq!(store.unassociated().len(), 1);

        let track_id = TrackId::new();
        store.associate(0, &track_id);
        assert_eq!(store.unassociated().len(), 0);
        assert_eq!(store.track_observation_count(&track_id), 1);

        let range = store.query_range(
            &track_id,
            Utc::now() - chrono::Duration::seconds(10),
            Utc::now() + chrono::Duration::seconds(10),
        );
        assert_eq!(range.len(), 1);
    }

    #[test]
    fn latest_per_sensor_returns_most_recent() {
        let mut store = TimelineStore::new(StoreConfig::default());
        let track_id = TrackId::new();

        let mut obs1 = make_test_obs("s1");
        obs1.timestamp = Utc::now() - chrono::Duration::seconds(5);
        store.insert(obs1);
        store.associate(0, &track_id);

        let mut obs2 = make_test_obs("s1");
        obs2.timestamp = Utc::now();
        store.insert(obs2);
        store.associate(0, &track_id);

        let latest = store.latest_per_sensor(&track_id);
        assert_eq!(latest.len(), 1);
        assert!(latest.contains_key("s1"));
    }

    #[test]
    fn multiple_sensors_per_track() {
        let mut store = TimelineStore::new(StoreConfig::default());
        let track_id = TrackId::new();

        store.insert(make_test_obs("adsb"));
        store.associate(0, &track_id);
        store.insert(make_test_obs("radar"));
        store.associate(0, &track_id);

        let latest = store.latest_per_sensor(&track_id);
        assert_eq!(latest.len(), 2);
        assert!(latest.contains_key("adsb"));
        assert!(latest.contains_key("radar"));
    }

    #[test]
    fn respects_max_observations_per_track() {
        let config = StoreConfig {
            max_observations_per_track: 3,
            ..Default::default()
        };
        let mut store = TimelineStore::new(config);
        let track_id = TrackId::new();

        for _ in 0..5 {
            store.insert(make_test_obs("s1"));
            store.associate(0, &track_id);
        }

        assert_eq!(store.track_observation_count(&track_id), 3);
    }

    #[test]
    fn associate_out_of_bounds_is_noop() {
        let mut store = TimelineStore::new(StoreConfig::default());
        let track_id = TrackId::new();
        store.associate(99, &track_id);
        assert_eq!(store.total_observation_count(), 0);
    }

    #[test]
    fn deduplicates_by_source_and_observation_identity() {
        let mut store = TimelineStore::new(StoreConfig::default());
        let identity = ObservationIdentity {
            frame_sequence: 42,
            payload_index: 0,
        };
        let timestamp = Utc::now();

        let mut first = make_test_obs("sensor-a");
        first.timestamp = timestamp;
        first.receipt_time = timestamp;
        first.metadata.observation_id = Some(identity);
        assert!(store.insert(first.clone()));
        assert!(!store.insert(first));

        let mut independent = make_test_obs("sensor-b");
        independent.timestamp = timestamp;
        independent.receipt_time = timestamp;
        independent.metadata.observation_id = Some(identity);
        assert!(store.insert(independent));
        assert_eq!(store.total_observation_count(), 2);
    }

    #[test]
    fn per_track_fifo_releases_an_evicted_observation_identity() {
        let config = StoreConfig {
            max_observations_per_track: 1,
            ..Default::default()
        };
        let mut store = TimelineStore::new(config);
        let track_id = TrackId::new();

        let first = make_identified_test_obs(1);
        assert!(store.insert(first.clone()));
        store.associate(0, &track_id);
        assert!(store.insert(make_identified_test_obs(2)));
        store.associate(0, &track_id);
        assert_eq!(store.track_observation_count(&track_id), 1);

        assert!(
            store.insert(first),
            "the identity of an observation discarded by the per-track FIFO must be reusable"
        );
    }

    #[test]
    fn per_track_fifo_bounds_dedup_identity_memory() {
        let config = StoreConfig {
            max_observations_per_track: 1,
            ..Default::default()
        };
        let mut store = TimelineStore::new(config);
        let track_id = TrackId::new();

        for frame_sequence in 1..=32 {
            assert!(store.insert(make_identified_test_obs(frame_sequence)));
            store.associate(0, &track_id);
        }

        assert_eq!(store.track_observation_count(&track_id), 1);
        assert!(
            store.seen_observations.len() <= 1,
            "FIFO retention of one observation must retain at most one dedup identity"
        );
    }

    #[test]
    fn evict_old_removes_empty_track_buckets_and_evicts_future_timestamp_by_receipt_time() {
        let mut store = TimelineStore::new(StoreConfig {
            hot_retention: Duration::from_secs(60),
            ..Default::default()
        });
        let base = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let track_id = TrackId::new();

        let mut skewed = make_identified_test_obs(1);
        skewed.timestamp = base + chrono::Duration::hours(24);
        skewed.receipt_time = base;
        assert!(store.insert(skewed));
        store.associate(0, &track_id);

        assert_eq!(store.diagnostics().track_buckets, 1);
        store.evict_old(base + chrono::Duration::seconds(61));

        let diag = store.diagnostics();
        assert_eq!(store.total_observation_count(), 0);
        assert_eq!(diag.track_buckets, 0);
        assert_eq!(diag.seen_observations, 0);
    }

    #[test]
    fn remove_track_releases_bucket_and_dedup_keys() {
        let mut store = TimelineStore::new(StoreConfig::default());
        let track_id = TrackId::new();
        for seq in 1..=5 {
            assert!(store.insert(make_identified_test_obs(seq)));
            store.associate(0, &track_id);
        }
        assert_eq!(store.diagnostics().track_buckets, 1);
        assert_eq!(store.remove_track(&track_id), 5);
        assert_eq!(store.total_observation_count(), 0);
        assert_eq!(store.diagnostics().track_buckets, 0);
        assert_eq!(store.diagnostics().seen_observations, 0);
    }

    #[test]
    fn global_observation_limit_caps_store_memory() {
        let mut store = TimelineStore::new(StoreConfig {
            max_total_observations: 10,
            ..Default::default()
        });
        let track_id = TrackId::new();
        for seq in 1..=25 {
            assert!(store.insert(make_identified_test_obs(seq)));
            store.associate(0, &track_id);
        }
        let diag = store.diagnostics();
        assert!(store.total_observation_count() <= 10);
        assert!(diag.seen_observations <= 10);
    }
}
