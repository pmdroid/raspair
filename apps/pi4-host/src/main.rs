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
mod audio_devices;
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
use axum::Router;
use clap::Parser;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::rustls;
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
    #[command(about = "Issue a new setup credential so the next claim replaces the admin (run with sudo)")]
    Recover,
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

    if let Some(Command::Recover) = cli.command {
        anyhow::ensure!(unsafe { libc::geteuid() } == 0, "recover must run as root: sudo vinyl-bridge-pi recover");
        let credential = access::recover(&cfg.state_dir, Some(install::service_ids()?))?;
        install::System::run(&mut install::HostSystem, &["systemctl", "try-restart", "vinyl-bridge.service"])?;
        println!("Admin recovery armed. Claim the device again with this setup credential: {credential}");
        return Ok(());
    }
    let tls = tls_config(&cfg)?;
    let settings = SettingsStore::open(&cfg).context("settings")?;
    settings.apply_to(&mut cfg);
    let snap = settings.get();
    let access = access::Access::open_with(&cfg.state_dir, cfg.tls_cert.as_deref().unwrap_or(std::path::Path::new(install::CERT))).context("access")?;
    if tls.is_some() {
        access.set_secure();
    }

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
    let inventory = audio_devices::system_inventory(&cfg.capture_device, None);
    tracing::info!(capture_devices = inventory.capture.len(), active = ?inventory.active, "audio devices probed");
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
        http_port: match (&tls, cfg.media_bind.as_deref()) {
            (None, _) => http_port,
            (Some(_), Some(bind)) => parse_port(bind).unwrap_or(80),
            (Some(_), None) => {
                tracing::warn!("TLS without media_bind: Chromecast cannot play the HTTPS stream");
                http_port
            }
        },
        stream_port: cfg.stream_port,
        stream_token: access.stream_token().to_string(),
    };
    tokio::spawn(session::run(rt));

    let media = webapi::media_router(state.clone());
    let tap_cfg = cfg.clone();
    // Live capture tap (Android CAPTURE_PORT / ESP capture_tap parity).
    serve(&cfg, tls, webapi::router(state), media, move || stream_tap::start_tcp_server(capture, &tap_cfg, access)).await
}

fn tls_config(cfg: &Config) -> Result<Option<Arc<rustls::ServerConfig>>> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    let (cert, key) = match (&cfg.tls_cert, &cfg.tls_key) {
        (None, None) => return Ok(None),
        (Some(cert), Some(key)) => (cert, key),
        _ => anyhow::bail!("tls_cert and tls_key must be set together"),
    };
    let certs = CertificateDer::pem_file_iter(cert).and_then(|i| i.collect::<Result<Vec<_>, _>>()).with_context(|| format!("read {}", cert.display()))?;
    anyhow::ensure!(!certs.is_empty(), "{} holds no certificate", cert.display());
    let key = PrivateKeyDer::from_pem_file(key).with_context(|| format!("read {}", key.display()))?;
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("load TLS certificate and key")?;
    Ok(Some(Arc::new(config)))
}

struct TlsListener {
    rx: tokio::sync::mpsc::Receiver<(tokio_rustls::server::TlsStream<TcpStream>, SocketAddr)>,
    addr: SocketAddr,
}

impl TlsListener {
    fn new(tcp: TcpListener, config: Arc<rustls::ServerConfig>) -> Result<Self> {
        let addr = tcp.local_addr()?;
        let acceptor = tokio_rustls::TlsAcceptor::from(config);
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        tokio::spawn(async move {
            loop {
                let Ok((stream, peer)) = tcp.accept().await else {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                };
                let (acceptor, tx) = (acceptor.clone(), tx.clone());
                tokio::spawn(async move {
                    if let Ok(Ok(tls)) = tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream)).await {
                        let _ = tx.send((tls, peer)).await;
                    }
                });
            }
        });
        Ok(Self { rx, addr })
    }
}

impl axum::serve::Listener for TlsListener {
    type Io = tokio_rustls::server::TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.rx.recv().await {
            Some(conn) => conn,
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(self.addr)
    }
}

