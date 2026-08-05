//! The IDM-style HTTP download engine.
//!
//! Each download is split into N segments (one per connection) using HTTP
//! `Range` requests. Every segment writes into its own `.part.N` file inside a
//! staging directory next to the final file. Because a segment's on-disk size
//! *is* its resume point, resuming after a crash or a restart is trivial:
//! re-open the parts, issue a new `Range` request from each part's current
//! size, and keep going. A `meta.json` in the staging directory stores enough
//! info to rebuild an item on the next launch.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use futures_util::StreamExt;
use reqwest::header::{
    ACCEPT_ENCODING, CONTENT_RANGE, COOKIE, RANGE, REFERER, USER_AGENT,
};
use reqwest::{Client, RequestBuilder, StatusCode};
use serde::{Deserialize, Serialize};
use tokio::fs::{self, File, OpenOptions};
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::config::Config;
use crate::util;

/// Hidden directory (inside the download folder) where staging data lives.
pub const STAGING_DIR: &str = ".rstdl";

/// Marker substring of the merge-failure error that means the downloaded data
/// does not match the size the server advertised — i.e. a *corrupt* download.
/// The notification layer matches on this to classify the failure.
pub const MERGE_SIZE_MISMATCH: &str = "part files sum to";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DlStatus {
    Queued,
    Connecting,
    Downloading,
    Paused,
    Merging,
    Completed,
    Cancelled,
    Failed,
}

impl DlStatus {
    pub fn label(&self) -> &'static str {
        match self {
            DlStatus::Queued => "Queued",
            DlStatus::Connecting => "Connecting",
            DlStatus::Downloading => "Downloading",
            DlStatus::Paused => "Paused",
            DlStatus::Merging => "Merging",
            DlStatus::Completed => "Completed",
            DlStatus::Cancelled => "Cancelled",
            DlStatus::Failed => "Failed",
        }
    }

    pub fn finished(&self) -> bool {
        matches!(self, DlStatus::Completed | DlStatus::Cancelled | DlStatus::Failed)
    }
}

/// Persistent metadata for one download, kept at `<staging>/meta.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DlMeta {
    pub url: String,
    pub filename: String,
    pub out_dir: String,
    pub total_size: Option<u64>,
    pub connections: usize,
    pub created_unix: u64,
    pub referer: Option<String>,
    pub cookie: Option<String>,
    pub user_agent: Option<String>,
}

/// A single in-memory HTTP download, shared between worker tasks and the UI.
pub struct HttpItem {
    pub id: usize,
    pub url: String,
    pub filename: RwLock<String>,
    pub out_dir: PathBuf,
    pub referer: Option<String>,
    pub cookie: Option<String>,
    pub user_agent: Option<String>,
    pub total_size: RwLock<Option<u64>>,
    pub downloaded: AtomicU64,
    pub speed_bps: AtomicU64,
    status: RwLock<DlStatus>,
    error: RwLock<Option<String>>,
    pub active_segments: AtomicUsize,
    pub staging: PathBuf,
    filename_explicit: bool,
    cancel: Mutex<Option<CancellationToken>>,
    removing: AtomicUsize,
}

impl HttpItem {
    pub fn filename(&self) -> String {
        self.filename.read().unwrap().clone()
    }

    pub fn status(&self) -> DlStatus {
        *self.status.read().unwrap()
    }

    fn set_status(&self, s: DlStatus) {
        *self.status.write().unwrap() = s;
    }

    pub fn error(&self) -> Option<String> {
        self.error.read().unwrap().clone()
    }

    fn set_error(&self, e: impl Into<String>) {
        *self.error.write().unwrap() = Some(e.into());
    }

    pub fn is_removing(&self) -> bool {
        self.removing.load(Ordering::SeqCst) == 1
    }

    pub fn progress(&self) -> (u64, Option<u64>) {
        let total = *self.total_size.read().unwrap();
        (self.downloaded.load(Ordering::SeqCst), total)
    }
}

