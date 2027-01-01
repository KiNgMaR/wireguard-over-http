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
    Note over C: Validate the complete batch
    par Forward in order
        C->>A: UDP from the local adapter port
    and Start the next poll
        C->>P: POST /v1/receive again
        P->>S: Hold the next request
    end
    S-->>P: 204 if the wait expires
    P-->>C: Poll again
```

The client has separate HTTP/1.1 connection pools for sends and receives, each with a single request in flight. It reuses TCP connections as long as possible. `TCP_NODELAY` is enabled on outgoing client sockets and on incoming origin sockets. Intermediaries control their own connections.

- **Upload** begins when a datagram arrives. The client includes other packets already waiting, without a batching delay. Nothing is sent on an idle upload connection.
- **Download** starts at client startup. The origin returns a finite response as soon as a datagram is available. If the wait reaches `--poll-seconds` (1–60, default 20), the origin returns an empty response and the client polls again. After validating a nonempty response, the client can start the next poll while forwarding a large batch to UDP. It finishes forwarding that batch before processing the next one.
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

Binary bodies use `Content-Type: application/octet-stream`. A batch has 1–8,192 records and occupies at most 8 MiB (8,388,608 bytes) including prefixes. Each record contains a two-byte unsigned length in network byte order followed by exactly that many UDP payload bytes. Zero-length records are invalid. The receiver validates the whole batch before forwarding any packet.

```text
00 03  01 02 03   00 01  ff
^^^^^  ^^^^^^^^   ^^^^^  ^^
  3    packet 1     1    packet 2
