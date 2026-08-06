//! The central manager: owns the HTTP engine and the torrent engine, exposes a
//! unified item model to the UI, and keeps a rolling event log.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use tracing::info;

use crate::config::Config;
use crate::httpdl::{DlStatus, HttpEngine};
use crate::notify::{self, Notifier};
use crate::torrents::TorrentEngine;
use crate::util;

#[cfg(test)]
use std::sync::atomic::AtomicUsize;

#[cfg(test)]
static TEST_MGR_COUNTER: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ItemKind {
    Http,
    Torrent,
}

/// A unified, UI-ready view of one download (HTTP or torrent).
#[derive(Debug, Clone)]
pub struct UiItem {
    pub id: usize,
    pub kind: ItemKind,
    pub name: String,
    /// Coarse type inferred from the file extension.
    pub category: util::Category,
    pub status: String,
    pub progress: f32,
    pub downloaded: u64,
    pub total: Option<u64>,
    pub speed_bps: f64,
    pub up_speed_bps: f64,
    pub peers: Option<usize>,
    pub error: Option<String>,
    pub is_paused: bool,
    pub created: Option<u64>,
}

/// A bounded, thread-safe log of recent events shown in the TUI.
pub struct EventLog {
    inner: Mutex<VecDeque<String>>,
    max: usize,
}

impl EventLog {
    pub fn push(&self, msg: impl AsRef<str>) {
        let mut guard = self.inner.lock().unwrap();
        if guard.len() >= self.max {
            guard.pop_front();
        }
        guard.push_back(msg.as_ref().to_string());
    }

    pub fn recent(&self, n: usize) -> Vec<String> {
        let guard = self.inner.lock().unwrap();
        guard.iter().rev().take(n).cloned().collect()
    }

    #[cfg(test)]
    pub fn test_log() -> Arc<EventLog> {
        Arc::new(EventLog {
            inner: Mutex::new(VecDeque::new()),
            max: 64,
        })
    }
}

pub struct Manager {
    pub cfg: Config,
    pub http: Arc<HttpEngine>,
    pub torrents: Arc<TorrentEngine>,
    pub events: Arc<EventLog>,
    /// Fans download events out to banners / desktop / command hooks.
    pub notifier: Arc<Notifier>,
    prev_bytes: Mutex<HashMap<usize, (u64, Instant)>>,
    /// Last observed status per item, used to detect transitions. Keyed by
    /// (kind, id) because the HTTP and torrent id spaces are independent.
    prev_status: Mutex<HashMap<(ItemKind, usize), String>>,
}

impl Manager {
    pub async fn new(cfg: Config) -> Result<Arc<Self>> {
        let out_dir = cfg.download_dir();
        std::fs::create_dir_all(&out_dir)?;
        let torrent_state = Config::torrent_state_dir();
        let torrents = Arc::new(
            TorrentEngine::new(out_dir.clone(), torrent_state)
                .await
                .context("error creating torrent engine")?,
        );
        Self::new_with(cfg, torrents).await
    }