#[derive(Default)]
struct Probe {
    total: Option<u64>,
    ranges: bool,
    suggested_name: Option<String>,
}

enum RunOutcome {
    Done,
    Paused,
    Failed(String),
}

enum SegOutcome {
    Done,
    Cancelled,
    Error(String),
}

pub struct HttpEngine {
    client: Client,
    items: RwLock<HashMap<usize, Arc<HttpItem>>>,
    next_id: AtomicUsize,
    semaphore: Arc<Semaphore>,
    cfg: Arc<Config>,
    /// Serializes `add()` so the duplicate-URL check and the map insert are
    /// atomic: two concurrent adds of the same URL could otherwise both pass
    /// the check and end up with items that share a staging directory.
    add_lock: tokio::sync::Mutex<()>,
}

impl HttpEngine {
    pub fn new(cfg: Arc<Config>) -> Result<Self> {
        let client = Client::builder()
            .user_agent(format!("rstdl/{}", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(15))
            .build()?;
        Ok(Self {
            client,
            items: RwLock::new(HashMap::new()),
            next_id: AtomicUsize::new(1),
            semaphore: Arc::new(Semaphore::new(cfg.max_concurrent_http.max(1))),
            cfg,
            add_lock: tokio::sync::Mutex::new(()),
        })
    }

    pub fn items(&self) -> Vec<Arc<HttpItem>> {
        self.items.read().unwrap().values().cloned().collect()
    }

    pub fn get(&self, id: usize) -> Option<Arc<HttpItem>> {
        self.items.read().unwrap().get(&id).cloned()
    }

    /// Queue a new download and start it.
    pub async fn add(
        self: &Arc<Self>,
        url: &str,
        out_dir: PathBuf,
        filename: Option<String>,
        referer: Option<String>,
        cookie: Option<String>,
        user_agent: Option<String>,
    ) -> Result<Arc<HttpItem>> {
        let filename_explicit = filename.as_ref().is_some_and(|s| !s.trim().is_empty());
        let filename = match filename.filter(|s| !s.trim().is_empty()) {
            Some(f) => util::sanitize_filename(&f),
            None => util::filename_from_url(url)
                .map(|f| util::sanitize_filename(&f))
                .unwrap_or_else(|| "download".into()),
        };

        let created = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let meta = DlMeta {
            url: url.into(),
            filename: filename.clone(),
            out_dir: out_dir.to_string_lossy().into_owned(),
            total_size: None,
            connections: self.cfg.connections.max(1),
            created_unix: created,
            referer,
            cookie,
            user_agent,
        };

        // The staging directory is derived from the filename + URL hash, so
        // two items for the same URL would share it and their segments would
        // append to the same `part.N` files concurrently, corrupting both
        // downloads. Reject a duplicate URL while an existing item still
        // owns its staging directory. A Completed item has already merged
        // and deleted its staging, so re-adding a finished download is fine.
        let _add_guard = self.add_lock.lock().await;
        {
            let items = self.items.read().unwrap();
            if let Some(existing) = items
                .values()
                .find(|it| it.url == url && it.status() != DlStatus::Completed)
            {
                bail!(
                    "a download with this URL already exists (#{}, {}) - resume or remove it first",
                    existing.id,
                    existing.status().label()
                );
            }
        }

        fs::create_dir_all(&out_dir).await?;
        let hash = util::fnv1a(url);
        let staging = out_dir
            .join(STAGING_DIR)
            .join(format!("{}-{:016x}", meta.filename, hash));
        fs::create_dir_all(&staging).await?;
        let meta_path = staging.join("meta.json");
        fs::write(&meta_path, serde_json::to_vec_pretty(&meta)?).await?;

        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let item = Arc::new(HttpItem {
            id,
            url: meta.url.clone(),
            filename: RwLock::new(meta.filename.clone()),
            out_dir,
            referer: meta.referer.clone(),
            cookie: meta.cookie.clone(),
            user_agent: meta.user_agent.clone(),
            total_size: RwLock::new(None),
            downloaded: AtomicU64::new(0),
            speed_bps: AtomicU64::new(0),
            status: RwLock::new(DlStatus::Queued),
            error: RwLock::new(None),
            active_segments: AtomicUsize::new(0),
            staging,
            filename_explicit,
            cancel: Mutex::new(None),
            removing: AtomicUsize::new(0),
        });
        self.items.write().unwrap().insert(id, item.clone());
        info!(id, url, "queued HTTP download");
        self.start(item.clone());
        Ok(item)
    }

    /// Register an in-memory item from an existing `meta.json` (recovery).
    fn register_recovered(&self, meta: DlMeta, staging: PathBuf) -> Option<Arc<HttpItem>> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let item = Arc::new(HttpItem {
            id,
            url: meta.url.clone(),
            filename: RwLock::new(meta.filename.clone()),
            out_dir: PathBuf::from(&meta.out_dir),
            referer: meta.referer.clone(),
            cookie: meta.cookie.clone(),
            user_agent: meta.user_agent.clone(),
            total_size: RwLock::new(meta.total_size),
            downloaded: AtomicU64::new(0),
            speed_bps: AtomicU64::new(0),
            status: RwLock::new(DlStatus::Paused),
            error: RwLock::new(None),
            active_segments: AtomicUsize::new(0),
            staging,
            filename_explicit: true,
            cancel: Mutex::new(None),
            removing: AtomicUsize::new(0),
        });
        self.items.write().unwrap().insert(id, item.clone());
        Some(item)
    }

