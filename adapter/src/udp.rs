use std::{io, net::SocketAddr, sync::Mutex, time::Duration};

use anyhow::{Context, Result, ensure};
use socket2::SockRef;
use tokio::{net::UdpSocket, time::sleep};
use tracing::{debug, info, warn};

use crate::{monitoring::Monitor, protocol::Outbox};

/// A single socket in both directions keeps the endpoint seen by WireGuard stable.
pub struct Udp {
    socket: UdpSocket,
    peer: Peer,
    pub outbox: Outbox,
    pub monitor: Monitor,
    pub limit: usize,
}

enum Peer {
    Connected,
    Loopback(Mutex<Option<SocketAddr>>),
}

impl Udp {
    pub async fn bind(
        bind: SocketAddr,
        peer: Option<SocketAddr>,
        limit: u16,
        monitor: Monitor,
    ) -> Result<Self> {
        let socket = UdpSocket::bind(bind)
            .await
            .with_context(|| format!("binding UDP {bind}"))?;
        // WireGuard can emit a burst while the adapter is handling HTTPS.
        // The OS may cap this hint. Keep working with the available buffer.
        const RECEIVE_BUFFER: usize = 4 * 1024 * 1024;
        let udp = SockRef::from(&socket);
        if udp
            .recv_buffer_size()
            .is_ok_and(|size| size < RECEIVE_BUFFER)
            && let Err(error) = udp.set_recv_buffer_size(RECEIVE_BUFFER)
        {
            warn!(%error, "could not enlarge UDP receive buffer");
        }
        let receive_buffer = udp.recv_buffer_size().ok();
        monitor.update(|c| c.udp_receive_buffer = receive_buffer);
        debug!(bytes = ?receive_buffer, "UDP receive buffer");
        let local = socket.local_addr()?;
        let peer = if let Some(target) = peer {
            ensure!(
                target.port() != 0 && !target.ip().is_unspecified() && !target.ip().is_multicast(),
                "expected a unicast UDP destination with a nonzero port"
            );
            ensure!(
                bind.is_ipv4() == target.is_ipv4(),
                "UDP address families differ"
            );
            socket
                .connect(target)
                .await
                .with_context(|| format!("connecting UDP to {target}"))?;
            ensure!(
                socket.local_addr()? != target,
                "UDP socket cannot forward to itself"
            );
            info!(local = %socket.local_addr()?, %target, "connected UDP");
            Peer::Connected
        } else {
            ensure!(
                bind.ip().is_loopback(),
                "--udp-peer is required for a non-loopback listener"
            );
            info!(%local, "listening for local WireGuard datagrams");
            Peer::Loopback(Mutex::new(None))
        };
        Ok(Self {
            socket,
            peer,
            outbox: Outbox::new(monitor.clone()),
            monitor,
            limit: usize::from(limit),
        })
    }

    pub async fn read_loop(&self) {
        // Read a whole UDP packet even when the configured limit is lower.
        // A short receive buffer could silently turn an oversized packet into a valid one.
        let mut buf = vec![0; 65536];
        loop {
            let (n, source) = match self.socket.recv_from(&mut buf).await {
                Ok(packet) => packet,
                Err(error) => {
                    self.monitor.update(|c| c.udp_errors += 1);
                    // A connected UDP socket can report e.g. an ICMP port unreachable
                    // while the WireGuard process is restarting.
                    warn!(%error, "UDP receive failed");
                    sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            if n == 0 || n > self.limit {
                self.monitor.update(|c| c.invalid += 1);
                debug!(bytes = n, "dropping empty or oversized datagram");
                continue;
            }
            if let Peer::Loopback(peer) = &self.peer {
                if !source.ip().is_loopback() {
                    self.monitor.update(|c| c.invalid += 1);
                    continue;
                }
                let mut peer = peer.lock().unwrap();
                if *peer != Some(source) {
                    info!(%source, "learned local WireGuard endpoint");
                    *peer = Some(source);
                }
            }
            self.outbox.push(&buf[..n]);
        }
    }

    pub async fn forward(&self, packets: &[&[u8]]) -> io::Result<()> {
        let destination = match &self.peer {
            Peer::Connected => None,
            Peer::Loopback(peer) => {
                let Some(addr) = *peer.lock().unwrap() else {
                    self.monitor.update(|c| c.no_peer += packets.len() as u64);
                    debug!("dropping batch until the local endpoint is known");
                    return Ok(());
                };
                Some(addr)
            }
        };
        for packet in packets {
            let bytes = match destination {
                Some(addr) => self.socket.send_to(packet, addr).await,
                None => self.socket.send(packet).await,
            }
            .inspect_err(|_| self.monitor.update(|c| c.udp_errors += 1))?;
            self.monitor.update(|c| c.udp_out.add(1, bytes));
        }
        debug!(packets = packets.len(), "forwarded UDP batch");
        Ok(())
    }
}
