mod basestation;
#[cfg(feature = "decoder-native")]
mod native;
#[cfg(feature = "decoder-rs1090")]
mod rs1090_decoder;
#[cfg(feature = "decoder-rs1090")]
mod rs1090_mapping;

use crate::framing::Frame;
use crate::protocol::{AircraftMessage, DecodedMessage, MessageTiming};
use airjedi_core::{ObservationIdentity, TimeSourceQuality};
use chrono::{DateTime, Duration, Utc};

pub use basestation::BaseStationDecoder;
#[cfg(feature = "decoder-native")]
pub use native::NativeDecoder;
#[cfg(feature = "decoder-rs1090")]
pub use rs1090_decoder::Rs1090Decoder;

const BEAST_TICK_MASK: u64 = (1 << 48) - 1;
const BEAST_TICK_HALF_RANGE: u64 = 1 << 47;
const BEAST_TICKS_PER_SECOND: u64 = 12_000_000;
/// Magic 48-bit BEAST timestamp used by dump1090/readsb/mlat-client for
/// synthetic MLAT frames (`FF 00 'M' 'L' 'A' 'T'`). Not a real 12 MHz tick.
const BEAST_MLAT_MAGIC_TIMESTAMP: u64 = 0xFF00_4D4C_4154;
/// Maximum amount a live receiver-clock timestamp may run ahead of receipt time
/// before re-anchoring to prevent future-dated observations from defeating
/// hot-store and history eviction.
const MAX_LIVE_FUTURE_SKEW_SECS: i64 = 5;
/// Maximum amount a live receiver-clock timestamp may lag behind receipt time
/// before re-anchoring (e.g. after long crystal drift or receiver stall).
const MAX_LIVE_PAST_SKEW_SECS: i64 = 60;
/// Maximum single-frame forward tick jump accepted during deterministic replay
/// when `receipt_time` does not advance.
const MAX_REPLAY_STEP_TICKS: u64 = 3_600 * BEAST_TICKS_PER_SECOND;

fn is_sentinel_beast_timestamp(ticks: u64) -> bool {
    ticks == 0 || ticks == BEAST_MLAT_MAGIC_TIMESTAMP
}

/// Converts a BEAST receiver tick counter into anchored UTC observation time.
///
/// BEAST carries a 48-bit 12 MHz counter, not UTC. The first valid timestamp in
/// a decoder session is anchored to its receipt time. Subsequent timestamps use
/// modular forward deltas, which naturally handles the normal counter rollover.
/// Sentinel timestamps (`0`, MLAT magic `0xFF004D4C4154`) fall back to receipt
/// time without disturbing the active receiver-clock anchor. Discontinuities or
/// live drift beyond sane bounds start a new receipt-time anchor and are marked
/// as `ReceiverReset`.
#[derive(Debug, Default)]
pub(crate) struct ObservationClock {
    last_ticks: Option<u64>,
    last_observation_time: Option<DateTime<Utc>>,
    last_receipt_time: Option<DateTime<Utc>>,
}

impl ObservationClock {
    pub(crate) fn resolve(
        &mut self,
        receiver_ticks: Option<u64>,
        receipt_time: DateTime<Utc>,
    ) -> (DateTime<Utc>, TimeSourceQuality) {
        let Some(ticks) = receiver_ticks.map(|value| value & BEAST_TICK_MASK) else {
            self.reset();
            return (receipt_time, TimeSourceQuality::ReceiptTime);
        };

        if is_sentinel_beast_timestamp(ticks) {
            return (receipt_time, TimeSourceQuality::ReceiptTime);
        }

        let Some(previous_ticks) = self.last_ticks else {
            self.last_ticks = Some(ticks);
            self.last_observation_time = Some(receipt_time);
            self.last_receipt_time = Some(receipt_time);
            return (receipt_time, TimeSourceQuality::ReceiverClock);
        };

        let delta_ticks = ticks.wrapping_sub(previous_ticks) & BEAST_TICK_MASK;
        if delta_ticks > BEAST_TICK_HALF_RANGE {
            self.last_ticks = Some(ticks);
            self.last_observation_time = Some(receipt_time);
            self.last_receipt_time = Some(receipt_time);
            return (receipt_time, TimeSourceQuality::ReceiverReset);
        }

        let live_receipt_advancing = self
            .last_receipt_time
            .is_some_and(|previous_receipt| receipt_time > previous_receipt);

        if !live_receipt_advancing && delta_ticks > MAX_REPLAY_STEP_TICKS {
            self.last_ticks = Some(ticks);
            self.last_observation_time = Some(receipt_time);
            self.last_receipt_time = Some(receipt_time);
            return (receipt_time, TimeSourceQuality::ReceiverReset);
        }

        let previous_time = self.last_observation_time.unwrap_or(receipt_time);
        let delta_nanos =
            ((u128::from(delta_ticks) * 1_000_000_000) / u128::from(BEAST_TICKS_PER_SECOND)) as i64;
        let observation_time = previous_time + Duration::nanoseconds(delta_nanos);

        if live_receipt_advancing {
            let skew = observation_time - receipt_time;
            if skew > Duration::seconds(MAX_LIVE_FUTURE_SKEW_SECS)
                || skew < -Duration::seconds(MAX_LIVE_PAST_SKEW_SECS)
            {
                self.last_ticks = Some(ticks);
                self.last_observation_time = Some(receipt_time);
                self.last_receipt_time = Some(receipt_time);
                return (receipt_time, TimeSourceQuality::ReceiverReset);
            }
        }

        self.last_ticks = Some(ticks);
        self.last_observation_time = Some(observation_time);
        self.last_receipt_time = Some(receipt_time);
        (observation_time, TimeSourceQuality::ReceiverClock)
    }

