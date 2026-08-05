//! TUI color theming.
//!
//! Colors live in `config.toml` under `[theme]` as strings — either named
//! colors (`"cyan"`, `"dark_gray"`, ...) or hex RGB (`"#5fd7ff"`). They are
//! resolved to [`ratatui`](ratatui::style::Color) values at startup.
//!
//! A theme is built from a **preset** ([`ThemeConfig::PRESET_NAMES`]) with any
//! explicitly-listed keys layered on top. Every key has a fallback default, so
//! a config only needs the entries you want to override. The `t` TUI key cycles
//! presets live and `r` re-reads the config file — both without a restart.

use ratatui::style::Color;
use serde::{Deserialize, Serialize};
/// Raw theme as stored in the config file. Every color is `None` unless the
/// user wrote it; the active value comes from (in order) the explicit key, the
/// selected [`ThemeConfig::preset`] palette, or the built-in fallback.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ThemeConfig {
    /// Base palette: one of [`PRESET_NAMES`] (e.g. `"solarized"`).
    pub preset: String,
    /// Header title text.
    pub title: Option<String>,
    /// Dim / de-emphasized text (sizes, ETA, version, counts).
    pub dim: Option<String>,
    /// Browser-trigger URL in the header.
    pub server: Option<String>,
    /// Download / upload speed values.
    pub speed: Option<String>,
    /// HTTP download icon.
    pub kind_http: Option<String>,
    /// Torrent icon.
    pub kind_torrent: Option<String>,
    /// Item names.
    pub name: Option<String>,
    /// Progress bar while downloading.
    pub progress: Option<String>,
    /// Progress bar when complete.
    pub progress_done: Option<String>,
    /// Percentage numbers.
    pub percent: Option<String>,
    /// Status label: completed / seeding.
    pub status_done: Option<String>,
    /// Status label: paused.
    pub status_paused: Option<String>,
    /// Status label: failed / error.
    pub status_error: Option<String>,
    /// Status label: actively downloading.
    pub status_active: Option<String>,
    /// Status label: everything else.
    pub status_idle: Option<String>,
    /// Inline error messages on a row.
    pub error: Option<String>,
    /// Event-log lines (the "events" panel).
    pub events: Option<String>,
    /// Footer bar text (normal mode).
    pub footer_fg: Option<String>,
    /// Footer bar background (normal mode).
    pub footer_bg: Option<String>,
    /// URL input bar text.
    pub input_fg: Option<String>,
    /// URL input bar background.
    pub input_bg: Option<String>,
    /// Panel borders.
    pub border: Option<String>,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            preset: "dark".into(),
            title: None,
            dim: None,
            server: None,
            speed: None,
            kind_http: None,
            kind_torrent: None,
            name: None,
            progress: None,
            progress_done: None,
            percent: None,
            status_done: None,
            status_paused: None,
            status_error: None,
            status_active: None,
            status_idle: None,
            error: None,
            events: None,
            footer_fg: None,
            footer_bg: None,
            input_fg: None,
            input_bg: None,
            border: None,
        }
    }
}

macro_rules! palette {
    ($($field:ident = $val:expr),* $(,)?) => {
        ThemeConfig {
            $($field: Some($val.into())),*,
            ..ThemeConfig::default()
        }
    };
}

impl ThemeConfig {
    /// Built-in theme palettes. `dark` is the default (matches the fallback
    /// palette); the others are full palettes that per-key overrides build on
    /// top of.
    pub const PRESET_NAMES: &[&str] = &["dark", "solarized", "light"];

    /// Base palette for a preset name, or `None` for unknown names.
    ///
    /// `"dark"` resolves to [`ThemeConfig::default`] — every key falls through
    /// to the built-in fallback palette.
    pub fn preset(name: &str) -> Option<Self> {
        let mut p = match name.to_ascii_lowercase().as_str() {
            "dark" => Self::default(),
            // Solarized dark on base03 (#002b36).
            "solarized" => palette! {
                title = "#268bd2", dim = "#586e75", server = "#2aa198",
                speed = "#2aa198", kind_http = "#859900", kind_torrent = "#d33682",
                name = "#839496", progress = "#b58900", progress_done = "#859900",
                percent = "#268bd2", status_done = "#859900", status_paused = "#b58900",
                status_error = "#dc322f", status_active = "#268bd2", status_idle = "#586e75",
                error = "#dc322f", events = "#93a1a1", footer_fg = "#002b36",
                footer_bg = "#586e75", input_fg = "#002b36", input_bg = "#b58900",
                border = "#586e75",
            },
            // Light theme (on base3, #fdf6e3): dark text, dark footer/input bars.
            "light" => palette! {
                title = "#268bd2", dim = "#657b83", server = "#859900",
                speed = "#2aa198", kind_http = "#859900", kind_torrent = "#d33682",
                name = "#586e75", progress = "#b58900", progress_done = "#859900",
                percent = "#268bd2", status_done = "#859900", status_paused = "#b58900",
                status_error = "#dc322f", status_active = "#268bd2", status_idle = "#93a1a1",
                error = "#dc322f", events = "#657b83", footer_fg = "#fdf6e3",
                footer_bg = "#073642", input_fg = "#fdf6e3", input_bg = "#268bd2",
                border = "#93a1a1",
            },
            _ => return None,
        };
        p.preset = name.to_ascii_lowercase();
        Some(p)
    }
}

