use std::collections::{BTreeMap, HashMap};

use rs1090::decode::adsb::ME;
use rs1090::decode::bds::bds05::Source;
use rs1090::decode::bds::bds09::AirborneVelocitySubType;
use rs1090::decode::bds::bds61::EmergencyState;
use rs1090::decode::cpr::{decode_position, update_global_reference, AircraftState, Position};
use rs1090::decode::{FlightStatus, Message, DF, ICAO};

use super::rs1090_mapping;
use super::{decorate_messages, Decoder, ObservationClock};
use crate::framing::{Frame, FrameType};
use crate::protocol::{AircraftMessage, Icao, MessagePayload};
use chrono::{DateTime, Utc};

/// Evict decoder per-ICAO state after this much inactivity so long-running
/// agents do not accumulate unbounded `known_icao` / `aircraft_state` entries.
const DECODER_ICAO_TTL_SECS: i64 = 1_800;
const DECODER_PRUNE_INTERVAL_SECS: i64 = 60;
const DECODER_MAX_TRACKED_ICAOS: usize = 16_384;

pub struct Rs1090Decoder {
    known_icao: HashMap<Icao, DateTime<Utc>>,
    aircraft_state: BTreeMap<ICAO, AircraftState>,
    reference: Option<Position>,
    decode_count: u64,
    last_prune: Option<DateTime<Utc>>,
    clock: ObservationClock,
}

impl std::fmt::Debug for Rs1090Decoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Rs1090Decoder")
            .field("known_icao_count", &self.known_icao.len())
            .field("aircraft_state_count", &self.aircraft_state.len())
            .finish()
    }
}

fn fs_is_alert(fs: &FlightStatus) -> bool {
    matches!(
        fs,
        FlightStatus::AlertNoSpiAirborne
            | FlightStatus::AlertNoSpiOnGround
            | FlightStatus::AlertSpiAirborneGround
    )
}

fn fs_is_spi(fs: &FlightStatus) -> bool {
    matches!(
        fs,
        FlightStatus::AlertSpiAirborneGround | FlightStatus::NoAlertSpiAirborneGround
    )
}

fn fs_is_on_ground(fs: &FlightStatus) -> bool {
    matches!(
        fs,
        FlightStatus::NoAlertNoSpiOnGround | FlightStatus::AlertNoSpiOnGround
    )
}

impl Rs1090Decoder {
    #[must_use]
    pub fn new() -> Self {
        Self {
            known_icao: HashMap::new(),
            aircraft_state: BTreeMap::new(),
            reference: None,
            decode_count: 0,
            last_prune: None,
            clock: ObservationClock::default(),
        }
    }

    /// Number of currently retained known ICAO addresses.
    #[must_use]
    pub fn known_icao_len(&self) -> usize {
        self.known_icao.len()
    }

    /// Number of currently retained per-aircraft CPR/BDS states.
    #[must_use]
    pub fn aircraft_state_len(&self) -> usize {
        self.aircraft_state.len()
    }

    /// Evict stale decoder ICAO and CPR state older than `DECODER_ICAO_TTL_SECS`.
    pub fn prune_stale_at(&mut self, now: DateTime<Utc>) {
        self.known_icao
            .retain(|_, last_seen| (now - *last_seen).num_seconds() < DECODER_ICAO_TTL_SECS);
        if self.known_icao.len() > DECODER_MAX_TRACKED_ICAOS {
            let mut entries: Vec<(Icao, DateTime<Utc>)> =
                self.known_icao.iter().map(|(&k, &v)| (k, v)).collect();
            entries.sort_by_key(|(_, seen)| *seen);
            let remove_count = self.known_icao.len() - DECODER_MAX_TRACKED_ICAOS;
            for (icao, _) in entries.into_iter().take(remove_count) {
                self.known_icao.remove(&icao);
            }
        }
        self.aircraft_state
            .retain(|icao, _| self.known_icao.contains_key(&Icao(icao.0)));
        if self.known_icao.capacity() > 1024
            && self.known_icao.len() * 4 < self.known_icao.capacity()
        {
            self.known_icao.shrink_to_fit();
        }
        self.last_prune = Some(now);
    }

