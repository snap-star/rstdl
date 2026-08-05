//! Download-event notifications.
//!
//! The [`Manager`](crate::manager::Manager) detects status transitions
//! (completed / failed / corrupt) and routes them through a [`Notifier`],
//! which fans out to the configured channels:
//!
//! - an **in-TUI toast banner** (consumed by the dashboard),
//! - a real **desktop notification** via `notify-rust`,
//! - an optional **command hook** (e.g. `notify-send`, dunst, or a script),
//! - a **sequence-numbered history** served over `GET /events?since=N` so
//!   the browser extension can surface `chrome.notifications`.
//!
//! Every channel and every event type can be toggled in `config.toml` under
//! `[notifications]`. Failures (no notification daemon, bad command) are
//! logged and never affect the download itself.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;

use crate::config::Config;
use crate::httpdl::MERGE_SIZE_MISMATCH;
use crate::manager::{EventLog, ItemKind};

/// The events users care about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum NotifyKind {
    Completed,
    Failed,
    Corrupt,
}

impl NotifyKind {
    pub fn label(self) -> &'static str {
        match self {
            NotifyKind::Completed => "Completed",
            NotifyKind::Failed => "Failed",
            NotifyKind::Corrupt => "Corrupt",
        }
    }
}

/// One ready-to-display notification.
#[derive(Debug, Clone, Serialize)]
pub struct Notification {
    pub kind: NotifyKind,
    pub title: String,
    pub body: String,
}

/// Routes download events to the configured notification channels.
pub struct Notifier {
    enabled: bool,
    tui_banner: bool,
    desktop: bool,
    command: Option<String>,
    completed: bool,
    failed: bool,
    corrupt: bool,
    /// Bounded queue consumed by the TUI banner.
    queue: Mutex<VecDeque<Notification>>,
    /// Sequence-numbered history of everything fired; served over `/events`.
    seq: AtomicU64,
    history: Mutex<VecDeque<(u64, Notification)>>,
    events: Arc<EventLog>,
}

impl Notifier {
    pub fn new(cfg: &Config, events: Arc<EventLog>) -> Self {
        let n = &cfg.notifications;
        Self {
            enabled: n.enabled,
            tui_banner: n.tui_banner,
            desktop: n.desktop,
            command: if n.command.trim().is_empty() {
                None
            } else {
                Some(n.command.clone())
            },
            completed: n.completed,
            failed: n.failed,
            corrupt: n.corrupt,
            queue: Mutex::new(VecDeque::with_capacity(32)),
            seq: AtomicU64::new(0),
            history: Mutex::new(VecDeque::with_capacity(128)),
            events,
        }
    }

    /// Fire a notification through every enabled channel.
    pub fn notify(&self, kind: NotifyKind, title: impl Into<String>, body: impl Into<String>) {
        if !self.enabled {
            return;
        }
        let allowed = match kind {
            NotifyKind::Completed => self.completed,
            NotifyKind::Failed => self.failed,
            NotifyKind::Corrupt => self.corrupt,
        };
        if !allowed {
            return;
        }
        let n = Notification {
            kind,
            title: title.into(),
            body: body.into(),
        };
        // Assign a monotonic sequence number and remember it for `/events`.
        // The increment happens under the history lock so `events_since` never
        // observes a high-water mark whose entry isn't in the history yet
        // (which could make a consumer skip an in-flight event).
        {
            let mut hist = self.history.lock().unwrap();
            let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
            if hist.len() >= 128 {
                hist.pop_front();
            }
            hist.push_back((seq, n.clone()));
        }
        // Always echo into the shared log so headless (`serve`) users see it too.
        self.events
            .push(format!("🔔 {}: {}", n.kind.label(), n.body));

        if self.tui_banner {
            let mut q = self.queue.lock().unwrap();
            if q.len() >= 32 {
                q.pop_front();
            }
            q.push_back(n.clone());
        }

        if self.desktop {
            let (title, body) = (n.title.clone(), n.body.clone());
            tokio::spawn(async move {
                let res = notify_rust::Notification::new()
                    .appname("rstdl")
                    .summary(&title)
                    .body(&body)
                    .show();
                if let Err(e) = res {
                    tracing::debug!("desktop notification unavailable: {e}");
                }
            });
        }

        if let Some(tmpl) = &self.command {
            let cmd = expand_template(tmpl, kind, &n.title, &n.body);
            tokio::spawn(async move {
                if let Err(e) = tokio::process::Command::new("sh")
                    .arg("-c")
                    .arg(cmd)
                    .status()
                    .await
                {
                    tracing::debug!("notification command failed: {e}");
                }
            });
        }
    }

