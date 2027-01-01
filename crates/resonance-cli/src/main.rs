//! Diagnostics, automation, and remote control CLI for Resonance Core.

use clap::{Parser, Subcommand};
use resonance_client::ResonanceClient;
use resonance_core::{
    CreateNetworkShareRequest, CreateZoneGroupRequest, EnrichLibraryRequest, LibraryScanStatus,
    LibraryStats, NetworkShareProtocol, NfsSecurity, ZoneKind,
};

#[derive(Debug, Parser)]
#[command(
    name = "resonance-cli",
    version = resonance_core::CLAP_VERSION_INFO,
    about = "Remote control and diagnostics CLI for Resonance"
)]
struct Cli {
    /// Resonance server URL
    #[arg(short, long, default_value = "http://127.0.0.1:8765")]
    server: String,

    /// Optional Bearer authentication token (prefer RESONANCE_AUTH_TOKEN or --token-file)
    #[arg(long)]
    token: Option<String>,

    /// Path to a file containing the Bearer authentication token
    #[arg(long)]
    token_file: Option<std::path::PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Show version, author, license, and project links
    Version,
    /// Show server health, LAN API state, library statistics, and scan progress
    Status,
    /// Add a music directory and index it in the background (pass --wait to block until done)
    AddFolder {
        path: String,
        /// Wait for indexing to finish before returning
        #[arg(long)]
        wait: bool,
    },
    /// Trigger an incremental or full library scan in the background (pass --wait to block until done)
    Scan {
        /// Re-read and re-index all files even when unchanged
        #[arg(long)]
        full: bool,
        /// Wait for indexing to finish before returning
        #[arg(long)]
        wait: bool,
    },
    /// View lyrics and metadata settings
    MetadataSettings,
    /// Update lyrics and metadata settings
    SetMetadataSettings {
        /// Fetch metadata for newly imported tracks during scan
        #[arg(long)]
        enrich_on_import: Option<bool>,
        /// Fetch missing lyrics from LRCLIB
        #[arg(long)]
        lrclib: Option<bool>,
        /// Fetch metadata from MusicBrainz
        #[arg(long)]
        musicbrainz: Option<bool>,
        /// Write missing lyrics/tags into local audio files (default: false)
        #[arg(long)]
        write_to_files: Option<bool>,
    },
    /// Fetch missing lyrics and metadata across library tracks
    Enrich {
        /// Re-fetch tracks that were already processed
        #[arg(long)]
        force: bool,
    },
    /// List configured NAS (SMB / NFS) music shares and live mount states
    Shares,
    /// Connect an SMB/CIFS NAS share (guest or authenticated) and scan it
    AddSmb {
        #[arg(long)]
        name: String,
        #[arg(long)]
        host: String,
        /// SMB share name or subpath (e.g. "music" or "media/flac")
        #[arg(long)]
        share: String,
        /// Username for authenticated SMB shares (omit for guest/unauthenticated)
        #[arg(long)]
        username: Option<String>,
        /// Password for authenticated SMB shares (prefer RESONANCE_SMB_PASSWORD or --password-file)
        #[arg(long)]
        password: Option<String>,
        /// Path to a file containing the SMB share password
        #[arg(long)]
        password_file: Option<std::path::PathBuf>,
        /// Optional SMB workgroup / domain
        #[arg(long)]
        domain: Option<String>,
        /// Optional SMB protocol version (e.g. "3.1.1", "3.0", "2.1")
        #[arg(long)]
        version: Option<String>,
        /// Mount read-write instead of read-only
        #[arg(long)]
        read_write: bool,
    },
    /// Connect an NFS NAS export (unauthenticated sec=sys or Kerberos krb5/krb5i/krb5p) and scan it
    AddNfs {
        #[arg(long)]
        name: String,
        #[arg(long)]
        host: String,
        /// NFS export path (e.g. "/volume1/music")
        #[arg(long)]
        export: String,
        /// NFS security flavor: sys (unauthenticated), krb5, krb5i, or krb5p (authenticated)
        #[arg(long, default_value = "sys")]
        sec: String,
        /// Optional NFS version (e.g. "4.2", "4", "3")
        #[arg(long)]
        version: Option<String>,
        /// Mount read-write instead of read-only
        #[arg(long)]
        read_write: bool,
    },
    /// Mount a configured NAS share and scan its files
    MountShare { id: String },
    /// Unmount a configured NAS share
    UnmountShare { id: String },
    /// Unmount and remove a NAS share from the server
    RemoveShare { id: String },
    /// Test network reachability and mount status of a NAS share
    TestShare { id: String },
    /// List albums in the library
    Albums {
        #[arg(long)]
        lossless_only: bool,
    },
    /// Search tracks, albums, and artists
    Search { query: String },
    /// List discovered local DACs and network streamers
    Devices,
    /// Scan for local DACs, network streamers, and plugin devices
    Discover,
    /// Manually register a network renderer (bridge://, mpd://, or UPnP/OpenHome XML URL)
    AddDevice { description_url: String },
    /// List playback zones and current states
    Zones,
    /// Group 2 or more zones for synchronized playback
    CreateGroup {
        #[arg(long)]
        name: String,
        /// Member zone IDs to synchronize (specify 2 or more via `--zone a --zone b` or `--zone a b`)
        #[arg(long = "zone", required = true, num_args = 1.., action = clap::ArgAction::Append)]
        zones: Vec<String>,
    },
    /// Calibrate a grouped member's sync offset (-5000..=5000 ms)
    GroupOffset {
        group_id: String,
        member_id: String,
        #[arg(allow_hyphen_values = true)]
        offset_ms: i32,
    },
    /// Re-synchronize a playing zone group
    ResyncGroup { group_id: String },
    /// Disband a zone group
    Ungroup { group_id: String },
    /// Play a track on a zone
    PlayTrack { zone_id: String, track_id: String },
    /// Play an album on a zone
    PlayAlbum { zone_id: String, album_id: String },
    /// Inspect the active Signal Path of a zone
    SignalPath { zone_id: String },
    /// Pause playback on a zone
    Pause { zone_id: String },
    /// Resume playback on a zone
    Resume { zone_id: String },
    /// Stop playback on a zone
    Stop { zone_id: String },
    /// Skip to next track in zone queue
    Next { zone_id: String },
    /// Enable or disable Autoplay continuation after a zone's queue finishes (`on` or `off`)
    Autoplay {
        zone_id: String,
        /// `on`/`true` or `off`/`false`
        enabled: String,
    },
    /// Manage plugins (.rplugin) and per-zone audio filters
    Plugin {
        #[command(subcommand)]
        action: PluginAction,
    },
    /// Manage server-side mixed-source playlists, M3U8 export/import, and third-party imports
    Playlist {
        #[command(subcommand)]
        action: PlaylistAction,
    },
    /// In-library smart discovery, forgotten gems, and local audio feature analysis
    SmartDiscover {
        #[command(subcommand)]
        action: SmartDiscoverAction,
    },
    /// Reset Resonance settings, library index, playlists, plugins, and local GUI config to factory defaults
    FactoryReset {
        /// Skip the interactive confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
        /// Reset only the remote server (keep local GUI config on this machine)
        #[arg(long)]
        server_only: bool,
        /// Reset local config and data files directly without contacting a running server
        #[arg(long)]
        local_only: bool,
    },
}

