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

use anyhow::{Result, bail};
use futures_util::StreamExt;
use reqwest::header::{
    ACCEPT_ENCODING, CONTENT_RANGE, COOKIE, ETAG, LAST_MODIFIED, RANGE, REFERER, USER_AGENT,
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
        matches!(
            self,
            DlStatus::Completed | DlStatus::Cancelled | DlStatus::Failed
        )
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
    #[serde(default)]
    pub etag: Option<String>,
    #[serde(default)]
    pub last_modified: Option<String>,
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
    /// Validators captured on the most recent probe, used to detect a remotely
    /// changed file on resume (see `detect_remote_change`).
    pub etag: RwLock<Option<String>>,
    pub last_modified: RwLock<Option<String>>,
    pub downloaded: AtomicU64,
    pub speed_bps: AtomicU64,
    status: RwLock<DlStatus>,
    error: RwLock<Option<String>>,
    pub staging: PathBuf,
    filename_explicit: bool,
    cancel: Mutex<Option<CancellationToken>>,
    removing: AtomicUsize,
    delete_files: AtomicUsize,
    created_unix: u64,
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
        let s = e.into();
        *self.error.write().unwrap() = if s.is_empty() { None } else { Some(s) };
    }

    pub fn is_removing(&self) -> bool {
        self.removing.load(Ordering::SeqCst) == 1
    }

    pub fn created_unix(&self) -> u64 {
        self.created_unix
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
            etag: None,
            last_modified: None,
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
            etag: RwLock::new(None),
            last_modified: RwLock::new(None),
            downloaded: AtomicU64::new(0),
            speed_bps: AtomicU64::new(0),
            status: RwLock::new(DlStatus::Queued),
            error: RwLock::new(None),
            staging,
            filename_explicit,
            cancel: Mutex::new(None),
            removing: AtomicUsize::new(0),
            delete_files: AtomicUsize::new(0),
            created_unix: created,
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
            etag: RwLock::new(meta.etag),
            last_modified: RwLock::new(meta.last_modified),
            downloaded: AtomicU64::new(0),
            speed_bps: AtomicU64::new(0),
            status: RwLock::new(DlStatus::Paused),
            error: RwLock::new(None),
            staging,
            filename_explicit: true,
            cancel: Mutex::new(None),
            removing: AtomicUsize::new(0),
            delete_files: AtomicUsize::new(0),
            created_unix: meta.created_unix,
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
            // Count what is already on disk, skipping stale parts from a
            // previous layout (index >= persisted connections), matching the
            // filter merge() applies so a recovered progress total stays in
            // sync with what will actually be merged.
            let mut downloaded = 0u64;
            if let Ok(mut rd) = fs::read_dir(&dir).await {
                while let Ok(Some(p)) = rd.next_entry().await {
                    let name = p.file_name().to_string_lossy().into_owned();
                    let is_valid_part = if let Some(idx) = name.strip_prefix("part.") {
                        idx.parse::<usize>()
                            .map(|n| n < meta.connections)
                            .unwrap_or(false)
                    } else {
                        false
                    };
                    if is_valid_part && let Ok(m) = p.metadata().await {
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
            if matches!(
                st,
                DlStatus::Queued | DlStatus::Connecting | DlStatus::Downloading
            ) {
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
            if matches!(
                st,
                DlStatus::Paused | DlStatus::Failed | DlStatus::Cancelled
            ) {
                item.set_error("");
                self.start(item);
                return true;
            }
        }
        false
    }

    /// Remove a download. `delete_files` also removes the finished file.
    /// Returns `true` if the item existed, regardless of whether the staging
    /// dir is cleaned up synchronously here or asynchronously by the driver
    /// task once it notices the `removing` flag.
    pub async fn remove(&self, id: usize, delete_files: bool) -> bool {
        let Some(item) = self.get(id) else {
            return false;
        };
        item.delete_files
            .store(delete_files as usize, Ordering::SeqCst);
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
        // The item was found and is being removed either way.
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
        // Honour `delete_files` even when this runs on the driver's async path.
        if item.delete_files.load(Ordering::SeqCst) == 1 {
            let _ = fs::remove_file(item.out_dir.join(item.filename())).await;
        }
        self.items.write().unwrap().remove(&item.id);
        item.set_status(DlStatus::Cancelled);
    }

    fn apply_headers(&self, req: RequestBuilder, item: &HttpItem) -> RequestBuilder {
        let mut req = req;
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

        // A download's segment layout is fixed once parts exist on disk: the
        // persisted `meta.connections` must be reused on resume, otherwise
        // changing `cfg.connections` between runs desyncs the part files from
        // merge()'s size validation (see merge). For a fresh item (no parts
        // yet, e.g. `add()` just queued it and pre-wrote `connections` from
        // config) we derive the count from the current config instead.
        let resuming = self.staging_has_parts(&item).await;

        // Before trusting any partial bytes on disk, make sure the remote file
        // hasn't changed since the download started — otherwise the segments we
        // reuse belong to a different file and would merge into a corrupt
        // result. `detect_remote_change` fails the item (staging left intact)
        // on a mismatch. Must run before `update_meta` overwrites the persisted
        // validators with the fresh probe values.
        if resuming && self.detect_remote_change(&item).await {
            return;
        }

        // If the server suggests a better filename (Content-Disposition) and the
        // user did not explicitly choose one, adopt it.
        if !item.filename_explicit
            && let Some(name) = probe.suggested_name.as_deref().map(util::sanitize_filename)
            && name != *item.filename.read().unwrap()
        {
            info!(id = item.id, from = %item.filename(), to = %name, "renamed from Content-Disposition");
            *item.filename.write().unwrap() = name;
        }
        // Persist total_size (and any filename change) so recovered items
        // know the file size without re-probing.
        self.update_meta(&item).await;

        if item.is_removing() {
            return self.cleanup(&item).await;
        }
        if token.is_cancelled() {
            item.set_status(DlStatus::Paused);
            return;
        }

        item.set_status(DlStatus::Downloading);

        let persisted_n = if resuming {
            self.read_connections(&item).await
        } else {
            None
        };
        let total = probe.total;
        let ranges = probe.ranges;

        let outcome = if let Some(total) = total {
            let wants_multi =
                ranges && total >= self.cfg.min_segment_size && self.cfg.connections > 1;
            let cfg_n = if wants_multi {
                (self.cfg.connections as u64)
                    .min(total.div_ceil(self.cfg.min_segment_size))
                    .max(1) as usize
            } else {
                1
            };
            // The persisted layout is only authoritative while the server still
            // supports ranges; if it stopped, fall back to a single stream.
            // Conversely, a download that began single-stream keeps its single
            // layout even if the server now advertises ranges, because re-
            // partitioning the existing part.0 is not safe.
            let n = if ranges {
                persisted_n.unwrap_or(cfg_n)
            } else {
                1
            };
            if n > 1 {
                // Segmented resume reuses the persisted segment count (or the
                // fresh multi-connection count for a new download).
                self.persist_connections(&item, n).await;
                self.run_segmented(&item, total, n, &token).await
            } else {
                // Single-stream writes into part.0 only; record `1` so merge
                // ignores any higher-index part files leftover from an older,
                // different layout.
                self.persist_connections(&item, 1).await;
                self.run_single(&item, Some(total), &token).await
            }
        } else {
            self.persist_connections(&item, 1).await;
            self.run_single(&item, None, &token).await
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
        // Remember the remote validators so a later resume can tell whether the
        // file changed under us.
        *item.etag.write().unwrap() = resp
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        *item.last_modified.write().unwrap() = resp
            .headers()
            .get(LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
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
                Ok(Probe {
                    total,
                    ranges: true,
                    suggested_name,
                })
            }
            StatusCode::OK => {
                let total = resp.content_length();
                *item.total_size.write().unwrap() = total;
                Ok(Probe {
                    total,
                    ranges: false,
                    suggested_name,
                })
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
            let (this, item, token) = (self.clone(), item.clone(), token.clone());
            handles.push(tokio::spawn(async move {
                this.download_segment(&item, start, end, idx, &token).await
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
                    return SegOutcome::Error(
                        "server rejected the requested byte range (416)".into(),
                    );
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
                && current >= t
            {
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

            match status {
                StatusCode::PARTIAL_CONTENT => {
                    let file = match OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&part_path)
                        .await
                    {
                        Ok(f) => f,
                        Err(e) => return RunOutcome::Failed(format!("cannot open part file: {e}")),
                    };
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
                        if attempt == self.cfg.retries {
                            return RunOutcome::Failed(
                                "connection ended before the full file downloaded".into(),
                            );
                        }
                        self.backoff(attempt).await;
                    } else {
                        return RunOutcome::Done;
                    }
                }
                StatusCode::OK => {
                    // A 200 means the server restarted from byte 0: truncate.
                    item.downloaded.store(0, Ordering::SeqCst);
                    let file = match OpenOptions::new()
                        .create(true)
                        .truncate(true)
                        .write(true)
                        .open(&part_path)
                        .await
                    {
                        Ok(f) => f,
                        Err(e) => return RunOutcome::Failed(format!("cannot open part file: {e}")),
                    };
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
                        if attempt == self.cfg.retries {
                            return RunOutcome::Failed(
                                "connection ended before the full file downloaded".into(),
                            );
                        }
                        self.backoff(attempt).await;
                    } else {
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

        // Read persisted metadata to get the authoritative segment count.
        // Only parts created by this download should be merged — stale parts
        // from a previous layout (different `connections`) are ignored.
        let meta_connections = {
            let meta_path = item.staging.join("meta.json");
            if let Ok(raw) = fs::read_to_string(&meta_path).await {
                serde_json::from_str::<DlMeta>(&raw)
                    .ok()
                    .map(|m| m.connections)
            } else {
                None
            }
        };

        let mut parts: Vec<(usize, PathBuf)> = Vec::new();
        let mut rd = fs::read_dir(&item.staging).await?;
        while let Ok(Some(entry)) = rd.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(idx) = name.strip_prefix("part.")
                && let Ok(n) = idx.parse::<usize>()
            {
                // If we know the original segment count, skip stale parts
                // beyond that range (they belong to a previous layout).
                if let Some(conn) = meta_connections
                    && n >= conn
                {
                    continue;
                }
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

    // ------------------------------------------------------------------ meta
    // All reads and writes of `<staging>/meta.json` funnel through the small
    // helpers below, so the segment layout (`connections`) and the remote
    // validators (`etag` / `last_modified`) survive a restart consistently.

    /// Load `<staging>/meta.json`, if present and parseable.
    async fn read_meta(&self, item: &HttpItem) -> Option<DlMeta> {
        let raw = fs::read_to_string(item.staging.join("meta.json"))
            .await
            .ok()?;
        serde_json::from_str::<DlMeta>(&raw).ok()
    }

    /// Write `meta` to `<staging>/meta.json` (best effort).
    async fn write_meta(&self, item: &HttpItem, meta: &DlMeta) {
        if let Ok(raw) = serde_json::to_vec_pretty(meta) {
            let _ = fs::write(item.staging.join("meta.json"), raw).await;
        }
    }

    /// Build a `DlMeta` from the current item state, preserving `connections`
    /// and `created_unix` from an existing record when provided so a resume
    /// keeps its layout and birth time.
    fn render_meta(
        &self,
        item: &HttpItem,
        existing: Option<&DlMeta>,
        connections: usize,
    ) -> DlMeta {
        DlMeta {
            url: item.url.clone(),
            filename: item.filename(),
            out_dir: item.out_dir.to_string_lossy().into_owned(),
            total_size: *item.total_size.read().unwrap(),
            connections,
            created_unix: existing
                .map(|m| m.created_unix)
                .unwrap_or_else(|| item.created_unix()),
            etag: item.etag.read().unwrap().clone(),
            last_modified: item.last_modified.read().unwrap().clone(),
            referer: item.referer.clone(),
            cookie: item.cookie.clone(),
            user_agent: item.user_agent.clone(),
        }
    }

    /// Rewrite `meta.json` (used when the filename changes after probing).
    async fn update_meta(&self, item: &HttpItem) {
        // Preserve the original connections and created_unix on resume — only
        // write them on first creation (when meta.json doesn't exist yet).
        let existing = self.read_meta(item).await;
        let connections = existing
            .as_ref()
            .map(|m| m.connections)
            .unwrap_or_else(|| self.cfg.connections.max(1));
        self.write_meta(
            item,
            &self.render_meta(item, existing.as_ref(), connections),
        )
        .await;
    }

    /// The segment count persisted to `meta.connections`, if `meta.json` is
    /// present and parseable.
    async fn read_connections(&self, item: &HttpItem) -> Option<usize> {
        self.read_meta(item).await.map(|m| m.connections)
    }

    /// Persist the segment/connection count so a future resume reuses the
    /// same layout. Preserves the created timestamp and validators.
    async fn persist_connections(&self, item: &HttpItem, n: usize) {
        let existing = self.read_meta(item).await;
        self.write_meta(item, &self.render_meta(item, existing.as_ref(), n))
            .await;
    }

    /// Whether any `part.*` file already exists in this item's staging dir.
    /// A download with parts on disk must resume with its persisted layout.
    async fn staging_has_parts(&self, item: &HttpItem) -> bool {
        let Ok(mut rd) = fs::read_dir(&item.staging).await else {
            return false;
        };
        loop {
            let Ok(Some(entry)) = rd.next_entry().await else {
                return false;
            };
            if entry.file_name().to_string_lossy().starts_with("part.") {
                return true;
            }
        }
    }

    /// True when the freshly probed file no longer matches what was persisted
    /// when the download started. A stored validator that is now absent or
    /// different counts as a change; without any stored validator the total
    /// size is compared instead.
    fn remote_changed(
        &self,
        persisted: &DlMeta,
        new_total: Option<u64>,
        new_etag: Option<&str>,
        new_last_modified: Option<&str>,
    ) -> bool {
        if let Some(old) = &persisted.etag {
            return new_etag.map(|n| n != old).unwrap_or(true);
        }
        if let Some(old) = &persisted.last_modified {
            return new_last_modified.map(|n| n != old).unwrap_or(true);
        }
        match (persisted.total_size, new_total) {
            (Some(old), Some(new)) => old != new,
            _ => false,
        }
    }

    /// On resume, compare the freshly probed file against the persisted meta
    /// and fail the item when the remote file changed, so stale `part.N` bytes
    /// are never merged into a corrupt file. Staging is left intact for
    /// inspection. Returns true when a change was detected.
    async fn detect_remote_change(&self, item: &Arc<HttpItem>) -> bool {
        let Some(persisted) = self.read_meta(item).await else {
            return false;
        };
        let new_total = *item.total_size.read().unwrap();
        let new_etag = item.etag.read().unwrap().clone();
        let new_last_modified = item.last_modified.read().unwrap().clone();
        if !self.remote_changed(
            &persisted,
            new_total,
            new_etag.as_deref(),
            new_last_modified.as_deref(),
        ) {
            return false;
        }
        info!(
            id = item.id,
            name = %item.filename(),
            "remote file changed since the download started; aborting resume to avoid corruption"
        );
        item.set_error(
            "remote file changed since the download started; the partial download is stale (remove and re-add to fetch the new file)",
        );
        item.set_status(DlStatus::Failed);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::path::Path;

    use std::sync::atomic::AtomicUsize;

    static TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// A standalone engine writing into a unique temp dir, so tests never
    /// touch the user's real download directory.
    fn test_engine() -> (Arc<HttpEngine>, PathBuf) {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rstdl-httpdl-test-{}-{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = Config {
            download_dir: dir.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let engine = Arc::new(HttpEngine::new(Arc::new(cfg)).expect("engine"));
        (engine, dir)
    }

    fn staging_dir(dir: &Path, name: &str, url: &str) -> PathBuf {
        let hash = crate::util::fnv1a(url);
        dir.join(STAGING_DIR).join(format!("{name}-{hash:016x}"))
    }

    // ── DlStatus ──────────────────────────────────────────────────────

    #[test]
    fn dl_status_label_and_finished() {
        assert_eq!(DlStatus::Queued.label(), "Queued");
        assert_eq!(DlStatus::Downloading.label(), "Downloading");
        assert_eq!(DlStatus::Completed.label(), "Completed");

        assert!(!DlStatus::Queued.finished());
        assert!(!DlStatus::Downloading.finished());
        assert!(DlStatus::Completed.finished());
        assert!(DlStatus::Cancelled.finished());
        assert!(DlStatus::Failed.finished());
    }

    // ── HttpItem ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn http_item_status_error_progress() {
        let (engine, dir) = test_engine();
        let item = engine
            .add(
                "http://127.0.0.1:1/a.bin",
                dir.clone(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        // Initial state
        assert_eq!(item.status(), DlStatus::Queued);
        assert_eq!(item.error(), None);
        let (dl, total) = item.progress();
        assert_eq!(dl, 0);
        assert_eq!(total, None);
        assert!(!item.is_removing());

        // Set error clears on empty string
        item.set_error("network timeout");
        assert_eq!(item.error(), Some("network timeout".to_string()));
        item.set_error("");
        assert_eq!(item.error(), None);

        // Set status
        item.set_status(DlStatus::Paused);
        assert_eq!(item.status(), DlStatus::Paused);

        // Filename
        assert_eq!(item.filename(), "a.bin");

        engine.shutdown();
        for i in engine.items() {
            let _ = std::fs::remove_dir_all(&i.staging);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── Engine: add, get, items, remove ───────────────────────────────

    #[tokio::test]
    async fn engine_add_and_get() {
        let (engine, dir) = test_engine();
        let item = engine
            .add(
                "http://127.0.0.1:1/test.bin",
                dir.clone(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        assert_eq!(engine.items().len(), 1);
        assert!(engine.get(item.id).is_some());
        assert!(engine.get(999).is_none());

        engine.shutdown();
        for i in engine.items() {
            let _ = std::fs::remove_dir_all(&i.staging);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression test for issue #1: two items for the same URL must never
    /// share a staging directory (its path is derived from the filename + URL
    /// hash), or their segments would append to the same `part.N` files and
    /// corrupt both downloads.
    #[tokio::test]
    async fn duplicate_url_add_is_rejected() {
        let (engine, dir) = test_engine();
        let url = "http://127.0.0.1:1/dup.bin";

        let first = engine
            .add(url, dir.clone(), None, None, None, None)
            .await
            .unwrap();
        assert_eq!(engine.items().len(), 1);

        // The same URL while the first item is still live must be rejected,
        // not start a second item on the same staging directory.
        let Err(err) = engine.add(url, dir.clone(), None, None, None, None).await else {
            panic!("duplicate add should have been rejected");
        };
        assert!(err.to_string().contains("already exists"), "got: {err}");
        assert_eq!(engine.items().len(), 1);

        // A different URL is unaffected.
        let other = engine
            .add(
                "http://127.0.0.1:1/other.bin",
                dir.clone(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        assert_ne!(first.id, other.id);
        assert_eq!(engine.items().len(), 2);

        // A finished (Completed) item no longer owns its staging directory,
        // so re-adding the same URL starts a fresh download.
        first.set_status(DlStatus::Completed);
        let retry = engine
            .add(url, dir.clone(), None, None, None, None)
            .await
            .unwrap();
        assert_ne!(retry.id, first.id);
        assert_eq!(engine.items().len(), 3);

        engine.shutdown();
        for i in engine.items() {
            let _ = std::fs::remove_dir_all(&i.staging);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn engine_pause_and_resume() {
        let (engine, dir) = test_engine();
        let item = engine
            .add(
                "http://127.0.0.1:1/test.bin",
                dir.clone(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        // The driver task fails probe quickly on 127.0.0.1:1, so item may
        // already be Failed. Set it to Downloading to test pause.
        item.set_status(DlStatus::Downloading);

        assert!(engine.pause(item.id));
        assert_eq!(item.status(), DlStatus::Paused);
        assert_eq!(item.speed_bps.load(Ordering::SeqCst), 0);

        // Resume a paused item
        assert!(engine.resume(item.id));

        // Pause on non-pausable status returns false
        item.set_status(DlStatus::Completed);
        assert!(!engine.pause(item.id));

        engine.shutdown();
        for i in engine.items() {
            let _ = std::fs::remove_dir_all(&i.staging);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn engine_remove_item() {
        let (engine, dir) = test_engine();
        let item = engine
            .add(
                "http://127.0.0.1:1/test.bin",
                dir.clone(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        // Cancel first so remove can clean up synchronously
        item.set_status(DlStatus::Cancelled);
        let removed = engine.remove(item.id, false).await;
        assert!(removed);
        assert_eq!(engine.items().len(), 0);

        // Remove non-existent returns false
        assert!(!engine.remove(999, false).await);

        engine.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── recover_from_disk ─────────────────────────────────────────────

    #[tokio::test]
    async fn recover_from_disk_restores_items() {
        let (engine, dir) = test_engine();
        let url = "http://127.0.0.1:1/recover.bin";
        let sd = staging_dir(&dir, "recover.bin", url);
        std::fs::create_dir_all(&sd).unwrap();

        // Write a meta.json
        let meta = DlMeta {
            url: url.to_string(),
            filename: "recover.bin".to_string(),
            out_dir: dir.to_string_lossy().into_owned(),
            total_size: Some(200),
            connections: 2,
            created_unix: 12345,
            etag: None,
            last_modified: None,
            referer: None,
            cookie: None,
            user_agent: None,
        };
        std::fs::write(
            sd.join("meta.json"),
            serde_json::to_string_pretty(&meta).unwrap(),
        )
        .unwrap();

        // Write two part files with known sizes
        std::fs::write(sd.join("part.0"), vec![0u8; 60]).unwrap();
        std::fs::write(sd.join("part.1"), vec![0u8; 40]).unwrap();

        let recovered = engine.recover_from_disk(&dir).await;
        assert_eq!(recovered.len(), 1);
        let item = &recovered[0];
        assert_eq!(item.filename(), "recover.bin");
        assert_eq!(item.status(), DlStatus::Paused);
        assert_eq!(item.downloaded.load(Ordering::SeqCst), 100); // 60 + 40
        assert_eq!(*item.total_size.read().unwrap(), Some(200));

        engine.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn recover_from_disk_skips_zero_byte_items() {
        let (engine, dir) = test_engine();
        let url = "http://127.0.0.1:1/empty.bin";
        let sd = staging_dir(&dir, "empty.bin", url);
        std::fs::create_dir_all(&sd).unwrap();

        let meta = DlMeta {
            url: url.to_string(),
            filename: "empty.bin".to_string(),
            out_dir: dir.to_string_lossy().into_owned(),
            total_size: None,
            connections: 1,
            created_unix: 12345,
            etag: None,
            last_modified: None,
            referer: None,
            cookie: None,
            user_agent: None,
        };
        std::fs::write(
            sd.join("meta.json"),
            serde_json::to_string_pretty(&meta).unwrap(),
        )
        .unwrap();
        // No part files — 0 bytes downloaded

        // recover_from_disk returns all items with meta.json,
        // regardless of downloaded bytes. The 0-byte cleanup is done by
        // Manager::new, not by recover_from_disk itself.
        let recovered = engine.recover_from_disk(&dir).await;
        assert_eq!(recovered.len(), 1);
        let item = &recovered[0];
        assert_eq!(item.downloaded.load(Ordering::SeqCst), 0);

        engine.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── merge ─────────────────────────────────────────────────────────

    /// Helper: register an item from a manually crafted meta + staging dir,
    /// without spawning any background driver.
    fn register_test_item(engine: &HttpEngine, meta: DlMeta, staging: PathBuf) -> Arc<HttpItem> {
        engine.register_recovered(meta, staging).unwrap()
    }

    #[tokio::test]
    async fn merge_size_mismatch_marks_failed() {
        let (engine, dir) = test_engine();
        let url = "http://127.0.0.1:1/mismatch.bin";
        let sd = staging_dir(&dir, "mismatch.bin", url);
        std::fs::create_dir_all(&sd).unwrap();

        let meta = DlMeta {
            url: url.to_string(),
            filename: "mismatch.bin".to_string(),
            out_dir: dir.to_string_lossy().into_owned(),
            total_size: Some(200),
            connections: 2,
            created_unix: 12345,
            etag: None,
            last_modified: None,
            referer: None,
            cookie: None,
            user_agent: None,
        };
        std::fs::write(
            sd.join("meta.json"),
            serde_json::to_string_pretty(&meta).unwrap(),
        )
        .unwrap();

        std::fs::write(sd.join("part.0"), vec![0u8; 100]).unwrap();
        std::fs::write(sd.join("part.1"), vec![0u8; 50]).unwrap();

        let item = register_test_item(&engine, meta, sd.clone());
        item.set_status(DlStatus::Merging);

        let result = engine.merge(&item).await;
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains(MERGE_SIZE_MISMATCH)
        );

        engine.shutdown();
        for i in engine.items() {
            let _ = std::fs::remove_dir_all(&i.staging);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn merge_success_concatenates_parts() {
        let (engine, dir) = test_engine();
        let url = "http://127.0.0.1:1/merge-ok.bin";
        let sd = staging_dir(&dir, "merge-ok.bin", url);
        std::fs::create_dir_all(&sd).unwrap();

        let meta = DlMeta {
            url: url.to_string(),
            filename: "merge-ok.bin".to_string(),
            out_dir: dir.to_string_lossy().into_owned(),
            total_size: Some(11), // "hello " (6) + "world" (5) = 11
            connections: 2,
            created_unix: 12345,
            etag: None,
            last_modified: None,
            referer: None,
            cookie: None,
            user_agent: None,
        };
        std::fs::write(
            sd.join("meta.json"),
            serde_json::to_string_pretty(&meta).unwrap(),
        )
        .unwrap();

        std::fs::write(sd.join("part.0"), b"hello ").unwrap();
        std::fs::write(sd.join("part.1"), b"world").unwrap();

        let item = register_test_item(&engine, meta, sd.clone());
        item.set_status(DlStatus::Merging);

        let result = engine.merge(&item).await;
        assert!(result.is_ok());

        let out = dir.join("merge-ok.bin");
        assert!(out.exists());
        let content = std::fs::read(&out).unwrap();
        assert_eq!(content, b"hello world");

        assert!(!sd.exists());
        assert_eq!(item.status(), DlStatus::Completed);

        engine.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── merge skips stale parts ───────────────────────────────────────

    #[tokio::test]
    async fn merge_ignores_stale_parts() {
        let (engine, dir) = test_engine();
        let url = "http://127.0.0.1:1/stale.bin";
        let sd = staging_dir(&dir, "stale.bin", url);
        std::fs::create_dir_all(&sd).unwrap();

        // meta says connections=2, but a stale part.2 exists from a previous layout
        let meta = DlMeta {
            url: url.to_string(),
            filename: "stale.bin".to_string(),
            out_dir: dir.to_string_lossy().into_owned(),
            total_size: Some(4), // "ab" (2) + "cd" (2) = 4
            connections: 2,
            created_unix: 12345,
            etag: None,
            last_modified: None,
            referer: None,
            cookie: None,
            user_agent: None,
        };
        std::fs::write(
            sd.join("meta.json"),
            serde_json::to_string_pretty(&meta).unwrap(),
        )
        .unwrap();

        std::fs::write(sd.join("part.0"), b"ab").unwrap();
        std::fs::write(sd.join("part.1"), b"cd").unwrap();
        std::fs::write(sd.join("part.2"), b"STALE").unwrap(); // stale, should be ignored

        let item = register_test_item(&engine, meta, sd.clone());
        item.set_status(DlStatus::Merging);

        let result = engine.merge(&item).await;
        assert!(result.is_ok());

        let out = dir.join("stale.bin");
        let content = std::fs::read(&out).unwrap();
        assert_eq!(content, b"abcd"); // only part.0 + part.1

        engine.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── remote change detection at resume (2.1) ───────────────────────

    /// Build a persisted `DlMeta` plus a matching staging dir (with a `part.0`)
    /// and register an in-memory item, so `detect_remote_change` has something
    /// to read. Returns the registered item.
    fn staged_item(
        engine: &HttpEngine,
        dir: &std::path::Path,
        name: &str,
        url: &str,
        total_size: Option<u64>,
        validators: (Option<&str>, Option<&str>),
    ) -> Arc<HttpItem> {
        let (etag, last_modified) = validators;
        let sd = staging_dir(dir, name, url);
        std::fs::create_dir_all(&sd).unwrap();
        let meta = DlMeta {
            url: url.to_string(),
            filename: name.to_string(),
            out_dir: dir.to_string_lossy().into_owned(),
            total_size,
            connections: 1,
            created_unix: 12345,
            etag: etag.map(str::to_string),
            last_modified: last_modified.map(str::to_string),
            referer: None,
            cookie: None,
            user_agent: None,
        };
        std::fs::write(
            sd.join("meta.json"),
            serde_json::to_string_pretty(&meta).unwrap(),
        )
        .unwrap();
        std::fs::write(sd.join("part.0"), b"").unwrap();
        register_test_item(engine, meta, sd)
    }

    #[test]
    fn remote_unchanged_when_etag_matches() {
        let (engine, _dir) = test_engine();
        let old = DlMeta {
            total_size: Some(100),
            etag: Some("v1".into()),
            ..empty_meta()
        };
        assert!(!engine.remote_changed(&old, Some(100), Some("v1"), Some("lm1")));
    }

    #[test]
    fn remote_changed_when_etag_differs() {
        let (engine, _dir) = test_engine();
        let old = DlMeta {
            total_size: Some(100),
            etag: Some("v1".into()),
            ..empty_meta()
        };
        assert!(engine.remote_changed(&old, Some(100), Some("v2"), None));
        // Same total, same-size file, different bytes — the exact silent-
        // corruption case: only the validator catches it.
        assert!(engine.remote_changed(&old, Some(100), Some("v2"), Some("lm")));
    }

    #[test]
    fn remote_changed_when_validator_disappears() {
        let (engine, _dir) = test_engine();
        let old = DlMeta {
            etag: Some("v1".into()),
            last_modified: Some("2024-01-01".into()),
            ..empty_meta()
        };
        // Server stopped sending the ETag we had stored -> can't verify -> changed.
        assert!(engine.remote_changed(&old, Some(100), None, None));
    }

    #[test]
    fn remote_changed_on_total_size_only() {
        let (engine, _dir) = test_engine();
        // No stored validator anywhere: fall back to comparing sizes (30MB -> 45MB repro).
        let old = DlMeta {
            total_size: Some(100),
            etag: None,
            last_modified: None,
            ..empty_meta()
        };
        assert!(engine.remote_changed(&old, Some(150), None, None));
        assert!(!engine.remote_changed(&old, Some(100), None, None));
    }

    fn empty_meta() -> DlMeta {
        DlMeta {
            url: String::new(),
            filename: String::new(),
            out_dir: String::new(),
            total_size: None,
            connections: 1,
            created_unix: 0,
            etag: None,
            last_modified: None,
            referer: None,
            cookie: None,
            user_agent: None,
        }
    }

    #[tokio::test]
    async fn detect_remote_change_fails_item_on_etag_mismatch() {
        let (engine, dir) = test_engine();
        let url = "http://127.0.0.1:1/remote.bin";
        let item = staged_item(
            &engine,
            &dir,
            "remote.bin",
            url,
            Some(100),
            (Some("v1"), None),
        );
        // Probe now reports a different etag.
        *item.total_size.write().unwrap() = Some(100);
        *item.etag.write().unwrap() = Some("v2".into());
        *item.last_modified.write().unwrap() = None;

        let changed = engine.detect_remote_change(&item).await;
        assert!(changed);
        assert_eq!(item.status(), DlStatus::Failed);
        // Staging is left intact (no wipe) for the user to inspect / retry.
        assert!(item.staging.join("meta.json").is_file());
    }

    #[tokio::test]
    async fn detect_remote_change_allows_matching_resume() {
        let (engine, dir) = test_engine();
        let url = "http://127.0.0.1:1/remote-ok.bin";
        let item = staged_item(
            &engine,
            &dir,
            "remote-ok.bin",
            url,
            Some(100),
            (Some("v1"), None),
        );
        *item.total_size.write().unwrap() = Some(100);
        *item.etag.write().unwrap() = Some("v1".into());

        let changed = engine.detect_remote_change(&item).await;
        assert!(!changed);
        assert_eq!(item.status(), DlStatus::Paused); // untouched by detection
    }
}
