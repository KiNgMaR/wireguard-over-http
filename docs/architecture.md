# How the adapter works

The server adapter holds a single connected UDP socket for its entire lifetime. The server-side WireGuard peer sees a stable UDP source port across polls, HTTPS reconnects and changes to the client's external IP address.

## Two independent requests

```mermaid
sequenceDiagram
    participant A as WireGuard on client
    participant C as wg-http client
    participant P as HTTPS proxy
    participant S as wg-http server
    participant B as WireGuard on server

    C->>P: POST /v1/receive, wait up to 20 s
    P->>S: Hold request for a reply
    Note over C,S: The receive connection stays open during upload
    A->>C: UDP handshake initiation
    C->>P: POST /v1/send with a binary batch
    P->>S: Forward upload
    S->>B: UDP from a stable port
    S-->>P: 204 No Content
    P-->>C: 204 No Content
    B->>S: UDP handshake response
    S-->>P: 200 with a binary batch
    P-->>C: Complete the receive request
    C->>A: UDP from the local adapter port
    C->>P: POST /v1/receive again
    P->>S: Hold the next request
    S-->>P: 204 if the wait expires
    P-->>C: Poll again
```

The client has separate HTTP/1.1 connection pools for sends and receives, each with a single request in flight. It reuses TCP connections as long as possible. `TCP_NODELAY` is enabled on outgoing client sockets and on incoming origin sockets. Intermediaries control their own connections.

- **Upload** begins when a datagram arrives. The client includes other packets already waiting, without a batching delay. Nothing is sent on an idle upload connection.
- **Download** starts at client startup. The origin waits for the first queued datagram and returns a finite response immediately, or finishes empty after `--poll-seconds` (1–60, default 20). The client polls again after either outcome.
- **Reconnect** runs separately in each direction. Connection establishment has a five-second timeout. Each upload allows ten seconds in total, and each poll allows its requested wait plus ten seconds. Failures back off from 250 ms to five seconds. A successful transfer resets the delay.

Finite requests allow a proxy to buffer a complete HTTP message. The design needs no streaming request bodies, connection upgrades or inbound connections to the client host. Each active direction still pays roughly one HTTP round trip per batch, and TCP retransmissions can delay later packets on that connection.

## Routing the HTTPS connection

Start with split tunneling. On the client, include only the required remote subnets in `AllowedIPs`. The client connects directly and ignores proxy environment variables. A network that requires an explicit forward proxy or rejects the destination or long polls may still prevent a connection.

For a full tunnel, the public relay must remain reachable through the physical network. Otherwise WireGuard sends the adapter's own HTTPS traffic back into the adapter. The peer endpoint visible to WireGuard is loopback, so any automatic route exemption for that endpoint alone is insufficient.