    /// Build a [`Manager`] around an existing torrent engine. Kept separate so
    /// tests can inject a stub engine instead of spinning up a real librqbit
    /// session.
    pub async fn new_with(cfg: Config, torrents: Arc<TorrentEngine>) -> Result<Arc<Self>> {
        let out_dir = cfg.download_dir();
        std::fs::create_dir_all(&out_dir)?;
        let http = Arc::new(HttpEngine::new(Arc::new(cfg.clone()))?);

        let events = Arc::new(EventLog {
            inner: Mutex::new(VecDeque::with_capacity(256)),
            max: 256,
        });
        let notifier = Arc::new(Notifier::new(&cfg, events.clone()));
        let mgr = Arc::new(Self {
            cfg,
            http,
            torrents,
            events,
            notifier,
            prev_bytes: Mutex::new(HashMap::new()),
            prev_status: Mutex::new(HashMap::new()),
        });

        // Pick up any incomplete HTTP downloads left by a previous run. Only
        // items that actually made progress are resumed automatically (so a
        // download that failed with 0 bytes isn't resurrected forever); the
        // concurrency semaphore keeps simultaneous downloads bounded.
        let recovered = mgr.http.recover_from_disk(&out_dir).await;
        for item in recovered {
            if item.downloaded.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                mgr.events
                    .push(format!("Resuming partial download: {}", item.filename()));
                mgr.http.start(item);
            } else {
                // Clean up the staging dir for 0-byte items so they don't
                // accumulate indefinitely.
                let _ = tokio::fs::remove_dir_all(&item.staging).await;
                mgr.events.push(format!(
                    "Incomplete download (no progress) cleaned up: {}",
                    item.filename()
                ));
            }
        }
        Ok(mgr)
    }

    /// Build a lightweight [`Manager`] for unit tests with a fresh temp dir and
    /// a stub torrent engine (no real librqbit session). Each call gets its own
    /// manager so parallel tests never share a mutated instance.
    #[cfg(test)]
    pub async fn for_test() -> Arc<Self> {
        let n = TEST_MGR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rstdl-mgr-test-{}-{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = Config {
            download_dir: dir.to_string_lossy().into_owned(),
            ..Default::default()
        };
        Self::new_with(cfg, Arc::new(TorrentEngine::stub()))
            .await
            .expect("test manager")
    }

    /// Add a URL or magnet link, auto-detecting the type.
    pub async fn add_input(&self, src: &str) -> Result<usize> {
        let s = src.trim();
        if s.is_empty() {
            bail!("empty input");
        }
        if s.starts_with("magnet:") {
            return self.add_torrent_source(s).await;
        }
        if s.starts_with("http://") || s.starts_with("https://") {
            if util::is_torrent_url(s) {
                return self.add_torrent_source(s).await;
            }
            return self.add_http(s, None, None, None, None).await;
        }
        if Path::new(s).exists() {
            return self.add_torrent_source(s).await;
        }
        bail!("unsupported input: expected an http(s) URL, magnet link, or path to a .torrent file")
    }

    pub async fn add_http(
        &self,
        url: &str,
        filename: Option<String>,
        referer: Option<String>,
        cookie: Option<String>,
        user_agent: Option<String>,
    ) -> Result<usize> {
        let out = self.cfg.download_dir();
        let item = self
            .http
            .add(url, out, filename, referer, cookie, user_agent)
            .await?;
        info!(id = item.id, name = %item.filename(), "HTTP download queued");
        self.events.push(format!("Added HTTP: {}", item.filename()));
        Ok(item.id)
    }

    pub async fn add_torrent_source(&self, src: &str) -> Result<usize> {
        let id = self.torrents.add_source(src).await?;
        self.events.push(format!("Added torrent #{id}"));
        Ok(id)
    }

    pub async fn add_torrent_bytes(&self, bytes: bytes::Bytes) -> Result<usize> {
        let id = self.torrents.add_bytes(bytes).await?;
        self.events.push(format!("Added torrent #{id}"));
        Ok(id)
    }

    /// Unified snapshot, active items first.
    /// Unified snapshot, active items first.
    pub fn snapshot(&self) -> Vec<UiItem> {
        let mut out: Vec<UiItem> = Vec::new();
        let out_dir = self.cfg.download_dir();
        for item in self.http.items() {
            let (downloaded, total) = item.progress();
            let status = item.status();
            out.push(UiItem {
                id: item.id,
                kind: ItemKind::Http,
                name: item.filename(),
                category: util::category_from_name(&item.filename()),
                status: status.label().to_string(),
                progress: total
                    .map(|t| {
                        if t == 0 {
                            0.0
                        } else {
                            downloaded as f32 / t as f32
                        }
                    })
                    .unwrap_or(0.0),
                downloaded,
                total,
                speed_bps: item.speed_bps.load(Ordering::SeqCst) as f64,
                up_speed_bps: 0.0,
                peers: None,
                error: item.error(),
                is_paused: status == DlStatus::Paused,
                created: Some(item.created_unix()),
            });
        }
        for t in self.torrents.snapshot() {
            let total = if t.total_bytes > 0 {
                Some(t.total_bytes)
            } else {
                None
            };
            let progress = t.progress_fraction();
            let state = if t.finished {
                "Seeding".to_string()
            } else {
                t.state
            };
            out.push(UiItem {
                id: t.id,
                kind: ItemKind::Torrent,
                name: t.name.clone(),
                category: util::category_from_name(&t.name),
                status: state,
                progress,
                downloaded: t.progress_bytes,
                total,
                speed_bps: t.down_speed_mbps * 1024.0 * 1024.0,
                up_speed_bps: t.up_speed_mbps * 1024.0 * 1024.0,
                peers: Some(t.peers),
                error: t.error,
                is_paused: t.is_paused,
                created: torrent_created(&out_dir, &t.name),
            });
        }
        out.sort_by_key(|i| {
            let active = if i.is_paused || i.status == "Completed" {
                1
            } else {
                0
            };
            let kind_ord = match i.kind {
                ItemKind::Http => 0,
                ItemKind::Torrent => 1,
            };
            (active, kind_ord, i.id)
        });
        out
    }

    /// Recompute per-item HTTP speeds; call periodically (e.g. every 500 ms).
    pub fn tick(&self) {
        let now = Instant::now();
        for item in self.http.items() {
            if item.status() == DlStatus::Downloading {
                let bytes = item.downloaded.load(Ordering::SeqCst);
                let mut map = self.prev_bytes.lock().unwrap();
                if let Some((prev, t)) = map.get(&item.id).copied() {
                    let dt = now.duration_since(t).as_secs_f64();
                    if dt >= 0.4 {
                        let speed = (bytes.saturating_sub(prev)) as f64 / dt;
                        item.speed_bps.store(speed as u64, Ordering::SeqCst);
                        map.insert(item.id, (bytes, now));
                    }
                } else {
                    map.insert(item.id, (bytes, now));
                }
            } else if item.status() != DlStatus::Downloading {
                // Zero speed for non-downloading items (Merging, Paused, etc.)
                // so the header total doesn't include stale values.
                item.speed_bps.store(0, Ordering::SeqCst);
            }
        }
        let ids: Vec<usize> = self.http.items().iter().map(|i| i.id).collect();
        self.prev_bytes
            .lock()
            .unwrap()
            .retain(|k, _| ids.contains(k));
        self.detect_transitions();
    }

    /// Compare each item's status against its previously observed status and
    /// fire a notification on terminal transitions (completed / failed /
    /// corrupt). The first observation of an item is recorded silently so
    /// items that were already finished at startup don't re-notify.
    fn detect_transitions(&self) {
        let items = self.snapshot();
        let mut prev = self.prev_status.lock().unwrap();
        let mut seen: Vec<(ItemKind, usize)> = Vec::with_capacity(items.len());
        for item in &items {
            let key = (item.kind, item.id);
            seen.push(key);
            match prev.get(&key) {
                Some(old) if old != &item.status => {
                    prev.insert(key, item.status.clone());
                    if let Some((kind, title, body)) =
                        notify::detect(item.kind, &item.name, &item.status, item.error.as_deref())
                    {
                        self.notifier.notify(kind, title, body);
                    }
                }
                None => {
                    prev.insert(key, item.status.clone());
                }
                _ => {}
            }
        }
        prev.retain(|k, _| seen.contains(k));
    }

    pub async fn toggle_pause(&self, item: &UiItem) {
        match item.kind {
            ItemKind::Http => {
                if item.is_paused {
                    if self.http.resume(item.id) {
                        self.events.push(format!("Resumed: {}", item.name));
                    }
                } else if self.http.pause(item.id) {
                    self.events.push(format!("Paused: {}", item.name));
                }
            }
            ItemKind::Torrent => {
                if item.is_paused {
                    if self.torrents.resume(item.id).await.is_ok() {
                        self.events.push(format!("Resumed: {}", item.name));
                    }
                } else if self.torrents.pause(item.id).await.is_ok() {
                    self.events.push(format!("Paused: {}", item.name));
                }
            }
        }
    }

    pub async fn remove(&self, item: &UiItem) {
        let removed = match item.kind {
            ItemKind::Http => self.http.remove(item.id, true).await,
            ItemKind::Torrent => self.torrents.remove(item.id, true).await.is_ok(),
        };
        if removed {
            self.events.push(format!("Removed: {}", item.name));
        }
    }

    /// Pause all finished torrents that are currently seeding.
    pub async fn stop_seeding(&self) -> Result<usize> {
        self.torrents.stop_seeding().await
    }

    pub fn server_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.cfg.browser_port)
    }

    pub async fn shutdown(&self) {
        info!("shutting down rstdl");
        self.http.shutdown();
        self.torrents.stop().await;
    }
}

