use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result};
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
    serve::ListenerExt,
};
use constant_time_eq::constant_time_eq;
use tokio::{net::TcpListener, sync::oneshot, time::timeout};
use tracing::{info, warn};

use crate::{cli, monitoring::Monitor, protocol, udp::Udp};

struct Origin {
    udp: Udp,
    active_poll: Mutex<Option<oneshot::Sender<()>>>,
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

async fn read_body(body: Body, limit: usize) -> Result<axum::body::Bytes, StatusCode> {
    timeout(Duration::from_secs(5), to_bytes(body, limit))
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)
}

async fn send(
    State(state): State<Arc<Origin>>,
    headers: HeaderMap,
    body: Body,
) -> Result<StatusCode, StatusCode> {
    if !protocol::is_binary(&headers) {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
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

    // A proxy can leave the old origin request alive after the client disconnects.
    // Replacing its sender retires it before it can consume a fresh reply.
    let (active, retired) = oneshot::channel();
    *state.active_poll.lock().unwrap() = Some(active);
    tokio::select! {
        biased;
        _ = retired => Err(StatusCode::CONFLICT),
        result = timeout(Duration::from_secs(seconds), state.udp.outbox.next_batch()) => {
            match result {
                Ok(batch) => Ok(([(header::CONTENT_TYPE, protocol::MEDIA_TYPE)], batch).into_response()),
                Err(_) => Ok(StatusCode::NO_CONTENT.into_response()),
            }
        }
    }
}