    /// Take all pending banner notifications (used by the TUI).
    pub fn drain(&self) -> Vec<Notification> {
        let mut q = self.queue.lock().unwrap();
        q.drain(..).collect()
    }

    /// All notifications with `seq > since`, oldest first, plus the current
    /// high-water mark. Used by `GET /events?since=N`.
    pub fn events_since(&self, since: u64) -> (u64, Vec<(u64, Notification)>) {
        let hist = self.history.lock().unwrap();
        (
            self.seq.load(Ordering::SeqCst),
            hist.iter().filter(|(s, _)| *s > since).cloned().collect(),
        )
    }
}

/// Classify a status transition into a notification, if the new status is one
/// users should hear about. HTTP "Failed" whose error points at the merge size
/// check is reported as [`NotifyKind::Corrupt`].
pub fn detect(
    kind: ItemKind,
    name: &str,
    status: &str,
    error: Option<&str>,
) -> Option<(NotifyKind, String, String)> {
    let err = error.unwrap_or("").trim();
    match (kind, status) {
        (ItemKind::Http, "Completed") => Some((
            NotifyKind::Completed,
            "Download completed".into(),
            name.into(),
        )),
        (ItemKind::Torrent, "Seeding") => Some((
            NotifyKind::Completed,
            "Torrent downloaded".into(),
            name.into(),
        )),
        (ItemKind::Http, "Failed") => {
            if err.contains(MERGE_SIZE_MISMATCH) {
                Some((
                    NotifyKind::Corrupt,
                    "Corrupt download".into(),
                    format!("{name}: {}", truncate(err, 140)),
                ))
            } else if err.is_empty() {
                Some((NotifyKind::Failed, "Download failed".into(), name.into()))
            } else {
                Some((
                    NotifyKind::Failed,
                    "Download failed".into(),
                    format!("{name}: {}", truncate(err, 140)),
                ))
            }
        }
        (ItemKind::Torrent, "Error") => {
            let e = if err.is_empty() { "unknown error" } else { err };
            Some((
                NotifyKind::Failed,
                "Torrent error".into(),
                format!("{name}: {}", truncate(e, 140)),
            ))
        }
        _ => None,
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{cut}…")
    }
}

