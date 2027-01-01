//! Embeddable and standalone Resonance Core HTTP/WebSocket music server.
//!
//! Used both by the headless `resonance-server` binary (for NAS / home server / Raspberry Pi)
//! and directly in-process by the `resonance` Desktop GUI in All-in-One mode.

pub mod api;
pub mod streaming;

use async_trait::async_trait;
use axum::Router;
use axum::routing::{delete, get, post, put};
use resonance_core::{
    AutoplayRecommendationsRequest, AutoplayRecommendationsResponse, ResonanceConfig,
    ResonanceError, Result, ServerEvent, Track, ZoneKind,
};
use resonance_db::{Database, PlayEventInput};
use resonance_library::{
    DiscoverEngine, FolderWatcher, LibraryScanner, MetadataEnricher, MountDriver, NasManager,
    SystemMountDriver,
};
use resonance_playback::{
    AutoplayRecommender, PlaySessionRecord, PlaybackManager, PlaybackTelemetrySink,
    RemoteAudioFetcher, SlimProtoServer, VerifiedRemoteAudio,
};
use resonance_plugins::PluginManager;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{RwLock, broadcast, oneshot, watch};
use tracing::{info, warn};

struct PluginRemoteFetcher {
    plugins: PluginManager,
}

#[async_trait]
impl RemoteAudioFetcher for PluginRemoteFetcher {
    async fn fetch_verified_raw_bytes(&self, track: &Track) -> Result<(Vec<u8>, String)> {
        self.plugins.fetch_plugin_track_bytes(track).await
    }

    async fn fetch_verified_audio(&self, track: &Track) -> Result<(VerifiedRemoteAudio, String)> {
        let cached = self.plugins.fetch_plugin_track_file(track).await?;
        let file = cached.reopen()?;
        Ok((VerifiedRemoteAudio::File(file), cached.label().to_string()))
    }
}

struct DbTelemetrySink {
    db: Database,
    plugins: PluginManager,
}

async fn build_observer_track_payload(db: &Database, track_id: &str) -> Option<serde_json::Value> {
    let track = db.get_track(track_id).await.ok()?;
    let enrichment = db.get_track_enrichment(track_id).await.ok().flatten();
    Some(serde_json::json!({
        "id": track.id,
        "title": track.title,
        "artist": track.artist_name,
        "album": track.album_title,
        "track_number": track.track_number,
        "disc_number": track.disc_number,
        "duration_ms": track.duration_ms,
        "year": track.year,
        "genre": track.genre,
        "isrc": enrichment.as_ref().and_then(|e| e.isrc.as_deref()),
        "musicbrainz_recording_id": enrichment
            .as_ref()
            .and_then(|e| e.musicbrainz_recording_id.as_deref()),
    }))
}

#[async_trait]
impl PlaybackTelemetrySink for DbTelemetrySink {
    async fn record_play_started(&self, track_id: String, zone_id: String, started_at: i64) {
        if let Err(e) = self.db.touch_track_last_played(&track_id, started_at).await {
            warn!(error = %e, "failed to record track playback start timestamp");
        }
        if !self.plugins.list_enabled_playback_observers().is_empty()
            && let Some(track_payload) = build_observer_track_payload(&self.db, &track_id).await
        {
            self.plugins.dispatch_playback_event(
                "now_playing",
                serde_json::json!({
                    "zone_id": zone_id,
                    "started_at": started_at,
                    "track": track_payload,
                }),
            );
        }
    }

    async fn record_play_session(&self, record: PlaySessionRecord) {
        let track_id = record.track_id.clone();
        let zone_id = record.zone_id.clone();
        let started_at = record.started_at;
        let ended_at = record.ended_at;
        let listened_ms = record.listened_ms;
        let track_duration_ms = record.track_duration_ms;
        let completed = record.completed;
        let skipped_early = record.skipped_early;
        let explicit_start = record.explicit_start;

        let input = PlayEventInput {
            track_id: record.track_id,
            zone_id: Some(record.zone_id),
            started_at: record.started_at,
            ended_at: record.ended_at,
            listened_ms: record.listened_ms,
            track_duration_ms: record.track_duration_ms,
            completed: record.completed,
            skipped_early: record.skipped_early,
            explicit_start: record.explicit_start,
        };
        if let Err(e) = self.db.record_play_event(&input).await {
            warn!(error = %e, "failed to persist playback telemetry event");
        }
        if !self.plugins.list_enabled_playback_observers().is_empty()
            && let Some(track_payload) = build_observer_track_payload(&self.db, &track_id).await
        {
            self.plugins.dispatch_playback_event(
                "scrobble",
                serde_json::json!({
                    "zone_id": zone_id,
                    "started_at": started_at,
                    "ended_at": ended_at,
                    "listened_ms": listened_ms,
                    "track_duration_ms": track_duration_ms,
                    "completed": completed,
                    "skipped_early": skipped_early,
                    "explicit_start": explicit_start,
                    "track": track_payload,
                }),
            );
        }
    }
}

