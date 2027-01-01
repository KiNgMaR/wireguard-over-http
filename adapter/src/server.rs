use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result};
use axum::{
    Router,
    body::{Body, Bytes, HttpBody},
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
    serve::ListenerExt,
};
use constant_time_eq::constant_time_eq;
use http_body_util::BodyExt;
use tokio::{
    net::TcpListener,
    sync::{OwnedSemaphorePermit, Semaphore, oneshot},
    time::timeout,
};
use tracing::{info, warn};

use crate::{cli, monitoring::Monitor, protocol, udp::Udp};

struct Origin {
    udp: Udp,
    active_poll: Mutex<Option<oneshot::Sender<()>>>,
    batches: Arc<Semaphore>,
}

// Keep a slot until HTTP releases the response bytes. A slow reader can
// retain a full batch even after its poll handler has returned.
struct Download {
    body: Vec<u8>,
    _slot: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for Download {
    fn as_ref(&self) -> &[u8] {
        &self.body
    }
}

pub async fn run(
    options: cli::Server,
    auth: HeaderValue,
    limit: u16,
    monitor: Monitor,
) -> Result<()> {
    let unspecified = match options.udp_target {
        SocketAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        SocketAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    };
    let bind = options.udp_bind.unwrap_or(SocketAddr::new(unspecified, 0));
    let udp = Udp::bind(bind, Some(options.udp_target), limit, monitor.clone()).await?;
    let state = Arc::new(Origin {
        udp,
        active_poll: Mutex::new(None),
        // A pair normally uses two slots. Allow overlap during reconnects,
        // but bound the number of large bodies buffered at the origin.
        batches: Arc::new(Semaphore::new(8)),
    });
    let app = Router::new()
        .route(protocol::SEND, post(send))
        .route(protocol::RECEIVE, post(receive))
        .route_layer(middleware::from_fn_with_state((auth, monitor), authorize))
        .with_state(state.clone());

    let listener = TcpListener::bind(options.http_listen)
        .await
        .with_context(|| format!("binding HTTP {}", options.http_listen))?;
    info!(local = %listener.local_addr()?, "listening for HTTP");
    let listener = listener.tap_io(|tcp| {
        if let Err(error) = tcp.set_nodelay(true) {
            warn!(%error, "could not set TCP_NODELAY");
        }
    });
    tokio::select! {
        result = axum::serve(listener, app) => result.context("serving HTTP"),
        _ = state.udp.read_loop() => unreachable!(),
    }
}

async fn authorize(
    State((expected, monitor)): State<(HeaderValue, Monitor)>,
    req: Request,
    next: Next,
) -> Response {
    let poll = req.uri().path() == protocol::RECEIVE;
    let authorized = req
        .headers()
        .get(header::AUTHORIZATION)
        .is_some_and(|value| constant_time_eq(value.as_bytes(), expected.as_bytes()));
    let mut response = if authorized {
        next.run(req).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
        )
            .into_response()
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    monitor.update(|c| {
        if response.status().is_success() {
            c.transfers_ok += 1;
            if poll && response.status() == StatusCode::NO_CONTENT {
                c.empty_polls += 1;
            }
        } else {
            c.transfer_errors += 1;
        }
    });
    response
}

async fn read_body(mut body: Body, limit: usize) -> Result<Vec<u8>, StatusCode> {
    let size = body.size_hint().exact().unwrap_or_default();
    if size > limit as u64 {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }

    // Collect into one buffer so many small HTTP chunks cannot consume a
    // second batch's worth of memory (or more) in retained frame metadata.
    timeout(Duration::from_secs(5), async {
        let mut data = Vec::with_capacity(size as usize);
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|_| StatusCode::BAD_REQUEST)?;
            if let Some(chunk) = frame.data_ref() {
                if chunk.len() > limit - data.len() {
                    return Err(StatusCode::PAYLOAD_TOO_LARGE);
                }
                data.extend_from_slice(chunk);
            }
        }
        Ok(data)
    })
    .await
    .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
}

async fn send(
    State(state): State<Arc<Origin>>,
    headers: HeaderMap,
    body: Body,
) -> Result<StatusCode, StatusCode> {
    if !protocol::is_binary(&headers) {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let _slot = state
        .batches
        .try_acquire()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let body = read_body(body, protocol::MAX_BODY).await?;
    let packets = protocol::decode(&body, state.udp.limit).map_err(|_| StatusCode::BAD_REQUEST)?;
    state.udp.forward(&packets).await.map_err(|error| {
        warn!(%error, "UDP send failed");
        StatusCode::BAD_GATEWAY
    })?;
    Ok(StatusCode::NO_CONTENT)
}

async fn receive(
    State(state): State<Arc<Origin>>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, StatusCode> {
    let seconds = headers
        .get(protocol::POLL_SECONDS)
        .and_then(|value| value.to_str().ok()?.parse::<u64>().ok())
        .filter(|value| (1..=60).contains(value))
        .ok_or(StatusCode::BAD_REQUEST)?;
    read_body(body, 0).await?;
    let slot = state
        .batches
        .clone()
        .try_acquire_owned()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;

    // A proxy can leave the old origin request alive after the client disconnects.
    // Replacing its sender retires it before it can consume a fresh reply.
    let (active, retired) = oneshot::channel();
    *state.active_poll.lock().unwrap() = Some(active);
    tokio::select! {
        biased;
        _ = retired => Err(StatusCode::CONFLICT),
        result = timeout(Duration::from_secs(seconds), state.udp.outbox.next_batch()) => {
            match result {
                Ok(body) => {
                    let batch = Bytes::from_owner(Download { body, _slot: slot });
                    Ok(([(header::CONTENT_TYPE, protocol::MEDIA_TYPE)], batch).into_response())
                }
                Err(_) => Ok(StatusCode::NO_CONTENT.into_response()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_bytes_keep_their_slot_until_the_transport_releases_them() {
        let slots = Arc::new(Semaphore::new(1));
        let body = Bytes::from_owner(Download {
            body: vec![1; 16],
            _slot: slots.clone().try_acquire_owned().unwrap(),
        });
        let pending = body.slice(8..);
        drop(body);
        assert_eq!(slots.available_permits(), 0);
        drop(pending);
        assert_eq!(slots.available_permits(), 1);
    }
}