    fn maybe_prune_stale(&mut self, now: DateTime<Utc>) {
        let interval_elapsed = self
            .last_prune
            .is_none_or(|prev| (now - prev).num_seconds() >= DECODER_PRUNE_INTERVAL_SECS);
        let over_cap = self.known_icao.len() > DECODER_MAX_TRACKED_ICAOS
            || self.aircraft_state.len() > DECODER_MAX_TRACKED_ICAOS;
        if interval_elapsed || over_cap {
            self.prune_stale_at(now);
        }
    }

    fn extract_icao_and_validate(
        &mut self,
        msg: &Message,
        receipt_time: DateTime<Utc>,
    ) -> Option<Icao> {
        match &msg.df {
            DF::AllCallReply { icao, .. } => {
                let addr = Icao(icao.0);
                self.known_icao.insert(addr, receipt_time);
                Some(addr)
            }
            DF::ExtendedSquitterADSB(adsb) => {
                let addr = Icao(adsb.icao24.0);
                self.known_icao.insert(addr, receipt_time);
                Some(addr)
            }
            DF::ExtendedSquitterTisB { cf, .. } => {
                let addr = Icao(cf.aa.0);
                self.known_icao.insert(addr, receipt_time);
                Some(addr)
            }
            _ => {
                let addr = Icao::from_parity(msg.crc);
                if let Some(last_seen) = self.known_icao.get_mut(&addr) {
                    if receipt_time > *last_seen {
                        *last_seen = receipt_time;
                    }
                    Some(addr)
                } else {
                    None
                }
            }
        }
    }

    fn decode_modes(
        &mut self,
        data: &[u8],
        signal_level: Option<f32>,
        timestamp: f64,
        receipt_time: DateTime<Utc>,
    ) -> Vec<AircraftMessage> {
        let mut msg = match Message::try_from(data) {
            Ok(m) => m,
            Err(_) => return vec![],
        };

        let icao = match self.extract_icao_and_validate(&msg, receipt_time) {
            Some(i) => i,
            None => return vec![],
        };

        match &mut msg.df {
            DF::ShortAirAirSurveillance { ac, .. } => {
                vec![AircraftMessage {
                    icao,
                    signal_level,
                    payload: MessagePayload::Altitude {
                        altitude: ac.0,
                        squawk: None,
                        alert: None,
                        emergency: None,
                        spi: None,
                        is_on_ground: None,
                    },
                }]
            }
            DF::SurveillanceAltitudeReply { ac, fs, .. } => {
                vec![AircraftMessage {
                    icao,
                    signal_level,
                    payload: MessagePayload::Altitude {
                        altitude: ac.0,
                        squawk: None,
                        alert: Some(fs_is_alert(fs)),
                        emergency: None,
                        spi: Some(fs_is_spi(fs)),
                        is_on_ground: Some(fs_is_on_ground(fs)),
                    },
                }]
            }
            DF::SurveillanceIdentityReply { id, fs, .. } => {
                vec![AircraftMessage {
                    icao,
                    signal_level,
                    payload: MessagePayload::Altitude {
                        altitude: None,
                        squawk: Some(format!("{:04o}", id.0)),
                        alert: Some(fs_is_alert(fs)),
                        emergency: None,
                        spi: Some(fs_is_spi(fs)),
                        is_on_ground: Some(fs_is_on_ground(fs)),
                    },
                }]
            }
            DF::AllCallReply { .. } => {
                vec![AircraftMessage {
                    icao,
                    signal_level,
                    payload: MessagePayload::Altitude {
                        altitude: None,
                        squawk: None,
                        alert: None,
                        emergency: None,
                        spi: None,
                        is_on_ground: None,
                    },
                }]
            }
            DF::LongAirAirSurveillance { ac, .. } => {
                vec![AircraftMessage {
                    icao,
                    signal_level,
                    payload: MessagePayload::Altitude {
                        altitude: ac.0,
                        squawk: None,
                        alert: None,
                        emergency: None,
                        spi: None,
                        is_on_ground: None,
                    },
                }]
            }
            DF::ExtendedSquitterADSB(adsb) => self.decode_and_extract(
                &mut adsb.message,
                ICAO(adsb.icao24.0),
                icao,
                signal_level,
                timestamp,
            ),
            DF::ExtendedSquitterTisB { cf, .. } => {
                self.decode_and_extract(&mut cf.me, ICAO(cf.aa.0), icao, signal_level, timestamp)
            }
            DF::ExtendedSquitterMilitary { .. } => {
                vec![AircraftMessage {
                    icao,
                    signal_level,
                    payload: MessagePayload::Altitude {
                        altitude: None,
                        squawk: None,
                        alert: None,
                        emergency: None,
                        spi: None,
                        is_on_ground: None,
                    },
                }]
            }
            DF::CommBAltitudeReply { ac, bds, fs, .. } => {
                let raw_mb = if data.len() >= 11 { &data[4..11] } else { &[] };
                let mut msgs = self.decode_commb_bds(bds, icao, signal_level, raw_mb);
                if msgs.is_empty() {
                    msgs.push(AircraftMessage {
                        icao,
                        signal_level,
                        payload: MessagePayload::Altitude {
                            altitude: ac.0,
                            squawk: None,
                            alert: Some(fs_is_alert(fs)),
                            emergency: None,
                            spi: Some(fs_is_spi(fs)),
                            is_on_ground: Some(fs_is_on_ground(fs)),
                        },
                    });
                }
                msgs
            }
            DF::CommBIdentityReply { id, bds, fs, .. } => {
                let raw_mb = if data.len() >= 11 { &data[4..11] } else { &[] };
                let mut msgs = self.decode_commb_bds(bds, icao, signal_level, raw_mb);
                if msgs.is_empty() {
                    msgs.push(AircraftMessage {
                        icao,
                        signal_level,
                        payload: MessagePayload::Altitude {
                            altitude: None,
                            squawk: Some(format!("{:04o}", id.0)),
                            alert: Some(fs_is_alert(fs)),
                            emergency: None,
                            spi: Some(fs_is_spi(fs)),
                            is_on_ground: Some(fs_is_on_ground(fs)),
                        },
                    });
                }
                msgs
            }
            DF::CommDExtended { .. } => vec![],
        }
    }

