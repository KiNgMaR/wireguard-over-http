# WireGuard over HTTPS

`wg-http` carries UDP datagrams between two unmodified WireGuard peers over HTTPS. One Rust binary runs in two modes.

- **Client** listens for UDP from the local WireGuard peer and opens both outbound HTTPS connections.
- **Server** accepts HTTP from a trusted TLS proxy and exchanges UDP with one configured WireGuard endpoint.

For example, a laptop running macOS can act as the client and a Linux machine as the server. The subcommand selects the role on each host.

```mermaid
flowchart TD
    subgraph Client["Client host"]
        A["WireGuard"] <-->|"UDP · 127.0.0.1:51821"| C["wg-http client"]
    end
    C -->|"HTTPS POST · send"| P["Cloudflare / TLS proxy"]
    C -->|"HTTPS long poll · receive"| P
    P -->|"Packets in responses"| C
    subgraph Server["Server host"]
        S["wg-http server"] <-->|"UDP · 127.0.0.1:51820"| W["WireGuard"]
    end
    P <-->|"Private HTTP origin · :8080"| S
```

One HTTP/1.1 connection carries uploads while the other waits for replies. Each receive request ends as soon as a packet is available or after 20 seconds by default. Both adapters forward complete datagrams. WireGuard handles peer authentication and encryption.

## Build and test

Use current stable Rust on each host. The TLS dependency needs a C toolchain. Run the following in the workspace root.

```sh
cargo build --release --locked
cargo test --workspace --locked
```

The binary is `target/release/wg-http`. For an end-to-end test with two real WireGuard devices, a local TLS proxy and no changes to system routes, install Go 1.23.1 or later and run

```sh
cargo test --locked --test interop -- --ignored --nocapture
```

To compare direct WireGuard with the HTTPS adapter using ICMP ping and UDP echo, run

```sh
cargo bench --locked --bench wireguard
```

For a speed test, run 12 parallel TCP streams through a single WireGuard tunnel with 50 ms of simulated round-trip delay. This measures upload and download separately and prints both adapters' counters.

```sh
cargo bench --locked --bench wireguard -- bulk50 --streams 12 --monitoring
```

See [Benchmarks and results](docs/benchmarks.md) for single-stream and aggregate throughput, p50, p90 and p99 ping latency, and test conditions. [Testing](docs/testing.md) covers longer runs that exercise rekeying.

## Connect a pair

1. **Generate one adapter token** and securely copy it to the other host. The server checks this [shared bearer token](docs/architecture.md#adapter-token) on every upload and receive request. Anyone with the token can send datagrams or collect replies. The token alone cannot decrypt WireGuard traffic.

   ```sh
   (umask 077 && openssl rand -hex 32 > wg-http.token)
   ```

   The examples read `wg-http.token` from the working directory on each host. To use `WG_HTTP_TOKEN` instead, set it on both hosts and omit `--token-file`.

2. **Start the server adapter.** In this example WireGuard already listens on UDP port 51820 on the same host.

   ```sh
   target/release/wg-http server --token-file wg-http.token \
     --http-listen 127.0.0.1:8080 --udp-target 127.0.0.1:51820
   ```

   Use a trusted HTTPS proxy or tunnel that forwards both POST paths and the `Authorization` header to this private HTTP origin. A proxy that terminates TLS, such as Cloudflare, can read the token. Cloudflare provisioning is outside this project.

3. **Start the client adapter** using the public HTTPS hostname for that origin.

   ```sh
   target/release/wg-http client --token-file wg-http.token \
     --server https://relay.example.com --udp-listen 127.0.0.1:51821
   ```

   HTTPS defaults to TCP 443. If external DNS is unavailable, supply `--resolve IP` with a current IP for the hostname. For full-tunnel routing, read [Routing the HTTPS connection](docs/architecture.md#routing-the-https-connection) before activating WireGuard.

4. **On the client, point WireGuard at the local adapter.** Update the existing `[Peer]` entry for the server. Keep its `PublicKey` and `AllowedIPs`. A periodic keepalive helps the client adapter learn WireGuard's UDP port after a restart.

   ```ini
   [Peer]
   Endpoint = 127.0.0.1:51821
   PersistentKeepalive = 25
   ```

   On the server, keep the existing WireGuard keys and allowed addresses. WireGuard learns the server adapter's UDP source address from authenticated traffic. Send traffic to an address inside the tunnel and check the latest handshake on each peer.

## Live monitoring

Add `--monitoring` to either command to refresh a local dashboard once a second. For example, to watch downloads during a speed test, run the server with

```sh
target/release/wg-http server --token-file wg-http.token --monitoring
```

The **server outbox** holds downloads and the **client outbox** holds uploads. Compare **UDP in** with **Batched** to see how quickly the adapter drains that queue into HTTP messages. **UDP out** shows the opposite direction, from HTTP to the local WireGuard peer.

If you see `full 32 (+3, 1.50%)`, the adapter has evicted 32 packets since startup, including three in the latest interval. In that interval, 1.5% of accepted arrivals triggered evictions. One large packet can displace several small ones. A high peak with no new drops can reflect an earlier burst.

Redirect stdout to save one plain-text snapshot per second. Logs stay on stderr. During a speed test, leave `-v` off to keep individual drop messages from scrolling past the dashboard. See [Monitoring counters](docs/architecture.md#monitoring-counters) for units, queue age and transfer errors. If packets go missing with no outbox drops, [check the Linux UDP socket](docs/architecture.md#checking-linux-udp-drops).

## Operating limits

- Run **one client per server process and token**. Use separate ports, tokens and origin routes for additional pairs.
- Both listeners default to loopback. The server speaks plain HTTP. The client permits plain HTTP only to a literal loopback IP for local testing.
- `--max-datagram` (alias `--mtu`) defaults to 2048 bytes on each adapter. It limits the **outer UDP payload**, including WireGuard framing. Set the tunnel interface MTU separately in WireGuard.
- Each HTTP request or response carries whatever is ready, up to 8,192 packets or 8 MiB including framing. A single packet can leave immediately. Configure the proxy to accept bodies up to 8 MiB in both directions.
- Each outbox holds up to 16,384 packets or 32 MiB of UDP payloads. Congestion, outages and reconnects can lose packets. Failed uploads are never deliberately replayed. Expect TCP head-of-line blocking and extra HTTP round trips.

Use `wg-http client --help` or `wg-http server --help` for all options. See [Architecture and protocol](docs/architecture.md) for framing, routing, proxy requirements and troubleshooting.