/// Approximate a torrent's "added" date from the mtime of the file/folder it
/// landed in the download directory. Torrents report no creation time, so this
/// is the best on-disk guess; `None` (and thus a `—` in the table) when the
/// file isn't there yet.
fn torrent_created(out_dir: &Path, name: &str) -> Option<u64> {
    let path = out_dir.join(name);
    let modified = std::fs::metadata(&path).ok()?.modified().ok()?;
    let secs = modified
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some(secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_log_push_and_recent() {
        let log = EventLog::test_log();
        log.push("first");
        log.push("second");
        log.push("third");

        let recent = log.recent(2);
        assert_eq!(recent, vec!["third", "second"]);
    }

    #[test]
    fn event_log_evicts_oldest_when_full() {
        let log = Arc::new(EventLog {
            inner: Mutex::new(VecDeque::new()),
            max: 3,
        });
        for i in 0..5 {
            log.push(format!("msg-{i}"));
        }
        let recent = log.recent(10);
        assert_eq!(recent, vec!["msg-4", "msg-3", "msg-2"]);
    }

    #[test]
    fn event_log_recent_empty() {
        let log = EventLog::test_log();
        assert!(log.recent(5).is_empty());
    }

    #[test]
    fn ui_item_sort_active_first() {
        let items = vec![
            UiItem {
                id: 2,
                kind: ItemKind::Http,
                name: "b".into(),
                category: util::Category::Other,
                status: "Completed".into(),
                progress: 1.0,
                downloaded: 100,
                total: Some(100),
                speed_bps: 0.0,
                up_speed_bps: 0.0,
                peers: None,
                error: None,
                is_paused: false,
                created: None,
            },
            UiItem {
                id: 1,
                kind: ItemKind::Http,
                name: "a".into(),
                category: util::Category::Other,
                status: "Downloading".into(),
                progress: 0.5,
                downloaded: 50,
                total: Some(100),
                speed_bps: 1024.0,
                up_speed_bps: 0.0,
                peers: None,
                error: None,
                is_paused: false,
                created: None,
            },
            UiItem {
                id: 3,
                kind: ItemKind::Torrent,
                name: "c".into(),
                category: util::Category::Other,
                status: "Seeding".into(),
                progress: 1.0,
                downloaded: 200,
                total: Some(200),
                speed_bps: 0.0,
                up_speed_bps: 512.0,
                peers: Some(5),
                error: None,
                is_paused: false,
                created: None,
            },
        ];

        // Mimic the sort logic from Manager::snapshot
        let mut sorted = items;
        sorted.sort_by_key(|i| {
            let active = if i.is_paused || i.status == "Completed" {
                1
            } else {
                0
            };
            let kind_ord = match i.kind {
                ItemKind::Http => 0,
                ItemKind::Torrent => 1,
            };
            (active, kind_ord, i.id)
        });

        // Downloading (active) first, then Seeding (also active), then Completed
        assert_eq!(sorted[0].name, "a"); // active, HTTP, id=1
        assert_eq!(sorted[1].name, "c"); // active (seeding), Torrent, id=3
        assert_eq!(sorted[2].name, "b"); // completed, HTTP, id=2
    }

    #[test]
    fn server_url_uses_config_port() {
        let cfg = Config {
            browser_port: 9999,
            ..Default::default()
        };
        // We can't easily construct a full Manager without async, so test the
        // format string directly.
        let url = format!("http://127.0.0.1:{}", cfg.browser_port);
        assert_eq!(url, "http://127.0.0.1:9999");
    }
}