    fn decode_and_extract(
        &mut self,
        me: &mut ME,
        rs_icao: ICAO,
        icao: Icao,
        signal_level: Option<f32>,
        ts: f64,
    ) -> Vec<AircraftMessage> {
        decode_position(
            me,
            ts,
            &rs_icao,
            &mut self.aircraft_state,
            &mut self.reference,
            &None,
        );
        self.decode_count += 1;
        self.maybe_update_global_reference(ts);
        self.extract_adsb_messages(icao, signal_level, me)
    }

    fn extract_adsb_messages(
        &self,
        icao: Icao,
        signal_level: Option<f32>,
        me: &ME,
    ) -> Vec<AircraftMessage> {
        match me {
            ME::BDS08 { inner, .. } => {
                let callsign = inner.callsign.trim().to_string();
                if callsign.is_empty() {
                    return vec![];
                }
                vec![AircraftMessage {
                    icao,
                    signal_level,
                    payload: MessagePayload::Identification {
                        callsign,
                        category: None,
                    },
                }]
            }
            ME::BDS05 { inner, .. } => {
                let altitude_gnss = if inner.source == Source::Gnss {
                    inner.alt
                } else {
                    None
                };

                match (inner.latitude, inner.longitude) {
                    (Some(lat), Some(lon)) => {
                        vec![AircraftMessage {
                            icao,
                            signal_level,
                            payload: MessagePayload::Position {
                                latitude: lat,
                                longitude: lon,
                                altitude: inner.alt,
                                ground_speed: None,
                                track: None,
                                is_on_ground: None,
                                altitude_gnss,
                            },
                        }]
                    }
                    _ => {
                        if let Some(alt) = inner.alt {
                            vec![AircraftMessage {
                                icao,
                                signal_level,
                                payload: MessagePayload::Altitude {
                                    altitude: Some(alt),
                                    squawk: None,
                                    alert: None,
                                    emergency: None,
                                    spi: None,
                                    is_on_ground: None,
                                },
                            }]
                        } else {
                            vec![]
                        }
                    }
                }
            }
            ME::BDS06 { inner, .. } => match (inner.latitude, inner.longitude) {
                (Some(lat), Some(lon)) => {
                    vec![AircraftMessage {
                        icao,
                        signal_level,
                        payload: MessagePayload::Position {
                            latitude: lat,
                            longitude: lon,
                            altitude: None,
                            ground_speed: inner.groundspeed.map(f64::from),
                            track: inner.track,
                            is_on_ground: Some(true),
                            altitude_gnss: None,
                        },
                    }]
                }
                _ => vec![],
            },
            ME::BDS09(velocity) => match &velocity.velocity {
                AirborneVelocitySubType::GroundSpeedDecoding(gs) => {
                    if let (Some(speed), Some(track)) = (gs.groundspeed, gs.track) {
                        vec![AircraftMessage {
                            icao,
                            signal_level,
                            payload: MessagePayload::Velocity {
                                speed,
                                track,
                                vertical_rate: velocity.vertical_rate.map(i32::from),
                                is_on_ground: Some(false),
                                heading: None,
                                airspeed: None,
                                roll_angle: None,
                                track_angle_rate: None,
                            },
                        }]
                    } else {
                        vec![]
                    }
                }
                AirborneVelocitySubType::AirspeedSubsonic(asp) => {
                    let heading = asp.heading.map(f64::from);
                    let airspeed = asp.airspeed.map(f64::from);
                    if let (Some(hdg), Some(aspd)) = (heading, airspeed) {
                        vec![AircraftMessage {
                            icao,
                            signal_level,
                            payload: MessagePayload::Velocity {
                                speed: aspd,
                                track: hdg,
                                vertical_rate: velocity.vertical_rate.map(i32::from),
                                is_on_ground: Some(false),
                                heading: Some(hdg),
                                airspeed: Some(aspd),
                                roll_angle: None,
                                track_angle_rate: None,
                            },
                        }]
                    } else {
                        vec![]
                    }
                }
                AirborneVelocitySubType::AirspeedSupersonic(asp) => {
                    let heading = asp.heading.map(f64::from);
                    let airspeed = asp.airspeed.map(f64::from);
                    if let (Some(hdg), Some(aspd)) = (heading, airspeed) {
                        vec![AircraftMessage {
                            icao,
                            signal_level,
                            payload: MessagePayload::Velocity {
                                speed: aspd,
                                track: hdg,
                                vertical_rate: velocity.vertical_rate.map(i32::from),
                                is_on_ground: Some(false),
                                heading: Some(hdg),
                                airspeed: Some(aspd),
                                roll_angle: None,
                                track_angle_rate: None,
                            },
                        }]
                    } else {
                        vec![]
                    }
                }
                _ => vec![],
            },
            ME::BDS61(status) => {
                vec![AircraftMessage {
                    icao,
                    signal_level,
                    payload: MessagePayload::Altitude {
                        altitude: None,
                        squawk: Some(format!("{:04o}", status.squawk.0)),
                        alert: None,
                        emergency: Some(!matches!(status.emergency_state, EmergencyState::None)),
                        spi: None,
                        is_on_ground: None,
                    },
                }]
            }
            _ => vec![],
        }
    }

