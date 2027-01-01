# WireGuard benchmarks

The [benchmark harness](../adapter/tests/interop/benchmark_test.go) measures round trips **inside WireGuard**. It switches the same two live peers between direct UDP and the HTTPS adapter. A separate load test measures TCP throughput and ping latency during uploads and downloads.

All traffic stays on one machine. The tests use in-memory TUN interfaces, ephemeral loopback ports, fresh WireGuard keys, a temporary adapter token and a local TLS proxy. They leave system VPNs, routes, DNS and trust stores unchanged. See [measured results](#measured-results) below.

## Run from the workspace root

Install stable Rust, a C toolchain for TLS, and Go 1.23.1 or later. The first run may download Cargo and Go dependencies. The [Cargo target](../adapter/benches/wireguard.rs) builds the optimized adapter and supplies its path to the Go harness. No running adapter or external WireGuard installation is needed.

```sh
# Quick comparison of ICMP and UDP over loopback, about 20 seconds after build
cargo bench --locked --bench wireguard

# Compare two ping rates with simulated delay
cargo bench --locked --bench wireguard -- rtt50_10hz rtt50_50hz

# Measure single-stream TCP upload and download with concurrent pings
cargo bench --locked --bench wireguard -- bulk0 bulk50

# Measure aggregate throughput through one tunnel at 50 ms RTT
cargo bench --locked --bench wireguard -- bulk50 --streams 12 --monitoring

# Run all eight cases in sequence, about 15 minutes after build
cargo bench --locked --bench wireguard -- all
```

Run one benchmark process at a time on an otherwise quiet host. Pass one or more case names after `--` in the desired order, or use `all` alone. Each case starts fresh peers and adapter processes. Cases specify their own timings and ignore the interoperability test's `WG_HTTP_RTT` and `WG_HTTP_SOAK` settings.

`--streams N` sets the number of concurrent application TCP connections in each bulk test (1–64, default 1). All streams share one pair of WireGuard peers and the same two HTTPS connections. Use one stream to measure a single transfer and several to measure aggregate throughput.

`--monitoring` prints [per-adapter snapshots](architecture.md#monitoring-counters) once per second for any case. Each snapshot occupies one line so both adapters can share the terminal with the test output. The verified application rate appears at the end of each transfer.

| Case | Traffic | Simulated RTT | Measured per path |
| --- | --- | ---: | --- |
| `warm` (default) | Sequential ICMP and UDP, each with 56 B and 1,392 B payloads | 0 ms | 20,000 per protocol and size |
| `rtt50` | Sequential 56 B ICMP and 1,392 B UDP | 50 ms | 1,000 each |
| `local_50hz` | 56 B ICMP at 50 pings/s | 0 ms | 1,000 |
| `local_50hz_repeat` | Repeat of `local_50hz` with fresh peers | 0 ms | 1,000 |
| `rtt50_10hz` | 56 B ICMP at 10 pings/s | 50 ms | 1,000 |
| `rtt50_50hz` | 56 B ICMP at 50 pings/s | 50 ms | 1,000 |
| `bulk0` | TCP and concurrent 56 B pings, HTTPS only | 0 ms | 15 s per direction |
| `bulk50` | TCP and concurrent 56 B pings, HTTPS only | 50 ms | 110 s per direction |

### Find the output

The harness prints the output directory and each case's measurements. By default, each invocation creates a new directory under `target/benchmarks/`. To keep a named run, pass a new or empty directory. Relative paths start at the workspace root. Choose a directory outside `target/` to keep the files across `cargo clean`.

```sh
cargo bench --locked --bench wireguard -- warm --out target/benchmarks/baseline
cat target/benchmarks/baseline/summary.csv
```

- `summary.csv` lists the sample count and nearest-rank p50, p90 and p99 RTTs in milliseconds. Each `https_minus_direct` row subtracts the direct percentile from the HTTPS percentile **before rounding**. The two paths have separate sets of probes.
- `<case>.csv` contains each successful probe's traffic type, payload bytes, route, block, sequence number and RTT in nanoseconds.
- `bulk0-flows.csv` and `bulk50-flows.csv` record elapsed time, verified application bytes received, pings sent, timeouts, aggregate TCP payload rate in decimal Mbit/s and stream count. A ping that times out counts toward loss and has no RTT sample.

For fixed-rate tests, the log identifies blocks where pings started more than one interval late. If this happens frequently, the sender missed the requested rate. Repeat the measurement on a quieter host with profiling and race detection disabled.

## Measured results

Measurements were taken on 1 January 2027 on an Apple M3 Mac running macOS 27.3.1 arm64, with rustc 1.101.0 and Go 1.27.4. All tests used optimized Rust binaries. The [Linux buffer comparison](#linux-udp-receive-buffers) ran in a separate VM on that host.

The numbers are a reference for this host and the local proxy. Internet routing, Cloudflare, WAN bandwidth limits and external packet loss were outside this test.

All latency cells show **p50 / p90 / p99 in milliseconds**. The unloaded runs received and verified every reply.

### Throughput with larger batches

With 50 ms of simulated RTT, 12 parallel TCP streams through a **single tunnel** delivered **552 Mbit/s up and 553 Mbit/s down**. These are separate averages over 110 seconds in each direction. The receiver counted only verified TCP payloads. The ping columns show total ICMP RTT under load, including the simulated delay.

| Simulated RTT | TCP streams | Direction | TCP payload Mbit/s | Ping p50 / p90 / p99 (ms) | Timeouts / attempts |
| ---: | ---: | --- | ---: | ---: | ---: |
| 0 ms | 1 | Upload | 798.45 | 4.80 / 7.21 / 9.84 | 0 / 750 |
| 0 ms | 1 | Download | 632.46 | 5.46 / 10.92 / 22.69 | 0 / 712 |
| 50 ms | 1 | Upload | 135.57 | 115.15 / 148.17 / 162.05 | 0 / 746 |
| 50 ms | 1 | Download | 105.15 | 136.07 / 156.41 / 160.74 | 0 / 663 |
| 50 ms | 12 | Upload | 552.32 | 155.32 / 191.17 / 271.10 | 0 / 587 |
| 50 ms | 12 | Download | 553.36 | 156.24 / 193.73 / 292.19 | 0 / 578 |

One TCP stream reached 500 Mbit/s only on loopback without added delay. With 50 ms RTT, parallel streams kept more data in flight and gave the adapter more packets to send per HTTP round trip. Loaded ping p99 also rose, reaching 292 ms during the parallel download. Use the single-stream numbers for a single file transfer and the parallel numbers for a speed test that opens several connections.

The same batch settings covered both light and heavy loads. In the sequential probe test both outboxes peaked at one packet. During the 12-stream test the client outbox peaked at 13,606 packets and the server outbox at 7,212. In one upload interval the mean HTTP body size reached 8,387,910 bytes, within 1 KiB of the 8 MiB limit. Neither adapter reported queue evictions, expired packets, failed transfers or UDP errors. These counters cannot detect kernel drops or TCP retransmissions.

The largest resident memory samples in the parallel run were **62.1 MiB for the client and 52.5 MiB for the server**. Each adapter's RSS was sampled about every two seconds with `ps`. The figures exclude the WireGuard peers and TLS proxy and do not establish an upper bound on process memory. See [batching and memory bounds](architecture.md#batching-and-memory-bounds) for the enforced limits.

A second 12-stream run at 50 ms RTT used the default mode with monitoring off. It reached **595.92 Mbit/s up and 567.65 Mbit/s down**. The 609 upload pings measured 150.30 / 181.49 / 242.78 ms and the 590 download pings measured 151.95 / 196.64 / 299.74 ms. All returned. A single run in each mode cannot isolate monitoring overhead from run-to-run variation.

To repeat the measurements, run these commands separately.

```sh
cargo bench --locked --bench wireguard -- bulk50 --streams 12 --monitoring
cargo bench --locked --bench wireguard -- warm bulk0 bulk50 --monitoring
cargo bench --locked --bench wireguard -- bulk50 --streams 12
```

### Unloaded loopback latency with larger batches

Each row uses 20,000 sequential probes per path. The adapter sends one packet immediately when the request loop is free.

| Traffic | Direct WireGuard | WireGuard over HTTPS | Added RTT |
| --- | ---: | ---: | ---: |
| ICMP 56 B | 0.042 / 0.046 / 0.075 | 0.161 / 0.213 / 0.376 | 0.119 / 0.167 / 0.301 |
| ICMP 1,392 B | 0.048 / 0.052 / 0.100 | 0.172 / 0.209 / 0.435 | 0.124 / 0.156 / 0.335 |
| UDP 56 B | 0.044 / 0.048 / 0.064 | 0.166 / 0.227 / 0.499 | 0.122 / 0.179 / 0.435 |
| UDP 1,392 B | 0.050 / 0.056 / 0.126 | 0.173 / 0.198 / 0.381 | 0.123 / 0.142 / 0.255 |

### Linux UDP receive buffers

The `bulk0` workload ran twice in one Alpine Linux ARM64 VM with two virtual CPUs, 512 MiB of memory and Linux 6.12.115. Both adapters, both WireGuard peers and the proxy ran inside the guest. Each run used four TCP streams, 15 seconds per direction and no added delay. Only the guest's `net.core.rmem_max` changed between runs. The adapter requested 4 MiB in both cases.

| Guest limit (bytes) | Reported UDP rcvbuf | TCP up / down (Mbit/s) | Kernel receive drops | Ping timeouts / attempts | Ping p99 up / down (ms) |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 212,992 | 416 KiB | 903.66 / 907.54 | 12,573 | 3 / 1,503 | 3.60 / 4.03 |
| 4,194,304 | 8 MiB | 1,035.23 / 1,069.49 | 0 | 0 / 1,133 | 24.77 / 26.98 |

Both runs reported **zero outbox drops**. Kernel drops are the change in the guest-wide UDP `RcvbufErrors` counter in `/proc/net/snmp`. The larger buffer absorbed bursts before they reached the outbox. Throughput rose and the tail of the ping distribution got longer. See [checking Linux UDP drops](architecture.md#checking-linux-udp-drops) for how to distinguish these two queues.

To run this workload on a Linux host with its current buffer policy, use

```sh
GOMEMLIMIT=200MiB cargo bench --locked --bench wireguard -- bulk0 --streams 4 --monitoring
```

The VM ran precompiled binaries. Both runs set the Go runtime's memory target because an earlier run without it exhausted the small guest's memory. This setting applies to the test harness. The Rust adapters have their own bounds.

## Historical baseline

The original measurements below used release build `ebc1f47`, which limited batches to 32 packets and 64 KiB. That revision predates the Cargo benchmark target. Use the current checkout to repeat the workloads.

### Original loopback measurements

| Traffic | Direct WireGuard | WireGuard over HTTPS | Added RTT |
| --- | ---: | ---: | ---: |
| ICMP 56 B, sequential | 0.044 / 0.048 / 0.084 | 0.161 / 0.195 / 0.384 | 0.117 / 0.147 / 0.300 |
| ICMP 1,392 B, sequential | 0.049 / 0.053 / 0.067 | 0.166 / 0.186 / 0.418 | 0.117 / 0.133 / 0.350 |
| UDP 56 B, sequential | 0.046 / 0.049 / 0.057 | 0.160 / 0.179 / 0.407 | 0.114 / 0.130 / 0.351 |
| UDP 1,392 B, sequential | 0.051 / 0.055 / 0.065 | 0.168 / 0.187 / 0.409 | 0.118 / 0.133 / 0.344 |
| ICMP 56 B, 50/s | 0.636 / 0.903 / 1.607 | 1.670 / 2.493 / 8.146 | 1.034 / 1.589 / 6.538 |
| ICMP 56 B, 50/s repeat | 0.599 / 0.901 / 2.509 | 1.662 / 2.458 / 4.464 | 1.063 / 1.557 / 1.955 |

At 50 pings/s the median overhead stayed near 1 ms, while p99 varied considerably. Five HTTPS probes in the first run and four direct probes in the repeat started more than one 20 ms interval late. All were retained. Timing starts at the actual send, so the scheduling slip before sending is excluded.

### Original simulated 50 ms round trip

| Traffic | Direct WireGuard | WireGuard over HTTPS | Added RTT |
| --- | ---: | ---: | ---: |
| ICMP 56 B, sequential | 53.11 / 53.62 / 54.44 | 53.41 / 54.21 / 57.32 | 0.30 / 0.59 / 2.88 |
| UDP 1,392 B, sequential | 54.01 / 55.56 / 57.44 | 54.30 / 55.87 / 58.09 | 0.28 / 0.31 / 0.65 |
| ICMP 56 B, 10/s | 54.88 / 55.81 / 56.90 | 55.64 / 56.93 / 59.85 | 0.77 / 1.12 / 2.95 |
| ICMP 56 B, 50/s | 53.35 / 54.40 / 57.94 | 135.21 / 156.66 / 163.43 | 81.86 / 102.26 / 105.49 |

The **ping rate** made a large difference. A pending receive poll can return an isolated reply while the upload completes. At 50 pings/s, new packets arrive every 20 ms and each HTTP request takes over 50 ms. With [one request in flight per direction](architecture.md#two-independent-requests), packets can wait for the next batch on both legs.

### Original single-stream throughput

| Link | TCP direction | TCP payload Mbit/s | Ping p50 / p90 / p99 (ms) | Timeouts / attempts |
| --- | --- | ---: | ---: | ---: |
| Loopback | Upload | 723.29 | 1.74 / 2.56 / 3.48 | 0 / 892 |
| Loopback | Download | 710.05 | 1.66 / 2.46 / 3.31 | 1 / 807 |
| 50 ms simulated | Upload | 5.71 | 237.33 / 310.52 / 329.71 | 0 / 405 |
| 50 ms simulated | Download | 5.52 | 170.22 / 241.86 / 276.97 | 1 / 521 |

That build limited each batch to 32 packets and 64 KiB, with a 128-packet outbox. At exactly 50 ms per batch, 32 full 1,392-byte UDP payloads per cycle would carry about 7.13 Mbit/s per direction. TCP has its own overhead and the measured request cycles take longer.

## Measurement method

- **Paths.** The [latency harness](../adapter/tests/interop/latency_test.go) alternates which path runs first across blocks. It checks WireGuard endpoints before and after each block. Direct traffic uses loopback UDP. The adapted path uses both Rust processes and a local TLS proxy with the default polling interval and datagram cap.
- **Network delay.** In the 50 ms cases a UDP forwarder delays each direct datagram by 25 ms. The [TLS proxy](../adapter/tests/interop/proxy_test.go) waits 25 ms before forwarding each request and 25 ms before returning each response. Host scheduling, forwarding and timer overshoot are included in observed RTTs.
- **Echoes.** The client times each probe from write to reply read on a monotonic clock. The remote peer's IP stack answers actual IPv4 ICMP Echo Requests. UDP echoes use sockets inside the tunnel. A 1,392-byte payload plus 20 bytes of IPv4 and 8 bytes of ICMP or UDP fills the 1,420-byte tunnel MTU.
- **Timing.** Handshakes and warm-up probes are excluded. Sequential probes wait for the preceding reply. Fixed-rate pings follow a schedule that allows overlapping requests. A missing or invalid reply fails an unloaded run.
- **Load.** The [TCP test](../adapter/tests/interop/throughput_test.go) runs an upload, then a download. It establishes all requested streams before starting a two-second warm-up in each direction. The receiver verifies full 16 KiB blocks on every stream and sums their bytes over the same timed interval. Concurrent pings have a 1.5 s timeout and one outstanding request. After each probe, the test waits 15 ms on loopback or a uniformly varied 0–60 ms with delay to sample different parts of the batch cycle.
