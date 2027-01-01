use std::{fs, net::SocketAddr, pin::pin, time::Duration};

use anyhow::{Context, Result, ensure};
use reqwest::{
    Certificate, Client, RequestBuilder, Response, StatusCode, Url,
    header::{self, HeaderValue},
};
use tokio::time::{Instant, sleep};
use tracing::{debug, info, warn};

use crate::{cli, monitoring::Monitor, protocol, udp::Udp};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn run(
    options: cli::Client,
    auth: HeaderValue,
    limit: u16,
    monitor: Monitor,
) -> Result<()> {
    // Separate HTTP/1.1 pools let an upload proceed while the receive request is open.
    let upload = Link::new(&options, auth.clone(), protocol::SEND)?;
    let download = Link::new(&options, auth, protocol::RECEIVE)?;
    let udp = Udp::bind(options.udp_listen, options.udp_peer, limit, monitor).await?;
    info!(origin = %options.server.origin().ascii_serialization(), "starting HTTP client");
    tokio::select! {
        _ = udp.read_loop() => unreachable!(),
        _ = run_loop("upload", &udp.monitor, || upload.send(&udp)) => unreachable!(),
        _ = download.receive_loop(&udp, options.poll_seconds) => unreachable!(),
    }
}

struct Link {
    client: Client,
    url: Url,
    auth: HeaderValue,
}

enum Transfer {
    Batch,
    EmptyPoll,
}

impl Link {
    fn new(options: &cli::Client, auth: HeaderValue, path: &str) -> Result<Self> {
        let base = &options.server;
        let url = Url::parse(&format!("{}{path}", base.as_str().trim_end_matches('/')))?;
        let mut builder = Client::builder()
            .http1_only()
            .tcp_nodelay(true)
            .no_proxy()
            .pool_max_idle_per_host(1)
            .connect_timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never());
        if let Some(ip) = options.resolve {
            let domain = base
                .domain()
                .context("--resolve requires an HTTPS hostname")?;
            builder = builder.resolve(domain, SocketAddr::new(ip, 0));
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if let Some(interface) = &options.interface {
            builder = builder.interface(interface);
        }
        if base.scheme() == "http" {
            // Loopback tests should also work on minimal systems without a CA store.
            ensure!(options.ca_cert.is_none(), "--ca-cert requires HTTPS");
            builder = builder.tls_certs_only([]);
        } else if let Some(path) = &options.ca_cert {
            let pem =
                fs::read(path).with_context(|| format!("reading CA file {}", path.display()))?;
            let certificates = Certificate::from_pem_bundle(&pem)?;
            ensure!(!certificates.is_empty(), "CA file contains no certificates");
            builder = builder.tls_certs_only(certificates);
        }
        Ok(Self {
            client: builder.build()?,
            url,
            auth,
        })
    }

    fn post(&self) -> RequestBuilder {
        self.client
            .post(self.url.clone())
            .header(header::AUTHORIZATION, self.auth.clone())
            .header(header::CACHE_CONTROL, "no-store")
    }

    async fn send(&self, udp: &Udp) -> Result<Transfer> {
        let batch = udp.outbox.next_batch().await;
        debug!(bytes = batch.len(), "uploading batch");
        let response = self
            .post()
            .timeout(REQUEST_TIMEOUT)
            .header(header::CONTENT_TYPE, protocol::MEDIA_TYPE)
            .body(batch)
            .send()
            .await?;
        ensure!(
            response.status() == StatusCode::NO_CONTENT,
            "unexpected HTTP {}",
            response.status()
        );
        Ok(Transfer::Batch)
    }

    async fn receive_loop(&self, udp: &Udp, seconds: u64) {
        let mut body = Vec::new();
        let mut poll = pin!(self.poll(seconds));
        let mut ready = None;
        run_loop("download", &udp.monitor, async || {
            let response = match ready.take() {
                Some(response) => response,
                None => poll.as_mut().await,
            };
            // Replace the completed future on every path, including errors.
            // A new HTTP request starts only when we first poll it.
            poll.set(self.poll(seconds));
            let Some(response) = response? else {
                return Ok(Transfer::EmptyPoll);
            };

            read_batch(response, &mut body).await?;
            let packets = protocol::decode(&body, udp.limit)?;
            // The previous HTTP body is fully validated. While a large UDP
            // burst drains, use its socket waits to start the next long poll.
            // Always finish sending this batch before processing another.
            let mut forwarding = pin!(udp.forward(&packets));
            tokio::select! {
                biased;
                result = forwarding.as_mut() => result?,
                response = poll.as_mut() => {
                    ready = Some(response);
                    forwarding.await?;
                }
            }
            Ok(Transfer::Batch)
        })
        .await
    }

    async fn poll(&self, seconds: u64) -> Result<Option<Response>> {
        let started = Instant::now();
        let wait = Duration::from_secs(seconds);
        let response = self
            .post()
            .timeout(wait + REQUEST_TIMEOUT)
            .header(protocol::POLL_SECONDS, seconds)
            .send()
            .await?;
        if response.status() == StatusCode::NO_CONTENT {
            // Avoid a tight loop if a misconfigured proxy answers every poll immediately.
            ensure!(
                started.elapsed() >= wait / 2,
                "empty poll returned too early"
            );
            return Ok(None);
        }
        ensure!(
            response.status() == StatusCode::OK,
            "unexpected HTTP {}",
            response.status()
        );
        ensure!(
            protocol::is_binary(response.headers()),
            "expected a binary response"
        );
        Ok(Some(response))
    }
}

async fn read_batch(mut response: Response, body: &mut Vec<u8>) -> Result<()> {
    // Reuse storage across polls, including responses without Content-Length.
    // Keep checking each chunk independently of the advertised size.
    body.clear();
    if let Some(size) = response.content_length() {
        ensure!(size <= protocol::MAX_BODY as u64, "response too large");
        body.reserve_exact(size as usize);
    }
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            body.len() + chunk.len() <= protocol::MAX_BODY,
            "response too large"
        );
        body.extend_from_slice(&chunk);
    }
    Ok(())
}

async fn run_loop(
    direction: &str,
    monitor: &Monitor,
    mut transfer: impl AsyncFnMut() -> Result<Transfer>,
) {
    const INITIAL: Duration = Duration::from_millis(250);
    let mut backoff = INITIAL;
    loop {
        match transfer().await {
            Ok(result) => {
                monitor.update(|c| {
                    c.transfers_ok += 1;
                    c.empty_polls += u64::from(matches!(result, Transfer::EmptyPoll));
                });
                if backoff != INITIAL {
                    info!(direction, "transfer recovered");
                }
                backoff = INITIAL;
            }
            Err(error) => {
                monitor.update(|c| c.transfer_errors += 1);
                // A failed POST may already have reached the origin. Do not replay it.
                warn!(direction, error = %format_args!("{error:#}"), ?backoff, "transfer failed");
                sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(5));
            }
        }
    }
}