    fn maybe_update_global_reference(&mut self, ts: f64) {
        if self.decode_count % 100 == 0 {
            update_global_reference(&self.aircraft_state, &mut self.reference, ts);
        }
    }

    fn decode_commb_bds<T: CommBFields>(
        &self,
        bds: &T,
        icao: Icao,
        signal_level: Option<f32>,
        raw_mb: &[u8],
    ) -> Vec<AircraftMessage> {
        let mut msgs = Vec::new();

        if let Some(bds20) = bds.bds20() {
            if let Some(raw_callsign) = bds20.callsign.as_deref() {
                let callsign = raw_callsign.trim().to_string();
                if !callsign.is_empty() {
                    msgs.push(AircraftMessage {
                        icao,
                        signal_level,
                        payload: MessagePayload::Identification {
                            callsign,
                            category: None,
                        },
                    });
                }
            }
        }

        for decoded in bds.decoded_bds() {
            if let Some(payload) = rs1090_mapping::map_bds(&decoded) {
                if !matches!(payload, MessagePayload::Identification { .. }) {
                    msgs.push(AircraftMessage {
                        icao,
                        signal_level,
                        payload,
                    });
                }
            }
        }

        // Fall back to native BDS heuristic when rs1090 found nothing beyond callsign
        let has_velocity = msgs
            .iter()
            .any(|m| matches!(m.payload, MessagePayload::Velocity { .. }));
        if !has_velocity && raw_mb.len() >= 7 {
            if let Some(msg) = crate::protocol::beast::modes::decode_bds(raw_mb, icao, signal_level)
            {
                msgs.push(msg);
            }
        }

        msgs
    }
}

