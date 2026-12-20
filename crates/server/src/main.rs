//! popcap-server: serves the web app and proxies archive.org downloads.
//!
//! archive.org's data nodes answer Range requests on PopCap.tar but send no
//! CORS headers.  The browser therefore fetches "/ia/<item>/<file>" from us
//! with the same Range header; we forward it and stream the bytes back
//! same-origin, several ranges at once.  Without this server (a static host)
//! the app falls back to archive.org's in-tar viewer, which sends CORS headers
//! but ignores Range, so each installer is one slower stream.
//!
//! Every response carries COOP/COEP so the page is cross-origin isolated
//! (needed for precise timers and SharedArrayBuffer).

use std::net::SocketAddr;
use std::path::PathBuf;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, Response, StatusCode};
use axum::routing::get;
use axum::Router;
use tower_http::services::ServeDir;
use tower_http::set_header::SetResponseHeaderLayer;

#[derive(Clone)]
struct App {
    client: reqwest::Client,
    allowed_items: Vec<String>,
}

const FORWARDED_RESPONSE_HEADERS: &[&str] =
    &["content-type", "content-length", "content-range", "accept-ranges", "etag", "last-modified"];

async fn proxy(State(app): State<App>, Path((item, file)): Path<(String, String)>, headers: HeaderMap) -> Response<Body> {
    let reject = |code: StatusCode, msg: &str| Response::builder().status(code).body(Body::from(msg.to_string())).unwrap();
    if !app.allowed_items.iter().any(|i| i == &item) {
        return reject(StatusCode::FORBIDDEN, "item not allowed");
    }
    if file.split('/').any(|p| p == ".." || p.is_empty()) {
        return reject(StatusCode::BAD_REQUEST, "bad path");
    }
    let url = format!("https://archive.org/download/{item}/{file}");
    let mut req = app.client.get(&url);
    if let Some(range) = headers.get("range") {
        req = req.header("range", range.clone());
    }
    let upstream = match req.send().await {
        Ok(r) => r,
        Err(e) => return reject(StatusCode::BAD_GATEWAY, &format!("upstream: {e}")),
    };
    let mut builder = Response::builder().status(upstream.status().as_u16());
    for name in FORWARDED_RESPONSE_HEADERS {
        if let Some(v) = upstream.headers().get(*name) {
            builder = builder.header(*name, v.clone());
        }
    }
    builder
        .header("cache-control", "public, max-age=86400")
        .body(Body::from_stream(upstream.bytes_stream()))
        .unwrap_or_else(|_| reject(StatusCode::INTERNAL_SERVER_ERROR, "response"))
}

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let first = args.next();
    // container healthcheck: popcap-server --health http://HOST:PORT/
    if first.as_deref() == Some("--health") {
        std::process::exit(if health(&args.next().unwrap_or_default()) { 0 } else { 1 });
    }
    let root: PathBuf = first.unwrap_or_else(|| "web".into()).into();
    let port: u16 = args.next().and_then(|p| p.parse().ok()).unwrap_or(8080);
    let app = App {
        client: reqwest::Client::builder().user_agent("popcap-web/0.1").build().expect("http client"),
        allowed_items: vec!["PopCap-Games".into()],
    };
    let isolate = |name: &'static str, value: &'static str| {
        SetResponseHeaderLayer::overriding(http::HeaderName::from_static(name), HeaderValue::from_static(value))
    };
    let router = Router::new()
        .route("/ia/{item}/{*file}", get(proxy))
        .with_state(app)
        .fallback_service(ServeDir::new(&root).precompressed_gzip())
        // app files change with every update: browsers revalidate them (a 304
        // when unchanged) instead of guessing a lifetime from Last-Modified,
        // which mixed old and new modules after an update; proxied installers
        // keep their own lifetime
        .layer(SetResponseHeaderLayer::if_not_present(http::header::CACHE_CONTROL, HeaderValue::from_static("no-cache")))
        .layer(isolate("cross-origin-opener-policy", "same-origin"))
        .layer(isolate("cross-origin-embedder-policy", "require-corp"))
        .layer(isolate("cross-origin-resource-policy", "same-origin"));
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    println!("popcap-server: serving {} on http://{addr}", root.display());
    let listener = tokio::net::TcpListener::bind(addr).await.expect("bind");
    axum::serve(listener, router).await.expect("serve");
}

/// GET the URL (plain http) and report whether it answered 200.
fn health(url: &str) -> bool {
    use std::io::{Read, Write};
    let rest = url.strip_prefix("http://").unwrap_or(url);
    let (host, path) = rest.split_once('/').map_or((rest, "/".to_string()), |(h, p)| (h, format!("/{p}")));
    let Ok(mut s) = std::net::TcpStream::connect(host) else { return false };
    let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(4)));
    if write!(s, "GET {path} HTTP/1.0\r\nHost: {host}\r\n\r\n").is_err() {
        return false;
    }
    let mut head = [0u8; 12];
    s.read_exact(&mut head).is_ok() && head.starts_with(b"HTTP/1.") && &head[9..12] == b"200"
}
