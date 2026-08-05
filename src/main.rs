//! rstdl — an IDM-style download manager for the terminal.
//!
//! Multi-connection HTTP downloads with resume, torrents & magnet links, an
//! interactive TUI dashboard, and a local API that a browser extension can use
//! to trigger downloads while the app is running.

mod config;
mod httpdl;
mod manager;
mod notify;
mod server;
mod theme;
mod torrents;
mod tui;
mod util;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use crate::config::Config;
use crate::manager::Manager;

#[derive(Parser)]
#[command(
    name = "rstdl",
    version,
    about = "rstdl — an IDM-style download manager: multi-connection HTTP with resume, torrents & magnets, and browser triggering."
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Launch the interactive TUI dashboard (the default)
    Tui {
        /// Browser-trigger API port
        #[arg(long, short = 'p')]
        port: Option<u16>,
        /// Download directory override
        #[arg(long, short = 'o')]
        dir: Option<String>,
    },
    /// Run a headless daemon exposing the browser-trigger API
    Serve {
        #[arg(long, short = 'p')]
        port: Option<u16>,
        #[arg(long, short = 'o')]
        dir: Option<String>,
    },
    /// Add a download to a running rstdl (URL, magnet, or .torrent)
    Add {
        url: String,
        #[arg(long, short = 'f')]
        filename: Option<String>,
        #[arg(long)]
        referer: Option<String>,
        #[arg(long)]
        cookie: Option<String>,
        #[arg(long, short = 'p')]
        port: Option<u16>,
    },
    /// List items from a running rstdl
    List {
        #[arg(long, short = 'p')]
        port: Option<u16>,
    },
    /// Stop seeding all completed torrents on a running rstdl
    StopSeeding {
        #[arg(long, short = 'p')]
        port: Option<u16>,
    },
    /// Show config / state paths
    Config,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    init_logging()?;

    match cli.cmd {
        None => run_tui(None, None).await,
        Some(Cmd::Tui { port, dir }) => run_tui(port, dir).await,
        Some(Cmd::Serve { port, dir }) => run_serve(port, dir).await,
        Some(Cmd::Add {
            url,
            filename,
            referer,
            cookie,
            port,
        }) => cli_add(&url, filename, referer, cookie, port).await,
        Some(Cmd::List { port }) => cli_list(port).await,
        Some(Cmd::StopSeeding { port }) => cli_stop_seeding(port).await,
        Some(Cmd::Config) => {
            println!("config dir : {}", Config::config_dir().display());
            println!("state dir  : {}", Config::state_dir().display());
            println!("config file: {}", Config::config_path().display());
            println!("log file   : {}", Config::log_path().display());
            let cfg = Config::load()?;
            let theme = crate::theme::Theme::from(&cfg.theme);
            println!("units      : {} (binary=KiB/s, decimal=KB/s)", cfg.units);
            println!(
                "notify     : enabled={}, banner={}, desktop={}, bell={}, command={:?}",
                cfg.notifications.enabled,
                cfg.notifications.tui_banner,
                cfg.notifications.desktop,
                cfg.notifications.bell,
                cfg.notifications.command,
            );
            println!("presets    : {}", crate::theme::ThemeConfig::PRESET_NAMES.join(", "));
            println!("theme      : preset={}, events={}, title={}, border={}",
                cfg.theme.preset, theme.events, theme.title, theme.border);
            println!("  (TUI: `u` toggles units, `t` cycles presets, `r` reloads config.toml)");
            Ok(())
        }
    }
}

fn init_logging() -> Result<()> {
    let dir = Config::state_dir();
    std::fs::create_dir_all(&dir)?;
    let file_appender = tracing_appender::rolling::daily(&dir, "rstdl.log");
    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
    // Keep the non-blocking guard alive for the whole process.
    std::mem::forget(guard);
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new("rstdl=info,librqbit=info,hyper=warn,reqwest=warn,tower_http=warn")
    });
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(non_blocking)
        .with_ansi(false)
        .init();
    Ok(())
}

async fn run_tui(port: Option<u16>, dir: Option<String>) -> Result<()> {
    let mgr = build_manager(port, dir).await?;
    spawn_services(mgr.clone());
    tui::run(mgr.clone()).await?;
    mgr.shutdown().await;
    Ok(())
}

