//! The interactive TUI dashboard built with ratatui.

use std::collections::VecDeque;
use std::io::{self, IsTerminal};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Frame;
use ratatui::backend::Backend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, List, ListItem, ListState, Paragraph, Wrap};

use crate::config::Config;
use crate::manager::{ItemKind, Manager, UiItem};
use crate::notify::{Notification, NotifyKind};
use crate::theme::{Theme, ThemeConfig};
use crate::util::{self, Units};

const PROGRESS_WIDTH: usize = 16;

pub struct Tui {
    mgr: Arc<Manager>,
    theme: Theme,
    /// Currently active theme preset (one of [`ThemeConfig::PRESET_NAMES`]).
    preset: String,
    /// Unit system for sizes & speeds (binary KiB/s or decimal KB/s).
    units: Units,
    /// Currently visible notification toast, if any.
    toast: Option<(Notification, Instant)>,
    /// Notifications waiting to be shown.
    toast_queue: VecDeque<Notification>,
    items: Vec<UiItem>,
    /// Track selection by item identity (kind + engine ID) so the highlight
    /// doesn't jump when the list reorders on refresh.
    selected_key: Option<(ItemKind, usize)>,
    input_mode: bool,
    input_buf: String,
    events: Vec<String>,
    quit: bool,
}

/// Run the dashboard until the user quits.
pub async fn run(mgr: Arc<Manager>) -> Result<()> {
    if !io::stdout().is_terminal() {
        anyhow::bail!(
            "the TUI needs a terminal.\n  tip: use `rstdl serve` for a headless daemon, or `rstdl add <url>` to enqueue a download"
        );
    }
    let theme = Theme::from(&mgr.cfg.theme);
    let preset = mgr.cfg.theme.preset.clone();
    let units = Units::parse(&mgr.cfg.units).unwrap_or(Units::Binary);
    let mut tui = Tui {
        mgr,
        theme,
        preset,
        units,
        toast: None,
        toast_queue: VecDeque::new(),
        items: Vec::new(),
        selected_key: None,
        input_mode: false,
        input_buf: String::new(),
        events: Vec::new(),
        quit: false,
    };
    let mut terminal = ratatui::init();
    let result = tui.main_loop(&mut terminal).await;
    ratatui::restore();
    result
}

impl Tui {
    async fn main_loop<B: Backend>(&mut self, terminal: &mut ratatui::Terminal<B>) -> Result<()> {
        loop {
            self.refresh();
            terminal.draw(|frame| self.draw(frame))?;

            if event::poll(Duration::from_millis(200))?
                && let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
            {
                self.on_key(key);
            }
            if self.quit {
                break;
            }
        }
        Ok(())
    }

    fn refresh(&mut self) {
        let old_items = std::mem::take(&mut self.items);
        self.items = self.mgr.snapshot();
        self.events = self.mgr.events.recent(4);
        self.refresh_toast();
        // Resolve the tracked selection key to a current index.
        if let Some((kind, id)) = self.selected_key {
            if let Some(_idx) = self.items.iter().position(|i| i.kind == kind && i.id == id) {
                // Selection still exists — nothing to do.
            } else {
                // Selected item disappeared (e.g. removed); stay on the same
                // row by selecting whatever now sits at the old position, so
                // the cursor doesn't jump back to the top.
                let old_idx = old_items.iter().position(|i| i.kind == kind && i.id == id);
                let pos = old_idx.unwrap_or(0).min(self.items.len().saturating_sub(1));
                if let Some(item) = self.items.get(pos) {
                    self.selected_key = Some((item.kind, item.id));
                } else {
                    self.selected_key = None;
                }
            }
        }
        // If nothing selected but items exist, select the first one.
        if self.selected_key.is_none() && !self.items.is_empty() {
            let first = &self.items[0];
            self.selected_key = Some((first.kind, first.id));
        }
    }

