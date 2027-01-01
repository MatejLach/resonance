//! Standalone `resonance-rooms` P2P collaborative playlist companion daemon & CLI.

use clap::{Parser, Subcommand};
use resonance_rooms::{
    AddRoomTrackPayload, CreateRoomPayload, DaemonStatus, JoinRoomPayload, MoveRoomEntryPayload,
    RoomDetail, RoomSummary, RoomsConfig, SyncRoomResponse, start_rooms_daemon,
};
use std::path::PathBuf;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "resonance-rooms",
    version = resonance_core::CLAP_VERSION_INFO,
    about = "Standalone P2P collaborative playlist rooms daemon and CLI for Resonance (iroh QUIC)"
)]
struct Cli {
    /// Local resonance-rooms HTTP control URL used by CLI subcommands
    /// (defaults to RESONANCE_ROOMS_URL or http://127.0.0.1:8767)
    #[arg(long)]
    rooms_url: Option<String>,

    /// Optional Bearer authentication token for the resonance-rooms HTTP control API
    /// (prefer RESONANCE_ROOMS_AUTH_TOKEN or --rooms-token-file)
    #[arg(long)]
    rooms_token: Option<String>,

    /// Path to a file containing the Bearer token for the resonance-rooms HTTP control API
    #[arg(long)]
    rooms_token_file: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Show version, author, license, and project links
    Version,
    /// Run the resonance-rooms P2P daemon alongside your local resonance-server
    Serve {
        /// Local HTTP control API bind address
        #[arg(long, default_value = "127.0.0.1")]
        bind: String,
        /// Local HTTP control API port
        #[arg(short, long, default_value_t = 8767)]
        port: u16,
        /// Local Resonance Core server URL
        #[arg(short, long, default_value = "http://127.0.0.1:8765")]
        server: String,
        /// Optional Bearer token for connecting to resonance-server when server.auth_token is set
        /// (prefer RESONANCE_AUTH_TOKEN or --server-token-file)
        #[arg(long, alias = "token")]
        server_token: Option<String>,
        /// Path to a file containing the Bearer token for resonance-server
        #[arg(long, alias = "token-file")]
        server_token_file: Option<PathBuf>,
        /// Optional Bearer token required on resonance-rooms's own HTTP control API
        /// (prefer RESONANCE_ROOMS_AUTH_TOKEN or --api-token-file)
        #[arg(long)]
        api_token: Option<String>,
        /// Path to a file containing the Bearer token required on resonance-rooms's HTTP control API
        #[arg(long)]
        api_token_file: Option<PathBuf>,
        /// Display name shown to peers in collaborative rooms
        #[arg(long)]
        name: Option<String>,
        /// Directory for Ed25519 identity key and SQLite room state
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Optional custom self-hosted iroh-relay URL (e.g. https://relay.example.com)
        #[arg(long)]
        relay_url: Option<String>,
        /// Disable all relay servers (direct IP/LAN QUIC connections only)
        #[arg(long)]
        disable_relay: bool,
        /// Background anti-entropy sync interval in seconds
        #[arg(long, default_value_t = 15)]
        sync_interval: u64,
    },
    /// Show running daemon peer ID, relay mode, and Resonance server connection status
    Status,
    /// List collaborative rooms joined by this server
    List,
    /// Create a new collaborative room and print its shareable invite code
    Create {
        name: String,
        #[arg(long)]
        description: Option<String>,
    },
    /// Print the shareable invite code (`resonance-room://v1/...`) for an existing room
    Invite { room_id: String },
    /// Join a friend's collaborative room using an invite code
    Join { invite_uri: String },
    /// Inspect room tracks, match status against local library, and connected peers
    Show { room_id: String },
    /// Add a track from your local Resonance library to a room
    AddTrack { room_id: String, track_id: String },
    /// Remove an entry from a room
    RemoveEntry { room_id: String, entry_id: String },
    /// Move a room entry to a new 0-based position
    MoveEntry {
        room_id: String,
        entry_id: String,
        position: usize,
    },
    /// Trigger an immediate P2P sync and local library track match for a room
    Sync { room_id: String },
    /// Leave a collaborative room
    Leave { room_id: String },
}

fn resolve_secret(
    file: Option<PathBuf>,
    direct: Option<String>,
    env_key: &str,
) -> Result<Option<String>, Box<dyn std::error::Error>> {
    if let Some(path) = file {
        let raw = std::fs::read_to_string(&path)?;
        let trimmed = raw.trim().to_string();
        return Ok(if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        });
    }
    if let Some(val) = direct {
        let trimmed = val.trim().to_string();
        return Ok(if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        });
    }
    Ok(std::env::var(env_key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty()))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,resonance_rooms=info")),
        )
        .init();

    let cli = Cli::parse();
    if matches!(cli.command, Commands::Version) {
        println!(
            "{}",
            resonance_core::format_version_screen("resonance-rooms", env!("CARGO_PKG_VERSION"))
        );
        return Ok(());
    }
    let rooms_client_token = resolve_secret(
        cli.rooms_token_file,
        cli.rooms_token,
        "RESONANCE_ROOMS_AUTH_TOKEN",
    )?;
    let mut default_headers = reqwest::header::HeaderMap::new();
    if let Some(ref token) = rooms_client_token {
        let val = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| "invalid characters in rooms auth token")?;
        default_headers.insert(reqwest::header::AUTHORIZATION, val);
    }
    let http = reqwest::Client::builder()
        .default_headers(default_headers)
        .build()?;
    let base = cli
        .rooms_url
        .or_else(|| {
            std::env::var("RESONANCE_ROOMS_URL")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "http://127.0.0.1:8767".to_string())
        .trim_end_matches('/')
        .to_string();

    match cli.command {
        Commands::Version => unreachable!(),
        Commands::Serve {
            bind,
            port,
            server,
            server_token,
            server_token_file,
            api_token,
            api_token_file,
            name,
            data_dir,
            relay_url,
            disable_relay,
            sync_interval,
        } => {
            let mut cfg = RoomsConfig {
                resonance_server_url: server,
                resonance_auth_token: resolve_secret(
                    server_token_file,
                    server_token,
                    "RESONANCE_AUTH_TOKEN",
                )?,
                api_auth_token: match resolve_secret(
                    api_token_file,
                    api_token,
                    "RESONANCE_ROOMS_AUTH_TOKEN",
                )? {
                    Some(t) => Some(t),
                    None => rooms_client_token,
                },
                relay_url,
                disable_relay,
                sync_interval_secs: sync_interval,
                ..RoomsConfig::default()
            };
            if let Some(n) = name {
                cfg.display_name = n;
            }
            if let Some(d) = data_dir {
                cfg.data_dir = d;
            }

            let api_auth_enabled = cfg.api_auth_token.is_some();
            let running = start_rooms_daemon(&bind, port, cfg).await?;
            println!("Resonance Rooms companion running:");
            println!(
                "  Local API:  {}{}",
                running.api_url,
                if api_auth_enabled {
                    " (bearer auth enabled)"
                } else {
                    ""
                }
            );
            println!("  Peer ID:    {}", running.engine.peer_id());
            println!("  Relay URL:  {}", running.engine.active_relay_url().as_deref().unwrap_or("disabled / direct-only"));
            println!("Press Ctrl+C to stop.");

            tokio::signal::ctrl_c().await?;
            running.shutdown().await;
        }
        Commands::Status => {
            let status: DaemonStatus = parse_resp(http.get(format!("{base}/api/v1/status")).send().await?).await?;
            println!("resonance-rooms v{}", status.version);
            println!("  Peer ID:          {}", status.peer_id);
            println!("  Display Name:     {}", status.display_name);
            println!(
                "  Resonance Server: {} ({})",
                status.resonance_server_url,
                if status.resonance_connected {
                    "connected"
                } else {
                    "unreachable"
                }
            );
            println!(
                "  Relay Mode:       {}{}",
                status.relay_mode,
                status
                    .relay_url
                    .as_deref()
                    .map(|u| format!(" ({u})"))
                    .unwrap_or_default()
            );
            println!("  Rooms:            {}", status.room_count);
        }
        Commands::List => {
            let rooms: Vec<RoomSummary> = parse_resp(http.get(format!("{base}/api/v1/rooms")).send().await?).await?;
            if rooms.is_empty() {
                println!("No collaborative rooms yet. Run `resonance-rooms create <name>` or `resonance-rooms join <invite>`.");
            } else {
                for r in rooms {
                    println!(
                        "{} | {} ({}/{} matched, {} peers)",
                        r.room_id, r.name, r.matched_entries, r.total_entries, r.peer_count
                    );
                }
            }
        }
        Commands::Create { name, description } => {
            let detail: RoomDetail = parse_resp(
                http.post(format!("{base}/api/v1/rooms"))
                    .json(&CreateRoomPayload { name, description })
                    .send()
                    .await?,
            )
            .await?;
            println!("Created room '{}' (id={})", detail.summary.name, detail.summary.room_id);
            if let Some(pid) = detail.summary.local_playlist_id {
                println!("Linked Resonance playlist: {pid}");
            }
            println!("Shareable invite code:\n{}", detail.summary.invite_uri);
        }
        Commands::Invite { room_id } => {
            let detail: RoomDetail =
                parse_resp(http.get(format!("{base}/api/v1/rooms/{room_id}")).send().await?).await?;
            println!("{}", detail.summary.invite_uri);
        }
        Commands::Join { invite_uri } => {
            let detail: RoomDetail = parse_resp(
                http.post(format!("{base}/api/v1/rooms/join"))
                    .json(&JoinRoomPayload { invite_uri })
                    .send()
                    .await?,
            )
            .await?;
            println!(
                "Joined room '{}' (id={}, {}/{} tracks matched in your library)",
                detail.summary.name,
                detail.summary.room_id,
                detail.summary.matched_entries,
                detail.summary.total_entries
            );
        }
        Commands::Show { room_id } => {
            let detail: RoomDetail =
                parse_resp(http.get(format!("{base}/api/v1/rooms/{room_id}")).send().await?).await?;
            println!(
                "{} ({}/{} matched, {} peers)",
                detail.summary.name,
                detail.summary.matched_entries,
                detail.summary.total_entries,
                detail.summary.peer_count
            );
            if let Some(desc) = detail.summary.description {
                println!("  {desc}");
            }
            for p in &detail.summary.peers {
                let peer_short: String = p.peer_id.chars().take(12).collect();
                println!("  Peer: {} [{}] ({})", p.display_name, p.connection_kind, peer_short);
            }
            for e in &detail.entries {
                let status = match (&e.matched_source, &e.matched_format) {
                    (Some(src), Some(fmt)) => format!("Matched: {src} · {fmt}"),
                    _ => "Not in your library".to_string(),
                };
                println!(
                    "  {:>2}. {} — {} [{}] (added by {}, entry_id={})",
                    e.position + 1,
                    e.track.title,
                    e.track.artist,
                    status,
                    e.added_by,
                    e.entry_id
                );
            }
        }
        Commands::AddTrack { room_id, track_id } => {
            let detail: RoomDetail = parse_resp(
                http.post(format!("{base}/api/v1/rooms/{room_id}/tracks"))
                    .json(&AddRoomTrackPayload {
                        track_id: Some(track_id),
                        track: None,
                    })
                    .send()
                    .await?,
            )
            .await?;
            println!("Room '{}' now has {} entries.", detail.summary.name, detail.summary.total_entries);
        }
        Commands::RemoveEntry { room_id, entry_id } => {
            let detail: RoomDetail = parse_resp(
                http.delete(format!("{base}/api/v1/rooms/{room_id}/tracks/{entry_id}"))
                    .send()
                    .await?,
            )
            .await?;
            println!("Removed entry; room '{}' now has {} entries.", detail.summary.name, detail.summary.total_entries);
        }
        Commands::MoveEntry {
            room_id,
            entry_id,
            position,
        } => {
            let detail: RoomDetail = parse_resp(
                http.post(format!("{base}/api/v1/rooms/{room_id}/tracks/{entry_id}/move"))
                    .json(&MoveRoomEntryPayload { position })
                    .send()
                    .await?,
            )
            .await?;
            println!("Moved entry in '{}' ({} entries).", detail.summary.name, detail.summary.total_entries);
        }
        Commands::Sync { room_id } => {
            let resp: SyncRoomResponse = parse_resp(
                http.post(format!("{base}/api/v1/rooms/{room_id}/sync"))
                    .send()
                    .await?,
            )
            .await?;
            println!(
                "Synced '{}' with {} peer(s): {}/{} tracks matched locally.",
                resp.room.summary.name,
                resp.synced_peers,
                resp.room.summary.matched_entries,
                resp.room.summary.total_entries
            );
        }
        Commands::Leave { room_id } => {
            let resp = http.delete(format!("{base}/api/v1/rooms/{room_id}")).send().await?;
            if !resp.status().is_success() {
                let bytes = read_bounded(resp, 64 * 1024).await.unwrap_or_default();
                let text = String::from_utf8_lossy(&bytes);
                let clean = resonance_core::sanitize_user_error(&text);
                return Err(format!("leave failed: {clean}").into());
            }
            println!("Left room {room_id}.");
        }
    }

    Ok(())
}

async fn read_bounded(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    if let Some(len) = resp.content_length()
        && len as usize > max_bytes
    {
        return Err(format!("HTTP response exceeded {max_bytes} byte safety limit").into());
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("HTTP response exceeded {max_bytes} byte safety limit").into());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

async fn parse_resp<T: serde::de::DeserializeOwned>(
    resp: reqwest::Response,
) -> Result<T, Box<dyn std::error::Error>> {
    const MAX_ROOMS_JSON_BYTES: usize = 16 * 1024 * 1024;
    let status = resp.status();
    if !status.is_success() {
        let bytes = read_bounded(resp, 64 * 1024).await.unwrap_or_default();
        let text = String::from_utf8_lossy(&bytes);
        let clean = resonance_core::sanitize_user_error(&text);
        return Err(format!("HTTP {status}: {clean}").into());
    }
    let body = read_bounded(resp, MAX_ROOMS_JSON_BYTES).await?;
    Ok(serde_json::from_slice::<T>(&body)?)
}
