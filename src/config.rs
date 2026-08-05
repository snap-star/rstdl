//! Application configuration: loaded from `~/.config/rstdl/config.toml`,
//! created with sensible defaults on first run.

use std::path::PathBuf;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::theme::ThemeConfig;
use crate::util;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Where files are downloaded to by default.
    pub download_dir: String,
    /// Number of parallel connections per HTTP download (IDM-style segmentation).
    pub connections: usize,
    /// Maximum number of HTTP downloads running at the same time.
    pub max_concurrent_http: usize,
    /// Port for the local browser-trigger HTTP API.
    pub browser_port: u16,
    /// Files smaller than this are downloaded with a single connection.
    pub min_segment_size: u64,
    /// Retry attempts per segment on transient network errors.
    pub retries: u32,
    /// Unit system for displayed sizes & speeds: `"binary"` (KiB/MiB) or
    /// `"decimal"` (KB/MB). See [`util::Units`].
    pub units: String,
    /// TUI colors (see [`ThemeConfig`]).
    pub theme: ThemeConfig,
    /// Download-event notifications (see [`NotificationsConfig`]).
    pub notifications: NotificationsConfig,
}

/// Notification options (`[notifications]` in `config.toml`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationsConfig {
    /// Master switch for all notifications.
    pub enabled: bool,
    /// Show a toast banner inside the TUI.
    pub tui_banner: bool,
    /// Send a desktop notification (via `notify-rust`; needs a notification
    /// daemon on Linux, Notification Center on macOS/Windows).
    pub desktop: bool,
    /// Optional shell command run for every event. `%k` = kind (Completed /
    /// Failed / Corrupt), `%t` = title, `%b` = body. Example:
    /// `notify-send -u normal 'rstdl' '%t: %b'`
    pub command: String,
    /// Ring the terminal bell when a notification toast appears in the TUI.
    pub bell: bool,
    /// Notify when a download finishes.
    pub completed: bool,
    /// Notify when a download fails.
    pub failed: bool,
    /// Notify when a download is detected as corrupt (e.g. size mismatch at
    /// merge).
    pub corrupt: bool,
}

impl Default for NotificationsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            tui_banner: true,
            desktop: true,
            command: String::new(),
            bell: false,
            completed: true,
            failed: true,
            corrupt: true,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            download_dir: "~/Downloads".into(),
            connections: 4,
            max_concurrent_http: 3,
            browser_port: 4578,
            min_segment_size: 1024 * 1024, // 1 MiB
            retries: 5,
            units: "binary".into(),
            theme: ThemeConfig::default(),
            notifications: NotificationsConfig::default(),
        }
    }
}