    fn on_key(&mut self, key: KeyEvent) {
        if self.input_mode {
            self.on_input_key(key);
            return;
        }
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => self.quit = true,
            KeyCode::Esc => self.quit = true,
            KeyCode::Char('a') => {
                self.input_mode = true;
                self.input_buf.clear();
            }
            KeyCode::Char('p') | KeyCode::Enter => self.toggle_selected(),
            KeyCode::Char('s') => self.stop_seeding_selected(),
            KeyCode::Char('d') => self.remove_selected(),
            KeyCode::Char('u') => self.toggle_units(),
            KeyCode::Char('t') => self.cycle_theme(),
            KeyCode::Char('r') => self.reload_theme(),
            KeyCode::Char('j') | KeyCode::Down => self.move_sel(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_sel(-1),
            KeyCode::Char('g') => {
                if let Some(first) = self.items.first() {
                    self.selected_key = Some((first.kind, first.id));
                }
            }
            KeyCode::Char('G') => {
                if let Some(last) = self.items.last() {
                    self.selected_key = Some((last.kind, last.id));
                }
            }
            _ => {}
        }
    }

    fn on_input_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Enter => {
                let src = self.input_buf.trim().to_string();
                if !src.is_empty() {
                    self.submit_input(src);
                }
                self.input_mode = false;
            }
            KeyCode::Esc => self.input_mode = false,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.input_mode = false;
            }
            KeyCode::Backspace => {
                self.input_buf.pop();
            }
            KeyCode::Char(c) => self.input_buf.push(c),
            _ => {}
        }
    }

    fn submit_input(&self, src: String) {
        let mgr = self.mgr.clone();
        let events = self.mgr.events.clone();
        tokio::spawn(async move {
            match mgr.add_input(&src).await {
                Ok(id) => events.push(format!("Added #{id}: {src}")),
                Err(e) => events.push(format!("Error: {e}")),
            }
        });
    }

    /// Push a line into the shared event log (shown in the "events" panel).
    fn log_event(&self, msg: String) {
        self.mgr.events.push(msg);
    }

    /// Re-read `config.toml` from disk and apply the theme + units live (`r`).
    fn reload_theme(&mut self) {
        match Config::load() {
            Ok(cfg) => {
                self.preset = cfg.theme.preset.clone();
                self.theme = Theme::from(&cfg.theme);
                self.units = Units::parse(&cfg.units).unwrap_or(Units::Binary);
                self.log_event(format!(
                    "Config reloaded from {}",
                    Config::config_path().display()
                ));
            }
            Err(e) => self.log_event(format!("Config reload failed: {e}")),
        }
    }

    /// Toggle binary ⇄ decimal units and persist it (`u` key).
    fn toggle_units(&mut self) {
        let next = self.units.toggle();
        match Config::set_units(next.as_str()) {
            Ok(()) => {
                self.units = next;
                self.log_event(format!(
                    "Units: {next} ({})",
                    if next == Units::Binary {
                        "KiB/s"
                    } else {
                        "KB/s"
                    }
                ));
            }
            Err(e) => self.log_event(format!("Units switch failed: {e}")),
        }
    }

    /// Cycle to the next built-in preset and persist it (`t` key).
    fn cycle_theme(&mut self) {
        let names = ThemeConfig::PRESET_NAMES;
        let next = match names.iter().position(|n| *n == self.preset) {
            Some(i) => names[(i + 1) % names.len()],
            None => names[0],
        };
        match Config::set_theme_preset(next) {
            Ok(()) => {
                self.preset = next.to_string();
                // Reload from disk so the user's per-key overrides in
                // `[theme]` keep applying on top of the new preset.
                match Config::load() {
                    Ok(cfg) => self.theme = Theme::from(&cfg.theme),
                    Err(e) => {
                        self.log_event(format!("Theme: {next} (reload failed: {e})"));
                        return;
                    }
                }
                self.log_event(format!("Theme: {next}"));
            }
            Err(e) => self.log_event(format!("Theme switch failed: {e}")),
        }
    }

    fn move_sel(&mut self, delta: isize) {
        if self.items.is_empty() {
            return;
        }
        let cur = self.selected_index().unwrap_or(0);
        let len = self.items.len() as isize;
        let next = ((cur as isize + delta).max(0).min(len - 1)) as usize;
        let item = &self.items[next];
        self.selected_key = Some((item.kind, item.id));
    }

    fn selected_index(&self) -> Option<usize> {
        let (kind, id) = self.selected_key?;
        self.items.iter().position(|i| i.kind == kind && i.id == id)
    }

    fn selected(&self) -> Option<&UiItem> {
        self.items.get(self.selected_index()?)
    }

    fn toggle_selected(&self) {
        if let Some(item) = self.selected().cloned() {
            let mgr = self.mgr.clone();
            tokio::spawn(async move {
                mgr.toggle_pause(&item).await;
            });
        }
    }

    fn stop_seeding_selected(&self) {
        let mgr = self.mgr.clone();
        tokio::spawn(async move {
            let _ = mgr.stop_seeding().await;
        });
    }

    fn remove_selected(&mut self) {
        if let Some(item) = self.selected().cloned() {
            let mgr = self.mgr.clone();
            tokio::spawn(async move {
                mgr.remove(&item).await;
            });
            // The selection resolves again on the next refresh; the removed
            // item's old position keeps the cursor on the neighbouring row.
        }
    }

    // ---------------------------------------------------------------- drawing

    fn draw(&self, frame: &mut Frame) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(4),
                Constraint::Min(0),
                Constraint::Length((self.events.len() as u16 + 2).max(2)),
                Constraint::Length(2),
            ])
            .split(frame.area());
        self.draw_header(frame, chunks[0]);
        self.draw_list(frame, chunks[1]);
        self.draw_events(frame, chunks[2]);
        self.draw_footer(frame, chunks[3]);
        self.draw_toast(frame, chunks[1]);
    }

    fn draw_header(&self, frame: &mut Frame, area: Rect) {
        let total_down: f64 = self.items.iter().map(|i| i.speed_bps).sum();
        let active = self
            .items
            .iter()
            .filter(|i| !i.is_paused && i.status != "Completed")
            .count();
        let block = Block::bordered()
            .border_style(Style::default().fg(self.theme.border))
            .title(Span::styled(
                " rstdl ",
                Style::default()
                    .fg(self.theme.title)
                    .add_modifier(Modifier::BOLD),
            ));
        frame.render_widget(&block, area);
        let inner = block.inner(area);
        let title = Line::from(vec![
            Span::styled(
                format!("v{}", env!("CARGO_PKG_VERSION")),
                Style::default().fg(self.theme.dim),
            ),
            Span::raw("   "),
            Span::styled(
                self.mgr.server_url(),
                Style::default().fg(self.theme.server),
            ),
            Span::raw("  browser-trigger API (extension / `rstdl add`)"),
            Span::styled(
                format!(
                    "{:>24}",
                    format!("{} items · {} active", self.items.len(), active)
                ),
                Style::default().fg(self.theme.dim),
            ),
        ]);
        let stats = Line::from(vec![
            Span::styled("↓ ", Style::default().fg(self.theme.speed)),
            Span::styled(
                util::human_speed(total_down, self.units),
                Style::default().fg(self.theme.speed),
            ),
            Span::raw("  total download speed"),
        ]);
        frame.render_widget(Paragraph::new(vec![title, stats]), inner);
    }

    fn draw_list(&self, frame: &mut Frame, area: Rect) {
        if self.items.is_empty() {
            let block = Block::bordered()
                .border_style(Style::default().fg(self.theme.border))
                .title(" downloads ");
            frame.render_widget(&block, area);
            let inner = block.inner(area);
            frame.render_widget(
                Paragraph::new("No downloads yet — press `a` to add a URL or magnet link.")
                    .wrap(Wrap { trim: true }),
                inner,
            );
            return;
        }
        let block = Block::bordered()
            .border_style(Style::default().fg(self.theme.border))
            .title(" downloads ");
        let rows: Vec<ListItem> = self
            .items
            .iter()
            .map(|item| ListItem::new(self.row_for(item)))
            .collect();
        let list = List::new(rows)
            .block(block)
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED))
            .highlight_symbol("▸ ");
        let mut state = ListState::default();
        state.select(self.selected_index());
        frame.render_stateful_widget(list, area, &mut state);
    }

    fn row_for(&self, item: &UiItem) -> Line<'static> {
        let (kind_icon, kind_color) = match item.kind {
            ItemKind::Http => ("↓", self.theme.kind_http),
            ItemKind::Torrent => ("◎", self.theme.kind_torrent),
        };
        let (bar, pct) = progress_bar(item.progress, PROGRESS_WIDTH);
        let name = truncate_mid(&item.name, 36);

        let mut spans: Vec<Span<'static>> = vec![
            Span::styled(
                format!("{kind_icon} "),
                Style::default().fg(kind_color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(pad_display(&name, 36), Style::default().fg(self.theme.name)),
            Span::styled(
                bar,
                Style::default().fg(if pct >= 100.0 {
                    self.theme.progress_done
                } else {
                    self.theme.progress
                }),
            ),
            Span::styled(
                format!(" {pct:>5.1}%"),
                Style::default().fg(self.theme.percent),
            ),
        ];

        let size = match (item.downloaded, item.total) {
            (d, Some(t)) => format!(
                " {}/{}",
                util::human_bytes(d, self.units),
                util::human_bytes(t, self.units)
            ),
            (d, None) => format!(" {}", util::human_bytes(d, self.units)),
        };
        spans.push(Span::styled(size, Style::default().fg(self.theme.dim)));

        if item.speed_bps > 0.0 {
            spans.push(Span::styled(
                format!(" {}", util::human_speed(item.speed_bps, self.units)),
                Style::default().fg(self.theme.speed),
            ));
        }
        if item.up_speed_bps > 0.0 {
            spans.push(Span::styled(
                format!(" ↑{}", util::human_speed(item.up_speed_bps, self.units)),
                Style::default().fg(self.theme.dim),
            ));
        }
        if let Some(eta) = eta_secs(item) {
            spans.push(Span::styled(
                format!(" eta {}", util::human_duration(eta)),
                Style::default().fg(self.theme.dim),
            ));
        }
        if let Some(peers) = item.peers {
            spans.push(Span::styled(
                format!(" peers {peers}"),
                Style::default().fg(self.theme.dim),
            ));
        }
        spans.push(Span::styled(
            format!("  {}", item.status),
            status_style(item, &self.theme),
        ));
        if let Some(err) = &item.error
            && !err.is_empty()
        {
            spans.push(Span::styled(
                format!("  ⚠ {err}"),
                Style::default().fg(self.theme.error),
            ));
        }
        Line::from(spans)
    }

    fn draw_events(&self, frame: &mut Frame, area: Rect) {
        let block = Block::bordered()
            .border_style(Style::default().fg(self.theme.border))
            .title(" events ");
        frame.render_widget(&block, area);
        let inner = block.inner(area);
        let lines: Vec<Line> = self
            .events
            .iter()
            .map(|e| {
                Line::from(Span::styled(
                    format!("· {e}"),
                    Style::default().fg(self.theme.events),
                ))
            })
            .collect();
        frame.render_widget(Paragraph::new(lines), inner);
    }

    /// Pull new notifications from the notifier and advance the toast queue;
    /// each toast stays visible for ~4 seconds.
    fn refresh_toast(&mut self) {
        for n in self.mgr.notifier.drain() {
            if self.mgr.cfg.notifications.bell {
                // Ring the terminal bell for each new notification. `Stdout`
                // is line-buffered, so a bare BEL byte must be flushed
                // explicitly or it may sit buffered and never reach the
                // terminal.
                use std::io::Write;
                let mut out = std::io::stdout();
                let _ = out.write_all(b"\x07").and_then(|_| out.flush());
            }
            self.toast_queue.push_back(n);
        }
        const TOAST_SECS: u64 = 4;
        if let Some((_, shown_at)) = &self.toast
            && shown_at.elapsed().as_secs() >= TOAST_SECS
        {
            self.toast = None;
        }
        if self.toast.is_none()
            && let Some(n) = self.toast_queue.pop_front()
        {
            self.toast = Some((n, Instant::now()));
        }
    }

    /// Draw the current toast as a one-row overlay at the top of the list.
    fn draw_toast(&self, frame: &mut Frame, list_area: Rect) {
        let Some((n, _)) = &self.toast else {
            return;
        };
        let style = match n.kind {
            NotifyKind::Completed => Style::default()
                .fg(self.theme.status_done)
                .bg(self.theme.footer_bg)
                .add_modifier(Modifier::BOLD),
            NotifyKind::Failed => Style::default()
                .fg(self.theme.status_error)
                .bg(self.theme.footer_bg)
                .add_modifier(Modifier::BOLD),
            NotifyKind::Corrupt => Style::default()
                .fg(self.theme.status_paused)
                .bg(self.theme.footer_bg)
                .add_modifier(Modifier::BOLD),
        };
        // Keep the toast inside the list's border: inset by one cell so it no
        // longer overlaps the top border row.
        let rect = Rect {
            x: list_area.x.saturating_add(1),
            y: list_area.y.saturating_add(1),
            width: list_area.width.saturating_sub(2),
            height: 1,
        };
        frame.render_widget(
            Paragraph::new(format!(" {}: {} — {}", n.kind.label(), n.title, n.body)).style(style),
            rect,
        );
    }

    fn draw_footer(&self, frame: &mut Frame, area: Rect) {
        // Line 1: keybindings (or the URL input bar in add mode).
        // Line 2: current mode indicators.
        let created = self
            .selected()
            .and_then(|i| i.created)
            .map(|c| format!("    created: {}", fmt_created(c)))
            .unwrap_or_default();
        let status = Line::from(Span::styled(
            format!(
                " theme:{}    units:{} ({}){}",
                self.preset,
                self.units,
                if self.units == Units::Binary {
                    "KiB/s"
                } else {
                    "KB/s"
                },
                created
            ),
            Style::default().fg(self.theme.dim),
        ));
        let keys = Line::from(
            " a:add   p:play/pause   s:stop-seeding   d:delete   u:units   t:theme   r:reload   ↑/↓:select   g/G:top/bottom   q:quit "
                .to_string(),
        );
        let input = Line::from(Span::styled(
            format!(" URL: {}▏", self.input_buf),
            Style::default()
                .fg(self.theme.input_fg)
                .bg(self.theme.input_bg)
                .add_modifier(Modifier::BOLD),
        ));
        let lines = if self.input_mode {
            vec![input, status]
        } else {
            vec![
                keys.style(
                    Style::default()
                        .fg(self.theme.footer_fg)
                        .bg(self.theme.footer_bg),
                ),
                status,
            ]
        };
        frame.render_widget(Paragraph::new(lines), area);
    }
}