#[derive(Debug, Subcommand)]
enum SmartDiscoverAction {
    /// Generate a smart discovery mix (hidden_gems, forgotten_favorites, fresh_mix, sonic_neighbors, deep_dive, dusty_albums)
    Show {
        #[arg(long, default_value = "hidden_gems")]
        lens: String,
        #[arg(long, default_value_t = 15)]
        limit: usize,
        #[arg(long)]
        seed: Option<u64>,
    },
    /// View discovery and local audio analysis settings
    Settings,
    /// Update discovery and local audio analysis settings
    SetSettings {
        /// Opt-in ListenBrainz Labs artist similarity (default: false)
        #[arg(long)]
        listenbrainz: Option<bool>,
        /// Enable local pure-Rust audio feature extraction (default: true)
        #[arg(long)]
        audio_analysis: Option<bool>,
        /// Automatically analyze newly imported tracks (default: true)
        #[arg(long)]
        analyze_on_import: Option<bool>,
        /// Days without a play before tracks count as forgotten (default: 60)
        #[arg(long)]
        forgotten_days: Option<u32>,
    },
    /// Run pure-Rust local acoustic feature extraction across pending library tracks
    Analyze {
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Subcommand)]
enum PlaylistAction {
    /// List all server-side playlists
    List,
    /// Show tracks and sources in a playlist
    Show { id: String },
    /// Create a new server-side playlist
    Create {
        name: String,
        #[arg(long)]
        description: Option<String>,
        #[arg(long = "track")]
        tracks: Vec<String>,
    },
    /// Rename or update a playlist's description
    Update {
        id: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        description: Option<String>,
    },
    /// Delete a server-side playlist
    Delete { id: String },
    /// Add tracks, an entire album, or a zone's current queue to a playlist
    Add {
        id: String,
        #[arg(long = "track")]
        tracks: Vec<String>,
        #[arg(long)]
        album: Option<String>,
        #[arg(long)]
        from_zone: Option<String>,
    },
    /// Remove an entry from a playlist by item_id
    RemoveItem { id: String, item_id: String },
    /// Play a playlist on a zone
    Play {
        zone_id: String,
        playlist_id: String,
        #[arg(long, default_value_t = 0)]
        start: usize,
        #[arg(long)]
        shuffle: bool,
    },
    /// Export a playlist to M3U8 (stdout or --output file)
    ExportM3u {
        id: String,
        #[arg(short, long)]
        output: Option<String>,
    },
    /// Import an M3U or M3U8 file into a server-side playlist
    ImportM3u {
        file: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        playlist_id: Option<String>,
    },
    /// List playlists available on an enabled music_source plugin (Subsonic, Plex, Jellyfin, Emby, etc.)
    ListPlugin { plugin_id: String },
    /// Import a playlist from an enabled music_source plugin
    ImportPlugin {
        plugin_id: String,
        external_id: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        playlist_id: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum PluginAction {
    /// List installed plugins and global Bit-Perfect Mode status
    List,
    /// Install a single-file .rplugin package (uploads archive over HTTP so remote servers work too)
    Install {
        path: String,
        #[arg(long)]
        enable: bool,
    },
    /// Install one of the official standalone reference .rplugin packages
    /// (DSP, music sources, renderers, metadata, discovery, or scrobbling; run `plugin list` to inspect installed IDs)
    InstallReference { id: String },
    /// Enable an installed plugin
    Enable {
        id: String,
        /// Acknowledge disabling Bit-Perfect Mode if this plugin modifies the audio signal
        #[arg(long)]
        allow_non_bit_perfect: bool,
    },
    /// Disable an installed plugin
    Disable { id: String },
    /// Uninstall and remove a plugin
    Remove { id: String },
    /// Toggle global Bit-Perfect Mode (enabling immediately disables all signal-modifying plugins)
    BitPerfect {
        /// Enable (`on`) or disable (`off`) strict Bit-Perfect Mode
        mode: String,
    },
    /// Test connectivity of an enabled music_source plugin
    TestSource { id: String },
    /// Sync catalog tracks from an enabled music_source plugin into the library
    SyncSource {
        id: String,
        /// Sync mode: incremental (update new tracks only) or full (re-import all and prune deleted)
        #[arg(long, default_value = "incremental")]
        mode: String,
    },
    /// Show live or most recent catalog sync status for a music_source plugin
    SyncStatus { id: String },
    /// Stop an ongoing catalog sync for a music_source plugin
    StopSync { id: String },
    /// Trigger device discovery on an enabled renderer_protocol plugin
    DiscoverRenderers { id: String },
    /// Inspect per-zone DSP chain, Bit-Perfect Mode status, and live engine telemetry
    ZoneDsp { zone_id: String },
    /// Toggle Bit-Perfect Mode for a single zone (on | off)
    ZoneBitPerfect { zone_id: String, mode: String },
    /// Add a DSP plugin instance to a specific zone's DSP chain
    ZoneAdd {
        zone_id: String,
        plugin_id: String,
        #[arg(long)]
        label: Option<String>,
        #[arg(long)]
        allow_non_bit_perfect: bool,
    },
    /// Enable or disable (A/B toggle) a single DSP filter instance in a zone
    ZoneToggle {
        zone_id: String,
        instance_id: String,
        mode: String,
        #[arg(long)]
        allow_non_bit_perfect: bool,
    },
    /// Remove a DSP filter instance from a zone
    ZoneRemove {
        zone_id: String,
        instance_id: String,
    },
    /// Upload a binary file (e.g. .wav impulse response) for a zone DSP filter setting key
    ZoneUploadFile {
        zone_id: String,
        instance_id: String,
        key: String,
        file_path: String,
    },
    /// Execute a plugin-defined UI action on a zone DSP filter (e.g. auto_headroom, flatten, import_autoeq)
    ZoneUiAction {
        zone_id: String,
        instance_id: String,
        action_id: String,
        /// Optional inline text input (e.g. AutoEQ / REW filter text)
        #[arg(long)]
        text: Option<String>,
        /// Optional file path whose UTF-8 text contents are passed as action input
        #[arg(long)]
        file: Option<String>,
    },
    /// Pack a plugin directory (manifest.toml + plugin.wasm or plugin.wat) into a single shareable .rplugin archive
    Pack {
        /// Directory containing manifest.toml and plugin.wasm (or plugin.wat)
        dir: String,
        /// Output .rplugin file path
        output: String,
    },
}

fn resolve_secret(
    file: Option<std::path::PathBuf>,
    direct: Option<String>,
    env_key: &str,
) -> Result<Option<String>, Box<dyn std::error::Error>> {
    if let Some(path) = file {
        let raw = std::fs::read_to_string(&path)?;
        let trimmed = raw.trim().to_string();
        return Ok(if trimmed.is_empty() { None } else { Some(trimmed) });
    }
    if let Some(val) = direct {
        return Ok(Some(val));
    }
    Ok(std::env::var(env_key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty()))
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("Error: {}", resonance_core::sanitize_user_error(&err.to_string()));
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    if matches!(cli.command, Commands::Version) {
        println!(
            "{}",
            resonance_core::format_version_screen("resonance-cli", env!("CARGO_PKG_VERSION"))
        );
        return Ok(());
    }
    let auth_token = resolve_secret(cli.token_file, cli.token, "RESONANCE_AUTH_TOKEN")?;
    let client = ResonanceClient::with_auth_token(&cli.server, auth_token);

    match cli.command {
        Commands::Version => unreachable!(),
        Commands::Status => {
            let health = client.health().await?;
            let stats = client.library_stats().await?;
            let scan_status = client.get_scan_status().await.ok();
            print!(
                "{}",
                format_cli_status(&cli.server, &health, &stats, scan_status.as_ref())
            );
        }
        Commands::AddFolder { path, wait } => {
            if wait {
                let report = client.add_folder_wait(&path).await?;
                println!(
                    "Scanned {} files in {} ms (+{} added, ~{} updated, -{} removed, {} skipped)",
                    report.scanned_files,
                    report.duration_ms,
                    report.added_tracks,
                    report.updated_tracks,
                    report.removed_tracks,
                    report.skipped_unchanged
                );
            } else {
                let _ = client.add_folder(&path).await?;
                println!("Added folder: {path}");
                println!(
                    "Library scan started in the background. Check progress with: {}",
                    format_status_hint(&cli.server)
                );
            }
        }
        Commands::Scan { full, wait } => {
            if wait {
                let report = if full {
                    client.trigger_full_scan_wait().await?
                } else {
                    client.trigger_scan_wait().await?
                };
                println!(
                    "Scan complete: {} files ({} ms) | +{} added, ~{} updated, -{} removed",
                    report.scanned_files,
                    report.duration_ms,
                    report.added_tracks,
                    report.updated_tracks,
                    report.removed_tracks
                );
            } else {
                let _ = if full {
                    client.trigger_full_scan().await?
                } else {
                    client.trigger_scan().await?
                };
                println!(
                    "{} started in the background. Check progress with: {}",
                    if full {
                        "Full library scan"
                    } else {
                        "Library scan"
                    },
                    format_status_hint(&cli.server)
                );
            }
        }
        Commands::MetadataSettings => {
            let cfg = client.get_metadata_config().await?;
            let status = client.get_enrichment_status().await.unwrap_or_default();
            println!("Metadata & Lyrics Enrichment Settings:");
            println!("  Auto-enrich on import:          {}", cfg.enrich_on_import);
            println!("  LRCLIB lyrics enabled:          {} ({})", cfg.enable_lrclib_lyrics, cfg.lrclib_base_url);
            println!("  MusicBrainz metadata enabled:   {} ({})", cfg.enable_musicbrainz, cfg.musicbrainz_base_url);
            println!(
                "  Write richer tags to disk:      {} ({})",
                cfg.write_enriched_metadata_to_files,
                if cfg.write_enriched_metadata_to_files {
                    "OPT-IN ENABLED — only writes missing/richer tags"
                } else {
                    "OFF (default) — files on disk are never touched"
                }
            );
            if status.in_progress {
                println!(
                    "  Live enrichment progress:       {}/{} ({})",
                    status.completed_tracks,
                    status.total_tracks,
                    status.current_track.as_deref().unwrap_or("working...")
                );
            }
            if let Some(notice) = status.notice {
                println!("  Notice:                         {notice}");
            }
        }
        Commands::SetMetadataSettings {
            enrich_on_import,
            lrclib,
            musicbrainz,
            write_to_files,
        } => {
            let mut cfg = client.get_metadata_config().await?;
            if let Some(v) = enrich_on_import {
                cfg.enrich_on_import = v;
            }
            if let Some(v) = lrclib {
                cfg.enable_lrclib_lyrics = v;
            }
            if let Some(v) = musicbrainz {
                cfg.enable_musicbrainz = v;
            }
            if let Some(v) = write_to_files {
                cfg.write_enriched_metadata_to_files = v;
            }
            let updated = client.update_metadata_config(&cfg).await?;
            println!(
                "Updated metadata settings: on_import={}, lrclib={}, musicbrainz={}, write_to_files={}",
                updated.enrich_on_import,
                updated.enable_lrclib_lyrics,
                updated.enable_musicbrainz,
                updated.write_enriched_metadata_to_files
            );
        }
        Commands::Enrich { force } => {
            let report = client
                .enrich_library(&EnrichLibraryRequest {
                    force,
                    track_ids: Vec::new(),
                })
                .await?;
            println!(
                "Enrichment complete: processed={} | lyrics_fetched={} | musicbrainz_matched={} | cache_hits={} | db_enriched={} | files_written_on_disk={} | skipped={}",
                report.tracks_processed,
                report.lyrics_fetched,
                report.musicbrainz_matched,
                report.cache_hits,
                report.db_records_enriched,
                report.files_written_on_disk,
                report.skipped_already_enriched
            );
            if let Some(notice) = report.friendly_notice {
                println!("Notice: {notice}");
            }
            for err in report.errors {
                eprintln!("  note: {}", resonance_core::sanitize_user_error(&err));
            }
        }
        Commands::Shares => {
            let shares = client.list_shares().await?;
            if shares.is_empty() {
                println!("No NAS shares configured.");
            }
            for s in shares {
                let auth = if s.authenticated {
                    match (&s.username, &s.nfs_security) {
                        (Some(u), _) => format!("auth:{u}"),
                        (_, Some(sec)) => format!("auth:{}", sec.as_mount_opt()),
                        _ => "auth".into(),
                    }
                } else {
                    "guest".into()
                };
                println!(
                    "{} | {} [{} | {}] {} -> {} | {}",
                    s.id,
                    s.name,
                    s.protocol,
                    auth,
                    s.remote_source(),
                    s.mount_point,
                    format_share_status(&s.status)
                );
            }
        }
        Commands::AddSmb {
            name,
            host,
            share,
            username,
            password,
            password_file,
            domain,
            version,
            read_write,
        } => {
            let password = resolve_secret(password_file, password, "RESONANCE_SMB_PASSWORD")?;
            let authenticated = username.is_some();
            let req = CreateNetworkShareRequest {
                name,
                protocol: NetworkShareProtocol::Smb,
                host,
                share_path: share,
                mount_point: None,
                authenticated,
                username,
                password,
                domain,
                read_only: !read_write,
                protocol_version: version,
                nfs_security: None,
                extra_options: None,
                auto_mount: true,
                mount_now: true,
            };
            let res = client.add_share(&req).await?;
            println!(
                "Connected SMB share '{}' ({}) -> {} [{}]",
                res.share.name,
                res.share.remote_source(),
                res.share.mount_point,
                format_share_status(&res.share.status)
            );
            if let Some(rep) = res.scan_report {
                println!(
                    "Indexed {} files (+{} added, {} ms)",
                    rep.scanned_files, rep.added_tracks, rep.duration_ms
                );
            }
        }
        Commands::AddNfs {
            name,
            host,
            export,
            sec,
            version,
            read_write,
        } => {
            let nfs_sec = NfsSecurity::from_str_opt(&sec)?;
            let req = CreateNetworkShareRequest {
                name,
                protocol: NetworkShareProtocol::Nfs,
                host,
                share_path: export,
                mount_point: None,
                authenticated: nfs_sec.is_authenticated(),
                username: None,
                password: None,
                domain: None,
                read_only: !read_write,
                protocol_version: version,
                nfs_security: Some(nfs_sec),
                extra_options: None,
                auto_mount: true,
                mount_now: true,
            };
            let res = client.add_share(&req).await?;
            println!(
                "Connected NFS share '{}' ({}) -> {} [{}]",
                res.share.name,
                res.share.remote_source(),
                res.share.mount_point,
                format_share_status(&res.share.status)
            );
            if let Some(rep) = res.scan_report {
                println!(
                    "Indexed {} files (+{} added, {} ms)",
                    rep.scanned_files, rep.added_tracks, rep.duration_ms
                );
            }
        }
        Commands::MountShare { id } => {
            let res = client.mount_share(&id).await?;
            println!("Mounted {} -> {}", res.share.name, res.share.mount_point);
        }
        Commands::UnmountShare { id } => {
            let s = client.unmount_share(&id).await?;
            println!("Unmounted {} ({})", s.name, format_share_status(&s.status));
        }
        Commands::RemoveShare { id } => {
            client.remove_share(&id).await?;
            println!("Removed NAS share {id}");
        }
        Commands::TestShare { id } => {
            let res = client.test_share(&id).await?;
            println!(
                "{} | reachable={} | mounted={} | {}",
                res.remote_source, res.reachable, res.mounted, res.message
            );
        }
        Commands::Albums { lossless_only } => {
            let filter = resonance_core::FocusFilter {
                lossless_only,
                ..Default::default()
            };
            let albums = client.list_albums(Some(&filter)).await?;
            for a in albums {
                println!(
                    "{} | {} — {} [{}] ({} tracks)",
                    a.id,
                    a.album_artist_name.as_deref().unwrap_or("Unknown"),
                    a.title,
                    a.format_badge(),
                    a.track_count
                );
            }
        }
        Commands::Search { query } => {
            let res = client.search(&query).await?;
            println!("Albums ({}):", res.albums.len());
            for a in res.albums {
                println!("  {} — {} [{}]", a.id, a.title, a.format_badge());
            }
            println!("Tracks ({}):", res.tracks.len());
            for t in res.tracks {
                println!(
                    "  {} | {} — {} [{}]",
                    t.id,
                    t.artist_name.as_deref().unwrap_or("Unknown"),
                    t.title,
                    t.format_badge()
                );
            }
        }
        Commands::Devices => {
            let devs = client.list_devices().await?;
            for d in devs {
                let codecs = if d.capabilities.supported_codecs.is_empty() {
                    "none".to_string()
                } else {
                    d.capabilities
                        .supported_codecs
                        .iter()
                        .map(|c| c.display_name())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let max_rate = d
                    .capabilities
                    .max_sample_rate
                    .map(|r| format!("{r} Hz"))
                    .unwrap_or_else(|| "unknown".into());
                println!(
                    "{} | {} [{}] @ {} | codecs: {} | max_rate: {} | exclusive: {}",
                    d.id,
                    d.name,
                    d.renderer_kind.display_name(),
                    d.address,
                    codecs,
                    max_rate,
                    d.capabilities.exclusive_hardware_path
                );
            }
        }
        Commands::Discover => {
            let devs = client.discover_devices().await?;
            println!("Discovered {} audio device(s):", devs.len());
            for d in devs {
                println!("  - {} ({}) [{}]", d.name, d.id, d.renderer_kind.display_name());
            }
        }
        Commands::AddDevice { description_url } => {
            let dev = client.add_manual_device(&description_url).await?;
            println!(
                "Added device: {} ({}) [{}]",
                dev.name,
                dev.id,
                dev.renderer_kind.display_name()
            );
        }
        Commands::Zones => {
            let zones = client.list_zones().await?;
            for z in zones {
                let now = z
                    .state
                    .current_track
                    .as_ref()
                    .map(|t| format!("{} [{}]", t.title, t.format_badge()))
                    .unwrap_or_else(|| "Idle".into());
                if z.kind == ZoneKind::GroupedRenderers
                    && let Some(ref g) = z.group
                {
                    println!(
                        "{} | {} [SYNC GROUP: {} members | drift: {} ms | in_sync={}] | {:?} | {}",
                        z.id,
                        z.name,
                        g.members.len(),
                        g.max_drift_ms,
                        g.in_sync,
                        z.state.status,
                        now
                    );
                    for m in &g.members {
                        let role = if m.zone_id == g.leader_zone_id {
                            "leader"
                        } else {
                            "follower"
                        };
                        println!(
                            "    - {} ({}) [{} | offset: {:+} ms | drift: {:+} ms | rtt: {} ms]",
                            m.name,
                            m.zone_id,
                            role,
                            m.sync_offset_ms,
                            m.measured_drift_ms,
                            m.measured_rtt_ms
                        );
                    }
                } else {
                    let grp_note = z
                        .member_of_group_id
                        .as_deref()
                        .map(|gid| format!(" (in group {gid})"))
                        .unwrap_or_default();
                    println!(
                        "{} | {} [{}]{} | {:?} | {}",
                        z.id,
                        z.name,
                        z.renderer_kind.display_name(),
                        grp_note,
                        z.state.status,
                        now
                    );
                }
            }
        }
        Commands::CreateGroup { name, zones } => {
            if zones.len() < 2 {
                return Err(
                    "create-group requires at least 2 zones (pass `--zone <id1> --zone <id2>` or `--zone <id1> <id2>`)"
                        .into(),
                );
            }
            let req = CreateZoneGroupRequest {
                name,
                member_zone_ids: zones,
                member_offsets_ms: Default::default(),
            };
            let group = client.create_zone_group(&req).await?;
            let count = group.group.as_ref().map(|g| g.members.len()).unwrap_or(0);
            let max_rate = group
                .capabilities
                .max_sample_rate
                .map(|r| format!("{r} Hz"))
                .unwrap_or_else(|| "unknown".into());
            println!(
                "Created zone group '{}' ({}) with {} members (max_rate={})",
                group.name, group.id, count, max_rate
            );
        }
        Commands::GroupOffset {
            group_id,
            member_id,
            offset_ms,
        } => {
            let group = client
                .set_group_member_sync_offset(&group_id, &member_id, offset_ms)
                .await?;
            println!(
                "Updated sync offset for member '{}' in group '{}' to {:+} ms",
                member_id, group.name, offset_ms
            );
        }
        Commands::ResyncGroup { group_id } => {
            let group = client.resync_zone_group(&group_id).await?;
            println!(
                "Re-synchronized group '{}' (max_drift={} ms)",
                group.name,
                group.group.as_ref().map(|g| g.max_drift_ms).unwrap_or(0)
            );
        }
        Commands::Ungroup { group_id } => {
            client.disband_zone_group(&group_id).await?;
            println!("Disbanded synchronized zone group {group_id}");
        }
        Commands::PlayTrack { zone_id, track_id } => {
            let path = client.play_tracks(&zone_id, vec![track_id], 0).await?;
            println!("{}", path.summary());
            for stage in path.stages {
                println!("  -> {}: {}", stage.name, stage.detail);
            }
        }
        Commands::PlayAlbum { zone_id, album_id } => {
            let path = client.play_album(&zone_id, &album_id, 0).await?;
            println!("{}", path.summary());
            for stage in path.stages {
                println!("  -> {}: {}", stage.name, stage.detail);
            }
        }
        Commands::SignalPath { zone_id } => {
            let z = client.get_zone(&zone_id).await?;
            match z.state.signal_path {
                Some(path) => {
                    println!("{}", path.summary());
                    println!(
                        "Exclusive: {} | Software Volume Bypassed: {} | Hardware Clock: {} Hz",
                        path.exclusive_mode,
                        path.software_volume_bypassed,
                        path.hardware_clock_rate_hz
                    );
                    if let Some(tel) = path.dsp_telemetry {
                        println!(
                            "DSP Engine: {:.1}x real-time | Peak: {:.1} dBFS | Clipped samples: {}",
                            tel.processing_speed_x, tel.peak_dbfs, tel.clipped_samples
                        );
                    }
                    for stage in path.stages {
                        println!("  [{:?}] {}: {}", stage.status, stage.name, stage.detail);
                    }
                }
                None => println!("No active signal path on zone '{zone_id}'."),
            }
        }
        Commands::Pause { zone_id } => client.pause(&zone_id).await?,
        Commands::Resume { zone_id } => client.resume(&zone_id).await?,
        Commands::Stop { zone_id } => client.stop(&zone_id).await?,
        Commands::Next { zone_id } => client.next_track(&zone_id).await?,
        Commands::Autoplay { zone_id, enabled } => {
            let flag = match enabled.trim().to_ascii_lowercase().as_str() {
                "on" | "true" | "1" | "yes" | "enable" => true,
                "off" | "false" | "0" | "no" | "disable" => false,
                other => {
                    return Err(format!(
                        "invalid autoplay value '{other}' (expected 'on' or 'off')"
                    )
                    .into());
                }
            };
            client.set_autoplay(&zone_id, flag).await?;
            println!(
                "Autoplay {} for zone '{zone_id}'",
                if flag { "enabled" } else { "disabled" }
            );
        }
        Commands::Plugin { action } => match action {
            PluginAction::List => {
                let status = client.list_plugins().await?;
                println!(
                    "Bit-Perfect Mode: {} | Signal Path Bit-Perfect: {}",
                    if status.strict_bit_perfect_mode {
                        "ON"
                    } else {
                        "OFF"
                    },
                    if status.signal_path_bit_perfect {
                        "YES"
                    } else {
                        "NO (Enhanced by DSP plugins)"
                    }
                );
                if !status.active_bit_perfect_blocking_plugins.is_empty() {
                    println!(
                        "Active signal-modifying plugins: {}",
                        status.active_bit_perfect_blocking_plugins.join(", ")
                    );
                }
                if status.plugins.is_empty() {
                    println!("No plugins installed.");
                } else {
                    for p in status.plugins {
                        let caps: Vec<&str> =
                            p.capabilities.iter().map(|c| c.display_name()).collect();
                        println!(
                            "  - {} ({}) v{} | {} | [{}]{}",
                            p.name,
                            p.id,
                            p.version,
                            if p.enabled { "ENABLED" } else { "DISABLED" },
                            caps.join(", "),
                            if p.affects_bit_perfect {
                                " [MODIFIES SIGNAL]"
                            } else {
                                ""
                            }
                        );
                        if let Some(err) = p.last_error {
                            println!(
                                "      Last fault: {}",
                                resonance_core::sanitize_user_error(&err)
                            );
                        }
                    }
                }
            }
            PluginAction::Install { path, enable } => {
                let bytes = std::fs::read(&path)?;
                let fname = std::path::Path::new(&path)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned());
                let info = client.install_plugin_bytes(fname, &bytes, enable).await?;
                println!(
                    "Installed plugin '{}' ({}) v{} [enabled={}, affects_bit_perfect={}]",
                    info.name, info.id, info.version, info.enabled, info.affects_bit_perfect
                );
            }
            PluginAction::InstallReference { id } => {
                let info = client.install_reference_plugin(&id).await?;
                println!(
                    "Installed reference plugin '{}' ({}) v{}",
                    info.name, info.id, info.version
                );
            }
            PluginAction::Enable {
                id,
                allow_non_bit_perfect,
            } => {
                let info = client.enable_plugin(&id, allow_non_bit_perfect).await?;
                println!("Enabled plugin '{}' ({})", info.name, info.id);
            }
            PluginAction::Disable { id } => {
                let info = client.disable_plugin(&id).await?;
                println!("Disabled plugin '{}' ({})", info.name, info.id);
            }
            PluginAction::Remove { id } => {
                client.uninstall_plugin(&id).await?;
                println!("Uninstalled plugin '{id}'");
            }
            PluginAction::BitPerfect { mode } => {
                let enabled = match mode.to_ascii_lowercase().as_str() {
                    "on" | "true" | "1" | "enable" => true,
                    "off" | "false" | "0" | "disable" => false,
                    other => {
                        return Err(format!(
                            "invalid mode '{other}': use 'on' or 'off'"
                        )
                        .into());
                    }
                };
                let resp = client.set_bit_perfect_mode(enabled).await?;
                println!(
                    "Bit-Perfect Mode: {}",
                    if resp.strict_bit_perfect_mode {
                        "ON"
                    } else {
                        "OFF"
                    }
                );
                if !resp.disabled_plugin_names.is_empty() {
                    println!(
                        "Disabled signal-modifying plugins: {}",
                        resp.disabled_plugin_names.join(", ")
                    );
                }
            }
            PluginAction::TestSource { id } => {
                let res = client.test_plugin_source(&id).await?;
                let clean_msg = resonance_core::sanitize_user_error(&res.message);
                println!(
                    "Source test ({id}): ok={} | {}{}",
                    res.ok,
                    clean_msg,
                    res.account
                        .map(|a| format!(" (account: {a})"))
                        .unwrap_or_default()
                );
            }
            PluginAction::SyncSource { id, mode } => {
                let sync_mode = match mode.to_ascii_lowercase().as_str() {
                    "incremental" | "update" => resonance_core::PluginSourceSyncMode::Incremental,
                    "full" | "resync" => resonance_core::PluginSourceSyncMode::Full,
                    other => {
                        return Err(format!(
                            "invalid --mode '{other}' (expected 'incremental' or 'full')"
                        )
                        .into());
                    }
                };
                let rep = client.sync_plugin_source_with_mode(&id, sync_mode).await?;
                println!(
                    "{} '{}' ({:?}): {} new, {} updated, {} unchanged, {} removed ({} albums / {} artists) in {} ms",
                    if rep.cancelled { "Stopped sync for" } else { "Synced" },
                    rep.plugin_name,
                    rep.mode,
                    rep.new_tracks,
                    rep.updated_tracks,
                    rep.skipped_tracks,
                    rep.removed_tracks,
                    rep.synced_albums,
                    rep.synced_artists,
                    rep.duration_ms
                );
            }
            PluginAction::SyncStatus { id } => {
                let st = client.get_plugin_source_sync_status(&id).await?;
                println!(
                    "Sync status ({}): {:?} | mode={:?} | pages={} | scanned={} | new={} | updated={} | unchanged={} | removed={} | elapsed={} ms{}",
                    st.plugin_name,
                    st.state,
                    st.mode,
                    st.pages_fetched,
                    st.tracks_scanned,
                    st.new_tracks,
                    st.updated_tracks,
                    st.skipped_tracks,
                    st.removed_tracks,
                    st.elapsed_ms,
                    st.current_item
                        .as_deref()
                        .map(|item| format!(" | current={item}"))
                        .unwrap_or_default()
                );
            }
            PluginAction::StopSync { id } => {
                let st = client.stop_plugin_source_sync(&id).await?;
                println!(
                    "Stop sync ({}): state={:?} ({} scanned, {} new)",
                    st.plugin_name, st.state, st.tracks_scanned, st.new_tracks
                );
            }
            PluginAction::DiscoverRenderers { id } => {
                let devs = client.discover_plugin_renderers(&id).await?;
                println!("Discovered {} device(s) from plugin '{id}':", devs.len());
                for d in devs {
                    println!("  - {} ({}) @ {}", d.name, d.id, d.address);
                }
            }
            PluginAction::ZoneDsp { zone_id } => {
                let st = client.get_zone_dsp(&zone_id).await?;
                println!(
                    "Zone '{}' DSP: Bit-Perfect Mode = {} | Effective Signal Path = {}",
                    st.zone_id,
                    if st.bit_perfect_mode { "ON" } else { "OFF" },
                    if st.signal_path_bit_perfect {
                        "BIT-PERFECT"
                    } else {
                        "ENHANCED"
                    }
                );
                if let Some(tel) = st.telemetry {
                    println!(
                        "  Engine Telemetry: {:.1}x real-time | Peak: {:.1} dBFS | Clipped: {}",
                        tel.processing_speed_x, tel.peak_dbfs, tel.clipped_samples
                    );
                }
                if st.instances.is_empty() {
                    println!("  (no per-zone DSP filters configured)");
                } else {
                    for inst in st.instances {
                        println!(
                            "  [{}] #{} {} ({}) — {} | plugin={}",
                            if inst.enabled { "ON " } else { "OFF" },
                            inst.position + 1,
                            inst.label,
                            inst.instance_id,
                            if inst.uploaded_blobs.is_empty() {
                                "no files".to_string()
                            } else {
                                inst.uploaded_blobs
                                    .iter()
                                    .map(|b| format!("{}={} ({} B)", b.key, b.filename, b.byte_len))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            },
                            inst.plugin_id
                        );
                    }
                }
            }
            PluginAction::ZoneBitPerfect { zone_id, mode } => {
                let enabled = match mode.to_ascii_lowercase().as_str() {
                    "on" | "true" | "1" | "enable" => true,
                    "off" | "false" | "0" | "disable" => false,
                    other => {
                        return Err(format!("invalid mode '{other}': use 'on' or 'off'").into());
                    }
                };
                let st = client.set_zone_dsp_bit_perfect(&zone_id, enabled).await?;
                println!(
                    "Zone '{}' Bit-Perfect Mode: {} (signal path bit-perfect: {})",
                    st.zone_id,
                    if st.bit_perfect_mode { "ON" } else { "OFF" },
                    st.signal_path_bit_perfect
                );
            }
            PluginAction::ZoneAdd {
                zone_id,
                plugin_id,
                label,
                allow_non_bit_perfect,
            } => {
                let st = client
                    .add_zone_dsp_instance(
                        &zone_id,
                        resonance_core::AddZoneDspInstanceRequest {
                            plugin_id,
                            label,
                            enabled: true,
                            settings: serde_json::Map::new(),
                            allow_non_bit_perfect,
                        },
                    )
                    .await?;
                println!(
                    "Zone '{}' now has {} DSP filter instance(s) (bit-perfect={})",
                    st.zone_id,
                    st.instances.len(),
                    st.signal_path_bit_perfect
                );
            }
            PluginAction::ZoneToggle {
                zone_id,
                instance_id,
                mode,
                allow_non_bit_perfect,
            } => {
                let enabled = match mode.to_ascii_lowercase().as_str() {
                    "on" | "true" | "1" | "enable" => true,
                    "off" | "false" | "0" | "disable" => false,
                    other => {
                        return Err(format!("invalid mode '{other}': use 'on' or 'off'").into());
                    }
                };
                let st = client
                    .update_zone_dsp_instance(
                        &zone_id,
                        &instance_id,
                        resonance_core::UpdateZoneDspInstanceRequest {
                            enabled: Some(enabled),
                            allow_non_bit_perfect,
                            ..Default::default()
                        },
                    )
                    .await?;
                println!(
                    "Updated filter '{}' on zone '{}' (bit-perfect={})",
                    instance_id, st.zone_id, st.signal_path_bit_perfect
                );
            }
            PluginAction::ZoneRemove {
                zone_id,
                instance_id,
            } => {
                let st = client
                    .remove_zone_dsp_instance(&zone_id, &instance_id)
                    .await?;
                println!(
                    "Removed filter '{}' from zone '{}' ({} remaining)",
                    instance_id,
                    st.zone_id,
                    st.instances.len()
                );
            }
            PluginAction::ZoneUploadFile {
                zone_id,
                instance_id,
                key,
                file_path,
            } => {
                let path = std::path::Path::new(&file_path);
                let bytes = std::fs::read(path)?;
                let filename = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("filter.wav");
                let info = client
                    .upload_zone_dsp_blob(&zone_id, &instance_id, &key, filename, &bytes)
                    .await?;
                println!(
                    "Uploaded '{}' ({} bytes) to zone '{}' filter '{}' setting '{}'",
                    info.filename, info.byte_len, zone_id, instance_id, info.key
                );
            }
            PluginAction::ZoneUiAction {
                zone_id,
                instance_id,
                action_id,
                text,
                file,
            } => {
                let input_text = match (text, file) {
                    (Some(t), _) => Some(t),
                    (None, Some(path)) => Some(std::fs::read_to_string(&path)?),
                    (None, None) => None,
                };
                let resp = client
                    .execute_zone_dsp_ui_action(
                        &zone_id,
                        &instance_id,
                        resonance_core::PluginUiActionRequest {
                            action_id,
                            input_text,
                        },
                    )
                    .await?;
                println!(
                    "[{}] {}",
                    if resp.ok { "OK" } else { "ERROR" },
                    resp.message
                );
            }
            PluginAction::Pack { dir, output } => {
                let pkg = resonance_plugins::pack_plugin_directory(
                    std::path::Path::new(&dir),
                    std::path::Path::new(&output),
                )?;
                println!(
                    "Packed {} v{} -> {} ({} bytes, blake3={})",
                    pkg.manifest.id,
                    pkg.manifest.version,
                    output,
                    pkg.archive_bytes.len(),
                    pkg.digest_blake3
                );
            }
        },
        Commands::Playlist { action } => match action {
            PlaylistAction::List => {
                let playlists = client.list_playlists().await?;
                if playlists.is_empty() {
                    println!("No playlists found.");
                } else {
                    for pl in playlists {
                        let src = pl
                            .source
                            .as_deref()
                            .map(|s| format!(" [{s}]"))
                            .unwrap_or_default();
                        println!(
                            "{} | {} ({} tracks, {}){}",
                            pl.id,
                            pl.name,
                            pl.track_count,
                            pl.format_duration(),
                            src
                        );
                    }
                }
            }
            PlaylistAction::Show { id } => {
                let detail = client.get_playlist(&id).await?;
                println!(
                    "{} ({} tracks, {})",
                    detail.playlist.name,
                    detail.playlist.track_count,
                    detail.playlist.format_duration()
                );
                if let Some(desc) = detail.playlist.description {
                    println!("  {desc}");
                }
                for (idx, item) in detail.items.iter().enumerate() {
                    println!(
                        "  {:>2}. {} — {} [{}] ({}) (item_id={})",
                        idx + 1,
                        item.track.title,
                        item.track.artist_name.as_deref().unwrap_or("Unknown Artist"),
                        item.track.source_label(),
                        item.track.format_badge(),
                        item.item_id
                    );
                }
            }
            PlaylistAction::Create {
                name,
                description,
                tracks,
            } => {
                let pl = client
                    .create_playlist(resonance_core::CreatePlaylistRequest {
                        name,
                        description,
                        track_ids: tracks,
                    })
                    .await?;
                println!(
                    "Created playlist '{}' (id={}, {} tracks)",
                    pl.name, pl.id, pl.track_count
                );
            }
            PlaylistAction::Update {
                id,
                name,
                description,
            } => {
                let pl = client
                    .update_playlist(
                        &id,
                        resonance_core::UpdatePlaylistRequest { name, description },
                    )
                    .await?;
                println!("Updated playlist '{}' (id={})", pl.name, pl.id);
            }
            PlaylistAction::Delete { id } => {
                client.delete_playlist(&id).await?;
                println!("Deleted playlist {id}");
            }
            PlaylistAction::Add {
                id,
                tracks,
                album,
                from_zone,
            } => {
                let detail = client
                    .add_playlist_tracks(
                        &id,
                        resonance_core::AddPlaylistTracksRequest {
                            track_ids: tracks,
                            album_id: album,
                            from_zone_id: from_zone,
                            position: None,
                        },
                    )
                    .await?;
                println!(
                    "Playlist '{}' now has {} tracks.",
                    detail.playlist.name, detail.playlist.track_count
                );
            }
            PlaylistAction::RemoveItem { id, item_id } => {
                let detail = client.remove_playlist_item(&id, &item_id).await?;
                println!(
                    "Removed item; playlist '{}' now has {} tracks.",
                    detail.playlist.name, detail.playlist.track_count
                );
            }
            PlaylistAction::Play {
                zone_id,
                playlist_id,
                start,
                shuffle,
            } => {
                let sp = client
                    .play_playlist(&zone_id, &playlist_id, start, shuffle)
                    .await?;
                println!("Playing playlist on {zone_id}: {}", sp.summary());
            }
            PlaylistAction::ExportM3u { id, output } => {
                let m3u = client.export_playlist_m3u8(&id).await?;
                if let Some(path) = output {
                    std::fs::write(&path, m3u)?;
                    println!("Exported M3U8 playlist to {path}");
                } else {
                    print!("{m3u}");
                }
            }
            PlaylistAction::ImportM3u {
                file,
                name,
                playlist_id,
            } => {
                let content = std::fs::read_to_string(&file)?;
                let report = client
                    .import_m3u_playlist(resonance_core::ImportM3uPlaylistRequest {
                        name,
                        description: None,
                        content,
                        playlist_id,
                    })
                    .await?;
                println!(
                    "Imported '{}' (id={}): {} matched, {} unmatched",
                    report.playlist.name,
                    report.playlist.id,
                    report.imported_tracks,
                    report.skipped_entries
                );
                for miss in report.unmatched_entries {
                    println!("  unmatched: {miss}");
                }
            }
            PlaylistAction::ListPlugin { plugin_id } => {
                let list = client.list_plugin_source_playlists(&plugin_id).await?;
                if list.is_empty() {
                    println!("No playlists found on plugin {plugin_id}.");
                } else {
                    for p in list {
                        println!("{} | {} ({} tracks)", p.external_id, p.name, p.track_count);
                    }
                }
            }
            PlaylistAction::ImportPlugin {
                plugin_id,
                external_id,
                name,
                playlist_id,
            } => {
                let report = client
                    .import_plugin_source_playlist(
                        &plugin_id,
                        resonance_core::ImportRemotePlaylistRequest {
                            external_id,
                            name,
                            playlist_id,
                        },
                    )
                    .await?;
                println!(
                    "Imported plugin playlist '{}' (id={}): {} tracks",
                    report.playlist.name, report.playlist.id, report.imported_tracks
                );
            }
        },
        Commands::SmartDiscover { action } => match action {
            SmartDiscoverAction::Show { lens, limit, seed } => {
                let parsed = resonance_core::DiscoverLens::from_str_opt(&lens)
                    .unwrap_or(resonance_core::DiscoverLens::HiddenGems);
                let ov = client.get_discover(parsed, Some(limit), seed, None).await?;
                println!("=== {} (seed {}) ===", ov.mix.title, ov.seed);
                println!("{}\n", ov.mix.description);
                for (i, pick) in ov.mix.tracks.iter().enumerate() {
                    let artist = pick.track.artist_name.as_deref().unwrap_or("Unknown");
                    let reasons = pick.reasons.join(" · ");
                    println!("{:2}. {} — {}  [{}]", i + 1, pick.track.title, artist, reasons);
                }
                if !ov.forgotten_albums.is_empty() {
                    println!("\nForgotten Albums:");
                    for a in ov.forgotten_albums.iter().take(5) {
                        println!(
                            "  - {} ({}) — {}",
                            a.album.title,
                            a.album.album_artist_name.as_deref().unwrap_or("Unknown"),
                            a.reasons.join(" · ")
                        );
                    }
                }
            }
            SmartDiscoverAction::Settings => {
                let cfg = client.get_discover_config().await?;
                println!(
                    "ListenBrainz similarity (opt-in): {}\nLocal audio analysis: {}\nAnalyze on import: {}\nForgotten threshold: {} days",
                    cfg.enable_listenbrainz_similarity,
                    cfg.enable_audio_analysis,
                    cfg.analyze_on_import,
                    cfg.forgotten_days_threshold
                );
            }
            SmartDiscoverAction::SetSettings {
                listenbrainz,
                audio_analysis,
                analyze_on_import,
                forgotten_days,
            } => {
                let mut cfg = client.get_discover_config().await?;
                if let Some(v) = listenbrainz {
                    cfg.enable_listenbrainz_similarity = v;
                }
                if let Some(v) = audio_analysis {
                    cfg.enable_audio_analysis = v;
                }
                if let Some(v) = analyze_on_import {
                    cfg.analyze_on_import = v;
                }
                if let Some(v) = forgotten_days {
                    cfg.forgotten_days_threshold = v;
                }
                let saved = client.update_discover_config(&cfg).await?;
                println!(
                    "Updated discover settings: audio_analysis={}, analyze_on_import={}, listenbrainz_similarity={}, forgotten_days={}",
                    saved.enable_audio_analysis,
                    saved.analyze_on_import,
                    saved.enable_listenbrainz_similarity,
                    saved.forgotten_days_threshold
                );
            }
            SmartDiscoverAction::Analyze { force } => {
                let report = client.trigger_audio_analysis(force, None).await?;
                println!(
                    "Audio analysis finished in {} ms: {} analyzed, {} cached, {} remote skipped, {} failed",
                    report.duration_ms,
                    report.analyzed_tracks,
                    report.skipped_cached,
                    report.skipped_remote,
                    report.failed_tracks
                );
            }
        },
        Commands::FactoryReset {
            yes,
            server_only,
            local_only,
        } => {
            if server_only && local_only {
                return Err(
                    "--server-only and --local-only cannot be used together".into(),
                );
            }

            let scope = if server_only {
                format!("Resonance server at {}", cli.server)
            } else if local_only {
                "local Resonance configuration and data".to_string()
            } else {
                format!("Resonance server ({}) and local configuration", cli.server)
            };

            if !yes && !resonance_core::prompt_factory_reset_confirmation(&scope)? {
                println!("Factory reset canceled. Nothing was modified.");
                return Ok(());
            }

            let config_dir = resonance_core::default_resonance_config_dir();
            let data_dir = resonance_core::default_resonance_data_dir();

            if local_only {
                let local_report =
                    resonance_core::perform_local_factory_reset(&config_dir, &data_dir, None)?;
                println!(
                    "Local factory reset complete ({} path(s) removed).",
                    local_report.removed_paths.len()
                );
                for path in &local_report.removed_paths {
                    println!("  removed: {path}");
                }
                for skipped in &local_report.skipped_mounted_paths {
                    println!("  skipped active/non-empty mount: {skipped}");
                }
            } else {
                match client.factory_reset().await {
                    Ok(report) => {
                        println!(
                            "Server factory reset complete: {} tracks cleared, {} playlists removed, {} plugins uninstalled, {} NAS shares removed, {} artwork files cleared.",
                            report.cleared_tracks,
                            report.cleared_playlists,
                            report.uninstalled_plugins,
                            report.unmounted_shares,
                            report.removed_artwork_files
                        );
                        if !server_only {
                            let local_report =
                                resonance_core::perform_local_client_reset(&config_dir)?;
                            println!(
                                "Local GUI configuration reset ({} path(s) removed).",
                                local_report.removed_paths.len()
                            );
                            for path in &local_report.removed_paths {
                                println!("  removed: {path}");
                            }
                        }
                    }
                    Err(err) if server_only => {
                        let clean = resonance_core::sanitize_user_error(&err.to_string());
                        return Err(format!("Failed to reset server {}: {clean}", cli.server).into());
                    }
                    Err(err) => {
                        let clean = resonance_core::sanitize_user_error(&err.to_string());
                        eprintln!(
                            "Could not reach server at {} ({clean}); resetting local Resonance files instead.",
                            cli.server
                        );
                        let local_report = resonance_core::perform_local_factory_reset(
                            &config_dir,
                            &data_dir,
                            None,
                        )?;
                        println!(
                            "Local factory reset complete ({} path(s) removed).",
                            local_report.removed_paths.len()
                        );
                        for path in &local_report.removed_paths {
                            println!("  removed: {path}");
                        }
                        for skipped in &local_report.skipped_mounted_paths {
                            println!("  skipped active/non-empty mount: {skipped}");
                        }
                    }
                }
            }
        }
    }

    Ok(())
}

fn format_status_hint(server_url: &str) -> String {
    if server_url == "http://127.0.0.1:8765" {
        "resonance-cli status".to_string()
    } else {
        format!("resonance-cli --server {server_url} status")
    }
}

fn format_cli_status(
    server_url: &str,
    health: &serde_json::Value,
    stats: &LibraryStats,
    scan: Option<&LibraryScanStatus>,
) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let status = health
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let version = health
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let api_version = health
        .get("api_version")
        .and_then(|v| v.as_u64())
        .unwrap_or(1);
    let plugin_abi_version = health
        .get("plugin_abi_version")
        .and_then(|v| v.as_u64())
        .unwrap_or(1);
    let bit_perfect = health
        .get("bit_perfect_enforced")
        .and_then(|v| v.as_bool())
        .map(|v| if v { "enforced" } else { "modified (DSP active)" })
        .unwrap_or("unknown");
    let lan_api = health
        .get("lan_api_enabled")
        .and_then(|v| v.as_bool())
        .map(|v| if v { "enabled" } else { "disabled (loopback only)" })
        .unwrap_or("unknown");

    let _ = writeln!(out, "Server:       {server_url} ({status})");
    let _ = writeln!(
        out,
        "Version:      {version} (API v{api_version}, Plugin ABI v{plugin_abi_version})"
    );
    let _ = writeln!(out, "Bit-Perfect:  {bit_perfect}");
    let _ = writeln!(out, "LAN API:      {lan_api}");
    let _ = writeln!(
        out,
        "Library:      {} albums | {} artists | {} tracks ({} lossless, {} hi-res)",
        stats.total_albums,
        stats.total_artists,
        stats.total_tracks,
        stats.lossless_tracks,
        stats.hi_res_tracks
    );
    if stats.music_folders.is_empty() {
        let _ = writeln!(out, "Folders:      (none)");
    } else {
        let _ = writeln!(out, "Folders:      {}", stats.music_folders.join(", "));
    }

    if let Some(scan) = scan {
        if scan.scanning {
            let phase_label = match scan.phase.as_str() {
                "starting" => "starting",
                "mounting" => "mounting",
                "pruning" => "pruning",
                "stopping" => "stopping",
                _ => "scanning",
            };
            let target = scan
                .target_label
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| format!(" {s}"))
                .unwrap_or_default();
            let err_suffix = if scan.error_count > 0 {
                format!(", {} errors", scan.error_count)
            } else {
                String::new()
            };
            let _ = writeln!(
                out,
                "Scan:         {phase_label}{target} — {} files (+{} added, ~{} updated, {} skipped{err_suffix})",
                scan.scanned_files,
                scan.added_tracks,
                scan.updated_tracks,
                scan.skipped_unchanged
            );
            if let Some(cur) = scan.current_path.as_deref().filter(|s| !s.is_empty()) {
                let _ = writeln!(out, "              current: {cur}");
            }
        } else if scan.phase == "cancelled" || scan.phase == "error" {
            let _ = writeln!(out, "Scan:         {}", scan.phase);
        } else if let Some(ref last) = scan.last_report {
            let _ = writeln!(
                out,
                "Scan:         idle (last scan: {} files in {} ms, +{} added, ~{} updated, -{} removed)",
                last.scanned_files,
                last.duration_ms,
                last.added_tracks,
                last.updated_tracks,
                last.removed_tracks
            );
        } else {
            let _ = writeln!(out, "Scan:         idle");
        }
    }