struct DiscoverAutoplayRecommender {
    discover: DiscoverEngine,
}

#[async_trait]
impl AutoplayRecommender for DiscoverAutoplayRecommender {
    async fn recommend_autoplay(
        &self,
        request: AutoplayRecommendationsRequest,
    ) -> Result<AutoplayRecommendationsResponse> {
        self.discover.recommend_autoplay(&request).await
    }
}

/// WebSocket Ping/Pong keepalive timing for `/api/v1/events`.
#[derive(Debug, Clone, Copy)]
pub struct WsKeepaliveConfig {
    /// Interval between server-initiated WebSocket Ping frames.
    pub ping_interval: std::time::Duration,
    /// Close the connection if no Pong or client activity arrives within this window after a Ping.
    pub pong_timeout: std::time::Duration,
}

impl Default for WsKeepaliveConfig {
    fn default() -> Self {
        Self {
            ping_interval: std::time::Duration::from_secs(30),
            pong_timeout: std::time::Duration::from_secs(60),
        }
    }
}

/// Shared runtime state accessible by all Axum API and streaming handlers.
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<RwLock<ResonanceConfig>>,
    pub db: Database,
    pub scanner: LibraryScanner,
    pub enricher: MetadataEnricher,
    pub discover: DiscoverEngine,
    pub nas: NasManager,
    pub plugins: PluginManager,
    pub playback: PlaybackManager,
    pub events: broadcast::Sender<ServerEvent>,
    pub folder_watcher: Option<FolderWatcher>,
    pub ws_keepalive: Arc<RwLock<WsKeepaliveConfig>>,
}

/// Handle to a running Resonance Core server (standalone or embedded inside Desktop GUI).
pub struct RunningServer {
    pub bound_addr: SocketAddr,
    pub advertise_base_url: String,
    pub local_api_url: String,
    pub state: AppState,
    shutdown_tx: Option<oneshot::Sender<()>>,
    bg_shutdown_tx: watch::Sender<bool>,
    bg_tasks: Vec<tokio::task::JoinHandle<()>>,
    slimproto: Option<SlimProtoServer>,
    watcher: Option<FolderWatcher>,
}

impl RunningServer {
    fn stop_all(&mut self) {
        let _ = self.bg_shutdown_tx.send(true);
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(srv) = self.slimproto.take() {
            srv.shutdown();
        }
        if let Some(w) = self.watcher.take() {
            w.shutdown();
        }
        for handle in self.bg_tasks.drain(..) {
            handle.abort();
        }
    }

    /// Gracefully shut down the HTTP server and all background tasks.
    pub fn shutdown(mut self) {
        self.stop_all();
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.stop_all();
    }
}

/// Start the Resonance Core server with the default OS mount driver (`SystemMountDriver`).
pub async fn start_server(config: ResonanceConfig) -> Result<RunningServer> {
    start_server_with_mount_driver(config, Arc::new(SystemMountDriver)).await
}

