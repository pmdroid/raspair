//! Vinyl Bridge — Raspberry Pi 4 Linux host.
//!
//! Same control surface as `apps/p4-bridge` (HTTP API, mDNS, capture gate,
//! record, session manager). AirPlay 2 uses `airplay-core` (buffered pcm24-48);
//! Chromecast remains a stub.
//!
//! Management: settings, auto-record (energy gate), music ID (AcoustID),
//! collection tags, and embedded web UI at `/`.

mod access;
mod airplay;
mod capture;
mod chromecast;
mod collection;
mod config;
mod control;
#[cfg(test)]
mod fixtures;
mod helper;
mod install;
mod mdns_svc;
mod music_id;
mod record;
mod session;
mod settings;
mod stats;
mod stream_tap;
mod webapi;

use crate::airplay::AirplayManager;
use crate::chromecast::ChromecastManager;
use crate::config::{Config, TargetConfig};
use crate::control::{ControlState, SpeakerTarget, TargetType};
use crate::mdns_svc::MdnsHub;
use crate::record::Recorder;
use crate::session::SessionRuntime;
use crate::settings::SettingsStore;
use crate::stats::Stats;
use crate::webapi::AppState;
use anyhow::{Context, Result};
use clap::Parser;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "vinyl-bridge-pi", version, about = "Vinyl Audio Bridge host for Raspberry Pi 4")]
struct Cli {
    /// Path to TOML config (default: /etc/vinyl-bridge/config.toml if present).
    #[arg(long, env = "VINYL_CONFIG")]
    config: Option<PathBuf>,

    /// Override HTTP bind address (e.g. 0.0.0.0:8080 for non-root bring-up).
    #[arg(long, env = "VINYL_HTTP_BIND")]
    http_bind: Option<String>,

    /// Log filter (RUST_LOG style).
    #[arg(long, default_value = "info", env = "RUST_LOG")]
    log: String,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, clap::Subcommand)]
enum Command {
    #[command(about = "Print the license notices embedded in this executable")]
    Licenses,
    #[command(about = "Install or repair the vinyl-bridge service (run with sudo)")]
    Install,
    #[command(about = "Run the restricted root system helper (started by systemd)")]
    Helper,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Some(Command::Licenses) = cli.command {
        let _ = std::io::Write::write_all(&mut std::io::stdout(), webapi::LICENSES.as_bytes());
        return Ok(());
    }
    if let Some(Command::Install) = cli.command {
        anyhow::ensure!(unsafe { libc::geteuid() } == 0, "install must run as root: sudo vinyl-bridge-pi install");
        let exe = std::fs::read(std::env::current_exe()?).context("read running executable")?;
        let out = install::install(&mut install::HostSystem, &exe)?;
        println!("vinyl-bridge installed. Setup: {}", out.url);
        if let Some(credential) = out.credential {
            println!("One-time setup credential: {credential}");
        }
        return Ok(());
    }
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_new(&cli.log).unwrap_or_else(|_| EnvFilter::new("info")))
        .init();
    if let Some(Command::Helper) = cli.command {
        anyhow::ensure!(unsafe { libc::geteuid() } == 0, "helper must run as root");
        return helper::run().await;
    }

    let config_path = cli.config.or_else(|| {
        let p = PathBuf::from("/etc/vinyl-bridge/config.toml");
        if p.exists() {
            Some(p)
        } else {
            None
        }
    });

    let mut cfg = Config::load(config_path.as_deref())?;
    if let Some(bind) = cli.http_bind {
        cfg.http_bind = bind;
    }
    // Env override for AcoustID when not in TOML
    if cfg.acoustid_api_key.is_empty() {
        if let Ok(k) = std::env::var("ACOUSTID_API_KEY") {
            cfg.acoustid_api_key = k;
        }
    }

    let settings = SettingsStore::open(&cfg).context("settings")?;
    settings.apply_to(&mut cfg);
    let snap = settings.get();
    let access = access::Access::open(&cfg.state_dir).context("access")?;

    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        device = %snap.device_name,
        bind = %cfg.http_bind,
        capture = %cfg.capture_device,
        auto_record = snap.auto_record,
        music_id_ready = snap.music_id_ready,
        "vinyl-bridge-pi starting"
    );

    let initial_targets: Vec<SpeakerTarget> = cfg
        .targets
        .iter()
        .map(target_from_cfg)
        .collect();
    let control = ControlState::new(snap.volume_db, initial_targets);
    let capture = capture::start(&cfg);
    let recorder = Recorder::new(&cfg);
    let stats = Arc::new(Stats::new());
    let airplay = Arc::new(AirplayManager::new(
        cfg.sample_rate,
        cfg.bits,
        cfg.channels,
        &cfg.airplay_mode,
    ));
    tracing::info!(mode = airplay.transport_label(), "airplay transport");
    let chromecast = Arc::new(ChromecastManager::new());

    let http_port = parse_port(&cfg.http_bind).unwrap_or(80);
    let mdns = MdnsHub::start(&cfg.mdns_hostname, &snap.device_name, http_port)
        .context("mDNS start")?;

    let state = AppState {
        cfg: cfg.clone(),
        control: control.clone(),
        capture: capture.clone(),
        recorder: recorder.clone(),
        stats: stats.clone(),
        mdns,
        airplay: airplay.clone(),
        chromecast: chromecast.clone(),
        settings: settings.clone(),
        access: access.clone(),
    };

    let rt = SessionRuntime {
        control,
        capture: capture.clone(),
        airplay,
        chromecast,
        recorder,
        stats,
        settings,
        http_port,
        stream_port: cfg.stream_port,
        stream_token: access.stream_token().to_string(),
    };
    tokio::spawn(session::run(rt));

    // Live capture tap (Android CAPTURE_PORT / ESP capture_tap parity).
    stream_tap::start_tcp_server(capture, &cfg, access);

    let addr: SocketAddr = cfg
        .http_bind
        .parse()
        .with_context(|| format!("parse http_bind {}", cfg.http_bind))?;
    let app = webapi::router(state);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("bind {addr}"))?;
    tracing::info!(%addr, "HTTP API + web UI listening");
    axum::serve(listener, app).await?;
    Ok(())
}

fn target_from_cfg(t: &TargetConfig) -> SpeakerTarget {
    let target_type = match t.target_type.to_ascii_lowercase().as_str() {
        "chromecast" | "cast" | "googlecast" => TargetType::Chromecast,
        _ => TargetType::Airplay,
    };
    SpeakerTarget {
        name: t.name.clone(),
        ip: t.ip.clone(),
        device_id: t.device_id.clone(),
        port: t.port,
        target_type,
        model: None,
        tight_sync_id: String::new(),
    }
}

fn parse_port(bind: &str) -> Option<u16> {
    bind.rsplit_once(':')
        .and_then(|(_, p)| p.parse().ok())
}