    /// Scan `<out_dir>/.rstdl` and re-register any leftover downloads from a
    /// previous run so they can be resumed. Returns the recovered items.
    pub async fn recover_from_disk(&self, out_dir: &std::path::Path) -> Vec<Arc<HttpItem>> {
        let root = out_dir.join(STAGING_DIR);
        let mut recovered = Vec::new();
        let Ok(mut entries) = fs::read_dir(&root).await else {
            return recovered;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            if !entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let dir = entry.path();
            let meta_path = dir.join("meta.json");
            if !meta_path.exists() {
                continue;
            }
            let Ok(raw) = fs::read_to_string(&meta_path).await else {
                continue;
            };
            let Ok(meta) = serde_json::from_str::<DlMeta>(&raw) else {
                continue;
            };
            // Count what is already on disk.
            let mut downloaded = 0u64;
            if let Ok(mut rd) = fs::read_dir(&dir).await {
                while let Ok(Some(p)) = rd.next_entry().await {
                    if p.file_name().to_string_lossy().starts_with("part.")
                        && let Ok(m) = p.metadata().await {
                            downloaded += m.len();
                        }
                }
            }
            if let Some(item) = self.register_recovered(meta, dir) {
                item.downloaded.store(downloaded, Ordering::SeqCst);
                info!(id = item.id, name = %item.filename(), "recovered incomplete download from disk");
                recovered.push(item);
            }
        }
        recovered
    }

    /// Start (or resume) a download by spawning its driver task.
    pub fn start(self: &Arc<Self>, item: Arc<HttpItem>) {
        let token = CancellationToken::new();
        *item.cancel.lock().unwrap() = Some(token.clone());
        item.set_status(DlStatus::Queued);
        item.speed_bps.store(0, Ordering::SeqCst);
        let engine = self.clone();
        tokio::spawn(async move {
            // Respect the global concurrency limit.
            let _permit = engine.semaphore.clone().acquire_owned().await;
            if token.is_cancelled() {
                return;
            }
            engine.run(item, token).await;
        });
    }

