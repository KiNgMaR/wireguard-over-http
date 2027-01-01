# WireGuard over HTTPS

`wg-http` carries UDP datagrams between two unmodified WireGuard peers. One Rust binary runs in two modes. On the Mac, `client` listens for UDP and makes outbound HTTPS requests. On Linux, `server` accepts HTTP from a trusted TLS terminator and talks UDP to one configured WireGuard endpoint.

```mermaid
flowchart LR
    subgraph Mac["macOS"]
        M["WireGuard"] <-->|"UDP · 127.0.0.1:51821"| C["wg-http client"]
    end
    C -->|"HTTPS POST · send"| P["Cloudflare / TLS proxy"]
    C -->|"HTTPS long poll · receive"| P
    P -->|"Packets in responses"| C
    subgraph Linux
        S["wg-http server"] <-->|"UDP · 127.0.0.1:51820"| W["WireGuard"]
    end
    P <-->|"Private HTTP origin · :8080"| S
```

The client opens both HTTP/1.1 connections over TCP. An upload can proceed while a receive request is waiting. The default receive timeout is 20 seconds. A queued packet ends the wait immediately. Each side forwards complete datagrams and leaves WireGuard keys, handshakes and encryption to WireGuard.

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

See [Testing](docs/testing.md) for a longer run that exercises rekeying.

## Connect a pair

1. **Generate one adapter token** and securely place a copy on each host. Keep it separate from WireGuard keys. The commands below assume `wg-http.token` in the working directory. Alternatively, set `WG_HTTP_TOKEN` on both hosts.

   ```sh
   (umask 077 && openssl rand -hex 32 > wg-http.token)
   ```

2. **Start the Linux origin** next to WireGuard. In this example WireGuard already listens on UDP 51820.

   ```sh
   target/release/wg-http server --token-file wg-http.token \
     --http-listen 127.0.0.1:8080 --udp-target 127.0.0.1:51820
   ```

   Use a trusted HTTPS proxy or tunnel that forwards both POST paths to this private HTTP origin. Keep the bearer token protected on the entire route. Cloudflare provisioning is outside this project.

3. **Start the Mac client** using the public HTTPS hostname for that origin.

   ```sh
   target/release/wg-http client --token-file wg-http.token \
     --server https://relay.example.com --udp-listen 127.0.0.1:51821
   ```

   HTTPS defaults to TCP 443. If external DNS is unavailable, supply `--resolve IP` with a current IP for the hostname. For full-tunnel routing, read [Routing the HTTPS connection](docs/architecture.md#routing-the-https-connection) before activating WireGuard.

4. **Point the Mac's existing WireGuard peer at the local adapter.** Keep the Linux public key and the intended `AllowedIPs`. A periodic keepalive helps the adapter learn the Mac's UDP port after a restart.

   ```ini
   [Peer]
   Endpoint = 127.0.0.1:51821
   PersistentKeepalive = 25
   ```

   Keep the Linux peer's usual keys and allowed addresses. It learns the origin adapter's UDP source from authenticated WireGuard traffic. Send traffic to an address inside the tunnel and check the latest handshake on each peer.

## Operating limits

- Run **one client per server process and token**. Use separate ports, tokens and origin routes for additional pairs.
- Both listeners default to loopback. The server speaks plain HTTP. The client permits plain HTTP only to a literal loopback IP for local testing.
- `--max-datagram` (alias `--mtu`) defaults to 2048 bytes on each adapter. It limits the **outer UDP payload**, including WireGuard framing. Set the tunnel interface MTU separately in WireGuard.
- Congestion, outages and reconnects can lose packets. Queues are bounded, and failed uploads are never deliberately replayed. Expect TCP head-of-line blocking and extra HTTP round trips.

Use `wg-http client --help` or `wg-http server --help` for all options. See [Architecture and protocol](docs/architecture.md) for framing, routing, proxy requirements and troubleshooting.
