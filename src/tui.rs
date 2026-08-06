//! The interactive TUI dashboard built with ratatui.

use std::cmp::Ordering;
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
use ratatui::widgets::{Block, Cell, Paragraph, Row, Table, TableState, Wrap};
use time::{OffsetDateTime, UtcOffset};

use crate::config::Config;
use crate::manager::{ItemKind, Manager, UiItem};
use crate::notify::{Notification, NotifyKind};
use crate::theme::{Theme, ThemeConfig};
use crate::util::{self, Units};

const PROGRESS_WIDTH: usize = 16;

/// Which group of items the table currently shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    All,
    Downloads,
    Torrents,
}

impl Tab {
    fn label(self) -> &'static str {
        match self {
            Self::All => "ALL",
            Self::Downloads => "DOWNLOADS",
            Self::Torrents => "TORRENTS",
        }
    }
}

/// The column the table is sorted by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortField {
    Name,
    Category,
    Date,
    Status,
    Progress,
    Size,
    Speed,
}

impl SortField {
    const ALL: [SortField; 7] = [
        SortField::Name,
        SortField::Category,
        SortField::Date,
        SortField::Status,
        SortField::Progress,
        SortField::Size,
        SortField::Speed,
    ];

    fn next(self) -> SortField {
        let i = Self::ALL.iter().position(|s| *s == self).unwrap_or(0);
        Self::ALL[(i + 1) % Self::ALL.len()]
    }