/// Start the Resonance Core server with an explicit `MountDriver` (used by tests to inject `MockMountDriver`).
pub async fn start_server_with_mount_driver(
    config: ResonanceConfig,
    mount_driver: Arc<dyn MountDriver>,
) -> Result<RunningServer> {
    let db = Database::connect(&config.server.database_path).await?;
    let (events_tx, _) = broadcast::channel::<ServerEvent>(512);

    for folder in &config.library.folders {
        let _ = db
            .add_music_folder(&folder.to_string_lossy())
            .await;
    }

    // Load any runtime-saved MetadataConfig override from SQLite, falling back to config.toml
    let effective_metadata_cfg = db
        .get_metadata_config_override()
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| config.metadata.clone());

    let effective_discover_cfg = db
        .get_discover_config_override()
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| config.discover.clone());

    let enricher = MetadataEnricher::new(db.clone(), effective_metadata_cfg, events_tx.clone());
    let discover = DiscoverEngine::new(db.clone(), effective_discover_cfg);

    let scanner = LibraryScanner::new(
        db.clone(),
        config.server.artwork_cache_dir.clone(),
        events_tx.clone(),
    )
    .with_enricher(enricher.clone())
    .with_discover(discover.clone());

    let nas = NasManager::new(
        db.clone(),
        scanner.clone(),
        mount_driver,
        config.server.mounts_dir.clone(),
        events_tx.clone(),
    );

    let plugins = PluginManager::new(db.clone(), config.plugins.clone(), events_tx.clone())
        .await?
        .with_artwork_cache_dir(config.server.artwork_cache_dir.clone());

    let bind_str = format!("{}:{}", config.server.bind_address, config.server.port);
    let listener = tokio::net::TcpListener::bind(&bind_str).await.map_err(|e| {
        ResonanceError::Network(format!("failed to bind server on {bind_str}: {e}"))
    })?;
    let bound_addr = listener.local_addr()?;

    let advertise_host = config
        .server
        .advertise_host
        .clone()
        .or_else(|| local_ip_address::local_ip().ok().map(|ip| ip.to_string()))
        .unwrap_or_else(|| "127.0.0.1".to_string());
    let advertise_base_url = format!("http://{advertise_host}:{}", bound_addr.port());
    let local_api_url = format!("http://127.0.0.1:{}", bound_addr.port());

    let playback = PlaybackManager::new(
        advertise_base_url.clone(),
        config.playback.bit_perfect_policy.clone(),
        events_tx.clone(),
    )
    .with_remote_fetcher(Arc::new(PluginRemoteFetcher {
        plugins: plugins.clone(),
    }))
    .with_dsp_pipeline(Arc::new(plugins.clone()))
    .with_telemetry_sink(Arc::new(DbTelemetrySink {
        db: db.clone(),
        plugins: plugins.clone(),
    }))
    .with_autoplay_recommender(Arc::new(DiscoverAutoplayRecommender {
        discover: discover.clone(),
    }));

    // Discover physical local hardware DACs (ALSA hw:X,Y / CoreAudio / WASAPI)
    if config.protocols.enable_local_audio {
        let local_devs = playback.refresh_local_devices().await;
        info!(count = local_devs.len(), "enumerated local bit-perfect hardware outputs");
    }

    // Restore any persisted synchronized zone groups whose members are already online
    if let Ok(saved_groups) = db.list_zone_groups().await {
        for (gid, gname, members) in saved_groups {
            let member_ids: Vec<String> = members.iter().map(|(id, _)| id.clone()).collect();
            let member_offsets_ms = members.into_iter().collect();
            let req = resonance_core::CreateZoneGroupRequest {
                name: gname,
                member_zone_ids: member_ids,
                member_offsets_ms,
            };
            match playback.create_zone_group_with_id(Some(gid.clone()), req).await {
                Ok(z) => {
                    info!(group_id = %z.id, name = %z.name, "restored persisted synchronized zone group");
                }
                Err(resonance_core::ResonanceError::ZoneNotFound(_)) => {}
                Err(err) => {
                    tracing::warn!(
                        group_id = %gid,
                        error = %err,
                        "skipping persisted zone group incompatible with hardware-synchronized grouping"
                    );
                }
            }
        }
    }

    let (bg_shutdown_tx, bg_shutdown_rx) = watch::channel(false);
    let mut bg_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();

    bg_tasks.push(playback.spawn_polling_loop_with_shutdown(bg_shutdown_rx.clone()));

    // Start SlimProto (Squeezelite) control server (TCP + UDP discovery)
    let mut slimproto_handle: Option<SlimProtoServer> = None;
    if config.protocols.enable_slimproto {
        let slim_bind = format!(
            "{}:{}",
            config.server.bind_address, config.protocols.slimproto_port
        );
        match playback
            .start_slimproto_server(&slim_bind, bound_addr.port(), true)
            .await
        {
            Ok(srv) => {
                info!(
                    addr = %srv.bound_addr(),
                    "SlimProto (Squeezelite) server enabled for Eversolo/WiiM/Volumio/piCorePlayer"
                );
                slimproto_handle = Some(srv);
            }
            Err(e) => {
                warn!(error = %e, addr = %slim_bind, "could not start SlimProto server");
            }
        }
    }

    if !config.protocols.manual_devices.is_empty() {
        let pb = playback.clone();
        let manual = config.protocols.manual_devices.clone();
        bg_tasks.push(tokio::spawn(async move {
            for uri in manual {
                match pb.add_manual_device(&uri).await {
                    Ok(dev) => info!(device = %dev.name, kind = ?dev.renderer_kind, "registered manual device from config"),
                    Err(e) => warn!(uri = %uri, error = %e, "failed to register manual device from config"),
                }
            }
        }));
    }

    // Start background multi-protocol LAN discovery loop (open UPnP/OpenHome SSDP + MPD/Bridge mDNS + enabled renderer plugins)
    let any_lan_discovery = config.protocols.enable_upnp
        || config.protocols.enable_openhome
        || config.protocols.enable_mpd
        || config.protocols.enable_resonance_bridge
        || config.plugins.enabled;
    if any_lan_discovery {
        let pb = playback.clone();
        let plg = plugins.clone();
        let proto_cfg = config.protocols.clone();
        let interval_secs = config.protocols.discovery_interval_secs.max(10);
        let mut disc_shutdown = bg_shutdown_rx.clone();
        bg_tasks.push(tokio::spawn(async move {
            loop {
                if *disc_shutdown.borrow() {
                    break;
                }
                let (builtin_res, plugin_devices) = tokio::join!(
                    pb.discover_network_devices_with_config(Duration::from_secs(3), &proto_cfg),
                    plg.discover_all_renderer_devices()
                );
                if let Err(e) = builtin_res {
                    warn!(error = %e, "LAN multi-protocol discovery sweep failed");
                }
                if *disc_shutdown.borrow() {
                    break;
                }
                let mut plugin_devs_for_probe = Vec::with_capacity(plugin_devices.len());
                for (dev, renderer) in plugin_devices {
                    if let Some(pid) = dev
                        .id
                        .strip_prefix("plugin:")
                        .and_then(|rest| rest.split(':').next())
                        && !plg.is_plugin_enabled(pid)
                    {
                        continue;
                    }
                    plugin_devs_for_probe.push(dev.clone());
                    pb.register_custom_device_and_zone(dev, renderer, ZoneKind::SingleRenderer)
                        .await;
                }
                if !plugin_devs_for_probe.is_empty() && !*disc_shutdown.borrow() {
                    let _ = pb
                        .probe_hosts_for_additional_protocols(&plugin_devs_for_probe, &proto_cfg)
                        .await;
                }
                tokio::select! {
                    _ = disc_shutdown.changed() => {
                        if *disc_shutdown.borrow() {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_secs(interval_secs)) => {}
                }
            }
        }));
    }

    // Only attach OS filesystem watchers to local folders; NAS mounts do not emit
    // remote inotify events and recursively watching them over LAN stalls startup.
    let nas_mount_points: std::collections::HashSet<std::path::PathBuf> = db
        .list_network_shares()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|s| std::path::PathBuf::from(s.share.mount_point))
        .collect();
    let mounts_root = config.server.mounts_dir.clone();
    let local_watch_folders: Vec<std::path::PathBuf> = db
        .list_music_folders()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(std::path::PathBuf::from)
        .filter(|p| !nas_mount_points.contains(p) && !p.starts_with(&mounts_root))
        .collect();

    let watcher = if config.library.watch_folders {
        scanner
            .spawn_folder_watcher(local_watch_folders, mounts_root)
            .ok()
    } else {
        None
    };

    let scan_on_startup = config.library.scan_on_startup;
    let state = AppState {
        config: Arc::new(RwLock::new(config)),
        db: db.clone(),
        scanner: scanner.clone(),
        enricher,
        discover,
        nas: nas.clone(),
        plugins,
        playback,
        events: events_tx,
        folder_watcher: watcher.clone(),
        ws_keepalive: Arc::new(RwLock::new(WsKeepaliveConfig::default())),
    };

    let router = build_router(state.clone());
    let (shutdown_tx, shutdown_rx) = oneshot::channel();

    info!(
        bound = %bound_addr,
        stream_base = %advertise_base_url,
        "Resonance Core server listening"
    );

    tokio::spawn(async move {
        let server = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
        });
        if let Err(e) = server.await {
            warn!(error = %e, "HTTP server exited with error");
        }
    });

    // Mount auto-mount NAS shares and run any startup library scan asynchronously
    // after the HTTP API is already accepting requests so UI startup stays responsive.
    bg_tasks.push(tokio::spawn(async move {
        let mounted_nas = nas.mount_auto_shares().await;
        if !mounted_nas.is_empty() {
            info!(
                count = mounted_nas.len(),
                "auto-mounted saved NAS music shares"
            );
        }

        if scan_on_startup {
            let folders: Vec<std::path::PathBuf> = db
                .list_music_folders()
                .await
                .unwrap_or_default()
                .into_iter()
                .map(std::path::PathBuf::from)
                .collect();
            if !folders.is_empty() {
                let _ = scanner.scan_folders(&folders).await;
            }
        }
    }));

    Ok(RunningServer {
        bound_addr,
        advertise_base_url,
        local_api_url,
        state,
        shutdown_tx: Some(shutdown_tx),
        bg_shutdown_tx,
        bg_tasks,
        slimproto: slimproto_handle,
        watcher,
    })
}