/// Resolved theme: every field is a parsed [`Color`]. Invalid entries fall back
/// through preset → default, so a typo never breaks the TUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Theme {
    pub title: Color,
    pub dim: Color,
    pub server: Color,
    pub speed: Color,
    pub kind_http: Color,
    pub kind_torrent: Color,
    pub name: Color,
    pub progress: Color,
    pub progress_done: Color,
    pub percent: Color,
    pub status_done: Color,
    pub status_paused: Color,
    pub status_error: Color,
    pub status_active: Color,
    pub status_idle: Color,
    pub error: Color,
    pub events: Color,
    pub footer_fg: Color,
    pub footer_bg: Color,
    pub input_fg: Color,
    pub input_bg: Color,
    pub border: Color,
}

/// Pick the first parseable color in the chain: explicit → preset → built-in
/// fallback → `Reset`.
fn resolve(explicit: &Option<String>, preset: &Option<String>, default: &str) -> Color {
    explicit
        .as_deref()
        .and_then(parse_color)
        .or_else(|| preset.as_deref().and_then(parse_color))
        .or_else(|| parse_color(default))
        .unwrap_or(Color::Reset)
}

impl From<&ThemeConfig> for Theme {
    fn from(cfg: &ThemeConfig) -> Self {
        let base = ThemeConfig::preset(&cfg.preset).unwrap_or_default();
        let c = |explicit: &Option<String>, preset: &Option<String>, default: &str| {
            resolve(explicit, preset, default)
        };
        Self {
            title: c(&cfg.title, &base.title, "light_cyan"),
            dim: c(&cfg.dim, &base.dim, "dark_gray"),
            server: c(&cfg.server, &base.server, "green"),
            speed: c(&cfg.speed, &base.speed, "cyan"),
            kind_http: c(&cfg.kind_http, &base.kind_http, "cyan"),
            kind_torrent: c(&cfg.kind_torrent, &base.kind_torrent, "magenta"),
            name: c(&cfg.name, &base.name, "white"),
            progress: c(&cfg.progress, &base.progress, "yellow"),
            progress_done: c(&cfg.progress_done, &base.progress_done, "green"),
            percent: c(&cfg.percent, &base.percent, "light_blue"),
            status_done: c(&cfg.status_done, &base.status_done, "green"),
            status_paused: c(&cfg.status_paused, &base.status_paused, "yellow"),
            status_error: c(&cfg.status_error, &base.status_error, "red"),
            status_active: c(&cfg.status_active, &base.status_active, "light_blue"),
            status_idle: c(&cfg.status_idle, &base.status_idle, "dark_gray"),
            error: c(&cfg.error, &base.error, "red"),
            events: c(&cfg.events, &base.events, "dark_gray"),
            footer_fg: c(&cfg.footer_fg, &base.footer_fg, "black"),
            footer_bg: c(&cfg.footer_bg, &base.footer_bg, "dark_gray"),
            input_fg: c(&cfg.input_fg, &base.input_fg, "black"),
            input_bg: c(&cfg.input_bg, &base.input_bg, "yellow"),
            border: c(&cfg.border, &base.border, "gray"),
        }
    }
}

