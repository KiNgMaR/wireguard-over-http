//! Local counters only. A slow terminal must never stall the UDP or HTTP loops.

use std::{
    env,
    io::{self, IsTerminal, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use tokio::time::Instant;

use crate::{
    cli::Mode,
    protocol::{MAX_BATCH, MAX_BODY, MAX_QUEUE, MAX_QUEUE_BYTES},
};

#[derive(Clone, Copy, Default)]
pub struct Traffic {
    packets: u64,
    bytes: u64,
}

impl Traffic {
    pub fn add(&mut self, packets: usize, bytes: usize) {
        self.packets += packets as u64;
        self.bytes += bytes as u64;
    }

    fn rates(self, previous: Self, seconds: f64) -> (f64, f64) {
        let bits = (self.bytes - previous.bytes) as f64 * 8.0;
        (
            bits / seconds / 1e6,
            (self.packets - previous.packets) as f64 / seconds,
        )
    }
}

#[derive(Clone, Copy, Default)]
pub struct Counters {
    pub udp_in: Traffic,
    pub batched: Traffic,
    pub udp_out: Traffic,
    pub udp_receive_buffer: Option<usize>,
    pub batches: u64,
    pub body_bytes: u64,
    pub queued: usize,
    pub queued_bytes: usize,
    pub peak: usize,
    pub oldest: Option<Instant>,
    pub overflow: u64,
    pub full_arrivals: u64,
    pub expired: u64,
    pub invalid: u64,
    pub no_peer: u64,
    pub udp_errors: u64,
    pub transfers_ok: u64,
    pub transfer_errors: u64,
    pub empty_polls: u64,
}

#[derive(Default)]
struct Shared {
    counters: Mutex<Counters>,
    redraw: AtomicBool,
}

#[derive(Clone, Default)]
pub struct Monitor(Option<Arc<Shared>>);

impl Monitor {
    pub fn start(enabled: bool, mode: &Mode) -> io::Result<Self> {
        if !enabled {
            return Ok(Self::default());
        }
        let shared = Arc::new(Shared::default());
        let weak = Arc::downgrade(&shared);
        let mut display = Display::new(mode);
        thread::Builder::new()
            .name("monitoring".into())
            .spawn(move || {
                let mut out = io::stdout();
                let live =
                    out.is_terminal() && env::var_os("TERM").is_none_or(|term| term != "dumb");
                loop {
                    thread::sleep(Duration::from_secs(1));
                    let Some(shared) = weak.upgrade() else { break };
                    let counters = *shared.counters.lock().unwrap();
                    let frame = display.render(counters, Instant::now(), live);
                    // A log message since the last frame moves the terminal cursor.
                    // Start below it instead of overwriting a diagnostic.
                    let redraw = live && shared.redraw.swap(true, Ordering::Relaxed);
                    let result = if redraw {
                        write!(out, "\x1b[{}A\x1b[J{frame}", frame.lines().count())
                    } else {
                        out.write_all(frame.as_bytes())
                    };
                    if result.and_then(|_| out.flush()).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self(Some(shared)))
    }

    pub fn update(&self, record: impl FnOnce(&mut Counters)) {
        if let Some(shared) = &self.0 {
            record(&mut shared.counters.lock().unwrap());
        }
    }

    pub fn log_writer(&self) -> impl Fn() -> io::Stderr + use<> {
        let terminal = self
            .0
            .as_ref()
            .filter(|_| io::stderr().is_terminal())
            .map(Arc::downgrade);
        move || {
            if let Some(shared) = terminal.as_ref().and_then(|weak| weak.upgrade()) {
                shared.redraw.store(false, Ordering::Relaxed);
            }
            io::stderr()
        }
    }
}

struct Display {
    role: &'static str,
    direction: &'static str,
    started: Instant,
    last: Instant,
    previous: Counters,
}

impl Display {
    fn new(mode: &Mode) -> Self {
        let (role, direction) = match mode {
            Mode::Client(_) => ("client", "upload"),
            Mode::Server(_) => ("server", "download"),
        };
        let now = Instant::now();
        Self {
            role,
            direction,
            started: now,
            last: now,
            previous: Counters::default(),
        }
    }

    fn render(&mut self, c: Counters, now: Instant, live: bool) -> String {
        use std::fmt::Write as _;
        let seconds = (now - self.last).as_secs_f64().max(1e-9);
        let uptime = (now - self.started).as_secs();
        let old = self.previous;
        self.previous = c;
        self.last = now;
        let age = c
            .oldest
            .map_or(0, |at| now.saturating_duration_since(at).as_millis());
        let overflows = c.overflow - old.overflow;
        let incoming = c.udp_in.packets - old.udp_in.packets;
        // One large arrival can evict several smaller packets at the byte limit.
        let full_pct =
            100.0 * (c.full_arrivals - old.full_arrivals) as f64 / incoming.max(1) as f64;
        let batches = c.batches - old.batches;
        let avg = (c.batched.packets - old.batched.packets) as f64 / batches.max(1) as f64;
        let avg_body = (c.body_bytes - old.body_bytes) as f64 / batches.max(1) as f64;
        let mut out = String::new();
        if live {
            write!(
                out,
                "wg-http  |  {}  |  {} outbox  |  up {uptime}s",
                self.role, self.direction
            )
            .unwrap();
            if let Some(bytes) = c.udp_receive_buffer {
                write!(out, "  |  UDP rcvbuf {} KiB", bytes / 1024).unwrap();
            }
            writeln!(
                out,
                "\n{:12} {:>10} {:>10} {:>13} {:>17}",
                "", "Mbit/s", "pkt/s", "packets", "bytes"
            )
            .unwrap();
        } else {
            write!(
                out,
                "monitor role={} uptime_s={uptime} outbox={}",
                self.role, self.direction
            )
            .unwrap();
            if let Some(bytes) = c.udp_receive_buffer {
                write!(out, " udp_rcvbuf_bytes={bytes}").unwrap();
            }
        }
        for (label, name, traffic, previous) in [
            ("UDP in", "udp_in", c.udp_in, old.udp_in),
            ("Batched", "batched", c.batched, old.batched),
            ("UDP out", "udp_out", c.udp_out, old.udp_out),
        ] {
            let (mbps, pps) = traffic.rates(previous, seconds);
            let Traffic { packets, bytes } = traffic;
            if live {
                writeln!(
                    out,
                    "{label:<12} {mbps:>10.3} {pps:>10.1} {packets:>13} {bytes:>17}"
                )
                .unwrap();
            } else {
                write!(out, " {name}_mbps={mbps:.3} {name}_pps={pps:.1} {name}_packets={packets} {name}_bytes={bytes}").unwrap();
            }
        }
        let Counters {
            queued,
            queued_bytes,
            peak,
            batches,
            overflow,
            expired,
            invalid,
            no_peer,
            transfers_ok,
            empty_polls,
            transfer_errors,
            udp_errors,
            ..
        } = c;
        if live {
            let queued_kib = queued_bytes as f64 / 1024.0;
            let queue_limit_kib = MAX_QUEUE_BYTES / 1024;
            let avg_kib = avg_body / 1024.0;
            let limit_kib = MAX_BODY / 1024;
            writeln!(
                out,
                "Outbox     {queued}/{MAX_QUEUE} packets  {queued_kib:.1}/{queue_limit_kib} KiB  peak {peak}  oldest {age} ms\n\
                 Batches    {batches} total   avg {avg:.1}/{MAX_BATCH} packets   {avg_kib:.1}/{limit_kib} KiB\n\
                 Drops      full {overflow} (+{overflows}, {full_pct:.2}%)   expired {expired}   invalid {invalid}   no peer {no_peer}\n\
                 Transfers  {transfers_ok} OK ({empty_polls} idle)   {transfer_errors} failed   {udp_errors} UDP errors"
            ).unwrap();
        } else {
            writeln!(
                out,
                " queue={queued}/{MAX_QUEUE} queue_bytes={queued_bytes} queue_byte_limit={MAX_QUEUE_BYTES} peak={peak} oldest_ms={age} \
                 batches={batches} avg_packets={avg:.1} limit={MAX_BATCH} \
                 avg_body_bytes={avg_body:.1} body_limit={MAX_BODY} \
                 drops_full={overflow} new_full={overflows} full_pct={full_pct:.2} \
                 expired={expired} invalid={invalid} no_peer={no_peer} \
                 transfers_ok={transfers_ok} empty_polls={empty_polls} failed={transfer_errors} udp_errors={udp_errors}"
            ).unwrap();
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{cli::Cli, protocol::Outbox};
    use clap::Parser;

    #[test]
    fn disabled_monitor_skips_counter_updates() {
        Monitor::default().update(|_| panic!("monitoring is off"));
    }

    #[test]
    fn byte_limit_can_evict_multiple_datagrams_on_a_single_arrival() {
        let shared = Arc::new(Shared::default());
        let outbox = Outbox::new(Monitor(Some(shared.clone())));
        outbox.push(&[0]);
        outbox.push(&[0; 31]);
        for _ in 1..MAX_QUEUE_BYTES / 4096 {
            outbox.push(&[1; 4096]);
        }
        outbox.push(&[2; 8192]);
        let c = *shared.counters.lock().unwrap();
        assert_eq!(c.queued_bytes, MAX_QUEUE_BYTES);
        assert!(c.peak < MAX_QUEUE);
        assert_eq!(c.overflow, 3);
        assert_eq!(c.full_arrivals, 1);
        assert_eq!(c.udp_in.packets, c.queued as u64 + c.overflow);
    }

    #[tokio::test(start_paused = true)]
    async fn outbox_accounts_for_every_packet_and_excludes_length_prefixes() {
        let shared = Arc::new(Shared::default());
        let outbox = Outbox::new(Monitor(Some(shared.clone())));
        let snapshot = || *shared.counters.lock().unwrap();
        // Evict different lengths so counting the replacement packet would be wrong.
        outbox.push(&[0]);
        outbox.push(&[0; 7]);
        tokio::time::advance(Duration::from_millis(250)).await;
        for _ in 0..MAX_QUEUE {
            outbox.push(&[1, 2, 3]);
        }
        let full = snapshot();
        assert_eq!(full.udp_in.packets, MAX_QUEUE as u64 + 2);
        assert_eq!(full.udp_in.bytes, MAX_QUEUE as u64 * 3 + 8);
        assert_eq!(full.queued_bytes, MAX_QUEUE * 3);
        assert_eq!(full.full_arrivals, 2);
        assert_eq!(
            (full.overflow, full.queued, full.peak),
            (2, MAX_QUEUE, MAX_QUEUE)
        );
        assert_eq!(full.oldest, Some(Instant::now()));

        assert_eq!(outbox.next_batch().await.len(), MAX_BATCH * 5);
        let partial = snapshot();
        assert_eq!(partial.batched.bytes, MAX_BATCH as u64 * 3);
        assert_eq!(partial.body_bytes, MAX_BATCH as u64 * 5);
        assert_eq!(partial.queued, MAX_QUEUE - MAX_BATCH);
        assert_eq!(partial.queued_bytes, partial.queued * 3);

        tokio::time::advance(Duration::from_secs(3)).await;
        outbox.push(&[4]);
        outbox.next_batch().await;
        let drained = snapshot();
        assert_eq!(drained.queued_bytes, 0);
        assert_eq!(
            (drained.queued, drained.oldest, drained.peak),
            (0, None, MAX_QUEUE)
        );
        assert_eq!(drained.batches, 2);
        assert_eq!(drained.expired, partial.queued as u64);
        assert_eq!(drained.batched.bytes, partial.batched.bytes + 1);
        assert_eq!(
            drained.udp_in.packets,
            drained.batched.packets + drained.expired + drained.overflow
        );
    }

    #[test]
    fn rates_and_batch_averages_use_the_last_interval_and_totals_survive_idle_time() {
        let cli = Cli::try_parse_from(["wg-http", "server"]).unwrap();
        let mut display = Display::new(&cli.mode);
        let start = display.started;
        let mut sample = Counters {
            udp_receive_buffer: Some(425_984),
            oldest: Some(start + Duration::from_millis(1980)),
            queued: 1,
            peak: MAX_QUEUE,
            overflow: 2,
            full_arrivals: 2,
            batches: 2,
            body_bytes: 175_014,
            ..Counters::default()
        };
        sample.udp_in.add(10, 250_000);
        sample.batched.add(7, 175_000);
        let line = display.render(sample, start + Duration::from_secs(2), false);
        assert!(line.starts_with("monitor role=server uptime_s=2 outbox=download "));
        assert!(line.contains("udp_rcvbuf_bytes=425984"));
        assert!(line.contains("udp_in_mbps=1.000 udp_in_pps=5.0"));
        assert!(line.contains("oldest_ms=20"));
        assert!(line.contains("batches=2 avg_packets=3.5"));
        assert!(line.contains("avg_body_bytes=87507.0"));
        assert!(line.contains("drops_full=2 new_full=2 full_pct=20.00 "));
        let idle = display.render(sample, start + Duration::from_secs(3), false);
        assert!(idle.contains("udp_in_mbps=0.000 udp_in_pps=0.0 udp_in_packets=10"));
        assert!(idle.contains("oldest_ms=1020"));
        assert!(idle.contains("batches=2 avg_packets=0.0"));
        assert!(idle.contains("avg_body_bytes=0.0"));
        assert!(idle.contains("drops_full=2 new_full=0 full_pct=0.00 "));
    }

    #[test]
    fn live_display_identifies_client_outbox_and_fits_a_standard_terminal() {
        let cli =
            Cli::try_parse_from(["wg-http", "client", "--server", "https://relay.test"]).unwrap();
        let mut display = Display::new(&cli.mode);
        let frame = display.render(
            Counters {
                udp_receive_buffer: Some(4 * 1024 * 1024),
                queued: MAX_QUEUE,
                queued_bytes: MAX_QUEUE_BYTES,
                peak: MAX_QUEUE,
                oldest: Some(display.started),
                ..Counters::default()
            },
            display.started + Duration::from_secs(1),
            true,
        );
        assert!(frame.contains("client  |  upload outbox"));
        assert!(frame.contains("UDP rcvbuf 4096 KiB"));
        assert!(frame.contains("16384/16384 packets"));
        assert!(frame.contains("32768.0/32768 KiB"));
        assert!(frame.contains("UDP in") && frame.contains("Batched") && frame.contains("UDP out"));
        assert!(frame.lines().all(|line| line.len() < 80));
        assert!(!frame.contains("relay.test"));
    }
}
