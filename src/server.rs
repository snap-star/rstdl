//! Local HTTP API that lets the browser extension (and `rstdl add`/`list`)
//! talk to a running instance. Bound to 127.0.0.1 only.

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Result;
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::routing::{get, post};
use axum::{Json, Router};
use bytes::Bytes;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::info;

use crate::manager::{ItemKind, Manager};

#[derive(Debug, Deserialize)]
pub struct AddDownloadReq {
    pub url: String,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default)]
    pub cookie: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
}

/// Build the axum [`Router`] — exposed for integration tests.
pub(crate) fn app(mgr: Arc<Manager>) -> Router {
    Router::new()
        .route("/", get(root))
        .route("/status", get(status))
        .route("/items", get(items))
        .route("/events", get(events))
        .route("/download", post(add_download))
        .route("/torrent", post(add_torrent))
        .route("/stop-seeding", post(stop_seeding))
        .layer(middleware::from_fn(reject_cross_origin))
        .with_state(mgr)
}

/// Run the browser-trigger server until the process exits.
pub async fn serve(mgr: Arc<Manager>) -> Result<()> {
    let app = app(mgr.clone());

    let addr = SocketAddr::from(([127, 0, 0, 1], mgr.cfg.browser_port));
    let listener = tokio::net::TcpListener::bind(addr).await.map_err(|e| {
        anyhow::anyhow!(
            "cannot bind browser-trigger API on {addr}: {e} (is another rstdl already running?)"
        )
    })?;
    info!("browser-trigger API listening on http://{addr}");
    eprintln!("rstdl browser-trigger API: http://{addr}");
    axum::serve(listener, app).await?;
    Ok(())
}

async fn root() -> &'static str {
    "rstdl local API\n\
     POST /download  { url, filename?, referer?, cookie?, user_agent? }\n\
     POST /torrent   { url } (magnet / .torrent URL) or raw .torrent bytes\n\
     POST /stop-seeding  pause all seeding (completed) torrents\n\
     GET  /status\n\
     GET  /items\n\
     GET  /events?since=N   notification events with seq > N\n"
}

async fn status(State(mgr): State<Arc<Manager>>) -> Json<Value> {
    let snap = mgr.snapshot();
    Json(json!({
        "app": "rstdl",
        "version": env!("CARGO_PKG_VERSION"),
        "items": snap.len(),
        "downloads": snap.iter().filter(|i| i.kind == ItemKind::Http).count(),
        "torrents": snap.iter().filter(|i| i.kind == ItemKind::Torrent).count(),
    }))
}

async fn items(State(mgr): State<Arc<Manager>>) -> Json<Value> {
    let snap = mgr.snapshot();
    Json(json!(
        snap.iter()
            .map(|i| json!({
                "id": i.id,
                "kind": if i.kind == ItemKind::Http { "http" } else { "torrent" },
                "name": i.name,
                "category": i.category.label(),
                "status": i.status,
                "progress": i.progress,
                "downloaded": i.downloaded,
                "total": i.total,
                "speed_bps": i.speed_bps as u64,
                "peers": i.peers,
                "error": i.error,
                "created": i.created,
            }))
            .collect::<Vec<_>>()
    ))
}

/// Query parameter for [`events`]: return only events with `seq > since`.
#[derive(Debug, Deserialize)]
struct EventsQuery {
    #[serde(default)]
    since: u64,
}

/// Notification history (Completed / Failed / Corrupt) with sequence numbers,
/// for the browser extension and external watchers. `?since=N` returns only
/// events newer than `N`; the response's `seq` is the new high-water mark.
async fn events(State(mgr): State<Arc<Manager>>, Query(q): Query<EventsQuery>) -> Json<Value> {
    let (seq, evs) = mgr.notifier.events_since(q.since);
    Json(json!({
        "seq": seq,
        "events": evs.iter().map(|(s, n)| json!({
            "seq": s,
            "kind": n.kind,
            "title": n.title,
            "body": n.body,
        })).collect::<Vec<_>>(),
    }))
}