impl Default for Rs1090Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder for Rs1090Decoder {
    fn decode_at(
        &mut self,
        frame: &Frame,
        receipt_time: DateTime<Utc>,
    ) -> Vec<super::DecodedMessage> {
        if !matches!(
            frame.frame_type,
            FrameType::ModeSShort | FrameType::ModeSLong
        ) {
            return vec![];
        }
        self.maybe_prune_stale(receipt_time);
        let (observation_time, time_source) = self.clock.resolve(frame.timestamp, receipt_time);
        let timestamp = observation_time.timestamp() as f64
            + f64::from(observation_time.timestamp_subsec_nanos()) / 1_000_000_000.0;
        let messages = self.decode_modes(&frame.data, frame.signal_level, timestamp, receipt_time);
        decorate_messages(frame, receipt_time, observation_time, time_source, messages)
    }

    fn set_reference_position(&mut self, lat: f64, lon: f64) {
        self.reference = Some(Position {
            latitude: lat,
            longitude: lon,
        });
    }

    fn reset(&mut self) {
        self.aircraft_state.clear();
        self.reference = None;
        self.decode_count = 0;
        self.last_prune = None;
        self.clock.reset();
    }
}

use rs1090::decode::bds::{bds20, DecodedBds};
use rs1090::decode::commb::{DF20DataSelector, DF21DataSelector};

trait CommBFields {
    fn bds20(&self) -> Option<&bds20::AircraftIdentification>;
    fn decoded_bds(&self) -> Vec<DecodedBds>;
}

impl CommBFields for DF20DataSelector {
    fn bds20(&self) -> Option<&bds20::AircraftIdentification> {
        self.bds20.as_ref()
    }

    fn decoded_bds(&self) -> Vec<DecodedBds> {
        let mut result = Vec::new();
        if let Some(ref v) = self.bds50 {
            result.push(DecodedBds::Bds50(v.clone()));
        }
        if let Some(ref v) = self.bds60 {
            result.push(DecodedBds::Bds60(v.clone()));
        }
        if let Some(ref v) = self.bds40 {
            result.push(DecodedBds::Bds40(v.clone()));
        }
        if let Some(ref v) = self.bds44 {
            result.push(DecodedBds::Bds44(v.clone()));
        }
        if let Some(ref v) = self.bds45 {
            result.push(DecodedBds::Bds45(v.clone()));
        }
        result
    }
}

impl CommBFields for DF21DataSelector {
    fn bds20(&self) -> Option<&bds20::AircraftIdentification> {
        self.bds20.as_ref()
    }

    fn decoded_bds(&self) -> Vec<DecodedBds> {
        let mut result = Vec::new();
        if let Some(ref v) = self.bds50 {
            result.push(DecodedBds::Bds50(v.clone()));
        }
        if let Some(ref v) = self.bds60 {
            result.push(DecodedBds::Bds60(v.clone()));
        }
        if let Some(ref v) = self.bds40 {
            result.push(DecodedBds::Bds40(v.clone()));
        }
        if let Some(ref v) = self.bds44 {
            result.push(DecodedBds::Bds44(v.clone()));
        }
        if let Some(ref v) = self.bds45 {
            result.push(DecodedBds::Bds45(v.clone()));
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    #[test]
    fn prunes_stale_known_icaos_and_aircraft_state() {
        let mut decoder = Rs1090Decoder::new();
        let t0 = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let stale_icao = Icao(0xA1B2C3);
        let fresh_icao = Icao(0xD4E5F6);

        decoder.known_icao.insert(stale_icao, t0);
        decoder
            .aircraft_state
            .insert(ICAO(stale_icao.0), AircraftState::default());

        let later = t0 + chrono::Duration::seconds(DECODER_ICAO_TTL_SECS + 10);
        decoder.known_icao.insert(fresh_icao, later);
        decoder
            .aircraft_state
            .insert(ICAO(fresh_icao.0), AircraftState::default());

        // Trigger pruning via decode_at on a Mode-S frame at `later`.
        let frame = Frame {
            sequence: 1,
            timestamp: Some(12_000_000),
            signal_level: None,
            data: Bytes::from_static(&[0u8; 7]),
            frame_type: FrameType::ModeSShort,
        };
        let _ = decoder.decode_at(&frame, later);

        assert_eq!(decoder.known_icao_len(), 1);
        assert_eq!(decoder.aircraft_state_len(), 1);
        assert!(decoder.known_icao.contains_key(&fresh_icao));
        assert!(!decoder.known_icao.contains_key(&stale_icao));
    }
}
