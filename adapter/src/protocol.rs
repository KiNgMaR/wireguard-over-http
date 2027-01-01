//! Each HTTP body is a sequence of nonempty, length-prefixed UDP payloads.

use std::{collections::VecDeque, sync::Mutex, time::Duration};

use anyhow::{Result, ensure};
use axum::http::{HeaderMap, header};
use tokio::{sync::Notify, time::Instant};
use tracing::debug;

use crate::monitoring::Monitor;

pub const SEND: &str = "/v1/send";
pub const RECEIVE: &str = "/v1/receive";
pub const POLL_SECONDS: &str = "x-poll-seconds";
pub const MEDIA_TYPE: &str = "application/octet-stream";
pub const MAX_BODY: usize = 64 * 1024;
pub const MAX_BATCH: usize = 32;
pub const MAX_QUEUE: usize = 128;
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
    queue: Mutex<VecDeque<(Instant, Vec<u8>)>>,
    ready: Notify,
    monitor: Monitor,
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
        let evicted = if queue.len() == MAX_QUEUE {
            debug!("outbox full, dropping oldest datagram");
            queue.pop_front().map(|(_, packet)| packet.len())
        } else {
            None
        };
        queue.push_back((Instant::now(), packet.to_vec()));
        self.monitor.update(|c| {
            c.udp_in.add(1, packet.len());
            c.queued_bytes += packet.len();
            if let Some(bytes) = evicted {
                c.overflow += 1;
                c.queued_bytes -= bytes;
            }
            c.queued = queue.len();
            c.peak = c.peak.max(c.queued);
            c.oldest = queue.front().map(|(at, _)| *at);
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
        let before = queue.len();
        let mut expired_bytes = 0;
        while let Some((received, packet)) = queue.front() {
            if received.elapsed() < MAX_AGE {
                break;
            }
            expired_bytes += packet.len();
            queue.pop_front();
            debug!("dropping expired datagram");
        }
        let fresh = queue.len();
        let mut body = Vec::new();
        for _ in 0..MAX_BATCH {
            let Some((_, packet)) = queue.front() else {
                break;
            };
            if body.len() + 2 + packet.len() > MAX_BODY {
                break;
            }
            body.extend_from_slice(&(packet.len() as u16).to_be_bytes());
            body.extend_from_slice(packet);
            queue.pop_front();
        }
        self.monitor.update(|c| {
            let packets = fresh - queue.len();
            let payload_bytes = body.len() - 2 * packets;
            c.expired += (before - fresh) as u64;
            c.queued = queue.len();
            c.queued_bytes -= expired_bytes + payload_bytes;
            c.oldest = queue.front().map(|(at, _)| *at);
            if packets > 0 {
                c.batches += 1;
                c.batched.add(packets, payload_bytes);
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
        outbox.push(&[7; 65507]);
        outbox.push(&[8; 25]);
        outbox.push(&[9]);
        let first = outbox.try_batch().unwrap();
        assert_eq!(first.len(), MAX_BODY);
        assert_eq!(decode(&first, 65507).unwrap().len(), 2);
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