fn progress_bar(progress: f32, width: usize) -> (String, f64) {
    let pct = progress.clamp(0.0, 1.0);
    let filled = (pct * width as f32).round() as usize;
    let bar = format!("{}{}", "█".repeat(filled), "░".repeat(width - filled));
    (bar, pct as f64 * 100.0)
}

fn truncate_mid(s: &str, max: usize) -> String {
    use unicode_width::UnicodeWidthStr;
    if s.width() <= max {
        return s.to_string();
    }
    let half = (max.saturating_sub(1)) / 2;
    // Take chars by display width, not char count.
    let mut taken = 0usize;
    let mut start = String::new();
    for ch in s.chars() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(1);
        if taken + w > half {
            break;
        }
        start.push(ch);
        taken += w;
    }
    let mut end = String::new();
    let mut taken_end = 0usize;
    for ch in s.chars().rev() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(1);
        if taken_end + w > half {
            break;
        }
        end.push(ch);
        taken_end += w;
    }
    let end: String = end.chars().rev().collect();
    format!("{start}…{end}")
}

/// Format a unix timestamp as a compact UTC date (`YYYY-MM-DD HH:MM`),
/// without pulling in a datetime crate.
fn fmt_created(unix: u64) -> String {
    let secs = unix as i64;
    let days = secs.div_euclid(86400);
    let sod = secs.rem_euclid(86400);
    let h = sod / 3600;
    let min = (sod % 3600) / 60;

    // Howard Hinnant's civil_from_days: convert days to (y, m, d).
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02} {h:02}:{min:02}")
}

/// Pad a string to a target display width using spaces.
fn pad_display(s: &str, width: usize) -> String {
    use unicode_width::UnicodeWidthStr;
    let cur = s.width();
    if cur >= width {
        s.to_string()
    } else {
        format!("{s}{}", " ".repeat(width - cur))
    }
}

fn eta_secs(item: &UiItem) -> Option<u64> {
    if item.speed_bps <= 10.0 {
        return None;
    }
    let total = item.total?;
    let remaining = total.saturating_sub(item.downloaded);
    if remaining == 0 {
        return None;
    }
    Some((remaining as f64 / item.speed_bps) as u64)
}

fn status_style(item: &UiItem, theme: &Theme) -> Style {
    match item.status.as_str() {
        "Completed" | "Seeding" => Style::default().fg(theme.status_done),
        "Paused" => Style::default().fg(theme.status_paused),
        "Failed" | "Error" => Style::default().fg(theme.status_error),
        "Downloading" | "Merging" | "Initializing" => Style::default()
            .fg(theme.status_active)
            .add_modifier(Modifier::BOLD),
        _ => Style::default().fg(theme.status_idle),
    }
}