/// Expand `%k` (kind), `%t` (title) and `%b` (body) in a command template.
/// Values are single-quote shell-escaped so user-controlled text cannot break
/// out of the `sh -c` invocation.
fn expand_template(tmpl: &str, kind: NotifyKind, title: &str, body: &str) -> String {
    tmpl.replace("%k", &shell_quote(kind.label()))
        .replace("%t", &shell_quote(title))
        .replace("%b", &shell_quote(body))
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http(status: &str) -> (ItemKind, &str, &str, Option<&str>) {
        (ItemKind::Http, "file.zip", status, None)
    }

    #[test]
    fn detects_completed_events() {
        let (k, t, b) = detect(http("Completed").0, "file.zip", "Completed", None).unwrap();
        assert_eq!(k, NotifyKind::Completed);
        assert_eq!(t, "Download completed");
        assert_eq!(b, "file.zip");
        let (k, t, _) = detect(ItemKind::Torrent, "ubuntu.iso", "Seeding", None).unwrap();
        assert_eq!(k, NotifyKind::Completed);
        assert_eq!(t, "Torrent downloaded");
    }

    #[test]
    fn detects_failed_events() {
        let (k, t, b) = detect(http("Failed").0, "file.zip", "Failed", Some("HTTP 404")).unwrap();
        assert_eq!(k, NotifyKind::Failed);
        assert_eq!(t, "Download failed");
        assert!(b.contains("HTTP 404"));
        let (k, _, _) = detect(ItemKind::Torrent, "t", "Error", Some("no peers")).unwrap();
        assert_eq!(k, NotifyKind::Failed);
    }

    #[test]
    fn detects_corrupt_merge() {
        let (k, t, b) = detect(
            http("Failed").0,
            "file.zip",
            "Failed",
            Some("part files sum to 42 bytes but the server reported 100 bytes"),
        )
        .unwrap();
        assert_eq!(k, NotifyKind::Corrupt);
        assert_eq!(t, "Corrupt download");
        assert!(b.contains("part files sum to"));
    }

    #[test]
    fn ignores_non_terminal_statuses() {
        assert!(detect(http("Downloading").0, "f", "Downloading", None).is_none());
        assert!(detect(http("Paused").0, "f", "Paused", None).is_none());
        assert!(detect(http("Queued").0, "f", "Queued", None).is_none());
        assert!(detect(http("Connecting").0, "f", "Connecting", None).is_none());
    }

    #[test]
    fn truncates_long_errors() {
        let long = "e".repeat(300);
        let (_, _, b) = detect(http("Failed").0, "f", "Failed", Some(&long)).unwrap();
        assert!(b.chars().count() < 160);
    }

    #[test]
    fn template_expansion_escapes_values() {
        let out = expand_template("echo %t %b %k", NotifyKind::Completed, "it's done", "a'b");
        assert_eq!(out, "echo 'it'\\''s done' 'a'\\''b' 'Completed'");
    }

    #[test]
    fn history_tracks_seq_numbers() {
        let events = EventLog::test_log();
        // Desktop/command channels spawn tokio tasks; disable them for the test.
        let mut cfg = Config::default();
        cfg.notifications.desktop = false;
        cfg.notifications.command = String::new();
        let n = Notifier::new(&cfg, events);
        n.notify(NotifyKind::Completed, "t1", "b1");
        n.notify(NotifyKind::Failed, "t2", "b2");
        let (seq, evs) = n.events_since(0);
        assert_eq!(seq, 2);
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].0, 1);
        assert_eq!(evs[0].1.title, "t1");
        assert_eq!(evs[1].0, 2);
        let (_, after) = n.events_since(1);
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].1.title, "t2");
        let (_, none) = n.events_since(2);
        assert!(none.is_empty());
    }

    #[test]
    fn history_respects_disabled_kinds() {
        let events = EventLog::test_log();
        let mut cfg = Config::default();
        cfg.notifications.desktop = false;
        cfg.notifications.command = String::new();
        cfg.notifications.completed = false;
        let n = Notifier::new(&cfg, events);
        n.notify(NotifyKind::Completed, "t1", "b1");
        n.notify(NotifyKind::Failed, "t2", "b2");
        // Completed is disabled: only Failed lands in the history, with seq 1.
        let (_, evs) = n.events_since(0);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].1.kind, NotifyKind::Failed);
    }

    #[test]
    fn notification_serializes_for_events_api() {
        let n = Notification {
            kind: NotifyKind::Corrupt,
            title: "Corrupt download".into(),
            body: "file.zip: part files sum to 42".into(),
        };
        let json = serde_json::to_value(&n).unwrap();
        assert_eq!(json["kind"], "Corrupt");
        assert_eq!(json["title"], "Corrupt download");
        assert!(json["body"].as_str().unwrap().contains("part files sum to"));
    }
}
