//! Each HTTP body is a sequence of nonempty, length-prefixed UDP payloads.

use std::{collections::VecDeque, sync::Mutex, time::Duration};

use anyhow::{Result, ensure};
use axum::http::{HeaderMap, header};
use tokio::{sync::Notify, time::Instant};
use tracing::debug;

use crate::monitoring::{Counters, Monitor};

pub const SEND: &str = "/v1/send";
pub const RECEIVE: &str = "/v1/receive";
pub const POLL_SECONDS: &str = "x-poll-seconds";
pub const MEDIA_TYPE: &str = "application/octet-stream";
// A 500 Mbit/s flow needs over 3 MB per 50 ms round trip, before HTTP,
// encryption and local forwarding time. These are ceilings, never fill targets.
pub const MAX_BODY: usize = 8 * 1024 * 1024;
pub const MAX_BATCH: usize = 8192;
pub const MAX_QUEUE: usize = 16384;
pub const MAX_QUEUE_BYTES: usize = 32 * 1024 * 1024;
const MAX_AGE: Duration = Duration::from_secs(3);

pub fn is_binary(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(MEDIA_TYPE.as_bytes()))
}

/// Check the *entire* body before allowing the first packet to reach a socket.
pub fn decode(mut body: &[u8], limit: usize) -> Result<Vec<&[u8]>> {
    ensure!(
        !body.is_empty() && body.len() <= MAX_BODY,
        "invalid batch size"
    );
    let mut packets = Vec::new();
    while !body.is_empty() {
        ensure!(packets.len() < MAX_BATCH, "too many datagrams");
        let Some((prefix, rest)) = body.split_first_chunk::<2>() else {
            anyhow::bail!("missing length");
        };
        let len = usize::from(u16::from_be_bytes(*prefix));
        ensure!(
            (1..=limit).contains(&len) && len <= rest.len(),
            "invalid datagram length"
        );
        packets.push(&rest[..len]);
        body = &rest[len..];
    }
    Ok(packets)
}

#[derive(Default)]
pub struct Outbox {
    queue: Mutex<Queue>,
    ready: Notify,
    monitor: Monitor,
}

#[derive(Default)]
struct Queue {
    packets: VecDeque<(Instant, Box<[u8]>)>,
    bytes: usize,
}

impl Queue {
    fn remove_first(&mut self) {
        let (_, packet) = self.packets.pop_front().unwrap();
        self.bytes -= packet.len();
    }

    fn record(&self, counters: &mut Counters) {
        counters.queued = self.packets.len();
        counters.queued_bytes = self.bytes;
        counters.peak = counters.peak.max(counters.queued);
        counters.oldest = self.packets.front().map(|(at, _)| *at);
    }
}

impl Outbox {
    pub fn new(monitor: Monitor) -> Self {
        Self {
            monitor,
            ..Self::default()
        }
    }

    // One producer (UDP) and one consumer (HTTP) per adapter. Never wait for
    // HTTP while reading UDP, even during an outage.
    pub fn push(&self, packet: &[u8]) {
        let mut queue = self.queue.lock().unwrap();
        queue.packets.push_back((Instant::now(), packet.into()));
        queue.bytes += packet.len();
        let mut evicted = 0;
        while queue.packets.len() > MAX_QUEUE || queue.bytes > MAX_QUEUE_BYTES {
            queue.remove_first();
            evicted += 1;
        }
        if evicted > 0 {
            debug!(evicted, "outbox full, dropping oldest datagrams");
        }
        self.monitor.update(|c| {
            c.udp_in.add(1, packet.len());
            c.overflow += evicted;
            c.full_arrivals += u64::from(evicted != 0);
            queue.record(c);
        });
        drop(queue);
        self.ready.notify_one();
    }

    pub async fn next_batch(&self) -> Vec<u8> {
        loop {
            if let Some(batch) = self.try_batch() {
                return batch;
            }
            self.ready.notified().await;
        }
    }

    fn try_batch(&self) -> Option<Vec<u8>> {
        let mut queue = self.queue.lock().unwrap();
        let before = queue.packets.len();
        while let Some((received, _)) = queue.packets.front() {
            if received.elapsed() < MAX_AGE {
                break;
            }
            queue.remove_first();
            debug!("dropping expired datagram");
        }
        // Avoid repeated reallocations and copies during a large transfer.
        let fresh = queue.packets.len();
        let capacity = (queue.bytes + 2 * fresh).min(MAX_BODY);
        let mut body = Vec::with_capacity(capacity);
        for _ in 0..MAX_BATCH {
            let Some((_, packet)) = queue.packets.front() else {
                break;
            };
            if body.len() + 2 + packet.len() > MAX_BODY {
                break;
            }
            body.extend_from_slice(&(packet.len() as u16).to_be_bytes());
            body.extend_from_slice(packet);
            queue.remove_first();
        }
        self.monitor.update(|c| {
            let packets = fresh - queue.packets.len();
            c.expired += (before - fresh) as u64;
            queue.record(c);
            if packets > 0 {
                c.batches += 1;
                c.body_bytes += body.len() as u64;
                c.batched.add(packets, body.len() - 2 * packets);
            }
        });
        (!body.is_empty()).then_some(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framing_preserves_boundaries_and_network_byte_order() {
        let outbox = Outbox::default();
        outbox.push(&[0, 1, 0xff]);
        outbox.push(&[0; 256]);
        let batch = outbox.try_batch().unwrap();
        assert_eq!(&batch[..7], &[0, 3, 0, 1, 0xff, 1, 0]);
        let packets = decode(&batch, 256).unwrap();
        assert_eq!(packets, [&[0, 1, 0xff][..], &[0; 256]]);
        assert!(decode(&batch, 255).is_err());
    }

    #[test]
    fn rejects_empty_truncated_and_excessive_batches() {
        for malformed in [&[][..], &[0], &[0, 0], &[0, 2, 1], &[0, 1, 9, 0]] {
            assert!(decode(malformed, 2048).is_err());
        }
        assert!(decode(&[0, 1, 0].repeat(MAX_BATCH + 1), 2048).is_err());
        assert!(decode(&vec![1; MAX_BODY + 1], 2048).is_err());
    }

    #[test]
    fn batches_stop_at_the_byte_limit_without_splitting_a_packet() {
        let outbox = Outbox::default();
        const FRAME: usize = 4096;
        for _ in 0..MAX_BODY / FRAME {
            outbox.push(&[7; FRAME - 2]);
        }
        outbox.push(&[9]);
        let first = outbox.try_batch().unwrap();
        assert_eq!(first.len(), MAX_BODY);
        assert_eq!(decode(&first, 65507).unwrap().len(), MAX_BODY / FRAME);
        assert_eq!(outbox.try_batch().unwrap(), [0, 1, 9]);
        assert!(outbox.try_batch().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn queue_discards_oldest_on_overflow_and_expires_stale_packets() {
        let outbox = Outbox::default();
        for n in 0..=MAX_QUEUE {
            outbox.push(&[n as u8]);
        }
        let batch = outbox.next_batch().await;
        let packets = decode(&batch, 1).unwrap();
        assert_eq!(packets.len(), MAX_BATCH);
        assert_eq!(packets[0], &[1]);
        tokio::time::advance(MAX_AGE).await;
        outbox.push(&[42]);
        assert_eq!(outbox.next_batch().await, [0, 1, 42]);
        assert!(outbox.try_batch().is_none());
    }
}
