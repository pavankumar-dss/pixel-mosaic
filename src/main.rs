mod admission;
mod decode;
mod mask;
mod mosaic;
mod ws;

use admission::{Queue, RateLimiter};
use axum::extract::{ConnectInfo, State, WebSocketUpgrade};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;
use socket2::{Domain, Socket, Type};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tower_http::cors::{AllowHeaders, AllowOrigin, CorsLayer};

const DEFAULT_ORIGINS: &str = "http://localhost:*,http://127.0.0.1:*,https://shreyasnandurkar.github.io";

pub struct App {
    model: mask::Model,
    queue: Arc<Queue>,
    limiter: RateLimiter,
    streams: Semaphore,
    processed: AtomicU64,
    since: SystemTime,
    max_running: usize,
    max_image_bytes: usize,
    max_pixels: u32,
    trusted_proxy_hops: usize,
    allowed_origins: Vec<String>,
    admin_token: String,
}

impl App {
    fn from_env() -> Self {
        let max_running = env("PIXELMOSAIC_MAX_CONCURRENT", 2).max(1);
        App {
            model: mask::load_model().expect("the bundled model loads"),
            queue: Queue::new(max_running, env("PIXELMOSAIC_MAX_QUEUED", 8)),
            limiter: RateLimiter::new(env("PIXELMOSAIC_RATE_LIMIT_PER_HOUR", 30)),
            streams: Semaphore::new(env("PIXELMOSAIC_MAX_STREAMS", 16)),
            processed: AtomicU64::new(0),
            since: SystemTime::now(),
            max_running,
            max_image_bytes: env("PIXELMOSAIC_MAX_IMAGE_BYTES", 10_485_760),
            max_pixels: env("PIXELMOSAIC_MAX_PIXELS", 2_000_000),
            trusted_proxy_hops: env("PIXELMOSAIC_TRUSTED_PROXY_HOPS", 0),
            allowed_origins: env("PIXELMOSAIC_ALLOWED_ORIGINS", DEFAULT_ORIGINS.to_string())
                .split(',')
                .map(|origin| origin.trim().to_string())
                .collect(),
            admin_token: env("ADMIN_TOKEN", String::new()),
        }
    }
}

/// A setting from the environment. A value that does not parse stops the server.
fn env<T: FromStr>(name: &str, default: T) -> T {
    match std::env::var(name) {
        Ok(value) => value.trim().parse().unwrap_or_else(|_| panic!("{name} has an invalid value")),
        Err(_) => default,
    }
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let port = env("PORT", 8080);
    let app = Arc::new(App::from_env());
    let listener = listen(port)?;
    eprintln!("listening on http://localhost:{port}");
    serve(listener, app).await
}

/// Accepts IPv6 and IPv4, since browsers may resolve `localhost` to either.
fn listen(port: u16) -> std::io::Result<TcpListener> {
    let bind = |domain, address: SocketAddr| {
        let socket = Socket::new(domain, Type::STREAM, None)?;
        if domain == Domain::IPV6 {
            socket.set_only_v6(false)?;
        }
        #[cfg(unix)]
        socket.set_reuse_address(true)?;
        socket.bind(&address.into())?;
        socket.listen(1024)?;
        socket.set_nonblocking(true)?;
        TcpListener::from_std(socket.into())
    };
    bind(Domain::IPV6, (Ipv6Addr::UNSPECIFIED, port).into()).or_else(|e| match e.kind() {
        std::io::ErrorKind::AddrInUse => Err(e),
        _ => bind(Domain::IPV4, (Ipv4Addr::UNSPECIFIED, port).into()), // no IPv6 on this host
    })
}

async fn serve(listener: TcpListener, app: Arc<App>) -> std::io::Result<()> {
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::predicate({
            let app = app.clone();
            move |origin, _| origin_allowed(origin, &app.allowed_origins)
        }))
        .allow_headers(AllowHeaders::mirror_request());
    let router = Router::new()
        .route("/ws/mosaic", get(websocket))
        .route("/health", get(|| async { "OK" }))
        .route("/info", get(info))
        .route("/admin/stats", get(admin_stats))
        .layer(cors)
        .with_state(app);
    axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>()).await
}

async fn websocket(
    upgrade: WebSocketUpgrade,
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    // Browsers always send Origin; other clients could fake it, so its absence proves nothing.
    if let Some(origin) = headers.get(header::ORIGIN)
        && !origin_allowed(origin, &app.allowed_origins)
        && !same_origin(origin, headers.get(header::HOST))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let client = ws::client_key(peer.ip(), &headers, app.trusted_proxy_hops);
    upgrade
        .max_message_size(app.max_image_bytes)
        .max_frame_size(app.max_image_bytes)
        .on_upgrade(move |socket| ws::serve(socket, app, client))
}

/// Matches exactly, or around one `*`. A pattern with more never matches.
fn origin_allowed(origin: &HeaderValue, allowed: &[String]) -> bool {
    let Ok(origin) = origin.to_str() else { return false };
    allowed.iter().any(|pattern| match pattern.split_once('*') {
        Some((start, end)) => {
            origin.len() >= start.len() + end.len() && origin.starts_with(start) && origin.ends_with(end)
        }
        None => origin == pattern,
    })
}

fn same_origin(origin: &HeaderValue, host: Option<&HeaderValue>) -> bool {
    let origin_host = origin.to_str().ok().and_then(|o| o.split_once("://")).map(|(_, host)| host);
    origin_host.is_some() && origin_host == host.and_then(|h| h.to_str().ok())
}

async fn info(State(app): State<Arc<App>>) -> Response {
    let version = env!("CARGO_PKG_VERSION");
    Json(json!({"version": version, "maxConcurrent": app.max_running, "modelLoaded": true})).into_response()
}

/// 404 rather than 401 without the token, so the endpoint does not reveal itself.
async fn admin_stats(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    let token = headers.get("x-admin-token").map_or(&[][..], HeaderValue::as_bytes);
    if app.admin_token.is_empty() || !constant_time_eq(token, app.admin_token.as_bytes()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(json!({
        "processed": app.processed.load(Ordering::Relaxed),
        "since": humantime::format_rfc3339_micros(app.since).to_string(),
    }))
    .into_response()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && std::hint::black_box(a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y))) == 0
}

#[cfg(test)]
mod tests;
