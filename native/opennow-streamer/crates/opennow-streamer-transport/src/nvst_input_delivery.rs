//! A bounded, ordered queue for discrete input the data channel could not take right away.
//!
//! Before, when the SCTP send buffer was briefly over budget and one key-up or button release
//! was refused, the library marked input unavailable and disconnected the whole stream. Now
//! discrete input (keys, buttons, wheel, gamepad) waits here in order, at most 256 messages or
//! 64 KiB, and is retried every loop iteration before anything newer is sent. Mouse motion is
//! dropped instead of queued, and never overtakes waiting discrete input. A message already on
//! the wire is never sent again. The stream still stops when this queue fills or the channel
//! closes, so input can never be left stuck down without anyone knowing.
//!
//! Ported from upstream OpenNOW 48d80fa6 (`nvst_input_delivery.rs`) without its paste and
//! held-key neutralization parts: the POP releases held input itself.

use std::collections::VecDeque;

use crate::nvst_input::{
    NvstEncodedInput, NvstInputCodec, NvstInputCodecError, NvstInputWrite,
    native_input_type_is_motion, native_input_types,
};

pub(crate) const PENDING_INPUT_MESSAGES: usize = 256;
pub(crate) const PENDING_INPUT_BYTES: usize = 64 * 1024;

#[derive(Debug)]
pub(crate) enum NvstInputDeliveryError {
    Encoding(NvstInputCodecError),
    Exhausted,
    Closed,
}