fn canonicalize_peer_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    }
}

fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    let host_only = if let Some(rest) = trimmed.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        trimmed.split(':').next().unwrap_or(trimmed)
    };
    matches!(
        host_only.to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1"
    )
}

fn is_loopback_origin(origin: &str) -> bool {
    let Ok(url) = url::Url::parse(origin.trim()) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some_and(is_loopback_host)
}

fn is_same_host_origin(origin: &str, host_header: Option<&str>) -> bool {
    let Some(host_hdr) = host_header.map(str::trim).filter(|h| !h.is_empty()) else {
        return false;
    };
    let Ok(url) = url::Url::parse(origin.trim()) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let Some(origin_host) = url.host_str() else {
        return false;
    };
    let origin_port = url.port_or_known_default();
    let default_port = if url.scheme() == "https" { 443 } else { 80 };
    let (hdr_host, hdr_port) = if let Some(rest) = host_hdr.strip_prefix('[') {
        let Some((h, tail)) = rest.split_once(']') else {
            return false;
        };
        let p = if tail.is_empty() {
            Some(default_port)
        } else {
            tail.strip_prefix(':').and_then(|s| s.parse::<u16>().ok())
        };
        (format!("[{h}]"), p)
    } else if let Some((h, p_str)) = host_hdr.rsplit_once(':') {
        let Ok(p) = p_str.parse::<u16>() else {
            return false;
        };
        (h.to_string(), Some(p))
    } else {
        (host_hdr.to_string(), Some(default_port))
    };
    origin_host.eq_ignore_ascii_case(&hdr_host) && origin_port == hdr_port
}