    /// Pause a running download. It can be resumed later from the same parts.
    pub fn pause(&self, id: usize) -> bool {
        if let Some(item) = self.get(id) {
            let st = item.status();
            if matches!(st, DlStatus::Queued | DlStatus::Connecting | DlStatus::Downloading) {
                if let Some(t) = item.cancel.lock().unwrap().take() {
                    t.cancel();
                }
                item.speed_bps.store(0, Ordering::SeqCst);
                item.set_status(DlStatus::Paused);
                return true;
            }
        }
        false
    }

    /// Resume a paused or failed download.
    pub fn resume(self: &Arc<Self>, id: usize) -> bool {
        if let Some(item) = self.get(id) {
            let st = item.status();
            if matches!(st, DlStatus::Paused | DlStatus::Failed | DlStatus::Cancelled) {
                item.set_error("");
                self.start(item);
                return true;
            }
        }
        false
    }

    /// Remove a download. `delete_files` also removes the finished file.
    pub async fn remove(&self, id: usize, delete_files: bool) -> bool {
        let Some(item) = self.get(id) else {
            return false;
        };
        item.removing.store(1, Ordering::SeqCst);
        if let Some(t) = item.cancel.lock().unwrap().take() {
            t.cancel();
        }
        // If no worker is active, clean up directly; otherwise the driver task
        // notices the `removing` flag when it exits and cleans up.
        let st = item.status();
        if st.finished() || matches!(st, DlStatus::Paused | DlStatus::Queued) {
            self.cleanup(&item).await;
        }
        if delete_files {
            let _ = fs::remove_file(item.out_dir.join(item.filename())).await;
        }
        true
    }

    /// Cancel everything (used on shutdown).
    pub fn shutdown(&self) {
        for item in self.items() {
            if let Some(t) = item.cancel.lock().unwrap().take() {
                t.cancel();
            }
        }
    }

    async fn cleanup(&self, item: &Arc<HttpItem>) {
        let _ = fs::remove_dir_all(&item.staging).await;
        self.items.write().unwrap().remove(&item.id);
        item.set_status(DlStatus::Cancelled);
    }

    fn apply_headers(
        &self,
        req: RequestBuilder,
        item: &HttpItem,
    ) -> RequestBuilder {
        let mut req = req.header(ACCEPT_ENCODING, "identity");
        if let Some(v) = &item.referer {
            req = req.header(REFERER, v);
        }
        if let Some(v) = &item.cookie {
            req = req.header(COOKIE, v);
        }
        if let Some(v) = &item.user_agent {
            req = req.header(USER_AGENT, v);
        }
        req
    }

    /// The main driver: probe the server, then download with either
    /// segmented (multi-connection) or single-stream strategy.
    async fn run(self: Arc<Self>, item: Arc<HttpItem>, token: CancellationToken) {
        if item.is_removing() {
            return self.cleanup(&item).await;
        }
        item.set_status(DlStatus::Connecting);

        let mut probe = None;
        for attempt in 0..3u32 {
            match self.probe(&item).await {
                Ok(p) => {
                    probe = Some(p);
                    break;
                }
                Err(e) => {
                    if token.is_cancelled() || item.is_removing() {
                        return;
                    }
                    if attempt < 2 {
                        info!(id = item.id, error = %e, "probe failed, retrying");
                        self.backoff(attempt).await;
                    } else {
                        item.set_error(e.to_string());
                        item.set_status(DlStatus::Failed);
                        return;
                    }
                }
            }
        }
        let probe = probe.expect("probe loop always sets or returns");

        // If the server suggests a better filename (Content-Disposition) and the
        // user did not explicitly choose one, adopt it.
        if !item.filename_explicit
            && let Some(name) = probe.suggested_name.as_deref().map(util::sanitize_filename)
                && name != *item.filename.read().unwrap() {
                    info!(id = item.id, from = %item.filename(), to = %name, "renamed from Content-Disposition");
                    *item.filename.write().unwrap() = name;
                    self.update_meta(&item).await;
                }

        if item.is_removing() {
            return self.cleanup(&item).await;
        }
        if token.is_cancelled() {
            item.set_status(DlStatus::Paused);
            return;
        }

        item.set_status(DlStatus::Downloading);

        let outcome = match probe {
            Probe {
                total: Some(total),
                ranges: true,
                ..
            } if total >= self.cfg.min_segment_size && self.cfg.connections > 1 => {
                let n = (self.cfg.connections as u64)
                    .min(total.div_ceil(self.cfg.min_segment_size))
                    .max(1) as usize;
                self.run_segmented(&item, total, n, &token).await
            }
            Probe { total, .. } => self.run_single(&item, total, &token).await,
        };

        if item.is_removing() {
            return self.cleanup(&item).await;
        }

        match outcome {
            RunOutcome::Done => {
                if let Err(e) = self.merge(&item).await {
                    item.set_error(e.to_string());
                    item.set_status(DlStatus::Failed);
                }
            }
            RunOutcome::Paused => {
                item.speed_bps.store(0, Ordering::SeqCst);
                item.set_status(DlStatus::Paused);
            }
            RunOutcome::Failed(e) => {
                item.speed_bps.store(0, Ordering::SeqCst);
                item.set_error(e);
                item.set_status(DlStatus::Failed);
            }
        }
    }