impl Config {
    /// `~/.config/rstdl`
    pub fn config_dir() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("rstdl")
    }

    /// `~/.local/state/rstdl` (or the config dir as a fallback).
    pub fn state_dir() -> PathBuf {
        dirs::state_dir()
            .unwrap_or_else(Self::config_dir)
            .join("rstdl")
    }

    /// `~/.config/rstdl/config.toml`
    pub fn config_path() -> PathBuf {
        Self::config_dir().join("config.toml")
    }

    /// `~/.local/state/rstdl/rstdl.log`
    pub fn log_path() -> PathBuf {
        Self::state_dir().join("rstdl.log")
    }

    /// Where librqbit persists torrent session state (for resume across restarts).
    pub fn torrent_state_dir() -> PathBuf {
        Self::state_dir().join("torrents")
    }

    /// Load the config, creating a default one on first run.
    pub fn load() -> Result<Self> {
        let path = Self::config_path();
        let cfg = if path.exists() {
            let raw = std::fs::read_to_string(&path)?;
            match toml::from_str::<Config>(&raw) {
                Ok(cfg) => {
                    // Configs written before theming existed won't have a
                    // `[theme]` table; append one (just the preset) so the
                    // option is visible and editable. Same for `[notifications]`.
                    let mut updated = raw;
                    let mut changed = false;
                    if !updated.contains("[theme]")
                        && let Ok(theme_toml) = toml::to_string(&ThemeConfig::default())
                    {
                        if !updated.ends_with('\n') {
                            updated.push('\n');
                        }
                        updated.push_str("[theme]\n");
                        updated.push_str(&theme_toml);
                        changed = true;
                    }
                    if !updated.contains("[notifications]")
                        && let Ok(notif_toml) = toml::to_string(&NotificationsConfig::default())
                    {
                        if !updated.ends_with('\n') {
                            updated.push('\n');
                        }
                        updated.push_str("[notifications]\n");
                        updated.push_str(&notif_toml);
                        changed = true;
                    }
                    if changed {
                        let _ = std::fs::write(&path, updated);
                    }
                    cfg
                }
                Err(e) => {
                    tracing::warn!("could not parse {:?}: {e}; using defaults", path);
                    eprintln!(
                        "warning: could not parse {}: {e}; using defaults",
                        path.display()
                    );
                    Config::default()
                }
            }
        } else {
            let cfg = Config::default();
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            if let Ok(rendered) = toml::to_string_pretty(&cfg) {
                let _ = std::fs::write(&path, rendered);
                info!("wrote default config to {:?}", path);
            }
            cfg
        };
        Ok(cfg)
    }

    /// Expand `~` and make the download directory absolute.
    pub fn download_dir(&self) -> PathBuf {
        expand_tilde(&self.download_dir)
    }

    /// Switch the theme preset in `config.toml` (used by the `t` TUI keybind).
    /// Only the `preset = "..."` line inside `[theme]` is touched.
    pub fn set_theme_preset(preset: &str) -> Result<()> {
        if ThemeConfig::preset(preset).is_none() {
            bail!(
                "unknown theme preset {preset:?} (try {})",
                ThemeConfig::PRESET_NAMES.join(", ")
            );
        }
        let preset = preset.to_ascii_lowercase();
        let p = preset.clone();
        Self::edit_key(Some("theme"), "preset", &p, move |cfg| {
            cfg.theme.preset = preset;
        })
    }

    /// Switch the unit system in `config.toml` (used by the `u` TUI keybind).
    pub fn set_units(units: &str) -> Result<()> {
        if util::Units::parse(units).is_none() {
            bail!("unknown units {units:?} (try \"binary\" or \"decimal\")");
        }
        let units = units.to_ascii_lowercase();
        let u = units.clone();
        Self::edit_key(None, "units", &u, move |cfg| {
            cfg.units = units;
        })
    }

    /// Apply a one-key edit to `config.toml` without clobbering comments or
    /// unrelated keys the user edited by hand. If no config file exists yet,
    /// a minimal one (with `apply`'s change) is written.
    fn edit_key(
        section: Option<&str>,
        key: &str,
        value: &str,
        apply: impl FnOnce(&mut Config),
    ) -> Result<()> {
        let path = Self::config_path();
        let raw = match std::fs::read_to_string(&path) {
            Ok(r) => r,
            // No config file yet — write a default one (with `apply`'s change).
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut cfg = Config::default();
                apply(&mut cfg);
                if let Some(dir) = path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                if let Ok(rendered) = toml::to_string_pretty(&cfg) {
                    std::fs::write(&path, rendered)?;
                }
                return Ok(());
            }
            // Anything else (permissions, ...) must not clobber the file.
            Err(e) => return Err(e.into()),
        };
        let rewritten = rewrite_key(&raw, section, key, value);
        // Skip the write when nothing actually changed.
        if rewritten != raw {
            std::fs::write(&path, rewritten)?;
        }
        Ok(())
    }
}

/// True if a line is the `[<section>]` table header (optionally with a trailing
/// comment like `[theme] # palette`). A comment elsewhere in the file that
/// merely *mentions* the header does not count.
fn is_section_header(line: &str, section: &str) -> bool {
    match line.trim().strip_prefix(&format!("[{section}]")) {
        Some(rest) => {
            let rest = rest.trim_start();
            rest.is_empty() || rest.starts_with('#')
        }
        None => false,
    }
}

/// True if a line is a TOML table header such as `[foo]` or `[foo.bar]`,
/// including a trailing comment (`[theme] # palette`).
fn is_table_header(line: &str) -> bool {
    let t = line.trim();
    t.starts_with('[') && t.split('#').next().unwrap_or("").trim_end().ends_with(']')
}

/// True if a line sets the exact key `key` (so `presets_dir` is not mistaken
/// for `preset`, `units_per_sec` for `units`, ...).
fn is_key_line(line: &str, key: &str) -> bool {
    match line.trim_start().strip_prefix(key) {
        Some(rest) => {
            let rest = rest.trim_start();
            rest.is_empty() || rest.starts_with('=') || rest.starts_with('#')
        }
        None => false,
    }
}

/// Rewrite `raw` config text so `key = "<value>"` is set in the given section
/// (or at the top level when `section` is `None`), creating the section or key
/// if needed. Everything else is preserved byte-for-byte.
fn rewrite_key(raw: &str, section: Option<&str>, key: &str, value: &str) -> String {
    let line = format!("{key} = \"{value}\"");
    let mut lines: Vec<String> = raw.lines().map(str::to_string).collect();
    let (start, end) = match section {
        Some(sec) => match lines.iter().position(|l| is_section_header(l, sec)) {
            Some(pos) => {
                let end = lines[pos + 1..]
                    .iter()
                    .position(|l| is_table_header(l))
                    .map(|i| pos + 1 + i)
                    .unwrap_or(lines.len());
                (pos, end)
            }
            None => {
                // Section missing: append it (plus the key) at the end.
                lines.push(format!("[{sec}]"));
                lines.push(line);
                return finish_rewrite(lines, raw);
            }
        },
        // Top-level keys must precede any `[table]` header in TOML.
        None => (
            0,
            lines
                .iter()
                .position(|l| is_table_header(l))
                .unwrap_or(lines.len()),
        ),
    };
    let key_pos = lines[start..end]
        .iter()
        .position(|l| is_key_line(l, key))
        .map(|i| start + i);
    match key_pos {
        Some(pi) => {
            let ws: String = lines[pi]
                .chars()
                .take_while(|c| c.is_whitespace())
                .collect();
            lines[pi] = format!("{ws}{line}");
        }
        None => {
            let insert_at = match section {
                Some(_) => start + 1, // right below the section header
                None => end,          // before the first table header / at EOF
            };
            lines.insert(insert_at, line);
        }
    }
    finish_rewrite(lines, raw)
}