    fn label(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Category => "category",
            Self::Date => "date",
            Self::Status => "status",
            Self::Progress => "progress",
            Self::Size => "size",
            Self::Speed => "speed",
        }
    }
}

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
    /// Indices into `items` that pass the current tab filter, in sort order.
    visible: Vec<usize>,
    /// Which tab is active (see [`Tab`]).
    tab: Tab,
    /// Column the table is sorted by (see [`SortField`]).
    sort_field: SortField,
    /// Whether the sort is ascending (`true`) or descending (`false`).
    sort_asc: bool,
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
        visible: Vec::new(),
        tab: Tab::All,
        sort_field: SortField::Name,
        sort_asc: true,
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
        self.recompute_visible();
        // Resolve the tracked selection key to a current index. If the item
        // disappeared entirely (e.g. removed), stay on the same row by
        // selecting whatever now sits at the old position, so the cursor
        // doesn't jump back to the top.
        if let Some((kind, id)) = self.selected_key
            && !self.items.iter().any(|i| i.kind == kind && i.id == id)
        {
            let old_idx = old_items.iter().position(|i| i.kind == kind && i.id == id);
            let pos = old_idx.unwrap_or(0).min(self.items.len().saturating_sub(1));
            if let Some(item) = self.items.get(pos) {
                self.selected_key = Some((item.kind, item.id));
            } else {
                self.selected_key = None;
            }
        }
        // If the selection no longer matches the current tab (or sort), fall
        // back to the first visible item.
        if let Some((kind, id)) = self.selected_key
            && !self
                .visible
                .iter()
                .any(|&i| self.items[i].kind == kind && self.items[i].id == id)
        {
            self.selected_key = self.visible.first().map(|&i| {
                let item = &self.items[i];
                (item.kind, item.id)
            });
        }
        // If nothing selected but items are visible, select the first one.
        if self.selected_key.is_none()
            && let Some(&i) = self.visible.first()
        {
            let item = &self.items[i];
            self.selected_key = Some((item.kind, item.id));
        }
    }

    /// Rebuild `visible` from the current tab filter + sort order.
    fn recompute_visible(&mut self) {
        let mut indices: Vec<usize> = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, i)| matches_tab(i, self.tab))
            .map(|(idx, _)| idx)
            .collect();
        sort_indices(&mut indices, &self.items, self.sort_field, self.sort_asc);
        self.visible = indices;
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
            KeyCode::Char('s') => self.stop_seeding_all(),
            KeyCode::Char('d') => self.remove_selected(),
            KeyCode::Char('u') => self.toggle_units(),
            KeyCode::Char('t') => self.cycle_theme(),
            KeyCode::Char('r') => self.reload_theme(),
            KeyCode::Char('j') | KeyCode::Down => self.move_sel(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_sel(-1),
            KeyCode::Char('1') => self.set_tab(Tab::All),
            KeyCode::Char('2') => self.set_tab(Tab::Downloads),
            KeyCode::Char('3') => self.set_tab(Tab::Torrents),
            KeyCode::Char('o') => {
                self.sort_field = self.sort_field.next();
                self.recompute_visible();
            }
            KeyCode::Char('O') => {
                self.sort_asc = !self.sort_asc;
                self.recompute_visible();
            }
            KeyCode::Char('g') => {
                if let Some(&i) = self.visible.first() {
                    let item = &self.items[i];
                    self.selected_key = Some((item.kind, item.id));
                }
            }
            KeyCode::Char('G') => {
                if let Some(&i) = self.visible.last() {
                    let item = &self.items[i];
                    self.selected_key = Some((item.kind, item.id));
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

    fn set_tab(&mut self, tab: Tab) {
        if self.tab == tab {
            return;
        }
        self.tab = tab;
        self.recompute_visible();
        // Move the selection into the newly shown tab if it doesn't belong.
        let ok = self.selected_key.is_some_and(|(kind, id)| {
            self.visible
                .iter()
                .any(|&i| self.items[i].kind == kind && self.items[i].id == id)
        });
        if !ok {
            self.selected_key = self.visible.first().map(|&i| {
                let item = &self.items[i];
                (item.kind, item.id)
            });
        }
    }

    fn move_sel(&mut self, delta: isize) {
        if self.visible.is_empty() {
            return;
        }
        let cur = self.selected_index().unwrap_or(0);
        let len = self.visible.len() as isize;
        let next = ((cur as isize + delta).max(0).min(len - 1)) as usize;
        let item = &self.items[self.visible[next]];
        self.selected_key = Some((item.kind, item.id));
    }

    fn selected_index(&self) -> Option<usize> {
        let (kind, id) = self.selected_key?;
        self.visible
            .iter()
            .position(|&i| self.items[i].kind == kind && self.items[i].id == id)
    }

    fn selected(&self) -> Option<&UiItem> {
        let idx = self.selected_index()?;
        self.items.get(self.visible[idx])
    }

    fn toggle_selected(&self) {
        if let Some(item) = self.selected().cloned() {
            let mgr = self.mgr.clone();
            tokio::spawn(async move {
                mgr.toggle_pause(&item).await;
            });
        }
    }

    fn stop_seeding_all(&self) {
        let mgr = self.mgr.clone();
        tokio::spawn(async move {
            match mgr.stop_seeding().await {
                Ok(count) => mgr.events.push(if count > 0 {
                    format!("Stopped seeding {count} torrent(s)")
                } else {
                    "No torrents are seeding".to_string()
                }),
                Err(e) => mgr.events.push(format!("Failed to stop seeding: {e}")),
            }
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
        self.draw_table(frame, chunks[1]);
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

    fn draw_table(&self, frame: &mut Frame, area: Rect) {
        let show_type = self.tab == Tab::All;
        let title = format!(
            " {}  ·  sort: {}{}  ",
            self.tab.label(),
            self.sort_field.label(),
            if self.sort_asc { " ↑" } else { " ↓" }
        );
        let block = Block::bordered()
            .border_style(Style::default().fg(self.theme.border))
            .title(title);
        let widths = self.table_widths(show_type);

        if self.visible.is_empty() {
            let inner = block.inner(area);
            frame.render_widget(&block, area);
            let msg = match self.tab {
                Tab::Torrents => "No torrents — press `a` to add a magnet link or a .torrent file.",
                _ => "No downloads yet — press `a` to add a URL or magnet link.",
            };
            frame.render_widget(Paragraph::new(msg).wrap(Wrap { trim: true }), inner);
            return;
        }

        let header = Row::new(self.table_header(show_type)).style(Style::default());
        let rows: Vec<Row> = self
            .visible
            .iter()
            .map(|&i| self.row_for(&self.items[i]))
            .collect();
        let table = Table::new(rows, widths)
            .header(header)
            .block(block)
            .column_spacing(1)
            .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED));
        let mut state = TableState::default();
        state.select(self.selected_index());
        frame.render_stateful_widget(table, area, &mut state);
    }

    fn table_widths(&self, show_type: bool) -> Vec<Constraint> {
        let mut widths: Vec<Constraint> = Vec::new();
        if show_type {
            widths.push(Constraint::Length(3));
        }
        widths.push(Constraint::Min(8));
        widths.push(Constraint::Length(9));
        widths.push(Constraint::Length(17));
        widths.push(Constraint::Length(11));
        widths.push(Constraint::Length((PROGRESS_WIDTH + 6) as u16));
        widths.push(Constraint::Length(14));
        widths.push(Constraint::Length(18));
        widths.push(Constraint::Length(7));
        widths
    }

    fn table_header(&self, show_type: bool) -> Vec<Cell<'static>> {
        let header_style = Style::default()
            .fg(self.theme.dim)
            .add_modifier(Modifier::BOLD);
        let mut cells: Vec<Cell<'static>> = Vec::new();
        if show_type {
            cells.push(cell("#".into(), header_style));
        }
        for h in [
            "NAME", "CATEGORY", "ADDED", "STATUS", "PROGRESS", "SIZE", "SPEED", "PEERS",
        ] {
            cells.push(cell(h.into(), header_style));
        }
        cells
    }

    fn row_for(&self, item: &UiItem) -> Row<'static> {
        let show_type = self.tab == Tab::All;
        let mut cells: Vec<Cell<'static>> = Vec::new();
        if show_type {
            let (kind_icon, kind_color) = match item.kind {
                ItemKind::Http => ("↓", self.theme.kind_http),
                ItemKind::Torrent => ("◎", self.theme.kind_torrent),
            };
            cells.push(cell(
                kind_icon.to_string(),
                Style::default().fg(kind_color).add_modifier(Modifier::BOLD),
            ));
        }
        cells.push(cell(
            truncate_mid(&item.name, 48),
            Style::default().fg(self.theme.name),
        ));
        cells.push(cell(
            item.category.label().into(),
            Style::default().fg(self.theme.dim),
        ));
        cells.push(cell(
            item.created.map(fmt_created).unwrap_or_else(|| "—".into()),
            Style::default().fg(self.theme.dim),
        ));
        cells.push(cell(item.status.clone(), status_style(item, &self.theme)));

        let (bar, pct) = progress_bar(item.progress, PROGRESS_WIDTH);
        cells.push(cell(
            format!("{bar} {pct:>5.1}%"),
            Style::default().fg(if pct >= 100.0 {
                self.theme.progress_done
            } else {
                self.theme.progress
            }),
        ));

        let size = match (item.downloaded, item.total) {
            (d, Some(t)) => format!(
                "{}/{}",
                util::human_bytes(d, self.units),
                util::human_bytes(t, self.units)
            ),
            (d, None) => util::human_bytes(d, self.units),
        };
        cells.push(cell(size, Style::default().fg(self.theme.dim)));

        let down = if item.speed_bps > 0.0 {
            util::human_speed(item.speed_bps, self.units)
        } else {
            "—".into()
        };
        let up = if item.up_speed_bps > 0.0 {
            format!(" ↑{}", util::human_speed(item.up_speed_bps, self.units))
        } else {
            String::new()
        };
        let eta = eta_secs(item).map(|e| format!("  eta {}", util::human_duration(e)));
        let has_speed = item.speed_bps > 0.0;
        cells.push(cell(
            format!("{down}{up}{}", eta.unwrap_or_default()),
            Style::default().fg(if has_speed {
                self.theme.speed
            } else {
                self.theme.dim
            }),
        ));

        cells.push(cell(
            item.peers
                .map(|p| p.to_string())
                .unwrap_or_else(|| "—".into()),
            Style::default().fg(self.theme.dim),
        ));

        Row::new(cells)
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
        // Line 2: current mode / view indicators.
        let status = Line::from(Span::styled(
            format!(
                " tab:{}    sort: {}{}    theme:{}    units:{} ({})",
                self.tab.label(),
                self.sort_field.label(),
                if self.sort_asc { " ↑" } else { " ↓" },
                self.preset,
                self.units,
                if self.units == Units::Binary {
                    "KiB/s"
                } else {
                    "KB/s"
                },
            ),
            Style::default().fg(self.theme.dim),
        ));
        let keys = Line::from(
            " 1/2/3:tabs   o:sort-field   O:dir   a:add   p:pause   s:stop-seed   d:delete   u:units   t:theme   r:reload   ↑/↓:select   g/G:top/bottom   q:quit "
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

/// A one-line, coloured table cell.
fn cell(text: String, style: Style) -> Cell<'static> {
    Cell::from(Line::from(Span::styled(text, style)))
}

/// Whether an item belongs in the given tab.
fn matches_tab(item: &UiItem, tab: Tab) -> bool {
    match tab {
        Tab::All => true,
        Tab::Downloads => item.kind == ItemKind::Http,
        Tab::Torrents => item.kind == ItemKind::Torrent,
    }
}

/// Stable sort of item indices by the given field and direction (ties broken
/// by ascending id so the order never flutters between refreshes).
fn sort_indices(indices: &mut [usize], items: &[UiItem], field: SortField, asc: bool) {
    let dir = |o: Ordering| if asc { o } else { o.reverse() };
    indices.sort_by(|&a, &b| {
        // The Date field is special-cased: items without a recorded date are
        // always pinned to the end, whichever direction is active.
        let ord = if field == SortField::Date {
            match (items[a].created, items[b].created) {
                (Some(x), Some(y)) => dir(x.cmp(&y)),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            }
        } else {
            dir(cmp_field(&items[a], &items[b], field))
        };
        ord.then_with(|| items[a].id.cmp(&items[b].id))
    });
}

/// Total size used for the Size sort column (falls back to downloaded).
fn size_key(item: &UiItem) -> u64 {
    item.total.unwrap_or(item.downloaded)
}

/// Order two items by a table column.
fn cmp_field(a: &UiItem, b: &UiItem, field: SortField) -> Ordering {
    match field {
        SortField::Name => a.name.cmp(&b.name),
        SortField::Category => a.category.cmp(&b.category),
        SortField::Date => a.created.cmp(&b.created),
        SortField::Status => a.status.cmp(&b.status),
        SortField::Progress => a
            .progress
            .partial_cmp(&b.progress)
            .unwrap_or(Ordering::Equal),
        SortField::Size => size_key(a).cmp(&size_key(b)),
        SortField::Speed => a
            .speed_bps
            .partial_cmp(&b.speed_bps)
            .unwrap_or(Ordering::Equal),
    }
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

/// Format a unix timestamp as a compact local date (`YYYY-MM-DD HH:MM`).
/// Renders in the system's local timezone, falling back to UTC when the local
/// offset can't be determined. The pure [`format_created`] is unit-tested; this
/// wrapper only adds the offset resolution.
fn fmt_created(unix: u64) -> String {
    let Ok(utc) = OffsetDateTime::from_unix_timestamp(unix as i64) else {
        return "unknown".to_string();
    };
    let offset = UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC);
    format_created(utc.to_offset(offset))
}

/// Render a timestamp as `YYYY-MM-DD HH:MM` in the offset it already carries.
fn format_created(dt: OffsetDateTime) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        dt.year(),
        dt.month() as u8,
        dt.day(),
        dt.hour(),
        dt.minute(),
    )
}

/// Pad a string to a target display width using spaces.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_created_renders_local_offset() {
        // 2024-03-05 12:34:56 UTC, shifted to a +02:00 offset.
        let utc = OffsetDateTime::from_unix_timestamp(1709642096).unwrap();
        let local = utc.to_offset(UtcOffset::from_hms(2, 0, 0).unwrap());
        assert_eq!(format_created(local), "2024-03-05 14:34");
    }

    #[test]
    fn format_created_negative_offset() {
        let utc = OffsetDateTime::from_unix_timestamp(1709642096).unwrap();
        let local = utc.to_offset(UtcOffset::from_hms(-8, 0, 0).unwrap());
        // Previous day, because local < UTC.
        assert_eq!(format_created(local), "2024-03-05 04:34");
    }

    #[test]
    fn format_created_backwards_compatible_plain_utc() {
        // Leap-year Feb 29 across the Feb->Mar boundary at UTC.
        let dt = OffsetDateTime::from_unix_timestamp(1709164800).unwrap();
        assert_eq!(format_created(dt), "2024-02-29 00:00");
    }

    fn item(id: usize, kind: ItemKind, name: &str, status: &str, created: Option<u64>) -> UiItem {
        UiItem {
            id,
            kind,
            name: name.into(),
            category: util::category_from_name(name),
            status: status.into(),
            progress: 0.0,
            downloaded: 0,
            total: None,
            speed_bps: 0.0,
            up_speed_bps: 0.0,
            peers: None,
            error: None,
            is_paused: false,
            created,
        }
    }

    #[test]
    fn matches_tab_filters_by_kind() {
        let http = item(0, ItemKind::Http, "a.mp4", "Completed", None);
        let tor = item(1, ItemKind::Torrent, "b", "Seeding", None);
        assert!(matches_tab(&http, Tab::All));
        assert!(matches_tab(&tor, Tab::All));
        assert!(matches_tab(&http, Tab::Downloads));
        assert!(!matches_tab(&tor, Tab::Downloads));
        assert!(!matches_tab(&http, Tab::Torrents));
        assert!(matches_tab(&tor, Tab::Torrents));
    }

    #[test]
    fn sort_indices_orders_by_name_and_id_tiebreak() {
        let items = vec![
            item(1, ItemKind::Http, "banana", "Completed", None),
            item(2, ItemKind::Torrent, "apple", "Seeding", None),
            item(3, ItemKind::Http, "banana", "Paused", None),
        ];
        let mut idx: Vec<usize> = vec![0, 1, 2];
        sort_indices(&mut idx, &items, SortField::Name, true);
        // apple(1) < banana(0) < cherry(2); tie banana by id asc.
        assert_eq!(idx, vec![1, 0, 2]);
    }

    #[test]
    fn sort_by_date_places_none_last_ascending() {
        let items = vec![
            item(1, ItemKind::Http, "old", "Completed", Some(100)),
            item(2, ItemKind::Http, "none", "Completed", None),
            item(3, ItemKind::Http, "new", "Completed", Some(200)),
        ];
        let mut idx: Vec<usize> = vec![0, 1, 2];
        sort_indices(&mut idx, &items, SortField::Date, true);
        assert_eq!(idx, vec![0, 2, 1]); // 100 then 200 then None
    }

    #[test]
    fn sort_field_cycles_through_all() {
        let mut f = SortField::Name;
        for _ in 0..SortField::ALL.len() {
            f = f.next();
        }
        assert_eq!(f, SortField::Name);
    }
}
