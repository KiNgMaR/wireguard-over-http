//! End-to-end tests with ordinary UDP sockets. No WireGuard or OS routes required.

use std::{
    net::SocketAddr,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{Router, body::Bytes, response::IntoResponse, routing::post};
use reqwest::{Client, StatusCode};
use socket2::SockRef;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    net::{TcpListener, TcpStream, UdpSocket},
    process::{Child, ChildStdout, Command},
    sync::mpsc,
    time::timeout,
};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const WAIT: Duration = Duration::from_secs(5);

fn loopback_http() -> Client {
    Client::builder()
        .no_proxy()
        .tls_certs_only([])
        .timeout(WAIT)
        .build()
        .unwrap()
}

struct Adapter {
    _child: Child,
    output: Lines<BufReader<ChildStdout>>,
    udp: SocketAddr,
    http: Option<SocketAddr>,
}

impl Adapter {
    async fn start(mode: &str, args: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_wg-http"))
            .arg(mode)
            .args(args)
            .env("WG_HTTP_TOKEN", TOKEN)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        // Port zero lets the kernel allocate distinct ports for parallel tests.
        let mut logs = BufReader::new(child.stderr.take().unwrap()).lines();
        let mut startup = String::new();
        let (udp, http) = timeout(WAIT, async {
            let mut udp = None;
            while let Some(line) = logs.next_line().await.unwrap() {
                startup.push_str(&line);
                if let Some((_, rest)) = line.split_once("local=") {
                    let addr = rest.split_whitespace().next().unwrap().parse().unwrap();
                    if line.contains("listening for HTTP") {
                        return (udp.unwrap(), Some(addr));
                    }
                    if mode == "client" {
                        return (addr, None);
                    }
                    udp = Some(addr);
                }
            }
            panic!("adapter exited during startup: {startup}")
        })
        .await
        .expect("adapter startup timeout");
        tokio::spawn(async move {
            while let Ok(Some(line)) = logs.next_line().await {
                eprintln!("{line}");
            }
        });
        Self {
            output: BufReader::new(child.stdout.take().unwrap()).lines(),
            _child: child,
            udp,
            http,
        }
    }

    async fn server(target: &UdpSocket, extra: &[&str]) -> Self {
        let address = target.local_addr().unwrap().to_string();
        let mut options = vec!["--http-listen", "127.0.0.1:0", "--udp-target", &address];
        options.extend_from_slice(extra);
        Self::start("server", &options).await
    }

    fn url(&self) -> String {
        format!("http://{}", self.http.unwrap())
    }

    async fn expect_stats(&mut self, expected: &[&str]) {
        let mut last = String::new();
        let result = timeout(WAIT, async {
            while let Some(line) = self.output.next_line().await.unwrap() {
                assert!(line.starts_with("monitor "));
                assert!(!line.contains('\x1b') && !line.contains(TOKEN));
                assert!(!line.contains("test-payload"));
                if expected
                    .iter()
                    .all(|field| line.split_whitespace().any(|s| s == *field))
                {
                    return true;
                }
                last = line;
            }
            false
        })
        .await;
        assert!(
            matches!(result, Ok(true)),
            "expected {expected:?}, last snapshot {last}"
        );
    }
}

async fn expect(socket: &UdpSocket, source: SocketAddr, expected: &[u8]) {
    let mut buffer = vec![0; 65536];
    let (n, from) = timeout(WAIT, socket.recv_from(&mut buffer))
        .await
        .expect("UDP receive timeout")
        .unwrap();
    assert_eq!(from, source);
    assert_eq!(&buffer[..n], expected);
}

async fn expect_status(stream: &mut BufReader<TcpStream>, status: StatusCode) {
    let mut line = String::new();
    stream.read_line(&mut line).await.unwrap();
    assert!(
        line.starts_with(&format!("HTTP/1.1 {} ", status.as_u16())),
        "{line}"
    );
    loop {
        line.clear();
        assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
    }
}

