//! Torrent & magnet support, powered by [`librqbit`] (a pure-Rust BitTorrent
//! client with DHT, uTP, fastresume and session persistence).

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use librqbit::api::TorrentIdOrHash;
use librqbit::{
    AddTorrent, AddTorrentOptions, Session, SessionOptions, SessionPersistenceConfig,
    TorrentStatsState,
};
use tracing::info;

#[derive(Debug, Clone)]
pub struct TorrentView {
    pub id: usize,
    pub name: String,
    pub state: String,
    pub progress_bytes: u64,
    pub total_bytes: u64,
    pub finished: bool,
    pub error: Option<String>,
    pub down_speed_mbps: f64,
    pub up_speed_mbps: f64,
    pub peers: usize,
    pub is_paused: bool,
}

impl TorrentView {
    pub fn progress_fraction(&self) -> f32 {
        if self.total_bytes == 0 {
            0.0
        } else {
            (self.progress_bytes as f32 / self.total_bytes as f32).clamp(0.0, 1.0)
        }
    }
}

pub struct TorrentEngine {
    /// `None` only in test mode (`stub()`), so unit tests never bind a real
    /// librqbit session (which grabs DHT ports and can collide in parallel CI).
    session: Option<Arc<Session>>,
}

impl TorrentEngine {
    /// Create the librqbit session. `state_dir` is where session persistence
    /// (fastresume) lives so torrents continue across restarts.
    pub async fn new(out_dir: PathBuf, state_dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&out_dir)?;
        std::fs::create_dir_all(&state_dir)?;
        let session = Session::new_with_opts(
            out_dir,
            SessionOptions {
                fastresume: true,
                persistence: Some(SessionPersistenceConfig::Json {
                    folder: Some(state_dir),
                }),
                ..Default::default()
            },
        )
        .await
        .context("error creating torrent session")?;
        Ok(Self {
            session: Some(session),
        })
    }

    /// A test double with no backing session. Any torrent operation errors out
    /// and `snapshot()` is empty, which is all the server/manager unit tests
    /// need.
    #[cfg(test)]
    pub fn stub() -> Self {
        Self { session: None }
    }

    async fn add_torrent(&self, add: AddTorrent<'_>) -> Result<usize> {
        let Some(session) = &self.session else {
            bail!("torrent engine is disabled in test mode");
        };
        let resp = session
            .add_torrent(
                add,
                Some(AddTorrentOptions {
                    overwrite: true,
                    ..Default::default()
                }),
            )
            .await
            .context("error adding torrent")?;
        let handle = resp
            .into_handle()
            .context("torrent was added in list-only mode")?;
        let id = handle.id();
        info!(id, "torrent added to session");
        Ok(id)
    }

    /// Add by magnet link, `http(s)` URL to a `.torrent`, or local file path.
    pub async fn add_source(&self, src: &str) -> Result<usize> {
        let add = if src.starts_with("magnet:")
            || src.starts_with("http://")
            || src.starts_with("https://")
        {
            AddTorrent::from_url(src.to_string())
        } else {
            AddTorrent::from_cli_argument(src)?
        };
        self.add_torrent(add).await
    }

    /// Add a `.torrent` file from raw bytes.
    pub async fn add_bytes(&self, bytes: Bytes) -> Result<usize> {
        self.add_torrent(AddTorrent::from_bytes(bytes)).await
    }

    /// Collect a snapshot of all managed torrents.
    pub fn snapshot(&self) -> Vec<TorrentView> {
        let Some(session) = &self.session else {
            return Vec::new();
        };
        session.with_torrents(|it| {
            it.map(|(id, handle)| {
                let stats = handle.stats();
                let live = stats.live.as_ref();
                let state = stats.state;
                TorrentView {
                    id,
                    name: handle.name().unwrap_or_else(|| format!("torrent #{id}")),
                    state: match state {
                        TorrentStatsState::Initializing => "Initializing",
                        TorrentStatsState::Live => "Downloading",
                        TorrentStatsState::Paused => "Paused",
                        TorrentStatsState::Error => "Error",
                    }
                    .to_string(),
                    progress_bytes: stats.progress_bytes,
                    total_bytes: stats.total_bytes,
                    finished: stats.finished,
                    error: stats.error.clone(),
                    down_speed_mbps: live.map(|l| l.download_speed.mbps).unwrap_or(0.0),
                    up_speed_mbps: live.map(|l| l.upload_speed.mbps).unwrap_or(0.0),
                    peers: live.map(|l| l.snapshot.peer_stats.live).unwrap_or(0),
                    is_paused: handle.is_paused(),
                }
            })
            .collect()
        })
    }

    pub async fn pause(&self, id: usize) -> Result<()> {
        let Some(session) = &self.session else {
            bail!("torrent engine is disabled in test mode");
        };
        let handle = session
            .get(TorrentIdOrHash::Id(id))
            .context("torrent not found")?;
        session
            .pause(&handle)
            .await
            .context("error pausing torrent")
    }

    pub async fn resume(&self, id: usize) -> Result<()> {
        let Some(session) = &self.session else {
            bail!("torrent engine is disabled in test mode");
        };
        let handle = session
            .get(TorrentIdOrHash::Id(id))
            .context("torrent not found")?;
        session
            .unpause(&handle)
            .await
            .context("error resuming torrent")
    }

    pub async fn remove(&self, id: usize, delete_files: bool) -> Result<()> {
        let Some(session) = &self.session else {
            bail!("torrent engine is disabled in test mode");
        };
        session
            .delete(TorrentIdOrHash::Id(id), delete_files)
            .await
            .context("error removing torrent")
    }

    /// Pause all finished torrents that are currently seeding.
    /// Returns the number of torrents paused.
    pub async fn stop_seeding(&self) -> Result<usize> {
        let Some(session) = &self.session else {
            return Ok(0);
        };
        let ids: Vec<usize> = session.with_torrents(|it| {
            it.filter(|(_, h)| h.stats().finished && !h.is_paused())
                .map(|(id, _)| id)
                .collect()
        });
        let mut count = 0;
        for id in ids {
            if self.pause(id).await.is_ok() {
                count += 1;
            }
        }
        Ok(count)
    }

    pub async fn stop(&self) {
        if let Some(session) = &self.session {
            session.stop().await;
        }
    }
}
