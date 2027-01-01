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

use axum::{Router, body::Bytes, routing::post};
use reqwest::{Client, StatusCode};
use tokio::{
    io::{AsyncBufReadExt, BufReader, Lines},
    net::{TcpListener, UdpSocket},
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

    async fn server(target: &UdpSocket) -> Self {
        Self::start(
            "server",
            &[
                "--http-listen",
                "127.0.0.1:0",
                "--udp-target",
                &target.local_addr().unwrap().to_string(),
            ],
        )
        .await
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

#[tokio::test]
async fn monitoring_reports_each_direction_and_distinguishes_drops_from_errors() {
    let remote = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let local = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut origin = Adapter::start(
        "server",
        &[
            "--monitoring",
            "--http-listen",
            "127.0.0.1:0",
            "--udp-target",
            &remote.local_addr().unwrap().to_string(),
        ],
    )
    .await;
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
async fn bidirectional_udp_preserves_boundaries_and_learns_new_wireguard_port() {
    let remote = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let local = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let origin = Adapter::server(&remote).await;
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
    let origin = Adapter::server(&remote).await;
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
    let origin = Adapter::server(&remote).await;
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
    for (body, status) in [
        (vec![0, 1, 1, 0, 2, 1], StatusCode::BAD_REQUEST),
        (vec![1; 65537], StatusCode::PAYLOAD_TOO_LARGE),
    ] {
        let response = send().bearer_auth(TOKEN).body(body).send().await.unwrap();
        assert_eq!(response.status(), status);
    }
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
async fn overlapping_polls_cannot_consume_each_others_replies() {
    let remote = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let origin = Adapter::server(&remote).await;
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
                    2 => ("application/octet-stream", vec![0, 1, 3]),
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
        .expect_stats(&["batched_packets=2", "failed=4", "transfers_ok=1"])
        .await;
}