    pub(crate) fn reset(&mut self) {
        self.last_ticks = None;
        self.last_observation_time = None;
        self.last_receipt_time = None;
    }
}

pub(crate) fn decorate_messages(
    frame: &Frame,
    receipt_time: DateTime<Utc>,
    observation_time: DateTime<Utc>,
    time_source: TimeSourceQuality,
    messages: Vec<AircraftMessage>,
) -> Vec<DecodedMessage> {
    messages
        .into_iter()
        .enumerate()
        .map(|(payload_index, message)| {
            DecodedMessage::new(
                message,
                MessageTiming {
                    observation_time,
                    receipt_time,
                    time_source,
                    identity: ObservationIdentity {
                        frame_sequence: frame.sequence,
                        payload_index: payload_index as u16,
                    },
                },
            )
        })
        .collect()
}

/// Decodes protocol frames into aircraft messages.
///
/// Each implementation is a fully independent decode pipeline. Stateful:
/// maintains known-ICAO set, CPR decode state, and reference position.
pub trait Decoder: Send {
    /// Decode a protocol frame into zero or more aircraft messages.
    ///
    /// Returns an empty Vec for frames that are valid but produce no
    /// message (e.g., Mode-A/C, unknown DF, failed CRC).
    fn decode(&mut self, frame: &Frame) -> Vec<DecodedMessage> {
        self.decode_at(frame, Utc::now())
    }

    /// Decode a frame using an explicitly supplied receipt time.
    ///
    /// Replay and deterministic tests must use this entry point instead of
    /// allowing the decoder to read the process wall clock.
    fn decode_at(&mut self, frame: &Frame, receipt_time: DateTime<Utc>) -> Vec<DecodedMessage>;

    /// Set the reference position for local CPR decode.
    fn set_reference_position(&mut self, lat: f64, lon: f64);

    /// Reset decode state (e.g., after reconnection).
    /// Clears CPR state but preserves known-ICAO set.
    fn reset(&mut self);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framing::FrameType;
    use crate::protocol::{Icao, MessagePayload};
    use bytes::Bytes;

    fn frame(sequence: u64, timestamp: Option<u64>) -> Frame {
        Frame {
            sequence,
            timestamp,
            signal_level: None,
            data: Bytes::new(),
            frame_type: FrameType::ModeSLong,
        }
    }

    fn message() -> AircraftMessage {
        AircraftMessage {
            icao: Icao(0xA1B2C3),
            signal_level: None,
            payload: MessagePayload::Altitude {
                altitude: Some(10_000),
                squawk: None,
                alert: None,
                emergency: None,
                spi: None,
                is_on_ground: None,
            },
        }
    }

    #[test]
    fn receiver_clock_handles_rollover_without_wall_clock_jump() {
        let base = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let mut clock = ObservationClock::default();
        let (_, first_quality) = clock.resolve(Some((1 << 48) - 5), base);
        let (observed, second_quality) = clock.resolve(Some(5), base + Duration::seconds(1));

        assert_eq!(first_quality, TimeSourceQuality::ReceiverClock);
        assert_eq!(second_quality, TimeSourceQuality::ReceiverClock);
        assert_eq!(observed - base, Duration::nanoseconds(833));
    }