async fn add_download(
    State(mgr): State<Arc<Manager>>,
    Json(req): Json<AddDownloadReq>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if req.url.trim().is_empty() {
        return Err(bad("url is required"));
    }
    match mgr
        .add_http(
            &req.url,
            req.filename,
            req.referer,
            req.cookie,
            req.user_agent,
        )
        .await
    {
        Ok(id) => Ok(Json(json!({ "ok": true, "kind": "http", "id": id }))),
        Err(e) => Err(bad(&e.to_string())),
    }
}

async fn add_torrent(
    State(mgr): State<Arc<Manager>>,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // Try a JSON body like { "url": "magnet:?..." } first.
    if let Ok(v) = serde_json::from_slice::<Value>(&body)
        && let Some(url) = v.get("url").and_then(|u| u.as_str())
    {
        return match mgr.add_torrent_source(url).await {
            Ok(id) => Ok(Json(json!({ "ok": true, "kind": "torrent", "id": id }))),
            Err(e) => Err(bad(&e.to_string())),
        };
    }
    // Also accept a raw `magnet:...` string in the body.
    if let Ok(text) = std::str::from_utf8(&body) {
        let t = text.trim();
        if t.starts_with("magnet:") {
            return match mgr.add_torrent_source(t).await {
                Ok(id) => Ok(Json(json!({ "ok": true, "kind": "torrent", "id": id }))),
                Err(e) => Err(bad(&e.to_string())),
            };
        }
    }
    // Otherwise treat the raw body as .torrent bytes.
    if body.is_empty() {
        return Err(bad("empty body"));
    }
    match mgr.add_torrent_bytes(body).await {
        Ok(id) => Ok(Json(json!({ "ok": true, "kind": "torrent", "id": id }))),
        Err(e) => Err(bad(&e.to_string())),
    }
}

async fn stop_seeding(
    State(mgr): State<Arc<Manager>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    match mgr.stop_seeding().await {
        Ok(count) => Ok(Json(json!({ "ok": true, "paused": count }))),
        Err(e) => Err(bad(&e.to_string())),
    }
}

fn bad(msg: &str) -> (StatusCode, Json<Value>) {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "ok": false, "error": msg })),
    )
}

/// Hosts a DNS-rebinding request can legitimately carry. Everything else is
/// rejected below even when the Origin check passes (same-origin pages from
/// `http://evil.com:4578` resolving to 127.0.0.1 send no `Origin` header).
const ALLOWED_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "[::1]"];

/// Whether the request's `Host` header names a loopback host. Requests without
/// a `Host` header are allowed (non-HTTP/1.1 clients; browsers always send one,
/// so a missing header can't come from a rebinding page).
fn host_is_allowed(req: &axum::http::Request<axum::body::Body>) -> bool {
    let Some(host) = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
    else {
        return true;
    };
    // Strip a trailing `:port` — but only for `host:port` form, not a
    // bracketed IPv6 literal like `[::1]` (there is no `:port` to strip).
    let host = if host.ends_with(']') {
        host
    } else {
        host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host)
    };
    ALLOWED_HOSTS.contains(&host)
}

