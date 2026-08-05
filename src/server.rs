//! Local HTTP API that lets the browser extension (and `rstdl add`/`list`)
//! talk to a running instance. Bound to 127.0.0.1 only.

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Result;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use bytes::Bytes;
use serde::Deserialize;
use serde_json::{json, Value};
use tower_http::cors::CorsLayer;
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

/// Run the browser-trigger server until the process exits.
pub async fn serve(mgr: Arc<Manager>) -> Result<()> {
    let app = Router::new()
        .route("/", get(root))
        .route("/status", get(status))
        .route("/items", get(items))
        .route("/events", get(events))
        .route("/download", post(add_download))
        .route("/torrent", post(add_torrent))
        .route("/stop-seeding", post(stop_seeding))
        .layer(CorsLayer::permissive())
        .with_state(mgr.clone());

    let addr = SocketAddr::from(([127, 0, 0, 1], mgr.cfg.browser_port));
    let listener = tokio::net::TcpListener::bind(addr).await.map_err(|e| {
        anyhow::anyhow!("cannot bind browser-trigger API on {addr}: {e} (is another rstdl already running?)")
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
    Json(json!(snap
        .iter()
        .map(|i| json!({
            "id": i.id,
            "kind": if i.kind == ItemKind::Http { "http" } else { "torrent" },
            "name": i.name,
            "status": i.status,
            "progress": i.progress,
            "downloaded": i.downloaded,
            "total": i.total,
            "speed_bps": i.speed_bps as u64,
            "peers": i.peers,
            "error": i.error,
        }))
        .collect::<Vec<_>>()))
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
async fn events(
    State(mgr): State<Arc<Manager>>,
    Query(q): Query<EventsQuery>,
) -> Json<Value> {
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
        .add_http(&req.url, req.filename, req.referer, req.cookie, req.user_agent)
        .await
    {
        Ok(id) => Ok(Json(json!({ "ok": true, "id": id }))),
        Err(e) => Err(bad(&e.to_string())),
    }
}

async fn add_torrent(
    State(mgr): State<Arc<Manager>>,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // Try a JSON body like { "url": "magnet:?..." } first.
    if let Ok(v) = serde_json::from_slice::<Value>(&body)
        && let Some(url) = v.get("url").and_then(|u| u.as_str()) {
            return match mgr.add_torrent_source(url).await {
                Ok(id) => Ok(Json(json!({ "ok": true, "id": id }))),
                Err(e) => Err(bad(&e.to_string())),
            };
        }
    // Also accept a raw `magnet:...` string in the body.
    if let Ok(text) = std::str::from_utf8(&body) {
        let t = text.trim();
        if t.starts_with("magnet:") {
            return match mgr.add_torrent_source(t).await {
                Ok(id) => Ok(Json(json!({ "ok": true, "id": id }))),
                Err(e) => Err(bad(&e.to_string())),
            };
        }
    }
    // Otherwise treat the raw body as .torrent bytes.
    if body.is_empty() {
        return Err(bad("empty body"));
    }
    match mgr.add_torrent_bytes(body).await {
        Ok(id) => Ok(Json(json!({ "ok": true, "id": id }))),
        Err(e) => Err(bad(&e.to_string())),
    }
}

async fn stop_seeding(
    State(mgr): State<Arc<Manager>>,
) -> Json<Value> {
    match mgr.stop_seeding().await {
        Ok(count) => Json(json!({ "ok": true, "paused": count })),
        Err(e) => Json(json!({ "ok": false, "error": e.to_string() })),
    }
}

fn bad(msg: &str) -> (StatusCode, Json<Value>) {
    (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": msg })))
}