async fn serve(cfg: &Config, tls: Option<Arc<rustls::ServerConfig>>, app: Router, media: Router, start_tap: impl FnOnce()) -> Result<()> {
    let addr: SocketAddr = cfg.http_bind.parse().with_context(|| format!("parse http_bind {}", cfg.http_bind))?;
    let listener = TcpListener::bind(addr).await.with_context(|| format!("bind {addr}"))?;
    let Some(tls) = tls else {
        start_tap();
        tracing::info!(%addr, "HTTP API + web UI listening");
        return Ok(axum::serve(listener, app).await?);
    };
    if let Some(bind) = &cfg.media_bind {
        let media_listener = TcpListener::bind(bind).await.with_context(|| format!("bind media {bind}"))?;
        tracing::info!(addr = %bind, "plain-HTTP live stream listening");
        tokio::spawn(async move { axum::serve(media_listener, media).await });
    }
    tracing::info!(%addr, "HTTPS API + web UI listening");
    axum::serve(TlsListener::new(listener, tls)?, app).await?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::tests::temp_dir;
    use axum::routing::get;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    fn installed_config(dir: &std::path::Path) -> Config {
        let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
        let status = std::process::Command::new("openssl").args(["req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes", "-days", "1", "-subj", "/CN=vinyl-bridge.local", "-keyout"]).arg(&key).arg("-out").arg(&cert).stderr(std::process::Stdio::null()).status().unwrap();
        assert!(status.success());
        let mut cfg: Config = toml::from_str(include_str!("../config.example.toml")).unwrap();
        cfg.http_bind = format!("127.0.0.1:{}", free_port());
        cfg.media_bind = Some(format!("127.0.0.1:{}", free_port()));
        cfg.stream_port = free_port();
        (cfg.tls_cert, cfg.tls_key, cfg.state_dir) = (Some(cert), Some(key), dir.to_path_buf());
        cfg
    }

    #[tokio::test]
    async fn installed_config_serves_https_and_no_raw_capture_port() {
        let dir = temp_dir();
        let cfg = installed_config(&dir);
        let access = access::Access::open(&dir).unwrap();
        let media = access::restrict_origins(access::protect(Router::new().route("/stream.wav", get(|| async { "RIFF" })), &access, true));
        let tapped = Arc::new(AtomicBool::new(false));
        let (tls, app, flag, c) = (tls_config(&cfg).unwrap(), access::routes(access.clone()), tapped.clone(), cfg.clone());
        assert!(tls.is_some());
        tokio::spawn(async move { serve(&c, tls, app, media, move || flag.store(true, Ordering::SeqCst)).await });
        let client = reqwest::Client::builder().danger_accept_invalid_certs(true).build().unwrap();
        let mut health = None;
        for _ in 0..100 {
            if let Ok(res) = client.get(format!("https://{}/api/health", cfg.http_bind)).send().await {
                health = Some((res.status(), res.text().await.unwrap()));
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let (code, body) = health.expect("HTTPS listener");
        assert!(code.is_success() && body.contains(r#""ok":true"#), "{body}");
        assert!(client.get(format!("http://{}/api/health", cfg.http_bind)).send().await.is_err());
        assert!(TcpStream::connect(("127.0.0.1", cfg.stream_port)).await.is_err());
        assert!(!tapped.load(Ordering::SeqCst));
        let media = format!("http://{}", cfg.media_bind.as_deref().unwrap());
        assert_eq!(client.get(format!("{media}/stream.wav")).send().await.unwrap().status(), 401);
        assert_eq!(client.get(format!("{media}/api/health")).send().await.unwrap().status(), 404);
        let res = client.get(format!("{media}/stream.wav?t={}", access.stream_token())).send().await.unwrap();
        assert_eq!((res.status().as_u16(), res.text().await.unwrap()), (200, "RIFF".to_string()));
    }

    #[test]
    fn half_present_or_unreadable_tls_fails_closed() {
        let dir = temp_dir();
        let cfg = installed_config(&dir);
        for (cert, key) in [(cfg.tls_cert.clone(), None), (None, cfg.tls_key.clone()), (cfg.tls_cert.clone(), Some(dir.join("missing.pem"))), (cfg.tls_key.clone(), cfg.tls_key.clone()), (cfg.tls_cert.clone(), cfg.tls_cert.clone())] {
            let c = Config { tls_cert: cert, tls_key: key, ..cfg.clone() };
            assert!(tls_config(&c).is_err(), "{:?} {:?}", c.tls_cert, c.tls_key);
        }
        assert!(tls_config(&Config::default()).unwrap().is_none());
    }
}