#[tokio::test]
async fn monitoring_reports_each_direction_and_distinguishes_drops_from_errors() {
    let remote = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let local = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut origin = Adapter::server(&remote, &["--monitoring"]).await;
    let http = loopback_http();
    let response = http
        .post(format!("{}/v1/receive", origin.url()))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response = http
        .post(format!("{}/v1/receive", origin.url()))
        .bearer_auth(TOKEN)
        .header("x-poll-seconds", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let mut client = Adapter::start(
        "client",
        &[
            "--monitoring",
            "--server",
            &origin.url(),
            "--udp-listen",
            "127.0.0.1:0",
            "--mtu",
            "1500",
        ],
    )
    .await;

    // Let a reply arrive before a local WireGuard peer has been learned.
    remote.send_to(b"early", origin.udp).await.unwrap();
    client
        .expect_stats(&["no_peer=1", "udp_out_packets=0"])
        .await;
    local.send_to(&[0; 1501], client.udp).await.unwrap();
    local.send_to(b"test-payload", client.udp).await.unwrap();
    expect(&remote, origin.udp, b"test-payload").await;
    remote.send_to(b"reply", origin.udp).await.unwrap();
    expect(&local, client.udp, b"reply").await;

    client
        .expect_stats(&[
            "role=client",
            "outbox=upload",
            "udp_in_packets=1",
            "batched_bytes=12",
            "udp_out_bytes=5",
            "invalid=1",
            "no_peer=1",
            "transfers_ok=3",
            "failed=0",
        ])
        .await;
    origin
        .expect_stats(&[
            "role=server",
            "outbox=download",
            "udp_in_packets=2",
            "batched_bytes=10",
            "udp_out_bytes=12",
            "invalid=0",
            "batches=2",
            "queue_bytes=0",
            "transfers_ok=4",
            "empty_polls=1",
            "failed=1",
        ])
        .await;
}

#[tokio::test]
async fn large_batches_keep_datagram_order_boundaries_and_exact_bytes() {
    let remote = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut origin = Adapter::server(&remote, &["--monitoring"]).await;
    let http = loopback_http();
    let packets: Vec<_> = (0..64u8)
        .map(|id| vec![id; 1100 + usize::from(id)])
        .collect();
    let mut batch = Vec::new();
    for packet in &packets {
        batch.extend_from_slice(&(packet.len() as u16).to_be_bytes());
        batch.extend_from_slice(packet);
    }

    let upload = http
        .post(format!("{}/v1/send", origin.url()))
        .bearer_auth(TOKEN)
        .header("content-type", "application/octet-stream")
        .body(batch.clone())
        .send();
    let drain = async {
        for packet in &packets {
            expect(&remote, origin.udp, packet).await;
        }
    };
    let (result, ()) = tokio::join!(upload, drain);
    assert_eq!(result.unwrap().status(), StatusCode::NO_CONTENT);

    for packet in &packets {
        remote.send_to(packet, origin.udp).await.unwrap();
    }
    // Hold off polling until the entire burst is available in one batch.
    origin
        .expect_stats(&["udp_in_packets=64", "batches=0"])
        .await;
    let download = http
        .post(format!("{}/v1/receive", origin.url()))
        .bearer_auth(TOKEN)
        .header("x-poll-seconds", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(download.status(), StatusCode::OK);
    assert!(download.bytes().await.unwrap() == batch);
}

#[tokio::test]
async fn bidirectional_udp_preserves_boundaries_and_learns_new_wireguard_port() {
    let remote = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let local = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let origin = Adapter::server(&remote, &[]).await;
    let client = Adapter::start(
        "client",
        &[
            "--server",
            &origin.url(),
            "--udp-listen",
            "127.0.0.1:0",
            "--mtu",
            "1500",
        ],
    )
    .await;

    // Oversized datagrams must be dropped, never silently truncated to the limit.
    local.send_to(&[0; 1501], client.udp).await.unwrap();
    for packet in [&[0xff, 0, 7][..], &[0x42; 1500], &[0x13]] {
        local.send_to(packet, client.udp).await.unwrap();
    }
    for packet in [&[0xff, 0, 7][..], &[0x42; 1500], &[0x13]] {
        expect(&remote, origin.udp, packet).await;
    }

    remote.send_to(&[1; 2049], origin.udp).await.unwrap();
    remote.send_to(b"reply", origin.udp).await.unwrap();
    expect(&local, client.udp, b"reply").await;

    let restarted = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    restarted.send_to(b"restarted", client.udp).await.unwrap();
    expect(&remote, origin.udp, b"restarted").await;
    remote.send_to(b"push", origin.udp).await.unwrap();
    expect(&restarted, client.udp, b"push").await;
}

#[tokio::test]
async fn pinned_ipv6_peers_filter_unexpected_sources_and_allow_server_first() {
    let remote = UdpSocket::bind("[::1]:0").await.unwrap();
    let local = UdpSocket::bind("[::1]:0").await.unwrap();
    let other = UdpSocket::bind("[::1]:0").await.unwrap();
    let origin = Adapter::server(&remote, &[]).await;
    let client = Adapter::start(
        "client",
        &[
            "--server",
            &origin.url(),
            "--udp-listen",
            "[::1]:0",
            "--udp-peer",
            &local.local_addr().unwrap().to_string(),
        ],
    )
    .await;
    other.send_to(b"unexpected", origin.udp).await.unwrap();
    remote.send_to(b"first", origin.udp).await.unwrap();
    expect(&local, client.udp, b"first").await;
    other.send_to(b"unexpected", client.udp).await.unwrap();
    local.send_to(b"second", client.udp).await.unwrap();
    expect(&remote, origin.udp, b"second").await;
}

#[tokio::test]
async fn origin_checks_authentication_and_whole_batches_before_forwarding() {
    let remote = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let origin = Adapter::server(&remote, &[]).await;
    let http = loopback_http();
    let send = || {
        http.post(format!("{}/v1/send", origin.url()))
            .header("content-type", "application/octet-stream")
    };
    let poll = || http.post(format!("{}/v1/receive", origin.url()));

    for request in [send().body(vec![0, 1, 1]), poll().bearer_auth("wrong")] {
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(response.headers()["cache-control"], "no-store");
    }
    let response = send()
        .bearer_auth(TOKEN)
        .body(vec![0, 1, 1, 0, 2, 1])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let response = poll()
        .bearer_auth(TOKEN)
        .header("x-poll-seconds", "61")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let response = send()
        .bearer_auth(TOKEN)
        .body(vec![0, 1, 2, 0, 2, 3, 4])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    expect(&remote, origin.udp, &[2]).await;
    expect(&remote, origin.udp, &[3, 4]).await;
}

#[tokio::test]
async fn origin_checks_chunked_bodies_without_a_content_length() {
    let remote = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let origin = Adapter::server(&remote, &[]).await;
    let addr = origin.http.unwrap();
    for (path, status) in [
        ("receive", StatusCode::PAYLOAD_TOO_LARGE),
        ("send", StatusCode::NO_CONTENT),
    ] {
        // Split a length prefix between chunks. An upload accepts the complete
        // record, while a poll must reject even the first byte of this body.
        let request = format!(
            "POST /v1/{path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {TOKEN}\r\n\
             X-Poll-Seconds: 1\r\nContent-Type: application/octet-stream\r\n\
             Transfer-Encoding: chunked\r\n\r\n1\r\n\x00\r\n2\r\n\x01\x07\r\n0\r\n\r\n"
        );
        timeout(WAIT, async {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            expect_status(&mut BufReader::new(stream), status).await;
        })
        .await
        .expect("chunked request timed out");
    }
    expect(&remote, origin.udp, &[7]).await;
}

#[tokio::test]
async fn origin_bounds_in_flight_batches_and_releases_slots() {
    // Expect: 100-continue lets the test hold each request precisely when
    // the handler starts reading the body, without timing assumptions.
    async fn start_upload(origin: &Adapter, length: usize) -> BufReader<TcpStream> {
        let addr = origin.http.unwrap();
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let headers = format!(
            "POST /v1/send HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {TOKEN}\r\n\
             Content-Type: application/octet-stream\r\nContent-Length: {length}\r\n\
             Expect: 100-continue\r\n\r\n"
        );
        stream.write_all(headers.as_bytes()).await.unwrap();
        BufReader::new(stream)
    }

    let remote = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let origin = Adapter::server(&remote, &[]).await;
    timeout(WAIT, async {
        let mut oversized = start_upload(&origin, 8 * 1024 * 1024 + 1).await;
        expect_status(&mut oversized, StatusCode::PAYLOAD_TOO_LARGE).await;
        let mut pending = Vec::new();
        for _ in 0..8 {
            let mut stream = start_upload(&origin, 3).await;
            expect_status(&mut stream, StatusCode::CONTINUE).await;
            pending.push(stream);
        }
        let mut busy = start_upload(&origin, 3).await;
        expect_status(&mut busy, StatusCode::TOO_MANY_REQUESTS).await;

        for mut stream in pending {
            stream.get_mut().write_all(&[0, 1, 7]).await.unwrap();
            expect_status(&mut stream, StatusCode::NO_CONTENT).await;
            expect(&remote, origin.udp, &[7]).await;
        }
        let mut fresh = start_upload(&origin, 3).await;
        expect_status(&mut fresh, StatusCode::CONTINUE).await;
    })
    .await
    .expect("timed out waiting for upload admission");
}

#[tokio::test]
async fn overlapping_polls_cannot_consume_each_others_replies() {
    let remote = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let origin = Adapter::server(&remote, &[]).await;
    let http = loopback_http();
    let poll = || {
        http.post(format!("{}/v1/receive", origin.url()))
            .bearer_auth(TOKEN)
            .header("x-poll-seconds", "20")
            .send()
    };
    let (first, second) = (poll(), poll());
    tokio::pin!(first, second);
    let (retired, active) = tokio::select! {
        result = &mut first => (result.unwrap(), second),
        result = &mut second => (result.unwrap(), first),
    };
    assert_eq!(retired.status(), StatusCode::CONFLICT);
    remote.send_to(b"push", origin.udp).await.unwrap();
    let response = active.await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(response.bytes().await.unwrap().as_ref(), b"\x00\x04push");
}

#[tokio::test]
async fn client_delivers_successive_download_batches_in_order() {
    let remote = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", remote.local_addr().unwrap());
    let sequence = Arc::new(AtomicUsize::new(0));
    const BATCH: usize = 160;
    let app = Router::new().route(
        "/v1/receive",
        post(async move || {
            let first = match sequence.fetch_add(1, Ordering::Relaxed) {
                0 => 0,
                1 => BATCH,
                2 => return StatusCode::BAD_GATEWAY.into_response(),
                3 => 2 * BATCH,
                _ => std::future::pending().await,
            };
            let mut body = Vec::new();
            for n in first..first + BATCH {
                body.extend_from_slice(&[0, 2]);
                body.extend_from_slice(&(n as u16).to_be_bytes());
            }
            ([("content-type", "application/octet-stream")], body).into_response()
        }),
    );
    tokio::spawn(async move { axum::serve(remote, app).await.unwrap() });

    let local = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    // Both batches may arrive before the test task runs. Even a two-byte UDP
    // payload consumes a full socket buffer entry in the receiving kernel.
    SockRef::from(&local)
        .set_recv_buffer_size(1024 * 1024)
        .unwrap();
    let client = Adapter::start(
        "client",
        &[
            "--server",
            &url,
            "--udp-listen",
            "127.0.0.1:0",
            "--udp-peer",
            &local.local_addr().unwrap().to_string(),
        ],
    )
    .await;
    timeout(WAIT, async {
        let mut buf = [0; 3];
        for expected in 0..3 * BATCH {
            let (n, src) = local.recv_from(&mut buf).await.unwrap();
            assert_eq!(src, client.udp);
            assert_eq!(n, 2);
            assert_eq!(u16::from_be_bytes([buf[0], buf[1]]) as usize, expected);
        }
    })
    .await
    .expect("missing or stalled batch");
}

#[tokio::test]
async fn client_recovers_without_replaying_uploads_or_forwarding_bad_responses() {
    let remote = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", remote.local_addr().unwrap());
    let (sent, mut uploads) = mpsc::channel(4);
    let polls = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route(
            "/v1/send",
            post(async move |body: Bytes| {
                // The request reached the origin, but the client sees a proxy failure.
                sent.send(body).await.unwrap();
                StatusCode::BAD_GATEWAY
            }),
        )
        .route(
            "/v1/receive",
            post(async move || {
                let (kind, body) = match polls.fetch_add(1, Ordering::Relaxed) {
                    0 => ("text/html", vec![0, 1, 1]),
                    1 => ("application/octet-stream", vec![0, 1, 2, 0]),
                    2 => ("application/octet-stream", vec![1; 8 * 1024 * 1024 + 1]),
                    3 => ("application/octet-stream", vec![0, 1, 3]),
                    _ => std::future::pending().await,
                };
                ([("content-type", kind)], body)
            }),
        );
    tokio::spawn(async move { axum::serve(remote, app).await.unwrap() });

    let local = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut client = Adapter::start(
        "client",
        &[
            "--monitoring",
            "--server",
            &url,
            "--udp-listen",
            "127.0.0.1:0",
            "--udp-peer",
            &local.local_addr().unwrap().to_string(),
        ],
    )
    .await;
    for byte in [10, 11] {
        local.send_to(&[byte], client.udp).await.unwrap();
        let body = timeout(WAIT, uploads.recv()).await.unwrap().unwrap();
        assert_eq!(body.as_ref(), &[0, 1, byte]);
    }
    expect(&local, client.udp, &[3]).await;
    client
        .expect_stats(&["batched_packets=2", "failed=5", "transfers_ok=1"])
        .await;
}
