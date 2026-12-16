use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use rtmp_core::config::{ConfigHandle, ConfigStore};
use rtmp_core::metrics::Metrics;
use rtmp_core::server::{run_rtmp_server, state::AppHandle};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{info, warn};
use tracing_subscriber::prelude::*;

const SYSTEMD_UNIT_TEMPLATE: &str = include_str!("../systemd/rtmp-proxy.service");

#[derive(Parser, Debug)]
#[command(author, version, about = "RTMP Stream Multiplexer powered by rtmp-rs", long_about = None)]
struct CliArgs {
    /// Path to the SQLite database
    #[arg(short, long, env = "CONFIG_PATH", default_value = "config.sqlite3")]
    config: PathBuf,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    InstallSystemd {
        #[arg(long, default_value = "/opt/rtmp-proxy")]
        work_dir: PathBuf,

        #[arg(long, default_value = "/opt/rtmp-proxy/config.sqlite3")]
        config_path: PathBuf,
    },
}

fn install_systemd(work_dir: &Path, config_path: &Path) -> Result<()> {
    let current_exe =
        std::env::current_exe().context("Failed to determine path of current executable")?;

    let state_dir = config_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(work_dir);
    let unit_content = SYSTEMD_UNIT_TEMPLATE
        .replace("{WORK_DIR}", &work_dir.display().to_string())
        .replace("{EXEC_START}", &current_exe.display().to_string())
        .replace("{CONFIG_PATH}", &config_path.display().to_string())
        .replace("{STATE_DIR}", &state_dir.display().to_string());

    let unit_path = Path::new("/etc/systemd/system/rtmp-proxy.service");
    fs::write(unit_path, unit_content)
        .with_context(|| format!("Failed to write systemd unit to {}", unit_path.display()))?;

    println!("Wrote systemd unit file to {}", unit_path.display());

    let status = std::process::Command::new("systemctl")
        .args(["daemon-reload"])
        .status();

    if let Ok(s) = status
        && s.success()
    {
        println!("Executed systemctl daemon-reload");
    }

    let enable_status = std::process::Command::new("systemctl")
        .args(["enable", "--now", "rtmp-proxy"])
        .status();

    if let Ok(s) = enable_status
        && s.success()
    {
        println!("Successfully enabled and started rtmp-proxy systemd service!");
    }

    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let (log_buffer, log_layer) = rtmp_core::log_buffer::init();
    let mut log_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "rtmp_proxy=info,rtmp_core=info,rtmp_web=info,rtmp_rs=off".into());
    if let Ok(directive) = "rtmp_rs=off".parse() {
        log_filter = log_filter.add_directive(directive);
    }
    tracing_subscriber::registry()
        .with(log_filter)
        .with(tracing_subscriber::fmt::layer())
        .with(log_layer)
        .init();

    let cli = CliArgs::parse();

    if let Some(Commands::InstallSystemd {
        work_dir,
        config_path,
    }) = cli.command
    {
        return install_systemd(&work_dir, &config_path);
    }

    info!(path = ?cli.config, "Loading configuration");
    let database_path = ConfigStore::database_path(&cli.config)?;
    if !database_path.exists() && std::env::var_os("TOPCOAT_DEV_URL").is_none() {
        anyhow::bail!(
            "Configuration database '{}' does not exist",
            database_path.display()
        );
    }
    let database = rtmp_core::db::connect(&database_path).await?;
    rtmp_core::db::run_migrations(&database).await?;
    log_buffer.attach_database(database.clone()).await?;
    let (config_handle, config) = ConfigHandle::open_with_database(&cli.config, database).await?;

    let metrics = Arc::new(Metrics::default());
    let http_client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;

    info!(
        "Starting RTMP Stream Multiplexer v{}",
        env!("CARGO_PKG_VERSION")
    );
    info!(
        "Listening for RTMP stream ingest on {}",
        config.server.listen
    );
    if config.server.srt_enabled {
        info!(
            "Listening for SRT stream ingest on {}",
            config.server.srt_listen
        );
    }

    for t in &config.targets {
        info!(name = %t.name, enabled = t.enabled, "Target configured");
    }

    let web_addr = config.server.api_listen;
    let rtmp_listen = config.server.listen;
    let srt_listen = config.server.srt_listen;
    let srt_enabled = config.server.srt_enabled;
    let listen_port = config.server.listen.port();
    let internal_rtmp_addr = SocketAddr::from(([127, 0, 0, 1], listen_port));

    let app = AppHandle::new(metrics, config_handle, http_client, listen_port).await?;

    let web_app = app.clone();
    tokio::spawn(async move {
        if let Err(e) = rtmp_web::web::run_web_server(web_app, web_addr).await {
            warn!("Web interface server error: {:#}", e);
        }
    });

    if srt_enabled {
        let srt_app = app.clone();
        tokio::spawn(async move {
            if let Err(e) =
                rtmp_core::server::run_srt_server(srt_listen, internal_rtmp_addr, srt_app).await
            {
                warn!("SRT ingest server error: {:#}", e);
            }
        });
    }

    let rtmp_app = app.clone();
    let result = tokio::select! {
        res = run_rtmp_server(rtmp_listen, rtmp_app) => res,
        _ = shutdown_signal() => Ok(()),
    };

    app.telemetry.shutdown().await;
    result
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            warn!("Failed to install Ctrl+C signal handler: {error}");
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(error) => {
                warn!("Failed to install SIGTERM signal handler: {error}");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => info!("Received Ctrl+C, shutting down"),
        _ = terminate => info!("Received SIGTERM, shutting down"),
    }
}