/// Middleware that rejects cross-origin and non-loopback requests. Only
/// same-origin loopback (localhost/127.0.0.1) and extension origins
/// (`chrome-extension://`, `moz-extension://`) are allowed. This prevents
/// arbitrary web pages from using the local API to trigger downloads.
async fn reject_cross_origin(
    req: axum::http::Request<axum::body::Body>,
    next: Next,
) -> Result<axum::http::Response<axum::body::Body>, StatusCode> {
    if let Some(origin) = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        && !origin.starts_with("chrome-extension://")
        && !origin.starts_with("moz-extension://")
    {
        return Err(StatusCode::FORBIDDEN);
    }
    if !host_is_allowed(&req) {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(next.run(req).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    /// A fresh manager per test: `for_test` uses a stub torrent engine (no real
    /// librqbit session) and a unique temp dir, so tests never share or mutate
    /// a single instance and can run in parallel.
    async fn test_app() -> Arc<Manager> {
        Manager::for_test().await
    }

    #[tokio::test]
    async fn root_returns_usage_text() {
        let mgr = test_app().await;
        let resp = app(mgr)
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("rstdl local API"));
    }

    #[tokio::test]
    async fn status_returns_json() {
        let mgr = test_app().await;
        let resp = app(mgr)
            .oneshot(
                Request::builder()
                    .uri("/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["app"], "rstdl");
        assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
        assert!(v["items"].is_number());
    }

    #[tokio::test]
    async fn items_returns_array() {
        let mgr = test_app().await;
        let resp = app(mgr)
            .oneshot(
                Request::builder()
                    .uri("/items")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert!(v.is_array());
    }

    #[tokio::test]
    async fn events_returns_seq_and_array() {
        let mgr = test_app().await;
        let resp = app(mgr)
            .oneshot(
                Request::builder()
                    .uri("/events?since=0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert!(v["seq"].is_number());
        assert!(v["events"].is_array());
    }

    #[tokio::test]
    async fn download_rejects_empty_url() {
        let mgr = test_app().await;
        let resp = app(mgr)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/download")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"url":""}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], false);
    }

    #[tokio::test]
    async fn download_accepts_valid_url() {
        let mgr = test_app().await;
        let resp = app(mgr.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/download")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"url":"http://127.0.0.1:1/test.bin"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["kind"], "http");
        assert!(v["id"].is_number());

        // The queued item is now visible to /items with its creation time.
        let resp = app(mgr.clone())
            .oneshot(
                Request::builder()
                    .uri("/items")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        let arr = v.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert!(arr[0]["created"].is_number());
        assert_eq!(arr[0]["name"], "test.bin");
    }

    #[tokio::test]
    async fn torrent_empty_body_returns_400() {
        let mgr = test_app().await;
        let resp = app(mgr)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/torrent")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], false);
    }

    #[tokio::test]
    async fn cross_origin_rejected() {
        let mgr = test_app().await;
        let resp = app(mgr)
            .oneshot(
                Request::builder()
                    .uri("/status")
                    .header("origin", "http://evil.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn chrome_extension_origin_allowed() {
        let mgr = test_app().await;
        let resp = app(mgr)
            .oneshot(
                Request::builder()
                    .uri("/status")
                    .header("origin", "chrome-extension://abc123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn firefox_extension_origin_allowed() {
        let mgr = test_app().await;
        let resp = app(mgr)
            .oneshot(
                Request::builder()
                    .uri("/status")
                    .header("origin", "moz-extension://abc123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[test]
    fn bracketed_ipv6_host_without_port_allowed() {
        let req = Request::builder()
            .uri("/status")
            .header("host", "[::1]")
            .body(Body::empty())
            .unwrap();
        assert!(host_is_allowed(&req));
        // With a port too.
        let req = Request::builder()
            .uri("/status")
            .header("host", "[::1]:4578")
            .body(Body::empty())
            .unwrap();
        assert!(host_is_allowed(&req));
        // A non-loopback IPv6 must still be rejected.
        let req = Request::builder()
            .uri("/status")
            .header("host", "[2001:db8::1]")
            .body(Body::empty())
            .unwrap();
        assert!(!host_is_allowed(&req));
    }

    #[tokio::test]
    async fn no_origin_header_allowed() {
        let mgr = test_app().await;
        let resp = app(mgr)
            .oneshot(
                Request::builder()
                    .uri("/status")
                    .header("host", "localhost:4578")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn loopback_host_allowed() {
        let mgr = test_app().await;
        let resp = app(mgr)
            .oneshot(
                Request::builder()
                    .uri("/status")
                    .header("host", "127.0.0.1:4578")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn evil_host_rejected() {
        let mgr = test_app().await;
        // Same-origin (no Origin header) but a non-loopback Host: a
        // DNS-rebinding page served from http://evil.com:4578.
        let resp = app(mgr)
            .oneshot(
                Request::builder()
                    .uri("/status")
                    .header("host", "evil.com:4578")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn stop_seeding_returns_ok() {
        let mgr = test_app().await;
        let resp = app(mgr)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/stop-seeding")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["paused"], 0);
    }
}