/// Parse a color name or `#RRGGBB` / `#RGB` hex string.
pub fn parse_color(s: &str) -> Option<Color> {
    let t = s.trim();
    match t.to_ascii_lowercase().as_str() {
        "reset" => Some(Color::Reset),
        "black" => Some(Color::Black),
        "red" => Some(Color::Red),
        "green" => Some(Color::Green),
        "yellow" => Some(Color::Yellow),
        "blue" => Some(Color::Blue),
        "magenta" => Some(Color::Magenta),
        "cyan" => Some(Color::Cyan),
        "gray" | "grey" => Some(Color::Gray),
        "dark_gray" | "darkgray" | "dark_grey" | "darkgrey" => Some(Color::DarkGray),
        "light_red" => Some(Color::LightRed),
        "light_green" => Some(Color::LightGreen),
        "light_yellow" => Some(Color::LightYellow),
        "light_blue" => Some(Color::LightBlue),
        "light_magenta" => Some(Color::LightMagenta),
        "light_cyan" => Some(Color::LightCyan),
        "white" => Some(Color::White),
        _ => parse_hex(t),
    }
}

fn parse_hex(s: &str) -> Option<Color> {
    let h = s.strip_prefix('#')?;
    let (r, g, b) = match h.len() {
        6 => (
            u8::from_str_radix(&h[0..2], 16).ok()?,
            u8::from_str_radix(&h[2..4], 16).ok()?,
            u8::from_str_radix(&h[4..6], 16).ok()?,
        ),
        3 => {
            let expand = |c: &str| u8::from_str_radix(&c.repeat(2), 16).ok();
            (expand(&h[0..1])?, expand(&h[1..2])?, expand(&h[2..3])?)
        }
        _ => return None,
    };
    Some(Color::Rgb(r, g, b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_named_colors() {
        assert_eq!(parse_color("cyan"), Some(Color::Cyan));
        assert_eq!(parse_color("DarkGray"), Some(Color::DarkGray));
        assert_eq!(parse_color("light_blue"), Some(Color::LightBlue));
        assert_eq!(parse_color("  GREEN  "), Some(Color::Green));
    }

    #[test]
    fn parses_hex_colors() {
        assert_eq!(parse_color("#5fd7ff"), Some(Color::Rgb(0x5f, 0xd7, 0xff)));
        assert_eq!(parse_color("#f00"), Some(Color::Rgb(255, 0, 0)));
    }

    #[test]
    fn rejects_invalid_colors() {
        assert_eq!(parse_color("not-a-color"), None);
        assert_eq!(parse_color("#zzz"), None);
        assert_eq!(parse_color(""), None);
    }

    #[test]
    fn all_presets_are_known() {
        for name in ThemeConfig::PRESET_NAMES {
            assert!(ThemeConfig::preset(name).is_some(), "{name} unknown");
        }
        assert_eq!(
            ThemeConfig::preset("SOLARIZED").unwrap().preset,
            "solarized"
        );
        assert_eq!(ThemeConfig::preset("bogus"), None);
    }

    #[test]
    fn dark_preset_matches_default_palette() {
        let default_theme = Theme::from(&ThemeConfig::default());
        let dark_theme = Theme::from(&ThemeConfig::preset("dark").unwrap());
        assert_eq!(default_theme, dark_theme);
    }

    #[test]
    fn presets_change_the_resolved_theme() {
        let solarized = Theme::from(&ThemeConfig::preset("solarized").unwrap());
        assert_eq!(solarized.events, Color::Rgb(0x93, 0xa1, 0xa1));
        assert_eq!(solarized.title, Color::Rgb(0x26, 0x8b, 0xd2));
        let light = Theme::from(&ThemeConfig::preset("light").unwrap());
        assert_eq!(light.name, Color::Rgb(0x58, 0x6e, 0x75));
        assert_ne!(solarized.events, light.events);
    }

    #[test]
    fn explicit_keys_override_the_preset() {
        let mut cfg = ThemeConfig::preset("solarized").unwrap();
        cfg.events = Some("red".into());
        let theme = Theme::from(&cfg);
        assert_eq!(theme.events, Color::Red);
        // Other keys still come from the preset.
        assert_eq!(theme.title, Color::Rgb(0x26, 0x8b, 0xd2));
    }

    #[test]
    fn theme_falls_back_on_bad_entries() {
        let cfg = ThemeConfig {
            events: Some("not-a-color".into()),
            ..ThemeConfig::default()
        };
        let theme = Theme::from(&cfg);
        assert_eq!(theme.events, Color::DarkGray); // default fallback
        assert_eq!(theme.title, Color::LightCyan);
    }

    #[test]
    fn theme_resolves_custom_values() {
        let cfg = ThemeConfig {
            events: Some("#ff00ff".into()),
            ..ThemeConfig::default()
        };
        let theme = Theme::from(&cfg);
        assert_eq!(theme.events, Color::Rgb(255, 0, 255));
    }
}