```

## Batching and memory bounds

The adapter sends immediately when the request loop is free. If a previous request is still in flight, arriving packets accumulate. The next batch takes as many complete packets as will fit, in arrival order. Both packet and byte limits apply independently. A large limit adds no timer to a handshake or ping.

| Resource | Bound | When reached |
| --- | --- | --- |
| HTTP batch | 8,192 datagrams or 8 MiB including prefixes | Leave the next whole packet queued. Reject inbound bodies over the limit. |
| UDP outbox per process | 16,384 datagrams or 32 MiB of payloads | Evict the oldest packets until the new arrival fits. |
| Queued packet age | 3 seconds | Discard stale packets when assembling a batch. In-flight messages can take longer. |
| Buffered operations at the origin | 8 shared slots | Return HTTP 429 when all slots are occupied. A pair normally uses one upload and one poll. |

The origin gives each request body five seconds to arrive. It checks declared lengths before reserving memory and checks incoming chunks as they arrive. A download keeps its slot until the HTTP layer releases the response bytes. The client reuses its download buffer across polls. These bounds cover adapter queues and bodies. Process memory also includes HTTP, TLS and allocator overhead.

At 500 Mbit/s, one 50 ms round trip represents 3,125,000 bytes of application data. Larger batches leave room for framing and local forwarding time. For a slow link, sending a large body can take much longer than a round trip. Watch the oldest queued packet and the drop rate during sustained transfers. See [the benchmark measurements](benchmarks.md) for the effect of traffic patterns and link delay.

Both adapters ask the OS for a 4 MiB UDP receive buffer if the existing buffer is smaller. Local kernel limits may cap the request. Use `--monitoring` or `-v` at startup to see the reported value. [Check the socket separately](#checking-linux-udp-drops) when packets go missing before a UDP read.

If a response is lost, the client cannot determine whether a POST was delivered. It discards that batch and continues with fresh traffic. WireGuard and the protocols inside it handle loss.

## Proxy and trust boundary

Use HTTPS on the public side and keep the origin listener private. A proxy that terminates TLS can read the bearer token and see packet sizes and timing. This includes [Cloudflare when it terminates TLS at the edge](https://developers.cloudflare.com/ssl/concepts/). The WireGuard payload stays encrypted between peers. Protect every hop from the proxy to the server adapter and keep the `Authorization` header out of logs.

The client verifies the HTTPS certificate using platform trust or only the PEM roots in `--ca-cert`. It never follows redirects. Preserve both POST paths, binary content, authorization and poll headers. Allow 8 MiB request and response bodies. Route both paths to the same process, disable caching and automatic POST replay, and keep the poll duration below the shortest proxy timeout. See [Cloudflare's connection limits](https://developers.cloudflare.com/fundamentals/reference/connection-limits/) for the separate timeout layers. Actual Cloudflare configuration and validation are outside this repository.

## Monitoring counters

Use `--monitoring` on either adapter or both. Each process reports its own counters once a second on stdout. In a terminal it refreshes in place. Redirected output and `TERM=dumb` use one line of space-separated `key=value` fields per snapshot, prefixed with `monitor`. Monitoring opens no extra ports and prints no tokens or packet contents. Ordinary logs and optional `-v` diagnostics go to stderr.

The client outbox carries **uploads** and the server outbox carries **downloads**. Each traffic row shows decimal Mbit/s and packets/s over the latest interval, plus cumulative packets and bytes since startup. Bytes count UDP payloads including WireGuard framing. They exclude the two-byte HTTP record prefixes and all transport headers.

| Display and snapshot fields | Meaning |
| --- | --- |
| UDP rcvbuf (`udp_rcvbuf_bytes`) | Kernel receive buffer reported by the socket at startup, when available. The dashboard shows KiB. This is separate from the outbox. |
| UDP in (`udp_in_*`) | Valid datagrams accepted from the local UDP socket, including any later dropped from the queue. |
| Batched (`batched_*`) | Datagrams taken from the outbox for an HTTP upload or poll response. This counts work before delivery is known. |
| UDP out (`udp_out_*`) | Successful local UDP sends from HTTP batches received in the opposite direction. |
| Outbox (`queue`, `queue_bytes`, `queue_byte_limit`, `peak`, `oldest_ms`) | Current depth and capacity in packets and UDP payload bytes, highest packet count since startup, and age of the oldest queued packet in milliseconds. The dashboard displays payload sizes in KiB. Age is zero for an empty queue. |
| Batches (`batches`, `avg_packets`, `limit`, `avg_body_bytes`, `body_limit`) | Total nonempty batches formed, mean packet count and mean framed body size over the latest interval, with their respective limits. Both averages are zero when idle. Body size includes the record prefixes. The dashboard displays it in KiB. |
| Full (`drops_full`, `new_full`, `full_pct`) | Total oldest-packet evictions, evictions in the latest interval, and the percentage of accepted arrivals that triggered at least one eviction in that interval. A byte-limited queue can evict several packets per arrival. |
| Other drops (`expired`, `invalid`, `no_peer`) | Cumulative packets discarded at dequeue after three seconds, rejected on UDP input, or discarded before the client learned its local WireGuard endpoint, respectively. |
| Transfers (`transfers_ok`, `empty_polls`, `failed`) | Completed operations in both directions. Successful operations include idle polls. Failures include client connection and validation errors or non-2xx responses produced by the server's two adapter routes, including authentication failures. |
| UDP errors (`udp_errors`) | Failed UDP send or receive operations. A send error can also fail the transfer. |

During a download, compare the server's **Batched** row with the client's **UDP out** row over several intervals. A growing queue and repeated full batches indicate that arrivals outpace polling. The full percentage measures local queue pressure only. It cannot measure end-to-end loss or confirm that WireGuard accepted the packets.

### Checking Linux UDP drops

The kernel can discard packets before they reach **UDP in**. If throughput stalls with a healthy outbox, check the UDP socket during the transfer.

```sh
ss -uanmp
sysctl net.core.rmem_max
```

Find the adapter's local UDP port in the output. Compare the `skmem` fields over time. `rb` is the receive buffer size and an increasing `d` indicates socket drops. See [ss(8)](https://man7.org/linux/man-pages/man8/ss.8.html).

Linux caps a normal receive-buffer request at `net.core.rmem_max` and reports twice the granted size to account for bookkeeping. For example, a 212,992-byte cap can appear as 416 KiB in the dashboard. See [SO_RCVBUF in socket(7)](https://man7.org/linux/man-pages/man7/socket.7.html). If socket drops persist, reduce the offered load or review the host's receive-buffer policy. The adapter leaves system settings unchanged. Restart it after a limit change so the socket can request the larger buffer.

## Troubleshooting

Use `-v` on both processes to see batch sizes and dropped packets. Stop either process with Ctrl-C or SIGTERM.

| Symptom | Check |
| --- | --- |
| HTTP 401 | Both sides need the same token and the proxy must forward the authorization header. |
| HTTP 404, redirect or HTML | Check path rewriting and that the URL reaches the adapter directly. |
| HTTP 409 | A newer authenticated poll displaced an older one. Repeated conflicts suggest two clients sharing one origin. |
| HTTP 400, 413 or 415 | Check framing, header values, matching datagram limits and proxy body limits. |
| HTTP 408 or 429 from the adapter | Check slow uploads, stalled response readers, proxy retries and extra clients sharing an origin. |
| HTTP 502 or UDP errors | Check the WireGuard listen port, address family and origin connectivity. |
| `outbox full` | Check `--monitoring` on the reporting side. Each message means the adapter evicted one or more old packets. If drops persist, reduce the offered load and check transfer errors and queue age. |
| Handshake works but larger transfers stall | Check WireGuard interface MTUs and the outer datagram cap on both ends. |
| Traffic stops after enabling the VPN | Verify the physical route to the HTTPS hostname and that DNS still works outside the tunnel. |