fn extract_bearer_or_query_token(req: &axum::extract::Request) -> Option<String> {
    if let Some(auth) = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        && let Some(token) = auth.strip_prefix("Bearer ").map(str::trim)
        && !token.is_empty()
    {
        return Some(token.to_string());
    }
    // Allow `?token=...` on WebSocket upgrade requests where browsers/WS clients cannot set headers.
    if req.uri().path() == "/api/v1/events"
        && let Some(q) = req.uri().query()
    {
        for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
            if k == "token" && !v.is_empty() {
                return Some(v.into_owned());
            }
        }
    }
    None
}

async fn api_security_middleware(
    axum::extract::State(state): axum::extract::State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::{Method, StatusCode, header};
    use axum::response::IntoResponse;

    let path = req.uri().path();
    let method = req.method();
    let is_lan_media = path.starts_with("/stream/")
        || (matches!(*method, Method::GET | Method::HEAD)
            && path.starts_with("/api/v1/artwork/")
            && !path.ends_with("/palette"));

    if is_lan_media {
        return next.run(req).await;
    }

    // Reject cross-origin browser requests (blocks CSRF and cross-origin WS hijacking).
    if let Some(raw_origin) = req.headers().get(header::ORIGIN) {
        let host_hdr = req.headers().get(header::HOST).and_then(|v| v.to_str().ok());
        let allowed = raw_origin.to_str().ok().is_some_and(|origin| {
            is_same_host_origin(origin, host_hdr)
                || (is_loopback_origin(origin) && host_hdr.is_none_or(is_loopback_host))
        });
        if !allowed {
            return (
                StatusCode::FORBIDDEN,
                axum::Json(resonance_core::ErrorResponse::new(
                    "forbidden_origin",
                    "cross-origin request blocked",
                )),
            )
                .into_response();
        }
    }

    let (enable_lan_api, auth_token) = {
        let cfg = state.config.read().await;
        (
            cfg.server.enable_lan_api,
            cfg.server
                .auth_token
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(ToString::to_string),
        )
    };

    if !enable_lan_api
        && let Some(ci) = req
            .extensions()
            .get::<axum::extract::ConnectInfo<SocketAddr>>()
        && !canonicalize_peer_ip(ci.0.ip()).is_loopback()
    {
        return (
            StatusCode::FORBIDDEN,
            axum::Json(resonance_core::ErrorResponse::new(
                "lan_api_disabled",
                "LAN API access is disabled (set server.enable_lan_api = true in config.toml)",
            )),
        )
            .into_response();
    }

    if let Some(expected) = auth_token
        && path != "/api/v1/health"
    {
        let provided = extract_bearer_or_query_token(&req);
        let authorized = provided
            .as_deref()
            .is_some_and(|p| blake3::hash(p.as_bytes()) == blake3::hash(expected.as_bytes()));
        if !authorized {
            return (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer")],
                axum::Json(resonance_core::ErrorResponse::new(
                    "unauthorized",
                    "missing or invalid bearer token",
                )),
            )
                .into_response();
        }
    }

    next.run(req).await
}

/// 24 MiB ceiling for base64-encoded `.rplugin` packages (up to 16 MiB raw) and convolution IR WAVs.
const LARGE_UPLOAD_BODY_LIMIT: usize = 24 * 1024 * 1024;

macro_rules! define_server_routes {
    (
        $(
            $path:literal => { $( $method:ident : $handler:expr ),+ $(,)? }
        ),* $(,)?
    ) => {
        /// Exact `(HTTP_METHOD, path)` inventory of every route mounted by `resonance-server`.
        /// Generated from the exact same table as [`build_router`] so implementation and OpenAPI
        /// specs can never drift out of sync.
        pub fn server_route_inventory() -> &'static [(&'static str, &'static str)] {
            &[
                $(
                    $( (stringify!($method), $path), )+
                )*
            ]
        }

        pub fn build_router(state: AppState) -> Router {
            let mut router = Router::new();
            $(
                let method_router = define_server_routes!(@chain $( $method : $handler ),+);
                let method_router = if matches!(
                    $path,
                    "/api/v1/plugins/install"
                        | "/api/v1/plugins/{id}/blobs/{key}"
                        | "/api/v1/zones/{id}/dsp/instances/{instance_id}/blobs/{key}"
                ) {
                    method_router.layer(axum::extract::DefaultBodyLimit::max(
                        LARGE_UPLOAD_BODY_LIMIT,
                    ))
                } else {
                    method_router
                };
                router = router.route($path, method_router);
            )*
            router
                .layer(axum::middleware::from_fn_with_state(
                    state.clone(),
                    api_security_middleware,
                ))
                .with_state(state)
        }
    };
    (@chain GET : $h:expr) => { get($h) };
    (@chain POST : $h:expr) => { post($h) };
    (@chain PUT : $h:expr) => { put($h) };
    (@chain DELETE : $h:expr) => { delete($h) };
    (@chain GET : $h1:expr, POST : $h2:expr) => { get($h1).post($h2) };
    (@chain GET : $h1:expr, DELETE : $h2:expr) => { get($h1).delete($h2) };
    (@chain POST : $h1:expr, DELETE : $h2:expr) => { post($h1).delete($h2) };
    (@chain PUT : $h1:expr, DELETE : $h2:expr) => { put($h1).delete($h2) };
    (@chain GET : $h1:expr, POST : $h2:expr, DELETE : $h3:expr) => { get($h1).post($h2).delete($h3) };
    (@chain GET : $h1:expr, PUT : $h2:expr, DELETE : $h3:expr) => { get($h1).put($h2).delete($h3) };
}