#[derive(Default)]
pub(crate) struct NvstInputDelivery {
    pending: VecDeque<NvstEncodedInput>,
    pending_bytes: usize,
    deferred_writes: u64,
    dropped_motion: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NvstInputDeliverySnapshot {
    pub(crate) pending_messages: usize,
    pub(crate) pending_bytes: usize,
    pub(crate) deferred_writes: u64,
    pub(crate) dropped_motion: u64,
}

impl NvstInputDelivery {
    pub(crate) fn snapshot(&self) -> NvstInputDeliverySnapshot {
        NvstInputDeliverySnapshot {
            pending_messages: self.pending.len(),
            pending_bytes: self.pending_bytes,
            deferred_writes: self.deferred_writes,
            dropped_motion: self.dropped_motion,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Encodes one native input packet and sends or queues it. A batch that does not fit in
    /// the queue is refused whole, before any of it is written, and the codec state goes back
    /// to what it was, so the next packet encodes as if this one never happened.
    pub(crate) fn submit(
        &mut self,
        codec: &mut NvstInputCodec,
        bytes: &[u8],
        timestamp_us: u64,
        mut send: impl FnMut(&NvstEncodedInput) -> NvstInputWrite,
    ) -> Result<(), NvstInputDeliveryError> {
        self.flush(&mut send)?;
        let previous_codec = codec.clone();
        let messages = match codec.encode(bytes, timestamp_us) {
            Ok(messages) => messages,
            Err(error) => {
                *codec = previous_codec;
                return Err(NvstInputDeliveryError::Encoding(error));
            }
        };
        let only_motion = native_input_types(bytes).is_ok_and(|types| {
            !types.is_empty() && types.into_iter().all(native_input_type_is_motion)
        });
        if only_motion {
            if !self.pending.is_empty() {
                self.dropped_motion = self.dropped_motion.saturating_add(messages.len() as u64);
                return Ok(());
            }
            for message in messages {
                match send(&message) {
                    NvstInputWrite::Sent => {}
                    NvstInputWrite::Deferred => {
                        self.deferred_writes = self.deferred_writes.saturating_add(1);
                        self.dropped_motion = self.dropped_motion.saturating_add(1);
                    }
                    NvstInputWrite::Closed => return Err(NvstInputDeliveryError::Closed),
                }
            }
            return Ok(());
        }
        let total_bytes: usize = messages.iter().map(|message| message.bytes.len()).sum();
        if self.pending.len().saturating_add(messages.len()) > PENDING_INPUT_MESSAGES
            || self.pending_bytes.saturating_add(total_bytes) > PENDING_INPUT_BYTES
        {
            *codec = previous_codec;
            return Err(NvstInputDeliveryError::Exhausted);
        }
        self.pending_bytes += total_bytes;
        self.pending.extend(messages);
        self.flush(send)
    }

    /// Sends waiting input in order until the channel defers one; that one stays first.
    pub(crate) fn flush(
        &mut self,
        mut send: impl FnMut(&NvstEncodedInput) -> NvstInputWrite,
    ) -> Result<(), NvstInputDeliveryError> {
        while let Some(message) = self.pending.front() {
            match send(message) {
                NvstInputWrite::Sent => {
                    self.pending_bytes -= message.bytes.len();
                    self.pending.pop_front();
                }
                NvstInputWrite::Deferred => {
                    self.deferred_writes = self.deferred_writes.saturating_add(1);
                    return Ok(());
                }
                NvstInputWrite::Closed => return Err(NvstInputDeliveryError::Closed),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nvst_input::NvstInputRoute;

    fn key(pressed: bool) -> Vec<u8> {
        let mut bytes = vec![0; 18];
        bytes[..4].copy_from_slice(&(if pressed { 3_u32 } else { 4_u32 }).to_le_bytes());
        bytes
    }

    fn gamepad() -> Vec<u8> {
        let mut bytes = vec![0; 38];
        bytes[..4].copy_from_slice(&12_u32.to_le_bytes());
        bytes[8..10].copy_from_slice(&1_u16.to_le_bytes());
        bytes
    }

    #[test]
    fn a_refused_key_up_waits_instead_of_ending_the_stream() {
        let mut delivery = NvstInputDelivery::default();
        let mut codec = NvstInputCodec::default();
        delivery
            .submit(&mut codec, &key(false), 1, |_| NvstInputWrite::Deferred)
            .unwrap();
        assert_eq!(delivery.snapshot().pending_messages, 1);
        let mut sent = 0;
        delivery
            .flush(|_| {
                sent += 1;
                NvstInputWrite::Sent
            })
            .unwrap();
        assert_eq!(sent, 1);
        assert!(delivery.is_empty());
        assert_eq!(delivery.snapshot().pending_bytes, 0);
    }

    #[test]
    fn releases_wait_behind_deferred_presses_and_sent_messages_are_not_replayed() {
        let mut delivery = NvstInputDelivery::default();
        let mut codec = NvstInputCodec::default();
        let mut expected = codec.clone().encode(&key(true), 1).unwrap();
        expected.extend(codec.clone().encode(&key(false), 2).unwrap());
        delivery
            .submit(&mut codec, &key(true), 1, |_| NvstInputWrite::Deferred)
            .unwrap();
        delivery
            .submit(&mut codec, &key(false), 2, |_| NvstInputWrite::Deferred)
            .unwrap();
        assert_eq!(delivery.pending.len(), 2);
        let mut delivered = Vec::new();
        delivery
            .flush(|message| {
                if delivered.is_empty() {
                    delivered.push(message.clone());
                    NvstInputWrite::Sent
                } else {
                    NvstInputWrite::Deferred
                }
            })
            .unwrap();
        assert_eq!(delivery.pending.len(), 1);
        delivery
            .flush(|message| {
                delivered.push(message.clone());
                NvstInputWrite::Sent
            })
            .unwrap();
        delivery
            .flush(|_| panic!("delivered input must not be retried"))
            .unwrap();
        assert_eq!(delivered, expected);
    }

    #[test]
    fn a_gamepad_batch_whose_second_message_is_deferred_sends_only_the_rest_later() {
        let mut delivery = NvstInputDelivery::default();
        let mut codec = NvstInputCodec::default();
        let expected = codec.clone().encode(&gamepad(), 1).unwrap();
        assert_eq!(expected.len(), 2);
        let mut delivered = Vec::new();
        delivery
            .submit(&mut codec, &gamepad(), 1, |message| {
                if delivered.is_empty() {
                    delivered.push(message.clone());
                    NvstInputWrite::Sent
                } else {
                    NvstInputWrite::Deferred
                }
            })
            .unwrap();
        delivery
            .flush(|message| {
                delivered.push(message.clone());
                NvstInputWrite::Sent
            })
            .unwrap();
        assert_eq!(delivered, expected);
    }

    #[test]
    fn repeated_refusals_keep_streaming_until_the_bounded_queue_is_full() {
        let mut delivery = NvstInputDelivery::default();
        let mut codec = NvstInputCodec::default();
        for _ in 0..PENDING_INPUT_MESSAGES {
            delivery
                .submit(&mut codec, &key(false), 1, |_| NvstInputWrite::Deferred)
                .unwrap();
        }
        assert!(matches!(
            delivery.submit(&mut codec, &key(false), 1, |_| NvstInputWrite::Deferred),
            Err(NvstInputDeliveryError::Exhausted)
        ));
        assert_eq!(delivery.pending.len(), PENDING_INPUT_MESSAGES);
        assert!(delivery.pending_bytes <= PENDING_INPUT_BYTES);
    }

    #[test]
    fn a_batch_that_does_not_fit_is_refused_whole_and_the_codec_is_restored() {
        let mut delivery = NvstInputDelivery::default();
        let mut codec = NvstInputCodec::default();
        for _ in 0..PENDING_INPUT_MESSAGES - 1 {
            delivery
                .submit(&mut codec, &key(false), 1, |_| NvstInputWrite::Deferred)
                .unwrap();
        }
        let expected = codec.clone().encode(&gamepad(), 1).unwrap();
        assert!(matches!(
            delivery.submit(&mut codec, &gamepad(), 1, |_| NvstInputWrite::Deferred),
            Err(NvstInputDeliveryError::Exhausted)
        ));
        assert_eq!(delivery.pending.len(), PENDING_INPUT_MESSAGES - 1);
        assert_eq!(codec.encode(&gamepad(), 1).unwrap(), expected);
    }

    #[test]
    fn byte_capacity_refuses_a_batch_before_any_new_write() {
        let mut delivery = NvstInputDelivery::default();
        let mut codec = NvstInputCodec::default();
        delivery.pending.push_back(NvstEncodedInput {
            route: NvstInputRoute::ControlReliable,
            bytes: vec![0; PENDING_INPUT_BYTES - 1],
        });
        delivery.pending_bytes = PENDING_INPUT_BYTES - 1;
        let mut writes = 0;
        assert!(matches!(
            delivery.submit(&mut codec, &key(false), 1, |message| {
                writes += 1;
                assert_eq!(message.bytes.len(), PENDING_INPUT_BYTES - 1);
                NvstInputWrite::Deferred
            }),
            Err(NvstInputDeliveryError::Exhausted)
        ));
        assert_eq!(writes, 1);
        assert_eq!(delivery.pending.len(), 1);
    }

    #[test]
    fn motion_is_dropped_instead_of_queued_or_sent_ahead_of_waiting_input() {
        let mut delivery = NvstInputDelivery::default();
        let mut codec = NvstInputCodec::default();
        let mut motion = vec![0; 22];
        motion[..4].copy_from_slice(&7_u32.to_le_bytes());
        delivery
            .submit(&mut codec, &motion, 1, |_| NvstInputWrite::Deferred)
            .unwrap();
        assert!(delivery.pending.is_empty());
        delivery
            .submit(&mut codec, &key(true), 1, |_| NvstInputWrite::Deferred)
            .unwrap();
        for _ in 0..1000 {
            delivery
                .submit(&mut codec, &motion, 1, |message| {
                    assert_eq!(message.route, NvstInputRoute::ControlReliable, "only the waiting key");
                    NvstInputWrite::Deferred
                })
                .unwrap();
        }
        assert_eq!(delivery.pending.len(), 1);
        assert_eq!(delivery.snapshot().dropped_motion, 1001);
    }

    #[test]
    fn a_closed_channel_is_reported_instead_of_retried_forever() {
        let mut delivery = NvstInputDelivery::default();
        delivery
            .submit(&mut NvstInputCodec::default(), &key(false), 1, |_| NvstInputWrite::Deferred)
            .unwrap();
        assert!(matches!(
            delivery.flush(|_| NvstInputWrite::Closed),
            Err(NvstInputDeliveryError::Closed)
        ));
        assert_eq!(delivery.pending.len(), 1);
    }
}
