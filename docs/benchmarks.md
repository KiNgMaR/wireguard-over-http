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

# Measure TCP upload and download with concurrent pings
cargo bench --locked --bench wireguard -- bulk0 bulk50

# Run all eight cases in sequence, about 15 minutes after build
cargo bench --locked --bench wireguard -- all
```

Run one benchmark process at a time on an otherwise quiet host. Pass one or more case names after `--` in the desired order, or use `all` alone. Each case starts fresh peers and adapter processes. Cases specify their own timings and ignore the interoperability test's `WG_HTTP_RTT` and `WG_HTTP_SOAK` settings.

| Case | Traffic | Simulated RTT | Measured per path |
| --- | --- | ---: | --- |
| `warm` (default) | Sequential ICMP and UDP, each with 56 B and 1,392 B payloads | 0 ms | 20,000 per protocol and size |
| `rtt50` | Sequential 56 B ICMP and 1,392 B UDP | 50 ms | 1,000 each |
| `local_50hz` | 56 B ICMP at 50 pings/s | 0 ms | 1,000 |
| `local_50hz_repeat` | Repeat of `local_50hz` with fresh peers | 0 ms | 1,000 |
| `rtt50_10hz` | 56 B ICMP at 10 pings/s | 50 ms | 1,000 |
| `rtt50_50hz` | 56 B ICMP at 50 pings/s | 50 ms | 1,000 |
| `bulk0` | One TCP stream and 56 B pings, HTTPS only | 0 ms | 15 s per direction |
| `bulk50` | One TCP stream and 56 B pings, HTTPS only | 50 ms | 110 s per direction |

### Find the output

The harness prints the output directory and each case's measurements. By default, each invocation creates a new directory under `target/benchmarks/`. To keep a named run, pass a new or empty directory. Relative paths start at the workspace root. Choose a directory outside `target/` to keep the files across `cargo clean`.

```sh
cargo bench --locked --bench wireguard -- warm --out target/benchmarks/baseline
cat target/benchmarks/baseline/summary.csv
```

- `summary.csv` lists the sample count and nearest-rank p50, p90 and p99 RTTs in milliseconds. Each `https_minus_direct` row subtracts the direct percentile from the HTTPS percentile **before rounding**. The two paths have separate sets of probes.
- `<case>.csv` contains each successful probe's traffic type, payload bytes, route, block, sequence number and RTT in nanoseconds.
- `bulk0-flows.csv` and `bulk50-flows.csv` record elapsed time, verified application bytes received, pings sent, timeouts and TCP payload rate in decimal Mbit/s. A ping that times out counts toward loss and has no RTT sample.

For fixed-rate tests, the log identifies blocks where pings started more than one interval late. If this happens frequently, the sender missed the requested rate. Repeat the measurement on a quieter host with profiling and race detection disabled.

## Measured results

These are the original measurements from 1 January 2027 on an Apple M3 Mac running macOS 27.3.1 arm64, with rustc 1.101.0 and Go 1.27.4. The release adapter was built from `ebc1f47`. That revision predates the Cargo benchmark target, so use the current checkout to repeat the workloads.

The numbers are a reference for this host and the local proxy. Internet routing, Cloudflare, WAN bandwidth limits and external packet loss were outside this test.

All latency cells show **p50 / p90 / p99 in milliseconds**. The unloaded runs received and verified every reply.

### Loopback

| Traffic | Direct WireGuard | WireGuard over HTTPS | Added RTT |
| --- | ---: | ---: | ---: |
| ICMP 56 B, sequential | 0.044 / 0.048 / 0.084 | 0.161 / 0.195 / 0.384 | 0.117 / 0.147 / 0.300 |
| ICMP 1,392 B, sequential | 0.049 / 0.053 / 0.067 | 0.166 / 0.186 / 0.418 | 0.117 / 0.133 / 0.350 |
| UDP 56 B, sequential | 0.046 / 0.049 / 0.057 | 0.160 / 0.179 / 0.407 | 0.114 / 0.130 / 0.351 |
| UDP 1,392 B, sequential | 0.051 / 0.055 / 0.065 | 0.168 / 0.187 / 0.409 | 0.118 / 0.133 / 0.344 |
| ICMP 56 B, 50/s | 0.636 / 0.903 / 1.607 | 1.670 / 2.493 / 8.146 | 1.034 / 1.589 / 6.538 |
| ICMP 56 B, 50/s repeat | 0.599 / 0.901 / 2.509 | 1.662 / 2.458 / 4.464 | 1.063 / 1.557 / 1.955 |

At 50 pings/s the median overhead stayed near 1 ms, while p99 varied considerably. Five HTTPS probes in the first run and four direct probes in the repeat started more than one 20 ms interval late. All were retained. Timing starts at the actual send, so the scheduling slip before sending is excluded.

### Simulated 50 ms round trip

| Traffic | Direct WireGuard | WireGuard over HTTPS | Added RTT |
| --- | ---: | ---: | ---: |
| ICMP 56 B, sequential | 53.11 / 53.62 / 54.44 | 53.41 / 54.21 / 57.32 | 0.30 / 0.59 / 2.88 |
| UDP 1,392 B, sequential | 54.01 / 55.56 / 57.44 | 54.30 / 55.87 / 58.09 | 0.28 / 0.31 / 0.65 |
| ICMP 56 B, 10/s | 54.88 / 55.81 / 56.90 | 55.64 / 56.93 / 59.85 | 0.77 / 1.12 / 2.95 |
| ICMP 56 B, 50/s | 53.35 / 54.40 / 57.94 | 135.21 / 156.66 / 163.43 | 81.86 / 102.26 / 105.49 |

The **ping rate** made a large difference. A pending receive poll can return an isolated reply while the upload completes. At 50 pings/s, new packets arrive every 20 ms and each HTTP request takes over 50 ms. With [one request in flight per direction](architecture.md#two-independent-requests), packets can wait for the next batch on both legs.

### Ping during a sustained TCP transfer

| Link | TCP direction | TCP payload Mbit/s | Ping p50 / p90 / p99 (ms) | Timeouts / attempts |
| --- | --- | ---: | ---: | ---: |
| Loopback | Upload | 723.29 | 1.74 / 2.56 / 3.48 | 0 / 892 |
| Loopback | Download | 710.05 | 1.66 / 2.46 / 3.31 | 1 / 807 |
| 50 ms simulated | Upload | 5.71 | 237.33 / 310.52 / 329.71 | 0 / 405 |
| 50 ms simulated | Download | 5.52 | 170.22 / 241.86 / 276.97 | 1 / 521 |

The [32-packet batch limit](architecture.md#http-protocol-v1) helps explain the drop in throughput. At exactly 50 ms per batch, 32 full 1,392-byte UDP payloads per cycle would carry about 7.13 Mbit/s per direction. TCP has its own overhead and the measured request cycles take longer. The 128-packet queue can hold four such batches.

## Measurement method

- **Paths.** The [latency harness](../adapter/tests/interop/latency_test.go) alternates which path runs first across blocks. It checks WireGuard endpoints before and after each block. Direct traffic uses loopback UDP. The adapted path uses both Rust processes and a local TLS proxy with the default polling interval and datagram cap.
- **Network delay.** In the 50 ms cases a UDP forwarder delays each direct datagram by 25 ms. The [TLS proxy](../adapter/tests/interop/proxy_test.go) waits 25 ms before forwarding each request and 25 ms before returning each response. Host scheduling, forwarding and timer overshoot are included in observed RTTs.
- **Echoes.** The client times each probe from write to reply read on a monotonic clock. The remote peer's IP stack answers actual IPv4 ICMP Echo Requests. UDP echoes use sockets inside the tunnel. A 1,392-byte payload plus 20 bytes of IPv4 and 8 bytes of ICMP or UDP fills the 1,420-byte tunnel MTU.
- **Timing.** Handshakes and warm-up probes are excluded. Sequential probes wait for the preceding reply. Fixed-rate pings follow a schedule that allows overlapping requests. A missing or invalid reply fails an unloaded run.
- **Load.** The [TCP test](../adapter/tests/interop/throughput_test.go) runs one upload, then one download, with two seconds of warm-up per direction. It verifies received 16 KiB blocks. Concurrent pings have a 1.5 s timeout and one outstanding request. After each probe, the test waits 15 ms on loopback or a uniformly varied 0–60 ms with delay to sample different parts of the batch cycle.