async fn run_serve(port: Option<u16>, dir: Option<String>) -> Result<()> {
    let mgr = build_manager(port, dir).await?;
    spawn_services(mgr.clone());
    println!(
        "rstdl daemon running — browser-trigger API at {}",
        mgr.server_url()
    );
    println!("Press Ctrl+C to stop.");
    tokio::signal::ctrl_c().await?;
    mgr.shutdown().await;
    Ok(())
}

async fn build_manager(port: Option<u16>, dir: Option<String>) -> Result<Arc<Manager>> {
    let mut cfg = Config::load()?;
    if let Some(p) = port {
        cfg.browser_port = p;
    }
    if let Some(d) = dir {
        cfg.download_dir = d;
    }
    Manager::new(cfg)
        .await
        .context("starting the download engine failed — is another rstdl instance already running?")
}

fn spawn_services(mgr: Arc<Manager>) {
    // Browser-trigger API server.
    let server_mgr = mgr.clone();
    tokio::spawn(async move {
        if let Err(e) = server::serve(server_mgr).await {
            tracing::error!("browser-trigger server: {e:#}");
            eprintln!("warning: browser-trigger server unavailable: {e:#}");
        }
    });
    // Periodic speed estimation.
    let tick_mgr = mgr.clone();
    tokio::spawn(async move {
        loop {
            tick_mgr.tick();
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    });
}

async fn default_port(port: Option<u16>) -> u16 {
    match port {
        Some(p) => p,
        None => Config::load()
            .map(|c| c.browser_port)
            .unwrap_or(4578),
    }
}

async fn cli_add(
    url: &str,
    filename: Option<String>,
    referer: Option<String>,
    cookie: Option<String>,
    port: Option<u16>,
) -> Result<()> {
    let port = default_port(port).await;
    let client = reqwest::Client::new();
    let endpoint = if url.starts_with("magnet:") || is_torrent_url(url) {
        "/torrent"
    } else {
        "/download"
    };
    let body = serde_json::json!({
        "url": url,
        "filename": filename,
        "referer": referer,
        "cookie": cookie,
    });
    let resp = client
        .post(format!("http://127.0.0.1:{port}{endpoint}"))
        .json(&body)
        .send()
        .await
        .with_context(|| {
            format!(
                "cannot reach rstdl on port {port}. Start it first: `rstdl` (TUI) or `rstdl serve`"
            )
        })?;
    let json: serde_json::Value = resp.json().await?;
    if json["ok"] == true {
        println!("added #{id}", id = json["id"]);
        Ok(())
    } else {
        bail!("server error: {}", json["error"])
    }
}

async fn cli_list(port: Option<u16>) -> Result<()> {
    let port = default_port(port).await;
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("http://127.0.0.1:{port}/items"))
        .send()
        .await
        .with_context(|| {
            format!(
                "cannot reach rstdl on port {port}. Start it first: `rstdl` (TUI) or `rstdl serve`"
            )
        })?;
    let items: serde_json::Value = resp.json().await?;
    if let Some(arr) = items.as_array() {
        if arr.is_empty() {
            println!("no active downloads");
            return Ok(());
        }
        for item in arr {
            println!(
                "[{kind:>3}] #{id:<4} {name:<40} {pct:>5.1}%  {status}",
                kind = item["kind"].as_str().unwrap_or("?"),
                id = item["id"],
                name = item["name"].as_str().unwrap_or("?"),
                pct = item["progress"].as_f64().unwrap_or(0.0) * 100.0,
                status = item["status"].as_str().unwrap_or("?"),
            );
        }
    }
    Ok(())
}

async fn cli_stop_seeding(port: Option<u16>) -> Result<()> {
    let port = default_port(port).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://127.0.0.1:{port}/stop-seeding"))
        .send()
        .await
        .with_context(|| {
            format!(
                "cannot reach rstdl on port {port}. Start it first: `rstdl` (TUI) or `rstdl serve`"
            )
        })?;
    let json: serde_json::Value = resp.json().await?;
    if json["ok"] == true {
        let paused = json["paused"].as_u64().unwrap_or(0);
        println!("stopped seeding {paused} torrent(s)");
        Ok(())
    } else {
        bail!("server error: {}", json["error"])
    }
}

fn is_torrent_url(url: &str) -> bool {
    url.split('?').next().unwrap_or(url).ends_with(".torrent")
}