- Check the physical interface before turning on the tunnel, for example with `route -n get default` on macOS. `--interface en0` binds the adapter's outbound TCP sockets to that interface. Replace `en0` with the actual uplink. Check both IP families and verify the route under the active VPN policy. See [Reqwest's interface option](https://docs.rs/reqwest/latest/reqwest/struct.ClientBuilder.html#method.interface).
- If DNS needs the tunnel or the network blocks DNS, use `--resolve 192.0.2.10` with `--server https://relay.example.com`. Replace the documentation IP with the current address. The client retains the hostname for SNI, HTTP Host and certificate verification. Update the override if the address changes.
- The adapter leaves OS routes, DNS settings and system VPN rules alone. A route exception for the relay address may be necessary. Confirm the connection survives a new TCP handshake after WireGuard starts.

## UDP endpoints and MTU

The client adapter normally learns the return address from the latest nonempty, size-valid datagram sent from loopback. Traffic from another local process can change it. Before the first such datagram, replies are discarded. A handshake initiated by the client or a [WireGuard persistent keepalive](https://www.wireguard.com/quickstart/#nat-and-firewall-traversal-persistence) establishes the return path.

For fixed endpoints or server-initiated traffic after a cold start, use distinct ports on each host. The following example pins both UDP endpoints.

| Host | WireGuard configuration | Adapter arguments |
| --- | --- | --- |
| Client | Interface `ListenPort = 51822`, peer `Endpoint = 127.0.0.1:51821` | `--udp-listen 127.0.0.1:51821 --udp-peer 127.0.0.1:51822` |
| Server | Interface `ListenPort = 51820`, peer `Endpoint = 127.0.0.1:51823` | `--udp-target 127.0.0.1:51820 --udp-bind 127.0.0.1:51823` |

Both fixed UDP sockets accept datagrams only from the specified peer. A non-loopback client listener requires `--udp-peer`. Without `--udp-bind`, the server's operating system allocates a source port at startup. Use numeric socket addresses, including brackets around IPv6 addresses such as `[::1]:51820`.

Use the same `--max-datagram` (or `--mtu`) on both adapters. It caps UDP payload bytes, excluding UDP and IP headers. The default 2048 accommodates a 1420-byte tunnel interface MTU. For a conservative custom limit allow 32 bytes of WireGuard transport overhead plus up to 15 bytes of padding above the inner MTU. For example, 1500 is ample for 1420. The [WireGuard protocol](https://www.wireguard.com/protocol/#subsequent-messages-exchange-of-data-packets) defines the encapsulation. The adapter never adjusts interface MTUs or fragments packets. Its configurable range is 1–65507, subject to OS UDP limits.

## Adapter token

The server authenticates the client adapter using a shared secret. The client verifies the HTTPS endpoint separately through its TLS certificate. On every upload and long poll, the client sends the secret in the same HTTP header.

```http
Authorization: Bearer <token>
```

The server checks the header before processing either request. If the token is missing or incorrect, the server returns `401 Unauthorized`. A valid token grants access to both operations.

| Endpoint | What the token allows |
| --- | --- |
| `POST /v1/send` | Send UDP datagrams to the server's configured `--udp-target`. |
| `POST /v1/receive` | Collect queued replies from that target. A new poll replaces any pending poll. |

**Why use a token when WireGuard already authenticates peers?** WireGuard checks packets only after the adapter forwards them. Without a check at the HTTP layer, anyone who found the public URL could flood the UDP target or take replies meant for the client. A leaked token gives its holder those same capabilities. The token alone cannot authenticate a WireGuard peer or decrypt tunnel traffic. [WireGuard uses its own keys](https://www.wireguard.com/#conceptual-overview) for those tasks.

### Token storage and rotation

Generate a separate secret for each pair, for example with `openssl rand -hex 32`. Store only the value, without the `Bearer` prefix. The adapter accepts 32–256 ASCII characters drawn from letters, digits and `-._~+/=`.

Both adapters require a token at startup. Each reads it from `--token-file` or, if that option is omitted, from `WG_HTTP_TOKEN`. Restrict access to the token file and keep it out of version control.

The token has no automatic expiry or rotation. To replace it, update the secret on both hosts and restart both adapters. Restarting the server with the new token revokes the old one.

## HTTP protocol v1

The client appends each path to `--server`. For a base URL ending in `/wg`, route `/wg/v1/...` to `/v1/...` at the origin. Both endpoints require the [adapter token](#adapter-token).

| Method and path | Request | Success |
| --- | --- | --- |
| `POST /v1/send` | Binary batch | `204` after the UDP sends succeed locally |
| `POST /v1/receive` | Empty body, `X-Poll-Seconds: N` | `200` with a binary batch, or `204` on timeout |

Binary bodies use `Content-Type: application/octet-stream`. A batch has 1–32 records and occupies at most 65,536 bytes including prefixes. Each record contains a two-byte unsigned length in network byte order followed by exactly that many UDP payload bytes. Zero-length records are invalid. The receiver validates the whole batch before forwarding any packet.

```text
00 03  01 02 03   00 01  ff
^^^^^  ^^^^^^^^   ^^^^^  ^^
  3    packet 1     1    packet 2
```

Each UDP reader keeps a FIFO of at most 128 datagrams. Overflow drops the oldest entry. Packets that have spent three seconds or more waiting are discarded when a batch is assembled. This bounds queueing during outages. An in-flight HTTP message can take longer. If a response is lost, the client cannot determine whether a POST was delivered. It discards that batch and continues with fresh traffic. WireGuard and the protocols inside it handle loss.

## Proxy and trust boundary

Use HTTPS on the public side and keep the origin listener private. A proxy that terminates TLS can read the bearer token and see packet sizes and timing. This includes [Cloudflare when it terminates TLS at the edge](https://developers.cloudflare.com/ssl/concepts/). The WireGuard payload stays encrypted between peers. Protect every hop from the proxy to the server adapter and keep the `Authorization` header out of logs.

The client verifies the HTTPS certificate using platform trust or only the PEM roots in `--ca-cert`. It never follows redirects. Preserve both POST paths, binary content, authorization and poll headers. Route both paths to the same process, disable caching and automatic POST replay, and keep the poll duration below the shortest proxy timeout. See [Cloudflare's connection limits](https://developers.cloudflare.com/fundamentals/reference/connection-limits/) for the separate timeout layers. Actual Cloudflare configuration and validation are outside this repository.

## Monitoring counters

Use `--monitoring` on either adapter or both. Each process reports its own counters once a second on stdout. In a terminal it refreshes in place. Redirected output and `TERM=dumb` use one line of space-separated `key=value` fields per snapshot, prefixed with `monitor`. Monitoring opens no extra ports and prints no tokens or packet contents. Ordinary logs and optional `-v` diagnostics go to stderr.

The client outbox carries **uploads** and the server outbox carries **downloads**. Each traffic row shows decimal Mbit/s and packets/s over the latest interval, plus cumulative packets and bytes since startup. Bytes count UDP payloads including WireGuard framing. They exclude the two-byte HTTP record prefixes and all transport headers.

| Display and snapshot fields | Meaning |
| --- | --- |
| UDP in (`udp_in_*`) | Valid datagrams accepted from the local UDP socket, including any later dropped from the queue. |
| Batched (`batched_*`) | Datagrams taken from the outbox for an HTTP upload or poll response. This counts work before delivery is known. |
| UDP out (`udp_out_*`) | Successful local UDP sends from HTTP batches received in the opposite direction. |
| Outbox (`queue`, `queue_bytes`, `peak`, `oldest_ms`) | Current depth/capacity in packets, queued UDP payload bytes, highest packet count since startup, and age of the oldest queued packet in milliseconds. Age is zero for an empty queue. |
| Batches (`batches`, `avg_packets`, `limit`) | Total nonempty batches formed, mean packets per batch in the latest interval (zero when idle), and packet limit. The byte limit can fill a batch sooner. |
| Full (`drops_full`, `new_full`, `full_pct`) | Total oldest-packet evictions, evictions in the latest interval, and the percentage of accepted arrivals that triggered an eviction in that interval. |
| Other drops (`expired`, `invalid`, `no_peer`) | Cumulative packets discarded at dequeue after three seconds, rejected on UDP input, or discarded before the client learned its local WireGuard endpoint, respectively. |
| Transfers (`transfers_ok`, `empty_polls`, `failed`) | Completed operations in both directions. Successful operations include idle polls. Failures include client connection and validation errors or non-2xx responses produced by the server's two adapter routes, including authentication failures. |
| UDP errors (`udp_errors`) | Failed UDP send or receive operations. A send error can also fail the transfer. |

During a download, compare the server's **Batched** row with the client's **UDP out** row over several intervals. A growing queue and repeated full batches indicate that arrivals outpace polling. The full percentage measures local queue pressure only. It cannot measure end-to-end loss or confirm that WireGuard accepted the packets.

## Troubleshooting

Use `-v` on both processes to see batch sizes and dropped packets. Stop either process with Ctrl-C or SIGTERM.

| Symptom | Check |
| --- | --- |
| HTTP 401 | Both sides need the same token and the proxy must forward the authorization header. |
| HTTP 404, redirect or HTML | Check path rewriting and that the URL reaches the adapter directly. |
| HTTP 409 | A newer authenticated poll displaced an older one. Repeated conflicts suggest two clients sharing one origin. |
| HTTP 400, 413 or 415 | Check framing, header values, matching datagram limits and proxy body limits. |
| HTTP 502 or UDP errors | Check the WireGuard listen port, address family and origin connectivity. |
| `outbox full` | Check `--monitoring` on the reporting side. Each new full drop evicts one old packet. If drops persist, reduce the offered load and check transfer errors and queue age. |
| Handshake works but larger transfers stall | Check WireGuard interface MTUs and the outer datagram cap on both ends. |
| Traffic stops after enabling the VPN | Verify the physical route to the HTTPS hostname and that DNS still works outside the tunnel. |