fn finish_rewrite(lines: Vec<String>, raw: &str) -> String {
    let mut out = lines.join("\n");
    if raw.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Expand a leading `~` into the user's home directory.
pub fn expand_tilde(p: &str) -> PathBuf {
    if p == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    }
    if let Some(rest) = p.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrite_key_replaces_existing_section_line() {
        let raw = "[theme]\nevents = \"red\"  # keep me\npreset = \"dark\"\n";
        assert_eq!(
            rewrite_key(raw, Some("theme"), "preset", "solarized"),
            "[theme]\nevents = \"red\"  # keep me\npreset = \"solarized\"\n"
        );
    }

    #[test]
    fn rewrite_key_inserts_when_missing_in_section() {
        let raw = "[theme]\nevents = \"red\"\n";
        assert_eq!(
            rewrite_key(raw, Some("theme"), "preset", "light"),
            "[theme]\npreset = \"light\"\nevents = \"red\"\n"
        );
    }

    #[test]
    fn rewrite_key_ignores_mentions_in_comments() {
        let raw = "# see the [theme] section below\n[theme]\n";
        assert_eq!(
            rewrite_key(raw, Some("theme"), "preset", "dark"),
            "# see the [theme] section below\n[theme]\npreset = \"dark\"\n"
        );
    }

    #[test]
    fn rewrite_key_does_not_touch_similar_keys() {
        // `presets_dir` must not be mistaken for `preset`.
        let raw = "[theme]\npresets_dir = \"x\"\n";
        assert_eq!(
            rewrite_key(raw, Some("theme"), "preset", "dark"),
            "[theme]\npreset = \"dark\"\npresets_dir = \"x\"\n"
        );
    }

    #[test]
    fn rewrite_key_appends_section_when_absent() {
        let raw = "connections = 8\n";
        assert_eq!(
            rewrite_key(raw, Some("theme"), "preset", "light"),
            "connections = 8\n[theme]\npreset = \"light\"\n"
        );
    }

    #[test]
    fn rewrite_key_stops_at_next_section() {
        let raw = "[theme]\nevents = \"red\"\n[other]\nx = 1\n";
        assert_eq!(
            rewrite_key(raw, Some("theme"), "preset", "solarized"),
            "[theme]\npreset = \"solarized\"\nevents = \"red\"\n[other]\nx = 1\n"
        );
    }

    #[test]
    fn rewrite_key_replaces_root_key() {
        let raw = "connections = 8\nunits = \"binary\"\nbrowser_port = 9999\n";
        assert_eq!(
            rewrite_key(raw, None, "units", "decimal"),
            "connections = 8\nunits = \"decimal\"\nbrowser_port = 9999\n"
        );
    }

    #[test]
    fn rewrite_key_inserts_root_key_before_tables() {
        let raw = "connections = 8\n[theme]\nevents = \"red\"\n";
        assert_eq!(
            rewrite_key(raw, None, "units", "decimal"),
            "connections = 8\nunits = \"decimal\"\n[theme]\nevents = \"red\"\n"
        );
    }

    #[test]
    fn rewrite_key_appends_root_key_when_no_tables() {
        let raw = "connections = 8\n";
        assert_eq!(
            rewrite_key(raw, None, "units", "decimal"),
            "connections = 8\nunits = \"decimal\"\n"
        );
    }

    #[test]
    fn rewrite_key_root_respects_comment_headers() {
        // A header with a trailing comment must still bound the root section,
        // otherwise `units` would land inside the `[theme]` table.
        let raw = "connections = 8\n[theme] # palette\nevents = \"red\"\n";
        assert_eq!(
            rewrite_key(raw, None, "units", "decimal"),
            "connections = 8\nunits = \"decimal\"\n[theme] # palette\nevents = \"red\"\n"
        );
    }

    #[test]
    fn rewrite_key_section_boundary_with_comment_header() {
        // `[other] # comment` must bound the `[theme]` section so a later
        // `preset` key in another section is never touched.
        let raw = "[theme]\npreset = \"dark\"\n[other] # comment\npreset = \"nope\"\n";
        assert_eq!(
            rewrite_key(raw, Some("theme"), "preset", "solarized"),
            "[theme]\npreset = \"solarized\"\n[other] # comment\npreset = \"nope\"\n"
        );
    }
}