    /// Probe the URL with a `Range: bytes=0-0` request to learn the total size
    /// and whether the server supports ranges.
    async fn probe(&self, item: &HttpItem) -> Result<Probe> {
        let mut req = self
            .client
            .get(&item.url)
            .header(RANGE, "bytes=0-0")
            .header(ACCEPT_ENCODING, "identity");
        req = self.apply_headers(req, item);
        let resp = req.send().await?;
        let status = resp.status();
        let suggested_name = resp
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .and_then(util::parse_content_disposition);
        match status {
            StatusCode::PARTIAL_CONTENT => {
                let cr = resp
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                let total = cr.as_deref().and_then(util::parse_content_range_total);
                if let Some(t) = total {
                    *item.total_size.write().unwrap() = Some(t);
                }
                Ok(Probe { total, ranges: true, suggested_name })
            }
            StatusCode::OK => {
                let total = resp.content_length();
                *item.total_size.write().unwrap() = total;
                Ok(Probe { total, ranges: false, suggested_name })
            }
            s if s.is_success() => Ok(Probe {
                total: resp.content_length(),
                ranges: false,
                suggested_name,
            }),
            _ => bail!("HTTP {status} while probing {}", item.url),
        }
    }

    async fn run_segmented(
        self: &Arc<Self>,
        item: &Arc<HttpItem>,
        total: u64,
        n: usize,
        token: &CancellationToken,
    ) -> RunOutcome {
        let segment_size = total.div_ceil(n as u64);
        let mut handles = Vec::with_capacity(n);
        for idx in 0..n {
            let start = idx as u64 * segment_size;
            let end = ((idx as u64 + 1) * segment_size).min(total);
            if start >= end {
                break;
            }
            item.active_segments.fetch_add(1, Ordering::SeqCst);
            let (this, item, token) = (self.clone(), item.clone(), token.clone());
            handles.push(tokio::spawn(async move {
                let out = this.download_segment(&item, start, end, idx, &token).await;
                item.active_segments.fetch_sub(1, Ordering::SeqCst);
                out
            }));
        }

        let mut failed: Option<String> = None;
        for h in handles {
            match h.await {
                Ok(SegOutcome::Done) | Ok(SegOutcome::Cancelled) => {}
                Ok(SegOutcome::Error(e)) => {
                    if failed.is_none() {
                        failed = Some(e);
                        token.cancel(); // stop sibling segments
                    }
                }
                Err(e) => {
                    failed.get_or_insert_with(|| format!("segment task panicked: {e}"));
                    token.cancel();
                }
            }
        }

        if item.is_removing() {
            RunOutcome::Paused
        } else if let Some(e) = failed {
            RunOutcome::Failed(e)
        } else if token.is_cancelled() {
            RunOutcome::Paused
        } else {
            RunOutcome::Done
        }
    }