define_server_routes! {
    // Health, OpenAPI Specs & Library Stats
    "/api/v1/health" => { GET: api::health },
    "/api/v1/openapi.yaml" => { GET: api::openapi_spec },
    "/api/v1/openapi.json" => { GET: api::openapi_json },
    "/api/v1/bridge-openapi.yaml" => { GET: api::bridge_openapi_spec },
    "/api/v1/bridge-openapi.json" => { GET: api::bridge_openapi_json },
    "/api/v1/stats" => { GET: api::library_stats },
    "/api/v1/system/factory-reset" => { POST: api::factory_reset },
    // Server-Side Open Metadata & Lyrics Enrichment (LRCLIB + MusicBrainz)
    "/api/v1/settings/metadata" => { GET: api::get_metadata_config, POST: api::update_metadata_config },
    "/api/v1/metadata/enrich" => { POST: api::enrich_library },
    "/api/v1/metadata/status" => { GET: api::get_enrichment_status },
    // In-Library Discovery, Smart Mixes & Local Audio Feature Analysis
    "/api/v1/settings/discover" => { GET: api::get_discover_config, POST: api::update_discover_config },
    "/api/v1/discover" => { GET: api::get_discover },
    "/api/v1/discover/feedback" => { POST: api::submit_discover_feedback },
    "/api/v1/discover/save-playlist" => { POST: api::save_discover_playlist },
    "/api/v1/discover/analyze-audio" => { POST: api::trigger_audio_analysis },
    "/api/v1/discover/analyze-audio/status" => { GET: api::get_audio_analysis_status },
    "/api/v1/discover/autoplay-recommendations" => { POST: api::recommend_autoplay },
    // Isolated Plugin Manager & Global Bit-Perfect Mode
    "/api/v1/plugins" => { GET: api::list_plugins },
    "/api/v1/plugins/install" => { POST: api::install_plugin },
    "/api/v1/plugins/reference/{id}" => { POST: api::install_reference_plugin },
    "/api/v1/plugins/{id}" => { GET: api::get_plugin, DELETE: api::uninstall_plugin },
    "/api/v1/plugins/{id}/enable" => { POST: api::enable_plugin },
    "/api/v1/plugins/{id}/disable" => { POST: api::disable_plugin },
    "/api/v1/plugins/{id}/settings" => { PUT: api::update_plugin_settings },
    "/api/v1/plugins/{id}/blobs/{key}" => { POST: api::upload_plugin_blob },
    "/api/v1/plugins/{id}/ui/evaluate" => { POST: api::evaluate_plugin_ui },
    "/api/v1/plugins/{id}/ui/action" => { POST: api::execute_plugin_ui_action },
    "/api/v1/plugins/{id}/source/verify" => { POST: api::test_plugin_source },
    "/api/v1/plugins/{id}/source/sync" => { GET: api::get_plugin_source_sync_status, POST: api::sync_plugin_source },
    "/api/v1/plugins/{id}/source/sync/start" => { POST: api::start_plugin_source_sync },
    "/api/v1/plugins/{id}/source/sync/stop" => { POST: api::stop_plugin_source_sync },
    "/api/v1/plugins/{id}/source/search" => { GET: api::search_plugin_source },
    "/api/v1/plugins/{id}/source/playlists" => { GET: api::list_plugin_source_playlists },
    "/api/v1/plugins/{id}/source/playlists/import" => { POST: api::import_plugin_source_playlist },
    "/api/v1/plugins/{id}/renderer/discover" => { POST: api::discover_plugin_renderers },
    "/api/v1/plugins/{id}/metadata/verify" => { POST: api::test_plugin_metadata },
    "/api/v1/plugins/{id}/metadata/cache" => { DELETE: api::clear_plugin_metadata_cache },
    "/api/v1/plugins/{id}/discover/verify" => { POST: api::test_plugin_discover },
    "/api/v1/plugins/{id}/observer/verify" => { POST: api::test_plugin_observer },
    "/api/v1/playback/bit-perfect-mode" => { POST: api::set_bit_perfect_mode },
    // Music folders & scanning
    "/api/v1/folders" => { GET: api::list_folders, POST: api::add_folder },
    "/api/v1/folders/remove" => { POST: api::remove_folder },
    "/api/v1/folders/delete" => { DELETE: api::remove_folder },
    "/api/v1/scan" => { POST: api::trigger_scan },
    "/api/v1/scan/status" => { GET: api::get_scan_status },
    "/api/v1/scan/stop" => { POST: api::stop_scan },
    // NAS SMB/CIFS & NFS Network Shares
    "/api/v1/shares" => { GET: api::list_shares, POST: api::add_share },
    "/api/v1/shares/{id}" => { DELETE: api::remove_share },
    "/api/v1/shares/{id}/mount" => { POST: api::mount_share },
    "/api/v1/shares/{id}/unmount" => { POST: api::unmount_share },
    "/api/v1/shares/{id}/verify" => { POST: api::test_share },
    "/api/v1/shares/{id}/scan" => { POST: api::scan_share },
    // Server-Side Mixed-Source Playlists & M3U8 Import/Export
    "/api/v1/playlists" => { GET: api::list_playlists, POST: api::create_playlist },
    "/api/v1/playlists/import/m3u" => { POST: api::import_m3u_playlist },
    "/api/v1/playlists/{id}" => { GET: api::get_playlist, PUT: api::update_playlist, DELETE: api::delete_playlist },
    "/api/v1/playlists/{id}/tracks" => { POST: api::add_playlist_tracks },
    "/api/v1/playlists/{id}/tracks/{item_id}" => { DELETE: api::remove_playlist_item },
    "/api/v1/playlists/{id}/reorder" => { POST: api::reorder_playlist },
    "/api/v1/playlists/{id}/export.m3u8" => { GET: api::export_playlist_m3u8 },
    // Library browsing & FTS5 search
    "/api/v1/albums" => { GET: api::list_albums },
    "/api/v1/albums/recent" => { GET: api::list_recently_played_albums },
    "/api/v1/albums/{id}" => { GET: api::get_album },
    "/api/v1/artists" => { GET: api::list_artists },
    "/api/v1/artists/{id}" => { GET: api::get_artist },
    "/api/v1/artists/{id}/photo" => { GET: api::get_artist_photo },
    "/api/v1/tracks" => { GET: api::list_tracks },
    "/api/v1/tracks/{id}" => { GET: api::get_track },
    "/api/v1/tracks/{id}/played" => { POST: api::mark_track_played },
    "/api/v1/tracks/{id}/lyrics" => { GET: api::get_track_lyrics },
    "/api/v1/tracks/{id}/now-playing" => { GET: api::get_now_playing_metadata },
    "/api/v1/tracks/{id}/enrichment" => { GET: api::get_track_enrichment },
    "/api/v1/search" => { GET: api::search },
    "/api/v1/artwork/{id}" => { GET: streaming::serve_artwork },
    "/api/v1/artwork/{id}/palette" => { GET: api::get_artwork_palette },
    "/api/v1/plugin-media/{id}" => { GET: streaming::serve_plugin_media },
    // Devices & Discovery
    "/api/v1/devices" => { GET: api::list_devices },
    "/api/v1/devices/discover" => { POST: api::discover_devices },
    "/api/v1/devices/manual" => { POST: api::add_manual_device },
    // Zones, Synchronized Zone Groups, Per-Zone DSP Chains & Bit-Perfect Playback Control
    "/api/v1/zones" => { GET: api::list_zones },
    "/api/v1/zones/groups" => { POST: api::create_zone_group },
    "/api/v1/zones/groups/{id}" => { POST: api::update_zone_group, DELETE: api::disband_zone_group },
    "/api/v1/zones/groups/{id}/members/{member_id}/offset" => { POST: api::set_group_member_offset },
    "/api/v1/zones/groups/{id}/resync" => { POST: api::resync_zone_group },
    "/api/v1/zones/{id}" => { GET: api::get_zone },
    "/api/v1/zones/{id}/dsp" => { GET: api::get_zone_dsp },
    "/api/v1/zones/{id}/dsp/bit-perfect" => { POST: api::set_zone_dsp_bit_perfect },
    "/api/v1/zones/{id}/dsp/instances" => { POST: api::add_zone_dsp_instance },
    "/api/v1/zones/{id}/dsp/instances/{instance_id}" => { PUT: api::update_zone_dsp_instance, DELETE: api::remove_zone_dsp_instance },
    "/api/v1/zones/{id}/dsp/instances/{instance_id}/blobs/{key}" => { POST: api::upload_zone_dsp_blob },
    "/api/v1/zones/{id}/dsp/instances/{instance_id}/ui/evaluate" => { POST: api::evaluate_zone_dsp_ui },
    "/api/v1/zones/{id}/dsp/instances/{instance_id}/ui/action" => { POST: api::execute_zone_dsp_ui_action },
    "/api/v1/zones/{id}/dsp/reorder" => { POST: api::reorder_zone_dsp },
    "/api/v1/zones/{id}/meters" => { GET: api::get_zone_meters },
    "/api/v1/zones/{id}/queue" => { GET: api::get_queue, POST: api::enqueue_tracks, DELETE: api::clear_queue },
    "/api/v1/zones/{id}/play" => { POST: api::play_tracks },
    "/api/v1/zones/{id}/play-album" => { POST: api::play_album },
    "/api/v1/zones/{id}/play-playlist" => { POST: api::play_playlist },
    "/api/v1/zones/{id}/jump" => { POST: api::jump_queue_index },
    "/api/v1/zones/{id}/pause" => { POST: api::pause },
    "/api/v1/zones/{id}/resume" => { POST: api::resume },
    "/api/v1/zones/{id}/stop" => { POST: api::stop },
    "/api/v1/zones/{id}/next" => { POST: api::next_track },
    "/api/v1/zones/{id}/previous" => { POST: api::previous_track },
    "/api/v1/zones/{id}/seek" => { POST: api::seek },
    "/api/v1/zones/{id}/volume" => { POST: api::set_volume },
    "/api/v1/zones/{id}/mute" => { POST: api::set_mute },
    "/api/v1/zones/{id}/repeat" => { POST: api::set_repeat },
    "/api/v1/zones/{id}/shuffle" => { POST: api::set_shuffle },
    "/api/v1/zones/{id}/autoplay" => { POST: api::set_autoplay },
    // Real-time WebSocket event stream
    "/api/v1/events" => { GET: api::ws_events },
    // Bit-Perfect & Optional Plugin-DSP HTTP Audio Streaming Endpoints
    "/stream/track/{id_with_ext}" => { GET: streaming::stream_raw_track },
    "/stream/track/{id}/lossless.wav" => { GET: streaming::stream_lossless_wav },
    "/stream/track/{id}/dsp.wav" => { GET: streaming::stream_dsp_wav },
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;

    #[test]
    fn test_is_same_host_origin_ipv6_portless_and_peer_canonicalization() {
        assert!(is_same_host_origin("http://[::1]", Some("[::1]")));
        assert!(is_same_host_origin("http://[::1]:80", Some("[::1]")));
        assert!(is_same_host_origin("https://[::1]", Some("[::1]")));
        assert!(!is_same_host_origin("http://[::1]:8765", Some("[::1]")));
        assert!(!is_same_host_origin("http://[::1]:9999", Some("[::1]:8765")));
        assert!(is_same_host_origin("http://[::1]:8765", Some("[::1]:8765")));

        let mapped_loopback: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        assert!(canonicalize_peer_ip(mapped_loopback).is_loopback());
        let mapped_lan: IpAddr = "::ffff:192.168.1.44".parse().unwrap();
        assert!(!canonicalize_peer_ip(mapped_lan).is_loopback());
    }

    #[tokio::test]
    async fn test_api_security_middleware_blocks_non_loopback_when_lan_api_disabled() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = ResonanceConfig::default();
        cfg.server.bind_address = "127.0.0.1".into();
        cfg.server.port = 0;
        cfg.server.enable_lan_api = false;
        cfg.server.database_path = tmp.path().join("lan_gate.db");
        cfg.server.artwork_cache_dir = tmp.path().join("art");
        cfg.plugins.plugins_dir = tmp.path().join("plugins");
        cfg.library.watch_folders = false;
        cfg.library.scan_on_startup = false;
        cfg.protocols.enable_local_audio = false;
        cfg.protocols.enable_upnp = false;
        cfg.protocols.enable_openhome = false;
        cfg.protocols.enable_slimproto = false;
        cfg.protocols.enable_mpd = false;
        cfg.protocols.enable_resonance_bridge = false;

        let running = start_server(cfg).await.unwrap();
        let state = running.state.clone();

        // Mount the exact production router behind a test middleware that injects a LAN peer IP.
        let inject_lan_peer = axum::middleware::from_fn(
            |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
                req.extensions_mut()
                    .insert(axum::extract::ConnectInfo::<SocketAddr>(
                        "192.168.1.99:54321".parse().unwrap(),
                    ));
                next.run(req).await
            },
        );
        let app = build_router(state).layer(inject_lan_peer);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let http = reqwest::Client::new();
        let base = format!("http://{addr}");

        let stats_resp = http.get(format!("{base}/api/v1/stats")).send().await.unwrap();
        assert_eq!(stats_resp.status(), StatusCode::FORBIDDEN);
        let stats_body: serde_json::Value = stats_resp.json().await.unwrap();
        assert_eq!(stats_body["code"], "lan_api_disabled");

        // Artwork palette is a control/metadata JSON route and must be blocked when LAN API is off.
        let pal_resp = http
            .get(format!("{base}/api/v1/artwork/missing-art/palette"))
            .send()
            .await
            .unwrap();
        assert_eq!(pal_resp.status(), StatusCode::FORBIDDEN);
        let pal_body: serde_json::Value = pal_resp.json().await.unwrap();
        assert_eq!(pal_body["code"], "lan_api_disabled");

        // Raw artwork image remains reachable on the LAN for renderers (404 missing, not 403).
        let art_resp = http
            .get(format!("{base}/api/v1/artwork/missing-art"))
            .send()
            .await
            .unwrap();
        assert_eq!(art_resp.status(), StatusCode::NOT_FOUND);

        srv.abort();
        running.shutdown();
    }
}