    #[test]
    fn receiver_reset_uses_receipt_time_and_marks_quality() {
        let base = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let mut clock = ObservationClock::default();
        clock.resolve(Some(100), base);
        let receipt = base + Duration::seconds(2);
        let (observed, quality) = clock.resolve(Some(90), receipt);

        assert_eq!(observed, receipt);
        assert_eq!(quality, TimeSourceQuality::ReceiverReset);
    }

    #[test]
    fn absent_receiver_timestamp_uses_receipt_time() {
        let receipt = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let mut clock = ObservationClock::default();
        let (observed, quality) = clock.resolve(None, receipt);

        assert_eq!(observed, receipt);
        assert_eq!(quality, TimeSourceQuality::ReceiptTime);
    }

    #[test]
    fn decoded_payloads_from_one_frame_have_distinct_identities() {
        let receipt = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let messages = decorate_messages(
            &frame(42, None),
            receipt,
            receipt,
            TimeSourceQuality::ReceiptTime,
            vec![message(), message()],
        );

        assert_eq!(messages[0].timing.observation_time, receipt);
        assert_eq!(messages[0].timing.identity.frame_sequence, 42);
        assert_eq!(messages[0].timing.identity.payload_index, 0);
        assert_eq!(messages[1].timing.identity.frame_sequence, 42);
        assert_eq!(messages[1].timing.identity.payload_index, 1);
    }

    #[test]
    fn receiver_ticks_are_independent_of_execution_speed() {
        let base = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let ticks = [12_000_000, 24_000_000];
        let mut first = ObservationClock::default();
        let mut second = ObservationClock::default();

        let first_times: Vec<_> = ticks
            .into_iter()
            .map(|tick| first.resolve(Some(tick), base).0)
            .collect();
        let second_times: Vec<_> = ticks
            .into_iter()
            .map(|tick| second.resolve(Some(tick), base).0)
            .collect();

        assert_eq!(first_times, second_times);
        assert_eq!(first_times[1] - first_times[0], Duration::seconds(1));
    }

    #[test]
    fn zero_timestamp_frames_do_not_anchor_or_jump_receiver_clock() {
        let base = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let mut clock = ObservationClock::default();

        // Readsb emits initial Mode-A/C / keepalive frames with ts=0 before
        // Mode-S frames carrying the receiver's 12 MHz uptime counter.
        let (t0, q0) = clock.resolve(Some(0), base);
        assert_eq!(t0, base);
        assert_eq!(q0, TimeSourceQuality::ReceiptTime);

        let t1_receipt = base + Duration::milliseconds(50);
        let (t1, q1) = clock.resolve(Some(0x2f_5d5f_1c2a), t1_receipt);
        assert_eq!(t1, t1_receipt);
        assert_eq!(q1, TimeSourceQuality::ReceiverClock);
    }

    #[test]
    fn mlat_magic_timestamp_does_not_corrupt_receiver_clock() {
        let base = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let mut clock = ObservationClock::default();

        let (t0, q0) = clock.resolve(Some(120_000_000), base);
        assert_eq!(t0, base);
        assert_eq!(q0, TimeSourceQuality::ReceiverClock);

        let mlat_receipt = base + Duration::milliseconds(500);
        let (t_mlat, q_mlat) = clock.resolve(Some(BEAST_MLAT_MAGIC_TIMESTAMP), mlat_receipt);
        assert_eq!(t_mlat, mlat_receipt);
        assert_eq!(q_mlat, TimeSourceQuality::ReceiptTime);

        let next_receipt = base + Duration::seconds(1);
        let (t1, q1) = clock.resolve(Some(132_000_000), next_receipt);
        assert_eq!(q1, TimeSourceQuality::ReceiverClock);
        assert_eq!(t1 - t0, Duration::seconds(1));
    }

    #[test]
    fn live_forward_clock_jump_reanchors_to_receipt_time() {
        let base = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let mut clock = ObservationClock::default();

        clock.resolve(Some(12_000_000), base);
        let next_receipt = base + Duration::seconds(1);
        // Receiver ticks jump +2 hours ahead while receipt time only advanced 1s.
        let (observed, quality) = clock.resolve(Some(12_000_000 + 7_200 * 12_000_000), next_receipt);

        assert_eq!(observed, next_receipt);
        assert_eq!(quality, TimeSourceQuality::ReceiverReset);
    }
}