    /// Download one byte range into `part.{idx}`, resuming from its current
    /// size, with retries and exponential backoff.
    async fn download_segment(
        self: &Arc<Self>,
        item: &Arc<HttpItem>,
        seg_start: u64,
        seg_end: u64,
        idx: usize,
        token: &CancellationToken,
    ) -> SegOutcome {
        let part_path = item.staging.join(format!("part.{idx}"));
        let seg_len = seg_end - seg_start;

        for attempt in 0..=self.cfg.retries {
            if token.is_cancelled() {
                return SegOutcome::Cancelled;
            }
            let current = match fs::metadata(&part_path).await {
                Ok(m) => m.len(),
                Err(_) => 0,
            };
            if current >= seg_len {
                return SegOutcome::Done;
            }
            let start = seg_start + current;
            let end = seg_end - 1;

            let mut req = self
                .client
                .get(&item.url)
                .header(RANGE, format!("bytes={start}-{end}"))
                .header(ACCEPT_ENCODING, "identity");
            req = self.apply_headers(req, item);

            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    if attempt == self.cfg.retries {
                        return SegOutcome::Error(format!("connection error: {e}"));
                    }
                    self.backoff(attempt).await;
                    continue;
                }
            };
            let status = resp.status();

            match status {
                StatusCode::PARTIAL_CONTENT => {
                    let mut file = match OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&part_path)
                        .await
                    {
                        Ok(f) => f,
                        Err(e) => return SegOutcome::Error(format!("cannot open part file: {e}")),
                    };
                    let mut stream = resp.bytes_stream();
                    while let Some(chunk) = stream.next().await {
                        if token.is_cancelled() {
                            return SegOutcome::Cancelled;
                        }
                        match chunk {
                            Ok(c) => {
                                if let Err(e) = file.write_all(&c).await {
                                    return SegOutcome::Error(format!("write error: {e}"));
                                }
                                item.downloaded.fetch_add(c.len() as u64, Ordering::SeqCst);
                            }
                            Err(e) => {
                                if attempt == self.cfg.retries {
                                    return SegOutcome::Error(format!("stream error: {e}"));
                                }
                                self.backoff(attempt).await;
                                break; // retry from the new part size
                            }
                        }
                    }
                    if token.is_cancelled() {
                        return SegOutcome::Cancelled;
                    }
                    let len = match fs::metadata(&part_path).await {
                        Ok(m) => m.len(),
                        Err(_) => 0,
                    };
                    if len >= seg_len {
                        return SegOutcome::Done;
                    }
                    // Otherwise loop again; the next attempt resumes from `len`.
                }
                // A part that is already fully downloaded is handled by the
                // `current >= seg_len` check above, so a 416 here means the
                // server disagreed with our range -> real error, not done.
                StatusCode::RANGE_NOT_SATISFIABLE => {
                    return SegOutcome::Error("server rejected the requested byte range (416)".into())
                }
                StatusCode::OK => {
                    return SegOutcome::Error("server does not support Range requests".into());
                }
                s if s.is_server_error() || s == StatusCode::TOO_MANY_REQUESTS => {
                    if attempt == self.cfg.retries {
                        return SegOutcome::Error(format!("HTTP {s}"));
                    }
                    self.backoff(attempt).await;
                }
                s => return SegOutcome::Error(format!("unexpected HTTP {s}")),
            }
        }
        SegOutcome::Error("exhausted retries".into())
    }

    /// Single-stream fallback: used when the server lacks `Range` support or
    /// the total size is unknown. Still resumable via the part file.
    async fn run_single(
        self: &Arc<Self>,
        item: &Arc<HttpItem>,
        total: Option<u64>,
        token: &CancellationToken,
    ) -> RunOutcome {
        let part_path = item.staging.join("part.0");
        for attempt in 0..=self.cfg.retries {
            if token.is_cancelled() {
                return RunOutcome::Paused;
            }
            let current = match fs::metadata(&part_path).await {
                Ok(m) => m.len(),
                Err(_) => 0,
            };
            if let Some(t) = total
                && current >= t {
                    return RunOutcome::Done;
                }
            let mut req = self
                .client
                .get(&item.url)
                .header(RANGE, format!("bytes={current}-"))
                .header(ACCEPT_ENCODING, "identity");
            req = self.apply_headers(req, item);

            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    if attempt == self.cfg.retries {
                        return RunOutcome::Failed(format!("connection error: {e}"));
                    }
                    self.backoff(attempt).await;
                    continue;
                }
            };
            let status = resp.status();

            let append = status == StatusCode::PARTIAL_CONTENT;
            let file = match if append {
                OpenOptions::new().create(true).append(true).open(&part_path).await
            } else {
                // A 200 means the server restarted from byte 0: truncate.
                item.downloaded.store(0, Ordering::SeqCst);
                OpenOptions::new()
                    .create(true)
                    .truncate(true)
                    .write(true)
                    .open(&part_path)
                    .await
            } {
                Ok(f) => f,
                Err(e) => return RunOutcome::Failed(format!("cannot open part file: {e}")),
            };

            match status {
                StatusCode::PARTIAL_CONTENT | StatusCode::OK => {
                    let mut file = file;
                    let mut stream = resp.bytes_stream();
                    while let Some(chunk) = stream.next().await {
                        if token.is_cancelled() {
                            return RunOutcome::Paused;
                        }
                        match chunk {
                            Ok(c) => {
                                if let Err(e) = file.write_all(&c).await {
                                    return RunOutcome::Failed(format!("write error: {e}"));
                                }
                                item.downloaded.fetch_add(c.len() as u64, Ordering::SeqCst);
                            }
                            Err(e) => {
                                if attempt == self.cfg.retries {
                                    return RunOutcome::Failed(format!("stream error: {e}"));
                                }
                                self.backoff(attempt).await;
                                break;
                            }
                        }
                    }
                    if token.is_cancelled() {
                        return RunOutcome::Paused;
                    }
                    if let Some(t) = total {
                        if item.downloaded.load(Ordering::SeqCst) >= t {
                            return RunOutcome::Done;
                        }
                        // Known size but the stream ended early: resume instead of
                        // silently marking a truncated file as complete.
                        if attempt == self.cfg.retries {
                            return RunOutcome::Failed(
                                "connection ended before the full file downloaded".into(),
                            );
                        }
                        self.backoff(attempt).await;
                    } else {
                        // Unknown size + stream ended cleanly: treat as done.
                        return RunOutcome::Done;
                    }
                }
                s if s.is_server_error() || s == StatusCode::TOO_MANY_REQUESTS => {
                    if attempt == self.cfg.retries {
                        return RunOutcome::Failed(format!("HTTP {s}"));
                    }
                    self.backoff(attempt).await;
                }
                s => return RunOutcome::Failed(format!("unexpected HTTP {s}")),
            }
        }
        RunOutcome::Failed("exhausted retries".into())
    }

    /// Concatenate all part files into the final file and clean up staging.
    async fn merge(&self, item: &Arc<HttpItem>) -> Result<()> {
        item.set_status(DlStatus::Merging);
        let filename = item.filename();
        let final_path = item.out_dir.join(&filename);

        let mut parts: Vec<(usize, PathBuf)> = Vec::new();
        let mut rd = fs::read_dir(&item.staging).await?;
        while let Ok(Some(entry)) = rd.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(idx) = name.strip_prefix("part.")
                && let Ok(n) = idx.parse::<usize>() {
                    parts.push((n, entry.path()));
                }
        }
        if parts.is_empty() {
            bail!("no part files to merge for {filename}");
        }
        parts.sort_by_key(|(n, _)| *n);

        let mut total_len = 0u64;
        for (_, path) in &parts {
            total_len += fs::metadata(path).await?.len();
        }
        if let Some(expected) = *item.total_size.read().unwrap()
            && total_len != expected
        {
            bail!(
                "{MERGE_SIZE_MISMATCH} {total_len} bytes but the server reported {expected} bytes"
            );
        }

        let mut out = File::create(&final_path).await?;
        for (_, path) in &parts {
            let mut part = File::open(path).await?;
            tokio::io::copy(&mut part, &mut out).await?;
        }
        out.flush().await?;

        fs::remove_dir_all(&item.staging).await?;
        // Tidy up the staging root if it is now empty.
        let _ = fs::remove_dir(item.out_dir.join(STAGING_DIR)).await;
        item.speed_bps.store(0, Ordering::SeqCst);
        item.set_status(DlStatus::Completed);
        info!(id = item.id, name = %filename, "download completed");
        Ok(())
    }

    async fn backoff(&self, attempt: u32) {
        let secs = 1u64 << attempt.min(4);
        tokio::time::sleep(Duration::from_secs(secs)).await;
    }

    /// Rewrite `meta.json` (used when the filename changes after probing).
    async fn update_meta(&self, item: &HttpItem) {
        let meta = DlMeta {
            url: item.url.clone(),
            filename: item.filename(),
            out_dir: item.out_dir.to_string_lossy().into_owned(),
            total_size: *item.total_size.read().unwrap(),
            connections: self.cfg.connections.max(1),
            created_unix: 0,
            referer: item.referer.clone(),
            cookie: item.cookie.clone(),
            user_agent: item.user_agent.clone(),
        };
        if let Ok(raw) = serde_json::to_vec_pretty(&meta) {
            let _ = fs::write(item.staging.join("meta.json"), raw).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    /// A standalone engine writing into a unique temp dir, so tests never
    /// touch the user's real download directory.
    fn test_engine() -> (Arc<HttpEngine>, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "rstdl-httpdl-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = Config {
            download_dir: dir.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let engine = Arc::new(HttpEngine::new(Arc::new(cfg)).expect("engine"));
        (engine, dir)
    }

    #[tokio::test]
    async fn duplicate_url_add_is_rejected() {
        let (engine, dir) = test_engine();
        // 127.0.0.1:1 fails instantly, so no real network is involved; the
        // driver tasks just fail their probe in the background.
        let url = "http://127.0.0.1:1/file.zip";

        let first = engine
            .add(url, dir.clone(), None, None, None, None)
            .await
            .unwrap();
        assert_eq!(engine.items().len(), 1);

        // The same URL while the first item is still live must be rejected,
        // not start a second item on the same staging directory.
        let Err(err) = engine.add(url, dir.clone(), None, None, None, None).await
        else {
            panic!("duplicate add should have been rejected");
        };
        assert!(err.to_string().contains("already exists"), "got: {err}");
        assert_eq!(engine.items().len(), 1);

        // A different URL is unaffected.
        let other = engine
            .add("http://127.0.0.1:1/other.zip", dir.clone(), None, None, None, None)
            .await
            .unwrap();
        assert_ne!(first.id, other.id);
        assert_eq!(engine.items().len(), 2);

        // An item that reached a finished state no longer owns its staging
        // directory, so re-adding the same URL is allowed again.
        first.set_status(DlStatus::Completed);
        let retry = engine
            .add(url, dir.clone(), None, None, None, None)
            .await
            .unwrap();
        assert_ne!(retry.id, first.id);
        assert_eq!(engine.items().len(), 3);

        engine.shutdown();
        for item in engine.items() {
            let _ = std::fs::remove_dir_all(&item.staging);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
