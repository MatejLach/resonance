//! Standalone headless `resonance-server` binary.
//!
//! Ideal for NAS boxes, home Linux servers, Raspberry Pi audio servers, or dedicated
//! headless music machines controlled over the LAN by `resonance` GUI or `resonance-cli`.

use clap::Parser;
use resonance_core::ResonanceConfig;
use std::path::PathBuf;
use tracing::info;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "resonance-server",
    version = resonance_core::CLAP_VERSION_INFO,
    about = "Resonance headless music server"
)]
struct Cli {
    /// Path to a TOML configuration file
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// Address to bind HTTP API and audio streaming server (default: 0.0.0.0)
    #[arg(long)]
    bind: Option<String>,

    /// Port to listen on (default: 8765)
    #[arg(short, long)]
    port: Option<u16>,

    /// Override advertised LAN host/IP for UPnP/OpenHome renderers
    #[arg(long)]
    advertise_host: Option<String>,

    /// Add one or more music library directories to scan
    #[arg(long = "music-dir")]
    music_dirs: Vec<PathBuf>,

    /// Override SQLite database path
    #[arg(long)]
    database: Option<PathBuf>,

    /// Reset all Resonance configuration, database, plugins, and caches to factory defaults
    #[arg(long)]
    factory_reset: bool,

    /// Skip the interactive confirmation prompt for --factory-reset
    #[arg(short = 'y', long)]
    yes: bool,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,resonance=debug")),
        )
        .init();

    let cli = Cli::parse();

    if cli.factory_reset {
        if !cli.yes
            && !resonance_core::prompt_factory_reset_confirmation("resonance-server")?
        {
            eprintln!("Factory reset cancelled.");
            return Ok(());
        }
        let cfg_dir = resonance_core::default_resonance_config_dir();
        let data_dir = resonance_core::default_resonance_data_dir();
        let report =
            resonance_core::perform_local_factory_reset(&cfg_dir, &data_dir, cli.config.as_deref())?;
        println!(
            "Factory reset complete ({} items removed). User music files were not touched.",
            report.removed_paths.len()
        );
        if !report.skipped_mounted_paths.is_empty() {
            eprintln!(
                "Skipped {} mounted or non-empty mount directories; unmount them manually if needed.",
                report.skipped_mounted_paths.len()
            );
        }
        return Ok(());
    }

    let mut config = ResonanceConfig::load_or_default(cli.config.as_deref())?;

    if let Some(bind) = cli.bind {
        config.server.bind_address = bind;
    }
    if let Some(port) = cli.port {
        config.server.port = port;
    }
    if let Some(host) = cli.advertise_host {
        config.server.advertise_host = Some(host);
    }
    if let Some(db) = cli.database {
        config.server.database_path = db;
    }
    for dir in cli.music_dirs {
        if !config.library.folders.contains(&dir) {
            config.library.folders.push(dir);
        }
    }

    let running = resonance_server::start_server(config).await?;
    info!(
        api = %running.local_api_url,
        lan_stream = %running.advertise_base_url,
        "resonance-server is running — press Ctrl+C to stop"
    );

    tokio::signal::ctrl_c().await?;
    info!("shutting down resonance-server");
    running.shutdown();
    Ok(())
}