    out
}

fn format_share_status(status: &resonance_core::ShareMountStatus) -> String {
    match status {
        resonance_core::ShareMountStatus::Mounted => "mounted".into(),
        resonance_core::ShareMountStatus::Unmounted => "unmounted".into(),
        resonance_core::ShareMountStatus::Error { message } => {
            format!("error: {}", resonance_core::sanitize_user_error(message))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use resonance_core::ScanReport;
    use serde_json::json;

    #[test]
    fn format_cli_status_renders_clean_output_with_lan_api_and_active_scan() {
        let health = json!({
            "status": "ok",
            "version": "0.1.0",
            "api_version": 1,
            "plugin_abi_version": 1,
            "bit_perfect_enforced": true,
            "lan_api_enabled": false,
        });
        let stats = LibraryStats {
            total_tracks: 120,
            total_albums: 12,
            total_artists: 8,
            lossless_tracks: 120,
            hi_res_tracks: 45,
            total_duration_ms: 0,
            music_folders: vec!["/srv/music".into()],
        };
        let scan = LibraryScanStatus {
            scanning: true,
            phase: "scanning".into(),
            target_label: Some("/srv/music".into()),
            scanned_files: 64,
            added_tracks: 60,
            updated_tracks: 2,
            skipped_unchanged: 2,
            error_count: 0,
            current_path: Some("/srv/music/Album/01.flac".into()),
            last_report: None,
        };

        let out = format_cli_status("http://127.0.0.1:8765", &health, &stats, Some(&scan));
        assert!(!out.contains("{\""), "must not leak raw JSON: {out}");
        assert!(out.contains("Server:       http://127.0.0.1:8765 (ok)"));
        assert!(out.contains("Version:      0.1.0 (API v1, Plugin ABI v1)"));
        assert!(out.contains("Bit-Perfect:  enforced"));
        assert!(out.contains("LAN API:      disabled (loopback only)"));
        assert!(out.contains("Folders:      /srv/music"));
        assert!(out.contains("Scan:         scanning /srv/music — 64 files (+60 added, ~2 updated, 2 skipped)"));
        assert!(out.contains("current: /srv/music/Album/01.flac"));
    }

    #[test]
    fn format_cli_status_renders_lan_enabled_and_idle_last_scan() {
        let health = json!({
            "status": "ok",
            "version": "0.1.0",
            "api_version": 1,
            "plugin_abi_version": 1,
            "bit_perfect_enforced": false,
            "lan_api_enabled": true,
        });
        let stats = LibraryStats {
            total_tracks: 10,
            total_albums: 1,
            total_artists: 1,
            lossless_tracks: 10,
            hi_res_tracks: 0,
            total_duration_ms: 0,
            music_folders: Vec::new(),
        };
        let scan = LibraryScanStatus {
            scanning: false,
            phase: "idle".into(),
            last_report: Some(ScanReport {
                scanned_files: 10,
                added_tracks: 10,
                updated_tracks: 0,
                removed_tracks: 0,
                skipped_unchanged: 0,
                errors: Vec::new(),
                suppressed_errors: 0,
                duration_ms: 215,
            }),
            ..LibraryScanStatus::default()
        };

        let out = format_cli_status("http://192.168.1.50:8765", &health, &stats, Some(&scan));
        assert!(out.contains("Bit-Perfect:  modified (DSP active)"));
        assert!(out.contains("LAN API:      enabled"));
        assert!(out.contains("Folders:      (none)"));
        assert!(out.contains("Scan:         idle (last scan: 10 files in 215 ms, +10 added, ~0 updated, -0 removed)"));
        assert_eq!(format_status_hint("http://127.0.0.1:8765"), "resonance-cli status");
        assert_eq!(
            format_status_hint("http://192.168.1.50:8765"),
            "resonance-cli --server http://192.168.1.50:8765 status"
        );
    }

    #[test]
    fn cli_parsing_and_share_status_formatter_avoid_debug_leaks() {
        let parsed = Cli::try_parse_from([
            "resonance-cli",
            "--server",
            "http://192.168.1.10:8765",
            "--token",
            "tok123",
            "albums",
            "--lossless-only",
        ])
        .unwrap();
        assert_eq!(parsed.server, "http://192.168.1.10:8765");
        assert_eq!(parsed.token.as_deref(), Some("tok123"));
        assert!(matches!(
            parsed.command,
            Commands::Albums { lossless_only: true }
        ));

        assert_eq!(
            format_share_status(&resonance_core::ShareMountStatus::Mounted),
            "mounted"
        );
        assert_eq!(
            format_share_status(&resonance_core::ShareMountStatus::Unmounted),
            "unmounted"
        );
        assert_eq!(
            format_share_status(&resonance_core::ShareMountStatus::Error {
                message: r#"{"error":"permission denied"}"#.into(),
            }),
            "error: permission denied"
        );

        let repeated = Cli::try_parse_from([
            "resonance-cli",
            "create-group",
            "--name",
            "Living Room + Studio",
            "--zone",
            "alsa:hw:1,0",
            "--zone",
            "bridge:rb-pi:alsa-hw-1,0",
        ])
        .unwrap();
        assert!(matches!(
            repeated.command,
            Commands::CreateGroup { ref name, ref zones }
                if name == "Living Room + Studio"
                    && zones == &["alsa:hw:1,0", "bridge:rb-pi:alsa-hw-1,0"]
        ));

        let multi = Cli::try_parse_from([
            "resonance-cli",
            "create-group",
            "--name",
            "Whole Home",
            "--zone",
            "z1",
            "z2",
        ])
        .unwrap();
        assert!(matches!(
            multi.command,
            Commands::CreateGroup { ref name, ref zones }
                if name == "Whole Home" && zones == &["z1", "z2"]
        ));
    }

    #[test]
    fn test_autoplay_subcommand_parses_on_and_off() {
        let on = Cli::try_parse_from(["resonance-cli", "autoplay", "alsa:hw:1,0", "on"]).unwrap();
        assert!(matches!(
            on.command,
            Commands::Autoplay { ref zone_id, ref enabled }
                if zone_id == "alsa:hw:1,0" && enabled == "on"
        ));
        let off = Cli::try_parse_from(["resonance-cli", "autoplay", "alsa:hw:1,0", "off"]).unwrap();
        assert!(matches!(
            off.command,
            Commands::Autoplay { ref zone_id, ref enabled }
                if zone_id == "alsa:hw:1,0" && enabled == "off"
        ));
    }
}

