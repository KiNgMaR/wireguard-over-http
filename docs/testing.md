# Testing

## Rust suite

From the workspace root with stable Rust, run

```sh
cargo fmt --all -- --check
cargo test --workspace --locked
cargo clippy --workspace --all-targets -- -D warnings
```

The normal suite covers framing, invalid input, the packet and byte limits on queues, packet expiry and CLI validation. The forwarding tests launch the built adapter, bind ephemeral local ports, and send bytes through real UDP and HTTP sockets. They check that large batches preserve packet order and boundaries and that [monitoring counters](architecture.md#monitoring-counters) account for both directions, rejected packets, idle polls and failed requests.

The HTTP tests split records across HTTP chunks and hold uploads open with `Expect: 100-continue` to check that excess requests receive HTTP 429 and slots become available again. A mock origin returns gateway errors, oversized replies and malformed bodies to check recovery. The suite requires IPv4 and IPv6 loopback but no WireGuard configuration.

## WireGuard over HTTPS

The [interoperability harness](../adapter/tests/interop/interop_test.go) uses the upstream [wireguard-go](https://git.zx2c4.com/wireguard-go/) device implementation with two in-memory TUN interfaces. This test and the [benchmarks](benchmarks.md) require Go 1.23.1 or later. Cargo builds the Rust executable and passes its path to the Go test. The first run may download modules listed in [go.mod](../adapter/tests/interop/go.mod).

```sh
cargo test --locked --test interop -- --ignored --nocapture
```

The test creates fresh WireGuard keys, an adapter token and a temporary certificate authority. It uses ephemeral ports and requires permission to bind sockets. The packets travel on loopback. The harness leaves system WireGuard profiles, routing tables, DNS and trust stores unchanged.

```mermaid
flowchart TD
    A["In-memory TUN A"] <--> WA["wireguard-go A"]
    WA <-->|UDP| C["Rust client"]
    C <-->|"HTTPS · relay.test"| R["Local TLS proxy"]
    R <-->|HTTP| S["Rust server"]
    S <-->|UDP| WB["wireguard-go B"]
    WB <--> B["In-memory TUN B"]
```

The client connects to `relay.test` using `--resolve 127.0.0.1` and verifies the proxy using `--ca-cert`. On macOS the test also binds TCP to `lo0`. The proxy checks the TLS hostname, HTTP host, request method, protocol version and separation of the two connections.

The test performs a WireGuard handshake and sends random 1,392-byte UDP payloads in both directions. With IPv4 and UDP headers each packet fills the 1,420-byte tunnel MTU. Both adapters enforce a 1,500-byte outer payload cap.

The proxy lets an idle poll expire and interrupts the following poll. A warning about a closed connection is expected. The test waits for polling to recover, sends traffic from the server-side peer first and checks that its learned UDP endpoint stayed the same. Finally, it compares a 128 KiB HTTP request and its echo over a TCP connection **inside** WireGuard. Both ends of that inner connection run on the in-memory IP stacks.

For a longer test, set `WG_HTTP_SOAK` to a Go duration. A three-minute run gives active peers time to rekey.

```sh
WG_HTTP_SOAK=3m cargo test --release --locked --test interop -- --ignored --nocapture
```

The log reports completed pairs of full-size UDP datagrams and whether the last handshake timestamp changed. To simulate a more distant relay, set `WG_HTTP_RTT`. The proxy sleeps for half the requested duration on the way to the origin and half on the way back. This models request latency without altering host networking.

```sh
WG_HTTP_RTT=200ms cargo test --release --locked --test interop -- --ignored --nocapture
```

Real proxy behavior and the client's VPN routing policy still need a two-host test.

## Performance measurements

The [benchmark suite](benchmarks.md) reuses the WireGuard peers and TLS proxy. The interoperability command above also checks percentile calculations, case selection and output directory handling. The timed workloads run separately. For example, compare ping latency at 10 and 50 packets per second with the same simulated 50 ms round trip on both paths.

```sh
cargo bench --locked --bench wireguard -- rtt50_10hz rtt50_50hz
```

The benchmark cases specify their own delay and duration. `WG_HTTP_RTT` and `WG_HTTP_SOAK` apply only to the interoperability test.

To compare a single TCP connection with a speed test, run these separately on a quiet machine. Each command measures upload and download for 110 seconds apiece. Both use the same local proxy and simulated 50 ms round trip.

```sh
cargo bench --locked --bench wireguard -- bulk50 --monitoring
cargo bench --locked --bench wireguard -- bulk50 --streams 12 --monitoring
```

Compare the verified payload rates in `bulk50-flows.csv` with ping percentiles in `summary.csv`. During an upload, watch the client outbox. During a download, watch the server outbox. Compare cumulative counters before and after the transfer to distinguish a short burst of drops from ongoing congestion.

## Two-host check

Start with the [README setup](../README.md#connect-a-pair) and existing working WireGuard peers. Keep the public WireGuard endpoint and routing configuration handy for rollback.

1. With the client's tunnel inactive, confirm the HTTPS hostname routes over the expected uplink. Start the server and client with `--verbose`. Check their logged UDP addresses and watch for TLS or HTTP errors.
2. Activate WireGuard on the client with the loopback endpoint. Ping the server's tunnel IP. Check for a recent handshake on each peer, for example in the WireGuard app on macOS or with `wg show` on Linux. The endpoint WireGuard reports on the server should match the server adapter's UDP source.
3. When firewall rules permit, ping the client's tunnel IP from the server. Let the pair sit through several polls and repeat. Check traffic in both directions with payloads close to the configured MTU.
4. Restart the client adapter, then send traffic from the client to refresh its learned endpoint. Check that the server adapter's source port stayed fixed. Repeat after changing uplinks if the client will roam.
5. For full-tunnel use, verify external HTTPS routing again after enabling WireGuard. Reconnect the adapter while the tunnel is active to detect a dependency on tunneled DNS or a recursive route early.
