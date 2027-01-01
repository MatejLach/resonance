//! Standalone `resonance-bridge` binary — exposes local USB/I2S/S/PDIF DACs as a network
//! audio endpoint automatically discovered by `resonance-server`.

use clap::Parser;
use resonance_bridge::{BridgeConfig, start_bridge};
use resonance_renderers::bridge_client::DEFAULT_BRIDGE_PORT;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "resonance-bridge",
    version = resonance_core::CLAP_VERSION_INFO,
    about = "Network DAC endpoint for Resonance"
)]
struct Args {
    /// Friendly name shown in Resonance Devices & Zones (defaults to hostname)
    #[arg(long)]
    name: Option<String>,

    /// Explicit unique bridge identifier (defaults to slugified hostname)
    #[arg(long)]
    id: Option<String>,

    /// Network interface address to bind (default: 0.0.0.0)
    #[arg(long, default_value = "0.0.0.0")]
    bind: String,

    /// HTTP control port (default: 8766; also serves UDP RASP clock sync on this port)
    #[arg(long, default_value_t = DEFAULT_BRIDGE_PORT)]
    port: u16,

    /// TCP port for RASP binary audio streaming (default: 8768)
    #[arg(long)]
    rasp_port: Option<u16>,

    /// Optional hardware device filter (e.g. "hw:1,0") to expose only a specific DAC
    #[arg(long)]
    device: Option<String>,

    /// Optional Bearer authentication token required by Resonance servers
    /// (prefer RESONANCE_BRIDGE_TOKEN or --token-file to keep secrets out of process argv)
    #[arg(long)]
    token: Option<String>,

    /// Path to a file containing the Bearer authentication token
    #[arg(long)]
    token_file: Option<std::path::PathBuf>,

    /// Disable automatic LAN mDNS (_resonance-bridge._tcp) advertisement
    #[arg(long, default_value_t = false)]
    no_mdns: bool,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,resonance_bridge=debug")),
        )
        .init();

    let args = Args::parse();
    let mut cfg = BridgeConfig::default();
    if let Some(name) = args.name {
        cfg.name = name;
    }
    if let Some(id) = args.id {
        cfg.bridge_id = id;
    }
    cfg.bind_address = args.bind;
    cfg.port = args.port;
    cfg.rasp_port = args.rasp_port;
    cfg.device_filter = args
        .device
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    cfg.auth_token = if let Some(path) = args.token_file {
        let raw = std::fs::read_to_string(&path)?;
        let trimmed = raw.trim().to_string();
        if trimmed.is_empty() { None } else { Some(trimmed) }
    } else if let Some(tok) = args.token {
        Some(tok)
    } else {
        std::env::var("RESONANCE_BRIDGE_TOKEN")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    cfg.enable_mdns = !args.no_mdns;

    let running = start_bridge(cfg).await?;
    println!(
        "Resonance Bridge listening on {} (endpoint: {}, RASP audio TCP {}, clock UDP {})",
        running.bound_addr, running.base_url, running.rasp_audio_port, running.rasp_clock_port
    );
    println!("Press Ctrl+C to stop.");

    tokio::signal::ctrl_c().await?;
    running.shutdown();
    Ok(())
}
