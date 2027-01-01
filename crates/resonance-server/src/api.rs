//! REST API and WebSocket event endpoints for Resonance Core.

use axum::Json;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use resonance_core::{
    AddPlaylistTracksRequest, AddZoneDspInstanceRequest, Album, AlbumDetail, Artist, ArtistDetail,
    ArtistPhotoResponse, ArtworkPalette, AudioAnalysisReport, AudioAnalysisStatus, AudioCodec,
    AudioMeterSnapshot, AutoplayRecommendationsRequest, AutoplayRecommendationsResponse,
    BitPerfectModeRequest, BitPerfectModeResponse, CreateNetworkShareRequest,
    CreatePlaylistRequest, CreateZoneGroupRequest, DiscoverConfig, DiscoverFeedbackRequest,
    DiscoverLens, DiscoverOverview, DiscoveredDevice, EditorialImage, EditorialSection,
    EnablePluginRequest, EnrichLibraryRequest, EnrichmentReport, EnrichmentStatus, ErrorResponse,
    FactoryResetReport, FactoryResetRequest, FocusFilter, ImportM3uPlaylistRequest,
    ImportRemotePlaylistRequest, InstallPluginRequest, LibraryStats, LyricsProviderEntry,
    LyricsProviderInfo, MetadataConfig, NetworkShare, NowPlayingMetadata, PaginatedResponse,
    Playlist, PlaylistDetail, PlaylistImportReport, PluginBlobInfo, PluginInfo,
    PluginManagerStatus, PluginSourceSearchResult, PluginSourceSyncReport,
    PluginSourceSyncRequest, PluginSourceSyncStatus, PluginSourceTestResult, PluginTrackUri,
    PluginUiActionRequest, PluginUiActionResponse, PluginUiEvaluateRequest,
    PluginUiEvaluateResponse, QueueItem, RemotePlaylistSummary, ReorderPlaylistRequest,
    ReorderZoneDspRequest, RepeatMode, ResonanceConfig, ResonanceError,
    SaveDiscoverPlaylistRequest, ScanReport, SearchResults, ServerEvent,
    SetMemberSyncOffsetRequest, ShareTestResult, SignalPath, Track, TrackEnrichmentRecord,
    TrackListeningStats, TrackLyrics, TrackLyricsResponse, UpdatePlaylistRequest,
    UpdatePluginSettingsRequest, UpdateZoneDspInstanceRequest, UpdateZoneGroupRequest,
    UploadPluginBlobRequest, Zone, ZoneDspChainStatus, ZoneKind, parse_lrc_text,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Duration;

use crate::AppState;

pub struct ApiError(pub ResonanceError);

impl From<ResonanceError> for ApiError {
    fn from(value: ResonanceError) -> Self {
        Self(value)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = match &self.0 {
            ResonanceError::BitPerfectBlocked(_) => StatusCode::UNPROCESSABLE_ENTITY,
            ResonanceError::DeviceNotFound(_)
            | ResonanceError::ZoneNotFound(_)
            | ResonanceError::TrackNotFound(_)
            | ResonanceError::AlbumNotFound(_)
            | ResonanceError::ArtistNotFound(_)
            | ResonanceError::PlaylistNotFound(_)
            | ResonanceError::PluginNotFound(_)
            | ResonanceError::NotFound(_) => StatusCode::NOT_FOUND,
            ResonanceError::InvalidArgument(_) | ResonanceError::Plugin(_) => {
                StatusCode::BAD_REQUEST
            }
            ResonanceError::Network(_) => StatusCode::BAD_GATEWAY,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let body = ErrorResponse::new(self.0.api_error_code(), self.0.to_string());
        (status, Json(body)).into_response()
    }
}

fn paginated_json<T: Serialize>(page: PaginatedResponse<T>) -> Response {
    let total_header = HeaderValue::from_str(&page.total.to_string())
        .unwrap_or_else(|_| HeaderValue::from_static("0"));
    (
        [(HeaderName::from_static("x-total-count"), total_header)],
        Json(page),
    )
        .into_response()
}

#[derive(Serialize)]
pub struct HealthResponse {
    pub status: &'static str,
    pub version: &'static str,
    pub api_version: u32,
    pub plugin_abi_version: u32,
    pub bit_perfect_enforced: bool,
    pub lan_api_enabled: bool,
}

pub async fn health(State(state): State<AppState>) -> Json<HealthResponse> {
    let lan_api_enabled = state.config.read().await.server.enable_lan_api;
    Json(HealthResponse {
        status: "ok",
        version: env!("CARGO_PKG_VERSION"),
        api_version: resonance_core::API_VERSION,
        plugin_abi_version: resonance_core::PLUGIN_ABI_VERSION,
        bit_perfect_enforced: state.plugins.status().signal_path_bit_perfect,
        lan_api_enabled,
    })
}

/// Serve the embedded OpenAPI 3.1.0 YAML specification for Resonance Core.
pub async fn openapi_spec() -> impl IntoResponse {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "application/yaml; charset=utf-8",
        )],
        include_str!("../../../docs/api/openapi.yaml"),
    )
}

/// Serve the embedded OpenAPI 3.1.0 JSON specification for Resonance Core.
pub async fn openapi_json() -> impl IntoResponse {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "application/json; charset=utf-8",
        )],
        include_str!("../../../docs/api/openapi.json"),
    )
}

/// Serve the embedded OpenAPI 3.1.0 YAML specification for Resonance Bridge endpoints.
pub async fn bridge_openapi_spec() -> impl IntoResponse {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "application/yaml; charset=utf-8",
        )],
        include_str!("../../../docs/api/bridge-openapi.yaml"),
    )
}

/// Serve the embedded OpenAPI 3.1.0 JSON specification for Resonance Bridge endpoints.
pub async fn bridge_openapi_json() -> impl IntoResponse {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "application/json; charset=utf-8",
        )],
        include_str!("../../../docs/api/bridge-openapi.json"),
    )
}

pub async fn library_stats(State(state): State<AppState>) -> Result<Json<LibraryStats>, ApiError> {
    Ok(Json(state.db.library_stats().await?))
}

pub async fn factory_reset(
    State(state): State<AppState>,
    Json(req): Json<FactoryResetRequest>,
) -> Result<Json<FactoryResetReport>, ApiError> {
    if !req.confirm {
        return Err(ApiError(ResonanceError::InvalidArgument(
            "factory reset requires explicit confirmation (confirm: true)".into(),
        )));
    }

    state.playback.factory_reset().await;

    let shares = state.nas.list_shares().await.unwrap_or_default();
    let mut unmounted_shares = 0usize;
    for s in shares {
        if state.nas.remove_share(&s.id).await.is_ok() {
            unmounted_shares += 1;
        }
    }

    let uninstalled_plugins = state.plugins.factory_reset().await?;
    let (cleared_tracks, cleared_playlists) = state.db.factory_reset().await?;

    let (artwork_dir, enable_local_audio) = {
        let cfg = state.config.read().await;
        (
            cfg.server.artwork_cache_dir.clone(),
            cfg.protocols.enable_local_audio,
        )
    };
    let removed_artwork_files =
        resonance_core::safe_clear_files_in_dir(&artwork_dir).unwrap_or(0);

    // Reset runtime settings to defaults while preserving bind/path settings for the live process.
    state.enricher.reset_in_memory_config().await;
    state.discover.reset_in_memory_config().await;
    {
        let mut cfg = state.config.write().await;
        let defaults = ResonanceConfig::default();
        cfg.library = defaults.library;
        cfg.library.folders.clear();
        cfg.playback = defaults.playback;
        cfg.protocols.manual_devices.clear();
        cfg.metadata = defaults.metadata;
        cfg.discover = defaults.discover;
        cfg.plugins.strict_bit_perfect_mode = true;
    }

    let mut removed_paths = Vec::new();
    let mut removed_config_file = false;
    let default_cfg_path = ResonanceConfig::default_config_path();
    if let Ok(meta) = std::fs::symlink_metadata(&default_cfg_path)
        && meta.is_file()
        && std::fs::remove_file(&default_cfg_path).is_ok()
    {
        removed_config_file = true;
        removed_paths.push(default_cfg_path.display().to_string());
    }
    if removed_artwork_files > 0 {
        removed_paths.push(artwork_dir.display().to_string());
    }

    if enable_local_audio {
        let _ = state.playback.refresh_local_devices().await;
    }

    Ok(Json(FactoryResetReport {
        cleared_tracks,
        cleared_playlists,
        uninstalled_plugins,
        unmounted_shares,
        removed_artwork_files,
        removed_config_file,
        removed_paths,
    }))
}

fn default_true() -> bool {
    true
}

#[derive(Serialize, Deserialize)]
pub struct FolderPayload {
    pub path: String,
    #[serde(default = "default_true")]
    pub background: bool,
}

pub async fn list_folders(State(state): State<AppState>) -> Result<Json<Vec<String>>, ApiError> {
    Ok(Json(state.db.list_music_folders().await?))
}

pub async fn add_folder(
    State(state): State<AppState>,
    Json(payload): Json<FolderPayload>,
) -> Result<Json<ScanReport>, ApiError> {
    state.db.add_music_folder(&payload.path).await?;
    if let Some(ref watcher) = state.folder_watcher {
        let mounts_root = state.config.read().await.server.mounts_dir.clone();
        let pb = PathBuf::from(&payload.path);
        if !pb.starts_with(&mounts_root) {
            watcher.watch_folder(pb);
        }
    }
    let folders: Vec<PathBuf> = state
        .db
        .list_music_folders()
        .await?
        .into_iter()
        .map(PathBuf::from)
        .collect();
    if payload.background {
        state.scanner.mark_scan_queued(payload.path.clone()).await;
        let scanner = state.scanner.clone();
        let db = state.db.clone();
        tokio::spawn(async move {
            let latest_folders: Vec<PathBuf> = db
                .list_music_folders()
                .await
                .map(|v| v.into_iter().map(PathBuf::from).collect())
                .unwrap_or(folders);
            if let Err(err) = scanner.scan_folders(&latest_folders).await {
                tracing::warn!(error = %err, "background library folder scan failed");
            }
        });
        return Ok(Json(ScanReport::default()));
    }
    let report = state.scanner.scan_folders(&folders).await?;
    Ok(Json(report))
}

pub async fn remove_folder(
    State(state): State<AppState>,
    Json(payload): Json<FolderPayload>,
) -> Result<Json<Vec<String>>, ApiError> {
    state.db.remove_music_folder(&payload.path).await?;
    if let Some(ref watcher) = state.folder_watcher {
        watcher.unwatch_folder(PathBuf::from(&payload.path));
    }
    {
        let mut cfg = state.config.write().await;
        cfg.library
            .folders
            .retain(|p| p.to_string_lossy() != payload.path);
    }
    let remaining = state.db.list_music_folders().await?;
    let removed = state
        .db
        .delete_tracks_under_prefix_excluding(&payload.path, &remaining)
        .await?;
    if removed > 0 {
        let art_dir = state.config.read().await.server.artwork_cache_dir.clone();
        let _ = state.db.prune_orphaned_artwork_files(&art_dir).await;
    }
    Ok(Json(remaining))
}

pub async fn trigger_scan(
    State(state): State<AppState>,
    payload: Option<Json<resonance_core::ScanRequest>>,
) -> Result<Json<ScanReport>, ApiError> {
    let req = payload.map(|Json(req)| req).unwrap_or_default();
    let folders: Vec<PathBuf> = state
        .db
        .list_music_folders()
        .await?
        .into_iter()
        .map(PathBuf::from)
        .collect();
    if req.background {
        let label = match folders.as_slice() {
            [] => "library".to_string(),
            [single] => single.to_string_lossy().to_string(),
            many => format!("{} folders", many.len()),
        };
        state.scanner.mark_scan_queued(label).await;
        let scanner = state.scanner.clone();
        let full = req.full;
        tokio::spawn(async move {
            if let Err(err) = scanner.scan_folders_with_options(&folders, full, true).await {
                tracing::warn!(error = %err, "background library scan failed");
            }
        });
        return Ok(Json(ScanReport::default()));
    }
    let report = state
        .scanner
        .scan_folders_with_options(&folders, req.full, true)
        .await?;
    Ok(Json(report))
}

pub async fn get_scan_status(
    State(state): State<AppState>,
) -> Result<Json<resonance_core::LibraryScanStatus>, ApiError> {
    Ok(Json(state.scanner.scan_status().await))
}

pub async fn stop_scan(
    State(state): State<AppState>,
) -> Result<Json<resonance_core::LibraryScanStatus>, ApiError> {
    Ok(Json(state.scanner.stop_scan().await))
}

// -------------------------------------------------------------------------
// Network Attached Storage (NAS: SMB/CIFS & NFS)
// -------------------------------------------------------------------------

#[derive(Serialize)]
pub struct ShareActionResponse {
    pub share: NetworkShare,
    pub scan_report: Option<ScanReport>,
}

pub async fn list_shares(State(state): State<AppState>) -> Result<Json<Vec<NetworkShare>>, ApiError> {
    Ok(Json(state.nas.list_shares().await?))
}

pub async fn add_share(
    State(state): State<AppState>,
    Json(payload): Json<CreateNetworkShareRequest>,
) -> Result<Json<ShareActionResponse>, ApiError> {
    let (share, scan_report) = state.nas.add_share(payload).await?;
    Ok(Json(ShareActionResponse { share, scan_report }))
}

pub async fn mount_share(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ShareActionResponse>, ApiError> {
    let (share, scan_report) = state.nas.mount_share(&id, true).await?;
    Ok(Json(ShareActionResponse { share, scan_report }))
}

pub async fn unmount_share(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<NetworkShare>, ApiError> {
    let share = state.nas.unmount_share(&id).await?;
    Ok(Json(share))
}

pub async fn remove_share(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    state.nas.remove_share(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn test_share(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ShareTestResult>, ApiError> {
    Ok(Json(state.nas.test_share(&id).await?))
}

pub async fn scan_share(
    State(state): State<AppState>,
    Path(id): Path<String>,
    payload: Option<Json<resonance_core::ScanRequest>>,
) -> Result<Json<ScanReport>, ApiError> {
    let full = payload.map(|Json(req)| req.full).unwrap_or(false);
    Ok(Json(state.nas.scan_share(&id, full).await?))
}

#[derive(Serialize, Deserialize, Default)]
pub struct AlbumQuery {
    pub codec: Option<String>,
    pub min_sample_rate: Option<u32>,
    pub min_bit_depth: Option<u8>,
    pub genre: Option<String>,
    pub lossless_only: Option<bool>,
    pub q: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

pub async fn list_albums(
    State(state): State<AppState>,
    Query(q): Query<AlbumQuery>,
) -> Result<Response, ApiError> {
    let limit = q.limit.unwrap_or(200).clamp(1, 2000);
    let offset = q.offset.unwrap_or(0).max(0);
    let filter = FocusFilter {
        codec: q.codec.as_deref().map(AudioCodec::from_db_str),
        min_sample_rate: q.min_sample_rate,
        min_bit_depth: q.min_bit_depth,
        genre: q.genre,
        lossless_only: q.lossless_only.unwrap_or(false),
        query: q.q,
    };
    let (items, total) = state
        .db
        .list_albums_page(Some(&filter), limit, offset)
        .await?;
    Ok(paginated_json(PaginatedResponse::new(
        items, total, limit, offset,
    )))
}

#[derive(Serialize, Deserialize)]
pub struct RecentAlbumsQuery {
    pub limit: Option<i64>,
}

pub async fn list_recently_played_albums(
    State(state): State<AppState>,
    Query(q): Query<RecentAlbumsQuery>,
) -> Result<Json<Vec<Album>>, ApiError> {
    let limit = q.limit.unwrap_or(12).clamp(1, 100);
    let albums = state.db.list_recently_played_albums(limit).await?;
    Ok(Json(albums))
}

pub async fn get_album(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<AlbumDetail>, ApiError> {
    Ok(Json(state.db.get_album_detail(&id).await?))
}

async fn attach_cached_artist_photos(state: &AppState, artists: &mut [Artist]) {
    if artists.is_empty() {
        return;
    }
    let ids: Vec<String> = artists.iter().map(|a| a.id.clone()).collect();
    let photos = state.plugins.cached_artist_photos_for(&ids).await;
    if photos.is_empty() {
        return;
    }
    for artist in artists {
        if let Some(mid) = photos.get(&artist.id) {
            artist.photo_media_id = Some(mid.clone());
        }
    }
}

pub async fn list_artists(
    State(state): State<AppState>,
    Query(p): Query<PaginationQuery>,
) -> Result<Response, ApiError> {
    let limit = p.limit.unwrap_or(200).clamp(1, 2000);
    let offset = p.offset.unwrap_or(0).max(0);
    let (mut items, total) = state.db.list_artists_page(limit, offset).await?;
    attach_cached_artist_photos(&state, &mut items).await;
    Ok(paginated_json(PaginatedResponse::new(
        items, total, limit, offset,
    )))
}

pub async fn get_artist(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ArtistDetail>, ApiError> {
    let mut detail = state.db.get_artist_detail(&id).await?;
    attach_cached_artist_photos(&state, std::slice::from_mut(&mut detail.artist)).await;
    Ok(Json(detail))
}

/// Resolve an artist/band photo from enabled metadata provider plugins (e.g. Wikipedia),
/// returning the cached/fetched `photo_media_id` alongside the local `artwork_id` fallback.
pub async fn get_artist_photo(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ArtistPhotoResponse>, ApiError> {
    let artist = state.db.get_artist(&id).await?;
    let photo_media_id = state
        .plugins
        .fetch_artist_photo(&artist.id, &artist.name, artist.musicbrainz_id.as_deref())
        .await;
    Ok(Json(ArtistPhotoResponse {
        artist_id: artist.id,
        photo_media_id,
        artwork_id: artist.artwork_id,
    }))
}

#[derive(Serialize, Deserialize, Default)]
pub struct PaginationQuery {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

pub async fn list_tracks(
    State(state): State<AppState>,
    Query(p): Query<PaginationQuery>,
) -> Result<Response, ApiError> {
    let limit = p.limit.unwrap_or(500).clamp(1, 5000);
    let offset = p.offset.unwrap_or(0).max(0);
    let (items, total) = state.db.list_tracks_page(limit, offset).await?;
    Ok(paginated_json(PaginatedResponse::new(
        items, total, limit, offset,
    )))
}

pub async fn get_track(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Track>, ApiError> {
    Ok(Json(state.db.get_track(&id).await?))
}

pub async fn mark_track_played(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    state.db.touch_track_last_played(&id, now).await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Debug, Default, Deserialize)]
pub struct TrackLyricsQuery {
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub refresh: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub struct NowPlayingQuery {
    #[serde(default)]
    pub lyrics_provider: Option<String>,
    #[serde(default)]
    pub refresh: Option<bool>,
}

async fn resolve_track_lyrics_bundle(
    state: &AppState,
    track: &Track,
    local_lyrics: Option<TrackLyrics>,
    mut track_enrich: Option<TrackEnrichmentRecord>,
    requested_provider: Option<&str>,
    refresh: bool,
) -> (TrackLyricsResponse, Option<TrackEnrichmentRecord>) {
    let meta_cfg = state.enricher.get_config().await;
    let has_local_synced = local_lyrics.as_ref().is_some_and(|l| l.synced);
    let lrclib_settled = track_enrich
        .as_ref()
        .and_then(|e| e.lrclib_status.as_deref())
        .is_some_and(|s| matches!(s, "found" | "not_found" | "local_synced"));

    let want_lrclib_lookup = meta_cfg.enable_lrclib_lyrics
        && match requested_provider {
            Some("lrclib") => !lrclib_settled || refresh,
            Some(_) => false,
            None => !has_local_synced && !lrclib_settled,
        };
    if want_lrclib_lookup
        && let Ok(updated) = state.enricher.enrich_track_lyrics_on_demand(track).await
    {
        track_enrich = updated;
    }

    let mut entries: Vec<LyricsProviderEntry> = Vec::new();
    let mut available: Vec<LyricsProviderInfo> = Vec::new();

    if let Some(ref local) = local_lyrics
        && !local.lines.is_empty()
    {
        let name = if local.source == "sidecar-lrc" {
            "Local .lrc".to_string()
        } else {
            "Embedded Tag".to_string()
        };
        available.push(LyricsProviderInfo {
            id: local.source.clone(),
            name: name.clone(),
            kind: "local".into(),
            enabled: true,
            has_lyrics: true,
            synced: local.synced,
        });
        entries.push(LyricsProviderEntry {
            provider_id: local.source.clone(),
            provider_name: name,
            synced: local.synced,
            lines: local.lines.clone(),
            attribution: None,
            source_url: None,
        });
    }

    let lrclib_entry = track_enrich.as_ref().and_then(|te| {
        let raw_lyr = te.lyrics_text.as_deref()?.trim();
        if raw_lyr.is_empty() {
            return None;
        }
        let (parsed_synced, lines) = parse_lrc_text(raw_lyr);
        if lines.is_empty() {
            return None;
        }
        Some(LyricsProviderEntry {
            provider_id: te
                .lyrics_source
                .clone()
                .unwrap_or_else(|| "lrclib".to_string()),
            provider_name: "LRCLIB".into(),
            synced: te.lyrics_synced || parsed_synced,
            lines,
            attribution: Some("LRCLIB".into()),
            source_url: Some(meta_cfg.lrclib_base_url.clone()),
        })
    });
    available.push(LyricsProviderInfo {
        id: "lrclib".into(),
        name: "LRCLIB".into(),
        kind: "builtin".into(),
        enabled: meta_cfg.enable_lrclib_lyrics,
        has_lyrics: lrclib_entry.is_some(),
        synced: lrclib_entry.as_ref().is_some_and(|e| e.synced),
    });
    if let Some(entry) = lrclib_entry {
        entries.push(entry);
    }

    let mb_rec_id = track_enrich
        .as_ref()
        .and_then(|t| t.musicbrainz_recording_id.as_deref());
    let isrc = track_enrich.as_ref().and_then(|t| t.isrc.as_deref());
    let plugin_lyrics = state
        .plugins
        .fetch_plugin_lyrics_for_track(track, mb_rec_id, isrc, None, refresh)
        .await;

    for (pid, pname, cached) in plugin_lyrics {
        if cached.unsupported {
            continue;
        }
        let parsed = cached
            .synced_lyrics
            .as_deref()
            .map(|raw| {
                let (_, lines) = parse_lrc_text(raw);
                (true, lines)
            })
            .filter(|(_, lines)| !lines.is_empty())
            .or_else(|| {
                cached.plain_lyrics.as_deref().map(|raw| {
                    let (is_synced, lines) = parse_lrc_text(raw);
                    (is_synced, lines)
                })
            })
            .filter(|(_, lines)| !lines.is_empty());

        let has_lyrics = parsed.is_some();
        let synced = parsed.as_ref().is_some_and(|(s, _)| *s);
        available.push(LyricsProviderInfo {
            id: pid.clone(),
            name: pname.clone(),
            kind: "plugin".into(),
            enabled: true,
            has_lyrics,
            synced,
        });
        if let Some((is_synced, lines)) = parsed {
            entries.push(LyricsProviderEntry {
                provider_id: pid,
                provider_name: pname,
                synced: is_synced,
                lines,
                attribution: cached.attribution,
                source_url: cached.source_url,
            });
        }
    }

    let selected_entry = if let Some(req_pid) = requested_provider {
        entries.iter().find(|e| e.provider_id == req_pid)
    } else {
        entries
            .iter()
            .find(|e| e.synced)
            .or_else(|| entries.first())
    };

    let selected_lyrics = selected_entry.map(|e| TrackLyrics {
        track_id: track.id.clone(),
        synced: e.synced,
        lines: e.lines.clone(),
        source: e.provider_id.clone(),
    });

    let response = TrackLyricsResponse {
        track_id: track.id.clone(),
        lyrics: selected_lyrics,
        providers: entries,
        available_providers: available,
    };
    (response, track_enrich)
}

/// Fetch lyrics for a track across local sources, LRCLIB, and enabled `metadata_provider` plugins.
/// Optional query parameters: `?provider=<id>` selects a specific provider, `?refresh=true` bypasses cache.
pub async fn get_track_lyrics(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<TrackLyricsQuery>,
) -> Result<Json<TrackLyricsResponse>, ApiError> {
    let track = state.db.get_track(&id).await?;
    let local_lyrics = if PluginTrackUri::is_plugin_uri(&track.file_path) {
        None
    } else {
        let track_clone = track.clone();
        tokio::task::spawn_blocking(move || {
            resonance_library::extract_local_track_lyrics_and_notes(&track_clone).0
        })
        .await
        .unwrap_or(None)
    };

    let track_enrich = state.db.get_track_enrichment(&track.id).await.ok().flatten();
    let requested = query
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let refresh = query.refresh.unwrap_or(false);
    let (bundle, _) = resolve_track_lyrics_bundle(
        &state,
        &track,
        local_lyrics,
        track_enrich,
        requested,
        refresh,
    )
    .await;
    Ok(Json(bundle))
}

/// Rich metadata for the Now Playing view: synced lyrics, dynamic color palette,
/// editorial artist biography & album notes, plugin editorial sections & galleries,
/// release credits, tracklist, and discography.
pub async fn get_now_playing_metadata(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<NowPlayingQuery>,
) -> Result<Json<NowPlayingMetadata>, ApiError> {
    let track = state.db.get_track(&id).await?;

    let album_detail = if let Some(ref album_id) = track.album_id {
        state.db.get_album_detail(album_id).await.ok()
    } else {
        None
    };

    let artwork_id = track
        .artwork_id
        .clone()
        .or_else(|| album_detail.as_ref().and_then(|d| d.album.artwork_id.clone()));

    let palette = if let Some(ref art_id) = artwork_id {
        if let Some(cached) = cached_artwork_palette(art_id) {
            cached
        } else if let Ok(Some((_, path))) = state.db.get_artwork(art_id).await
            && let Ok(bytes) = tokio::fs::read(&path).await
            && let Some(extracted) = tokio::task::spawn_blocking(move || {
                resonance_library::extract_palette_from_image_bytes(&bytes)
            })
            .await
            .ok()
            .flatten()
        {
            store_cached_artwork_palette(art_id, extracted.clone());
            extracted
        } else {
            ArtworkPalette::from_seed(
                track
                    .album_title
                    .as_deref()
                    .or(track.artist_name.as_deref())
                    .unwrap_or(&track.title),
            )
        }
    } else {
        ArtworkPalette::from_seed(
            track
                .album_title
                .as_deref()
                .or(track.artist_name.as_deref())
                .unwrap_or(&track.title),
        )
    };

    let (local_lyrics, mut artist_bio, mut album_notes, mut similar_artists) =
        if PluginTrackUri::is_plugin_uri(&track.file_path) {
            (None, None, None, Vec::new())
        } else {
            let track_clone = track.clone();
            let (lyrics, notes) = tokio::task::spawn_blocking(move || {
                resonance_library::extract_local_track_lyrics_and_notes(&track_clone)
            })
            .await
            .unwrap_or((None, None));
            (lyrics, None, notes, Vec::new())
        };

    let track_enrich = state.db.get_track_enrichment(&track.id).await.ok().flatten();
    let requested_lyrics_provider = query
        .lyrics_provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let refresh = query.refresh.unwrap_or(false);

    let (lyrics_bundle, track_enrich) = resolve_track_lyrics_bundle(
        &state,
        &track,
        local_lyrics,
        track_enrich,
        requested_lyrics_provider,
        refresh,
    )
    .await;

    let album_enrich = if let Some(ref album_id) = track.album_id {
        state.db.get_album_enrichment(album_id).await.ok().flatten()
    } else {
        None
    };
    let artist_enrich = if let Some(ref artist_id) = track.artist_id {
        state.db.get_artist_enrichment(artist_id).await.ok().flatten()
    } else {
        None
    };

    if artist_bio.is_none()
        && let Some(ref ae) = artist_enrich
    {
        artist_bio = ae.artist_bio.clone();
    }
    if album_notes.is_none()
        && let Some(ref ale) = album_enrich
    {
        album_notes = ale.album_notes.clone();
    }

    let other_albums_by_artist = if let Some(ref artist_id) = track.artist_id
        && let Ok(detail) = state.db.get_artist_detail(artist_id).await
    {
        detail
            .albums
            .into_iter()
            .filter(|a| track.album_id.as_deref() != Some(a.id.as_str()))
            .collect()
    } else {
        Vec::new()
    };

    let (album_tracks, mut record_label, mut catalog_number, mut release_date) = match album_detail
    {
        Some(detail) => (
            detail.tracks,
            detail.album.label,
            detail.album.catalog_number,
            detail.album.release_date,
        ),
        None => (
            Vec::new(),
            None,
            None,
            track.year.map(|y| y.to_string()),
        ),
    };

    if record_label.is_none() {
        record_label = album_enrich
            .as_ref()
            .and_then(|a| a.record_label.clone())
            .or_else(|| track_enrich.as_ref().and_then(|t| t.enriched_label.clone()));
    }
    if catalog_number.is_none() {
        catalog_number = album_enrich
            .as_ref()
            .and_then(|a| a.catalog_number.clone())
            .or_else(|| {
                track_enrich
                    .as_ref()
                    .and_then(|t| t.enriched_catalog_number.clone())
            });
    }
    if release_date.is_none() {
        release_date = album_enrich
            .as_ref()
            .and_then(|a| a.release_date.clone())
            .or_else(|| {
                track_enrich
                    .as_ref()
                    .and_then(|t| t.enriched_release_date.clone())
            });
    }

    let mb_artist_id = artist_enrich
        .as_ref()
        .and_then(|a| a.musicbrainz_artist_id.as_deref())
        .or_else(|| {
            track_enrich
                .as_ref()
                .and_then(|t| t.musicbrainz_artist_id.as_deref())
        });
    let mb_release_id = album_enrich
        .as_ref()
        .and_then(|a| a.musicbrainz_release_id.as_deref())
        .or_else(|| {
            track_enrich
                .as_ref()
                .and_then(|t| t.musicbrainz_release_id.as_deref())
        });

    let plugin_editorials = state
        .plugins
        .fetch_plugin_editorial_for_track(&track, mb_artist_id, mb_release_id, refresh)
        .await;

    let mut editorial_sections: Vec<EditorialSection> = Vec::new();
    let mut artist_gallery: Vec<EditorialImage> = Vec::new();

    for (_pid, _pname, ed) in plugin_editorials {
        if artist_bio.is_none() {
            artist_bio = ed.bio;
        }
        if album_notes.is_none() {
            album_notes = ed.album_notes;
        }
        if record_label.is_none() {
            record_label = ed.record_label;
        }
        if catalog_number.is_none() {
            catalog_number = ed.catalog_number;
        }
        if release_date.is_none() {
            release_date = ed.release_date;
        }
        for sim in ed.similar_artists {
            if !similar_artists.iter().any(|s: &String| s.eq_ignore_ascii_case(&sim)) {
                similar_artists.push(sim);
            }
        }
        editorial_sections.extend(ed.sections);
        for img in ed.images {
            if !artist_gallery.iter().any(|g| g.media_id == img.media_id) {
                artist_gallery.push(img);
            }
        }
    }

    Ok(Json(NowPlayingMetadata {
        track_id: track.id,
        lyrics: lyrics_bundle.lyrics,
        palette,
        album_notes,
        artist_bio,
        similar_artists,
        other_albums_by_artist,
        album_tracks,
        record_label,
        catalog_number,
        release_date,
        lyrics_providers: lyrics_bundle.available_providers,
        editorial_sections,
        artist_gallery,
    }))
}

/// Inspect cached server-side LRCLIB + MusicBrainz enrichment record for a track.
pub async fn get_track_enrichment(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Option<TrackEnrichmentRecord>>, ApiError> {
    Ok(Json(state.db.get_track_enrichment(&id).await?))
}

/// Get current server-side open metadata & lyrics enrichment settings.
pub async fn get_metadata_config(State(state): State<AppState>) -> Json<MetadataConfig> {
    Json(state.enricher.get_config().await)
}

/// Update server-side open metadata & lyrics enrichment settings (persisted in SQLite).
pub async fn update_metadata_config(
    State(state): State<AppState>,
    Json(payload): Json<MetadataConfig>,
) -> Result<Json<MetadataConfig>, ApiError> {
    let updated = state.enricher.update_config(payload).await?;
    Ok(Json(updated))
}

/// Trigger server-side LRCLIB + MusicBrainz enrichment for library tracks (or an explicit list of track IDs).
pub async fn enrich_library(
    State(state): State<AppState>,
    Json(payload): Json<EnrichLibraryRequest>,
) -> Result<Json<EnrichmentReport>, ApiError> {
    let report = if payload.track_ids.is_empty() {
        state.enricher.enrich_library(payload.force, 500).await?
    } else {
        state
            .enricher
            .enrich_track_ids(&payload.track_ids, payload.force)
            .await?
    };
    Ok(Json(report))
}

/// Live enrichment progress and active provider rate-limit cooldown status.
pub async fn get_enrichment_status(State(state): State<AppState>) -> Json<EnrichmentStatus> {
    Json(state.enricher.get_status().await)
}

const ARTWORK_PALETTE_CACHE_MAX: usize = 512;

fn artwork_palette_cache()
-> &'static std::sync::Mutex<std::collections::HashMap<String, ArtworkPalette>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, ArtworkPalette>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn cached_artwork_palette(artwork_id: &str) -> Option<ArtworkPalette> {
    artwork_palette_cache()
        .lock()
        .ok()
        .and_then(|c| c.get(artwork_id).cloned())
}

fn store_cached_artwork_palette(artwork_id: &str, palette: ArtworkPalette) {
    if let Ok(mut cache) = artwork_palette_cache().lock() {
        if cache.len() >= ARTWORK_PALETTE_CACHE_MAX && !cache.contains_key(artwork_id) {
            cache.clear();
        }
        cache.insert(artwork_id.to_string(), palette);
    }
}

/// Extract the dynamic color palette for a specific cached album artwork ID.
pub async fn get_artwork_palette(
    State(state): State<AppState>,
    Path(artwork_id): Path<String>,
) -> Result<Json<ArtworkPalette>, ApiError> {
    if let Some(cached) = cached_artwork_palette(&artwork_id) {
        return Ok(Json(cached));
    }
    let Some((_, file_path)) = state.db.get_artwork(&artwork_id).await? else {
        return Ok(Json(ArtworkPalette::default_obsidian()));
    };
    let bytes = tokio::fs::read(&file_path)
        .await
        .map_err(ResonanceError::from)?;
    let extracted = tokio::task::spawn_blocking(move || {
        resonance_library::extract_palette_from_image_bytes(&bytes)
    })
    .await
    .ok()
    .flatten();
    let palette = if let Some(p) = extracted {
        store_cached_artwork_palette(&artwork_id, p.clone());
        p
    } else {
        ArtworkPalette::default_obsidian()
    };
    Ok(Json(palette))
}

#[derive(Serialize, Deserialize)]
pub struct SearchQuery {
    pub q: String,
}

pub async fn search(
    State(state): State<AppState>,
    Query(q): Query<SearchQuery>,
) -> Result<Json<SearchResults>, ApiError> {
    let mut results = state.db.search(&q.q).await?;
    attach_cached_artist_photos(&state, &mut results.artists).await;
    Ok(Json(results))
}

// -------------------------------------------------------------------------
// Devices & Discovery
// -------------------------------------------------------------------------

pub async fn list_devices(
    State(state): State<AppState>,
    Query(p): Query<PaginationQuery>,
) -> Response {
    let devices = state.playback.list_devices().await;
    paginated_json(PaginatedResponse::from_vec(
        devices, p.limit, p.offset, 200, 2000,
    ))
}

pub async fn discover_devices(
    State(state): State<AppState>,
) -> Result<Json<Vec<DiscoveredDevice>>, ApiError> {
    let proto_cfg = state.config.read().await.protocols.clone();
    if proto_cfg.enable_local_audio {
        state.playback.refresh_local_devices().await;
    }
    let (_, plugin_devices) = tokio::join!(
        state
            .playback
            .discover_network_devices_with_config(Duration::from_secs(3), &proto_cfg),
        state.plugins.discover_all_renderer_devices()
    );
    let mut plugin_devs_for_probe = Vec::with_capacity(plugin_devices.len());
    for (dev, renderer) in plugin_devices {
        if let Some(pid) = dev
            .id
            .strip_prefix("plugin:")
            .and_then(|rest| rest.split(':').next())
            && !state.plugins.is_plugin_enabled(pid)
        {
            continue;
        }
        plugin_devs_for_probe.push(dev.clone());
        state
            .playback
            .register_custom_device_and_zone(dev, renderer, ZoneKind::SingleRenderer)
            .await;
    }
    if !plugin_devs_for_probe.is_empty() {
        let _ = state
            .playback
            .probe_hosts_for_additional_protocols(&plugin_devs_for_probe, &proto_cfg)
            .await;
    }
    Ok(Json(state.playback.list_devices().await))
}

#[derive(Serialize, Deserialize)]
pub struct ManualDevicePayload {
    pub description_url: String,
}

pub async fn add_manual_device(
    State(state): State<AppState>,
    Json(payload): Json<ManualDevicePayload>,
) -> Result<Json<DiscoveredDevice>, ApiError> {
    let dev = state
        .playback
        .add_manual_device(&payload.description_url)
        .await?;
    Ok(Json(dev))
}

// -------------------------------------------------------------------------
// Zones & Bit-Perfect Playback Control
// -------------------------------------------------------------------------

pub async fn list_zones(
    State(state): State<AppState>,
    Query(p): Query<PaginationQuery>,
) -> Response {
    let zones = state.playback.list_zones().await;
    paginated_json(PaginatedResponse::from_vec(
        zones, p.limit, p.offset, 200, 2000,
    ))
}

pub async fn create_zone_group(
    State(state): State<AppState>,
    Json(req): Json<CreateZoneGroupRequest>,
) -> Result<(StatusCode, Json<Zone>), ApiError> {
    let zone = state.playback.create_zone_group(req).await?;
    if let Ok((name, members)) = state.playback.export_group_persistence(&zone.id).await {
        let _ = state.db.save_zone_group(&zone.id, &name, &members).await;
    }
    Ok((StatusCode::CREATED, Json(zone)))
}

pub async fn update_zone_group(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateZoneGroupRequest>,
) -> Result<Json<Zone>, ApiError> {
    let zone = state.playback.update_zone_group(&id, req).await?;
    if let Ok((name, members)) = state.playback.export_group_persistence(&id).await {
        let _ = state.db.save_zone_group(&id, &name, &members).await;
    }
    Ok(Json(zone))
}

pub async fn set_group_member_offset(
    State(state): State<AppState>,
    Path((group_id, member_id)): Path<(String, String)>,
    Json(req): Json<SetMemberSyncOffsetRequest>,
) -> Result<Json<Zone>, ApiError> {
    let zone = state
        .playback
        .set_group_member_sync_offset(&group_id, &member_id, req.offset_ms)
        .await?;
    let _ = state
        .db
        .update_zone_group_member_offset(&group_id, &member_id, req.offset_ms)
        .await;
    Ok(Json(zone))
}

pub async fn resync_zone_group(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Zone>, ApiError> {
    let zone = state.playback.resync_zone_group(&id).await?;
    Ok(Json(zone))
}

pub async fn disband_zone_group(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    state.playback.disband_zone_group(&id).await?;
    let _ = state.db.delete_zone_group(&id).await;
    let _ = state.plugins.remove_zone_dsp_state(&id).await;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn get_zone(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Zone>, ApiError> {
    Ok(Json(state.playback.get_zone(&id).await?))
}

/// Passive read-only PCM metering snapshot (VU, Peak, 24-band spectrum, waveform) for a zone.
pub async fn get_zone_meters(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<AudioMeterSnapshot>, ApiError> {
    Ok(Json(state.playback.get_zone_meters(&id).await?))
}

pub async fn get_queue(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<QueueItem>>, ApiError> {
    Ok(Json(state.playback.get_queue(&id).await?))
}

#[derive(Serialize, Deserialize)]
pub struct PlayTracksPayload {
    pub track_ids: Vec<String>,
    #[serde(default)]
    pub start_index: usize,
}

async fn load_tracks_in_order(
    db: &resonance_db::Database,
    track_ids: &[String],
) -> Result<Vec<Track>, ApiError> {
    let tracks = db.get_tracks_by_ids(track_ids).await?;
    if tracks.len() != track_ids.len() {
        let found: std::collections::HashSet<&str> =
            tracks.iter().map(|t| t.id.as_str()).collect();
        if let Some(missing) = track_ids.iter().find(|id| !found.contains(id.as_str())) {
            return Err(ResonanceError::TrackNotFound(missing.clone()).into());
        }
    }
    Ok(tracks)
}

pub async fn play_tracks(
    State(state): State<AppState>,
    Path(zone_id): Path<String>,
    Json(payload): Json<PlayTracksPayload>,
) -> Result<Json<SignalPath>, ApiError> {
    let tracks = load_tracks_in_order(&state.db, &payload.track_ids).await?;
    let signal_path = state
        .playback
        .play_tracks(&zone_id, tracks, payload.start_index)
        .await?;
    Ok(Json(signal_path))
}

#[derive(Serialize, Deserialize)]
pub struct PlayAlbumPayload {
    pub album_id: String,
    #[serde(default)]
    pub start_index: usize,
}

pub async fn play_album(
    State(state): State<AppState>,
    Path(zone_id): Path<String>,
    Json(payload): Json<PlayAlbumPayload>,
) -> Result<Json<SignalPath>, ApiError> {
    let tracks = state.db.list_tracks_by_album(&payload.album_id).await?;
    let signal_path = state
        .playback
        .play_tracks(&zone_id, tracks, payload.start_index)
        .await?;
    Ok(Json(signal_path))
}

#[derive(Serialize, Deserialize)]
pub struct PlayPlaylistPayload {
    pub playlist_id: String,
    #[serde(default)]
    pub start_index: usize,
    #[serde(default)]
    pub shuffle: bool,
}

pub async fn play_playlist(
    State(state): State<AppState>,
    Path(zone_id): Path<String>,
    Json(payload): Json<PlayPlaylistPayload>,
) -> Result<Json<SignalPath>, ApiError> {
    let detail = state.db.get_playlist_detail(&payload.playlist_id).await?;
    let mut tracks: Vec<Track> = detail.items.into_iter().map(|i| i.track).collect();
    if tracks.is_empty() {
        return Err(ResonanceError::InvalidArgument(format!(
            "playlist '{}' has no tracks",
            detail.playlist.name
        ))
        .into());
    }
    let start_index = if payload.shuffle {
        let mut seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15);
        for i in (1..tracks.len()).rev() {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let j = ((seed >> 33) as usize) % (i + 1);
            tracks.swap(i, j);
        }
        0
    } else {
        payload.start_index.min(tracks.len().saturating_sub(1))
    };
    let signal_path = state
        .playback
        .play_tracks(&zone_id, tracks, start_index)
        .await?;
    Ok(Json(signal_path))
}

#[derive(Serialize, Deserialize)]
pub struct EnqueuePayload {
    pub track_ids: Vec<String>,
    #[serde(default)]
    pub play_next: bool,
}

pub async fn enqueue_tracks(
    State(state): State<AppState>,
    Path(zone_id): Path<String>,
    Json(payload): Json<EnqueuePayload>,
) -> Result<Json<Vec<QueueItem>>, ApiError> {
    let tracks = load_tracks_in_order(&state.db, &payload.track_ids).await?;
    let queue = state
        .playback
        .enqueue_tracks(&zone_id, tracks, payload.play_next)
        .await?;
    Ok(Json(queue))
}

pub async fn clear_queue(
    State(state): State<AppState>,
    Path(zone_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    state.playback.clear_queue(&zone_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, Deserialize)]
pub struct JumpPayload {
    pub index: usize,
}

pub async fn jump_queue_index(
    State(state): State<AppState>,
    Path(zone_id): Path<String>,
    Json(payload): Json<JumpPayload>,
) -> Result<Json<SignalPath>, ApiError> {
    Ok(Json(
        state
            .playback
            .start_queue_index(&zone_id, payload.index)
            .await?,
    ))
}

pub async fn pause(
    State(state): State<AppState>,
    Path(zone_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    state.playback.pause(&zone_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn resume(
    State(state): State<AppState>,
    Path(zone_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    state.playback.resume(&zone_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn stop(
    State(state): State<AppState>,
    Path(zone_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    state.playback.stop(&zone_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn next_track(
    State(state): State<AppState>,
    Path(zone_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    state.playback.next_track(&zone_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn previous_track(
    State(state): State<AppState>,
    Path(zone_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    state.playback.previous_track(&zone_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, Deserialize)]
pub struct SeekPayload {
    pub position_ms: u64,
}

pub async fn seek(
    State(state): State<AppState>,
    Path(zone_id): Path<String>,
    Json(payload): Json<SeekPayload>,
) -> Result<StatusCode, ApiError> {
    state.playback.seek(&zone_id, payload.position_ms).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, Deserialize)]
pub struct VolumePayload {
    pub volume: u8,
}

pub async fn set_volume(
    State(state): State<AppState>,
    Path(zone_id): Path<String>,
    Json(payload): Json<VolumePayload>,
) -> Result<StatusCode, ApiError> {
    state.playback.set_volume(&zone_id, payload.volume).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, Deserialize)]
pub struct MutePayload {
    pub muted: bool,
}

pub async fn set_mute(
    State(state): State<AppState>,
    Path(zone_id): Path<String>,
    Json(payload): Json<MutePayload>,
) -> Result<StatusCode, ApiError> {
    state.playback.set_mute(&zone_id, payload.muted).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, Deserialize)]
pub struct RepeatPayload {
    pub mode: RepeatMode,
}

pub async fn set_repeat(
    State(state): State<AppState>,
    Path(zone_id): Path<String>,
    Json(payload): Json<RepeatPayload>,
) -> Result<StatusCode, ApiError> {
    state
        .playback
        .set_repeat_mode(&zone_id, payload.mode)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, Deserialize)]
pub struct ShufflePayload {
    pub shuffle: bool,
}

pub async fn set_shuffle(
    State(state): State<AppState>,
    Path(zone_id): Path<String>,
    Json(payload): Json<ShufflePayload>,
) -> Result<StatusCode, ApiError> {
    state.playback.set_shuffle(&zone_id, payload.shuffle).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, Deserialize)]
pub struct AutoplayPayload {
    pub autoplay: bool,
}

pub async fn set_autoplay(
    State(state): State<AppState>,
    Path(zone_id): Path<String>,
    Json(payload): Json<AutoplayPayload>,
) -> Result<StatusCode, ApiError> {
    state
        .playback
        .set_autoplay(&zone_id, payload.autoplay)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

// -------------------------------------------------------------------------
// Isolated Plugin Manager & Global Bit-Perfect Mode
// -------------------------------------------------------------------------

pub async fn list_plugins(
    State(state): State<AppState>,
) -> Result<Json<PluginManagerStatus>, ApiError> {
    Ok(Json(state.plugins.status()))
}

pub async fn get_plugin(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<PluginInfo>, ApiError> {
    Ok(Json(state.plugins.get_plugin_info(&id)?))
}

pub async fn install_plugin(
    State(state): State<AppState>,
    connect_info: Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    Json(req): Json<InstallPluginRequest>,
) -> Result<(StatusCode, Json<PluginInfo>), ApiError> {
    let info = if let Some(b64) = req.archive_base64.as_deref() {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map_err(|e| {
                ResonanceError::InvalidArgument(format!("invalid archive_base64 payload: {e}"))
            })?;
        state
            .plugins
            .install_from_bytes(&bytes, req.enable, false)
            .await?
    } else if let Some(path) = req.file_path.as_deref() {
        if let Some(axum::Extension(axum::extract::ConnectInfo(addr))) = connect_info {
            let ip = match addr.ip() {
                std::net::IpAddr::V6(v6) => v6
                    .to_ipv4_mapped()
                    .map(std::net::IpAddr::V4)
                    .unwrap_or(std::net::IpAddr::V6(v6)),
                v4 => v4,
            };
            if !ip.is_loopback() {
                return Err(ResonanceError::InvalidArgument(
                    "remote clients must upload plugins via archive_base64 rather than server-local file_path"
                        .into(),
                )
                .into());
            }
        }
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return Err(ResonanceError::InvalidArgument(
                "file_path cannot be empty".into(),
            )
            .into());
        }
        let pb = PathBuf::from(trimmed);
        let has_rplugin_ext = pb
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("rplugin"));
        if !has_rplugin_ext {
            return Err(ResonanceError::InvalidArgument(
                "file_path must point to a .rplugin archive".into(),
            )
            .into());
        }
        state
            .plugins
            .install_from_path(&pb, req.enable, false)
            .await?
    } else {
        return Err(ResonanceError::InvalidArgument(
            "install requires either 'file_path' or 'archive_base64'".into(),
        )
        .into());
    };

    if info.enabled
        && info
            .capabilities
            .contains(&resonance_core::PluginCapability::RendererProtocol)
        && let Ok(found) = state.plugins.discover_renderer_devices(&info.id).await
        && state.plugins.is_plugin_enabled(&info.id)
    {
        for (dev, renderer) in found {
            state
                .playback
                .register_custom_device_and_zone(dev, renderer, ZoneKind::SingleRenderer)
                .await;
        }
    }

    Ok((StatusCode::CREATED, Json(info)))
}

pub async fn install_reference_plugin(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<PluginInfo>), ApiError> {
    let Some((_filename, bytes)) = resonance_plugins::build_reference_rplugin_by_id(&id)? else {
        return Err(ResonanceError::PluginNotFound(id).into());
    };
    let info = state.plugins.install_from_bytes(&bytes, false, false).await?;
    Ok((StatusCode::CREATED, Json(info)))
}

pub async fn enable_plugin(
    State(state): State<AppState>,
    Path(id): Path<String>,
    payload: Option<Json<EnablePluginRequest>>,
) -> Result<Json<PluginInfo>, ApiError> {
    let allow_non_bp = payload.map(|p| p.0.allow_non_bit_perfect).unwrap_or(false);
    let affects_dsp = state.plugins.validate_enable_plugin(&id, allow_non_bp)?;
    if affects_dsp {
        state.playback.stop_zones_for_dsp_change(None).await;
    }
    let info = state.plugins.enable_plugin(&id, allow_non_bp).await?;

    if info
        .capabilities
        .contains(&resonance_core::PluginCapability::RendererProtocol)
        && let Ok(found) = state.plugins.discover_renderer_devices(&info.id).await
        && state.plugins.is_plugin_enabled(&info.id)
    {
        for (dev, renderer) in found {
            state
                .playback
                .register_custom_device_and_zone(dev, renderer, ZoneKind::SingleRenderer)
                .await;
        }
    }

    Ok(Json(info))
}

pub async fn disable_plugin(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<PluginInfo>, ApiError> {
    let affects_dsp = state.plugins.validate_disable_plugin(&id)?;
    if affects_dsp {
        state.playback.stop_zones_for_dsp_change(None).await;
    }
    let info = state.plugins.disable_plugin(&id).await?;
    state.playback.remove_plugin_devices(&id).await;
    Ok(Json(info))
}

pub async fn uninstall_plugin(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let affects_dsp = state.plugins.validate_uninstall_plugin(&id)?;
    if affects_dsp {
        state.playback.stop_zones_for_dsp_change(None).await;
    }
    state.plugins.uninstall_plugin(&id).await?;
    state.playback.remove_plugin_devices(&id).await;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn update_plugin_settings(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdatePluginSettingsRequest>,
) -> Result<Json<PluginInfo>, ApiError> {
    let needs_stop = state
        .plugins
        .validate_update_settings_needs_stop(&id, &req)?;
    if needs_stop {
        state.playback.stop_zones_for_dsp_change(None).await;
    }
    let info = state.plugins.update_settings(&id, req).await?;
    if info.enabled
        && info
            .capabilities
            .contains(&resonance_core::PluginCapability::RendererProtocol)
    {
        let plugins = state.plugins.clone();
        let playback = state.playback.clone();
        let pid = id.clone();
        tokio::spawn(async move {
            if let Ok(found) = plugins.discover_renderer_devices(&pid).await
                && plugins.is_plugin_enabled(&pid)
            {
                for (dev, renderer) in found {
                    playback
                        .register_custom_device_and_zone(dev, renderer, ZoneKind::SingleRenderer)
                        .await;
                }
            }
        });
    }
    Ok(Json(info))
}

pub async fn test_plugin_source(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<PluginSourceTestResult>, ApiError> {
    Ok(Json(state.plugins.test_source(&id).await?))
}

pub async fn get_plugin_source_sync_status(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<PluginSourceSyncStatus>, ApiError> {
    Ok(Json(state.plugins.get_source_sync_status(&id)?))
}

pub async fn start_plugin_source_sync(
    State(state): State<AppState>,
    Path(id): Path<String>,
    payload: Option<Json<PluginSourceSyncRequest>>,
) -> Result<Json<PluginSourceSyncStatus>, ApiError> {
    let mode = payload.map(|p| p.0.mode).unwrap_or_default();
    Ok(Json(state.plugins.start_source_sync(&id, mode)?))
}

pub async fn stop_plugin_source_sync(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<PluginSourceSyncStatus>, ApiError> {
    Ok(Json(state.plugins.stop_source_sync(&id)?))
}

pub async fn sync_plugin_source(
    State(state): State<AppState>,
    Path(id): Path<String>,
    payload: Option<Json<PluginSourceSyncRequest>>,
) -> Result<Json<PluginSourceSyncReport>, ApiError> {
    let mode = payload.map(|p| p.0.mode).unwrap_or_default();
    Ok(Json(state.plugins.sync_source_with_mode(&id, mode).await?))
}

pub async fn search_plugin_source(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<SearchQuery>,
) -> Result<Json<PluginSourceSearchResult>, ApiError> {
    Ok(Json(state.plugins.search_source(&id, &q.q, 50).await?))
}

pub async fn discover_plugin_renderers(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<DiscoveredDevice>>, ApiError> {
    let found = state.plugins.discover_renderer_devices(&id).await?;
    if !state.plugins.is_plugin_enabled(&id) {
        return Ok(Json(Vec::new()));
    }
    let mut devices = Vec::with_capacity(found.len());
    for (dev, renderer) in found {
        devices.push(dev.clone());
        state
            .playback
            .register_custom_device_and_zone(dev, renderer, ZoneKind::SingleRenderer)
            .await;
    }
    Ok(Json(devices))
}

pub async fn test_plugin_metadata(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<PluginSourceTestResult>, ApiError> {
    Ok(Json(state.plugins.test_metadata_provider(&id).await?))
}

pub async fn test_plugin_discover(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<PluginSourceTestResult>, ApiError> {
    Ok(Json(state.plugins.test_discover_provider(&id).await?))
}

pub async fn test_plugin_observer(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<PluginSourceTestResult>, ApiError> {
    Ok(Json(state.plugins.test_playback_observer(&id).await?))
}

pub async fn clear_plugin_metadata_cache(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    state.plugins.clear_plugin_metadata_cache(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn set_bit_perfect_mode(
    State(state): State<AppState>,
    Json(req): Json<BitPerfectModeRequest>,
) -> Result<Json<BitPerfectModeResponse>, ApiError> {
    if state.plugins.is_strict_bit_perfect_mode() != req.enabled {
        state.playback.stop_zones_for_dsp_change(None).await;
    }
    let resp = state.plugins.set_bit_perfect_mode(req.enabled).await?;
    Ok(Json(resp))
}

pub async fn upload_plugin_blob(
    State(state): State<AppState>,
    Path((id, key)): Path<(String, String)>,
    Json(req): Json<UploadPluginBlobRequest>,
) -> Result<Json<PluginBlobInfo>, ApiError> {
    let info = state.plugins.upload_plugin_blob(&id, &key, req).await?;
    Ok(Json(info))
}

// -------------------------------------------------------------------------
// Per-Zone DSP Chains & Binary Blobs
// -------------------------------------------------------------------------

pub async fn get_zone_dsp(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ZoneDspChainStatus>, ApiError> {
    Ok(Json(state.plugins.get_zone_dsp_status(&id).await?))
}

pub async fn set_zone_dsp_bit_perfect(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<BitPerfectModeRequest>,
) -> Result<Json<ZoneDspChainStatus>, ApiError> {
    if state
        .plugins
        .zone_bit_perfect_change_affects_active_chain(&id, req.enabled)
    {
        state.playback.stop_zones_for_dsp_change(Some(&id)).await;
    }
    let status = state
        .plugins
        .set_zone_bit_perfect_mode(&id, req.enabled)
        .await?;
    Ok(Json(status))
}

pub async fn add_zone_dsp_instance(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<AddZoneDspInstanceRequest>,
) -> Result<(StatusCode, Json<ZoneDspChainStatus>), ApiError> {
    let affects_active = state.plugins.validate_add_zone_dsp_instance(&id, &req)?;
    if affects_active {
        state.playback.stop_zones_for_dsp_change(Some(&id)).await;
    }
    let status = state.plugins.add_zone_dsp_instance(&id, req).await?;
    Ok((StatusCode::CREATED, Json(status)))
}

pub async fn update_zone_dsp_instance(
    State(state): State<AppState>,
    Path((id, instance_id)): Path<(String, String)>,
    Json(req): Json<UpdateZoneDspInstanceRequest>,
) -> Result<Json<ZoneDspChainStatus>, ApiError> {
    let needs_stop = state
        .plugins
        .validate_update_zone_dsp_instance_needs_stop(&id, &instance_id, &req)
        .await?;
    if needs_stop {
        state.playback.stop_zones_for_dsp_change(Some(&id)).await;
    }
    let status = state
        .plugins
        .update_zone_dsp_instance(&id, &instance_id, req)
        .await?;
    Ok(Json(status))
}

pub async fn remove_zone_dsp_instance(
    State(state): State<AppState>,
    Path((id, instance_id)): Path<(String, String)>,
) -> Result<Json<ZoneDspChainStatus>, ApiError> {
    let needs_stop = state
        .plugins
        .validate_remove_zone_dsp_instance_needs_stop(&id, &instance_id)
        .await?;
    if needs_stop {
        state.playback.stop_zones_for_dsp_change(Some(&id)).await;
    }
    let status = state
        .plugins
        .remove_zone_dsp_instance(&id, &instance_id)
        .await?;
    Ok(Json(status))
}

pub async fn reorder_zone_dsp(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<ReorderZoneDspRequest>,
) -> Result<Json<ZoneDspChainStatus>, ApiError> {
    if state.plugins.zone_has_active_transform_dsp(&id) {
        state.playback.stop_zones_for_dsp_change(Some(&id)).await;
    }
    let status = state.plugins.reorder_zone_dsp_instances(&id, req).await?;
    Ok(Json(status))
}

pub async fn upload_zone_dsp_blob(
    State(state): State<AppState>,
    Path((id, instance_id, key)): Path<(String, String, String)>,
    Json(req): Json<UploadPluginBlobRequest>,
) -> Result<Json<PluginBlobInfo>, ApiError> {
    let info = state
        .plugins
        .upload_zone_dsp_blob(&id, &instance_id, &key, req)
        .await?;
    Ok(Json(info))
}

pub async fn evaluate_plugin_ui(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<PluginUiEvaluateRequest>,
) -> Result<Json<PluginUiEvaluateResponse>, ApiError> {
    let resp = state.plugins.evaluate_plugin_ui(&id, req).await?;
    Ok(Json(resp))
}

pub async fn execute_plugin_ui_action(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<PluginUiActionRequest>,
) -> Result<Json<PluginUiActionResponse>, ApiError> {
    if state.plugins.plugin_has_active_transform_dsp(&id) {
        state.playback.stop_zones_for_dsp_change(None).await;
    }
    let resp = state.plugins.execute_plugin_ui_action(&id, req).await?;
    Ok(Json(resp))
}

pub async fn evaluate_zone_dsp_ui(
    State(state): State<AppState>,
    Path((id, instance_id)): Path<(String, String)>,
    Json(req): Json<PluginUiEvaluateRequest>,
) -> Result<Json<PluginUiEvaluateResponse>, ApiError> {
    let resp = state
        .plugins
        .evaluate_zone_dsp_ui(&id, &instance_id, req)
        .await?;
    Ok(Json(resp))
}

pub async fn execute_zone_dsp_ui_action(
    State(state): State<AppState>,
    Path((id, instance_id)): Path<(String, String)>,
    Json(req): Json<PluginUiActionRequest>,
) -> Result<Json<PluginUiActionResponse>, ApiError> {
    if state.plugins.zone_has_active_transform_dsp(&id) {
        state.playback.stop_zones_for_dsp_change(Some(&id)).await;
    }
    let resp = state
        .plugins
        .execute_zone_dsp_ui_action(&id, &instance_id, req)
        .await?;
    Ok(Json(resp))
}

// -------------------------------------------------------------------------
// Server-Side Mixed-Source Playlists, M3U8 Export/Import & 3rd-Party Imports
// -------------------------------------------------------------------------

pub async fn list_playlists(
    State(state): State<AppState>,
    Query(p): Query<PaginationQuery>,
) -> Result<Response, ApiError> {
    let limit = p.limit.unwrap_or(200).clamp(1, 2000);
    let offset = p.offset.unwrap_or(0).max(0);
    let (items, total) = state.db.list_playlists_page(limit, offset).await?;
    Ok(paginated_json(PaginatedResponse::new(
        items, total, limit, offset,
    )))
}

pub async fn create_playlist(
    State(state): State<AppState>,
    Json(req): Json<CreatePlaylistRequest>,
) -> Result<(StatusCode, Json<Playlist>), ApiError> {
    let playlist = state
        .db
        .create_playlist(
            &req.name,
            req.description.as_deref(),
            None,
            None,
            &req.track_ids,
        )
        .await?;
    let _ = state.events.send(ServerEvent::PlaylistCreated {
        playlist: playlist.clone(),
    });
    Ok((StatusCode::CREATED, Json(playlist)))
}

pub async fn get_playlist(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<PlaylistDetail>, ApiError> {
    Ok(Json(state.db.get_playlist_detail(&id).await?))
}

pub async fn update_playlist(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdatePlaylistRequest>,
) -> Result<Json<Playlist>, ApiError> {
    let playlist = state
        .db
        .update_playlist(&id, req.name.as_deref(), req.description.as_deref())
        .await?;
    let _ = state.events.send(ServerEvent::PlaylistUpdated {
        playlist: playlist.clone(),
    });
    Ok(Json(playlist))
}

pub async fn delete_playlist(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    state.db.delete_playlist(&id).await?;
    let _ = state
        .events
        .send(ServerEvent::PlaylistDeleted { playlist_id: id });
    Ok(StatusCode::NO_CONTENT)
}

pub async fn add_playlist_tracks(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<AddPlaylistTracksRequest>,
) -> Result<Json<PlaylistDetail>, ApiError> {
    let mut track_ids = req.track_ids;

    if let Some(ref album_id) = req.album_id
        && !album_id.trim().is_empty()
    {
        let album_tracks = state.db.list_tracks_by_album(album_id.trim()).await?;
        track_ids.extend(album_tracks.into_iter().map(|t| t.id));
    }

    if let Some(ref zone_id) = req.from_zone_id
        && !zone_id.trim().is_empty()
    {
        let queue_items = state.playback.get_queue(zone_id.trim()).await?;
        track_ids.extend(queue_items.into_iter().map(|qi| qi.track.id));
    }

    let detail = state
        .db
        .add_tracks_to_playlist(&id, &track_ids, req.position)
        .await?;
    let _ = state.events.send(ServerEvent::PlaylistUpdated {
        playlist: detail.playlist.clone(),
    });
    Ok(Json(detail))
}

pub async fn remove_playlist_item(
    State(state): State<AppState>,
    Path((id, item_id)): Path<(String, String)>,
) -> Result<Json<PlaylistDetail>, ApiError> {
    let detail = state.db.remove_playlist_item(&id, &item_id).await?;
    let _ = state.events.send(ServerEvent::PlaylistUpdated {
        playlist: detail.playlist.clone(),
    });
    Ok(Json(detail))
}

pub async fn reorder_playlist(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<ReorderPlaylistRequest>,
) -> Result<Json<PlaylistDetail>, ApiError> {
    let detail = state.db.reorder_playlist(&id, &req.item_ids).await?;
    let _ = state.events.send(ServerEvent::PlaylistUpdated {
        playlist: detail.playlist.clone(),
    });
    Ok(Json(detail))
}

pub async fn export_playlist_m3u8(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let detail = state.db.get_playlist_detail(&id).await?;
    let slug = resonance_library::playlist_filename_slug(&detail.playlist.name);
    let body = resonance_library::export_playlist_m3u8(&detail);
    let content_disp = format!("attachment; filename=\"{slug}.m3u8\"");
    Ok((
        [
            (
                axum::http::header::CONTENT_TYPE,
                "audio/x-mpegurl; charset=utf-8".to_string(),
            ),
            (axum::http::header::CONTENT_DISPOSITION, content_disp),
        ],
        body,
    )
        .into_response())
}

pub async fn import_m3u_playlist(
    State(state): State<AppState>,
    Json(req): Json<ImportM3uPlaylistRequest>,
) -> Result<(StatusCode, Json<PlaylistImportReport>), ApiError> {
    let appending = req
        .playlist_id
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let report = resonance_library::import_m3u_playlist(&state.db, &req).await?;
    let event = if appending {
        ServerEvent::PlaylistUpdated {
            playlist: report.playlist.clone(),
        }
    } else {
        ServerEvent::PlaylistCreated {
            playlist: report.playlist.clone(),
        }
    };
    let _ = state.events.send(event);
    Ok((StatusCode::CREATED, Json(report)))
}

pub async fn list_plugin_source_playlists(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<RemotePlaylistSummary>>, ApiError> {
    Ok(Json(state.plugins.list_source_playlists(&id).await?))
}

pub async fn import_plugin_source_playlist(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<ImportRemotePlaylistRequest>,
) -> Result<(StatusCode, Json<PlaylistImportReport>), ApiError> {
    let report = state.plugins.import_source_playlist(&id, &req).await?;
    Ok((StatusCode::CREATED, Json(report)))
}

// -------------------------------------------------------------------------
// In-Library Discovery, Smart Mixes & Local Audio Feature Analysis
// -------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Default)]
pub struct DiscoverQuery {
    pub lens: Option<String>,
    pub limit: Option<usize>,
    pub seed: Option<u64>,
    pub seed_track_id: Option<String>,
    pub refresh: Option<bool>,
}

#[derive(Serialize, Deserialize, Default)]
pub struct AnalyzeAudioPayload {
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub track_ids: Option<Vec<String>>,
}

pub async fn get_discover_config(State(state): State<AppState>) -> Json<DiscoverConfig> {
    Json(state.discover.get_config().await)
}

pub async fn update_discover_config(
    State(state): State<AppState>,
    Json(payload): Json<DiscoverConfig>,
) -> Result<Json<DiscoverConfig>, ApiError> {
    let updated = state.discover.update_config(payload).await?;
    {
        let mut cfg = state.config.write().await;
        cfg.discover = updated.clone();
    }
    Ok(Json(updated))
}

pub async fn get_discover(
    State(state): State<AppState>,
    Query(q): Query<DiscoverQuery>,
) -> Result<Json<DiscoverOverview>, ApiError> {
    let lens = match q.lens.as_deref() {
        Some(raw) => DiscoverLens::from_str_opt(raw).ok_or_else(|| {
            ResonanceError::InvalidArgument(format!("unknown discover lens '{raw}'"))
        })?,
        None => DiscoverLens::HiddenGems,
    };
    let limit = q.limit.unwrap_or(20);
    let mut overview = state
        .discover
        .generate_overview_with_refresh(
            lens,
            limit,
            q.seed,
            q.seed_track_id.as_deref(),
            q.refresh.unwrap_or(false),
        )
        .await?;

    if !state.plugins.list_enabled_discover_providers().is_empty() {
        let mut top_artists: Vec<String> = Vec::new();
        let mut top_genres: Vec<String> = Vec::new();
        for pick in &overview.rediscover_artists {
            if top_artists.len() < 12 && !top_artists.iter().any(|a| a.eq_ignore_ascii_case(&pick.artist.name)) {
                top_artists.push(pick.artist.name.clone());
            }
        }
        for pick in &overview.mix.tracks {
            if top_artists.len() < 16
                && let Some(ref a) = pick.track.artist_name
                && !a.trim().is_empty()
                && !top_artists.iter().any(|x| x.eq_ignore_ascii_case(a))
            {
                top_artists.push(a.clone());
            }
            if top_genres.len() < 10
                && let Some(ref g) = pick.track.genre
                && !g.trim().is_empty()
                && !top_genres.iter().any(|x| x.eq_ignore_ascii_case(g))
            {
                top_genres.push(g.clone());
            }
        }
        let context = serde_json::json!({
            "lens": lens.as_str(),
            "limit": limit,
            "top_artists": top_artists,
            "top_genres": top_genres,
        });
        let mut shelves = state
            .plugins
            .fetch_plugin_discover_shelves(context, lens.as_str(), q.refresh.unwrap_or(false))
            .await;

        let mut search_cache: std::collections::HashMap<String, resonance_core::SearchResults> =
            std::collections::HashMap::new();
        for shelf in &mut shelves {
            for item in &mut shelf.items {
                let artist_norm = item.artist.trim().to_ascii_lowercase();
                if artist_norm.is_empty() {
                    continue;
                }
                if !search_cache.contains_key(&artist_norm)
                    && let Ok(res) = state.db.search(&item.artist).await
                {
                    search_cache.insert(artist_norm.clone(), res);
                }
                let Some(res) = search_cache.get(&artist_norm) else {
                    continue;
                };
                if let Some(a) = res
                    .artists
                    .iter()
                    .find(|a| a.name.trim().eq_ignore_ascii_case(&artist_norm))
                {
                    item.matched_artist_id = Some(a.id.clone());
                    if item.matched_artwork_id.is_none() {
                        item.matched_artwork_id = a.artwork_id.clone();
                    }
                }
                if let Some(ref album_q) = item.album {
                    let album_norm = album_q.trim();
                    if let Some(al) = res.albums.iter().find(|al| {
                        al.title.trim().eq_ignore_ascii_case(album_norm)
                            && al
                                .album_artist_name
                                .as_deref()
                                .is_none_or(|a| a.trim().eq_ignore_ascii_case(&artist_norm))
                    }) {
                        item.matched_album_id = Some(al.id.clone());
                        if al.artwork_id.is_some() {
                            item.matched_artwork_id = al.artwork_id.clone();
                        }
                    }
                }
                if let Some(ref title_q) = item.title {
                    let title_norm = title_q.trim();
                    if let Some(tr) = res.tracks.iter().find(|t| {
                        t.title.trim().eq_ignore_ascii_case(title_norm)
                            && t.artist_name
                                .as_deref()
                                .is_some_and(|a| a.trim().eq_ignore_ascii_case(&artist_norm))
                    }) {
                        item.matched_track_id = Some(tr.id.clone());
                        if item.matched_album_id.is_none() {
                            item.matched_album_id = tr.album_id.clone();
                        }
                        if item.matched_artist_id.is_none() {
                            item.matched_artist_id = tr.artist_id.clone();
                        }
                        if tr.artwork_id.is_some() {
                            item.matched_artwork_id = tr.artwork_id.clone();
                        }
                    }
                }
            }
        }
        overview.plugin_shelves = shelves;
    }

    Ok(Json(overview))
}

pub async fn submit_discover_feedback(
    State(state): State<AppState>,
    Json(req): Json<DiscoverFeedbackRequest>,
) -> Result<Json<TrackListeningStats>, ApiError> {
    let stats = state
        .discover
        .record_feedback(&req.track_id, req.action, req.snooze_days)
        .await?;
    if !state.plugins.list_enabled_playback_observers().is_empty()
        && let Some(track_payload) = crate::build_observer_track_payload(&state.db, &req.track_id).await
    {
        let action_str = match req.action {
            resonance_core::DiscoverFeedbackAction::Love => "love",
            resonance_core::DiscoverFeedbackAction::Dismiss => "dismiss",
            resonance_core::DiscoverFeedbackAction::Snooze => "snooze",
            resonance_core::DiscoverFeedbackAction::Clear => "clear",
        };
        state.plugins.dispatch_playback_event(
            "feedback",
            serde_json::json!({
                "action": action_str,
                "track": track_payload,
            }),
        );
    }
    Ok(Json(stats))
}

pub async fn save_discover_playlist(
    State(state): State<AppState>,
    Json(req): Json<SaveDiscoverPlaylistRequest>,
) -> Result<(StatusCode, Json<PlaylistDetail>), ApiError> {
    let name = req.name.trim();
    if name.is_empty() {
        return Err(ApiError(ResonanceError::InvalidArgument(
            "playlist name cannot be empty".into(),
        )));
    }
    if req.track_ids.is_empty() {
        return Err(ApiError(ResonanceError::InvalidArgument(
            "track_ids cannot be empty".into(),
        )));
    }
    let playlist = state
        .db
        .create_playlist(
            name,
            req.description.as_deref(),
            Some("discover"),
            None,
            &req.track_ids,
        )
        .await?;
    let detail = state.db.get_playlist_detail(&playlist.id).await?;
    let _ = state.events.send(ServerEvent::PlaylistCreated { playlist });
    Ok((StatusCode::CREATED, Json(detail)))
}

pub async fn trigger_audio_analysis(
    State(state): State<AppState>,
    body: Option<Json<AnalyzeAudioPayload>>,
) -> Result<Json<AudioAnalysisReport>, ApiError> {
    let payload = body.map(|Json(p)| p).unwrap_or_default();
    let report = state
        .discover
        .trigger_audio_analysis(payload.track_ids.as_deref(), payload.force)
        .await?;
    Ok(Json(report))
}

pub async fn get_audio_analysis_status(State(state): State<AppState>) -> Json<AudioAnalysisStatus> {
    Json(state.discover.audio_analysis_status().await)
}

pub async fn recommend_autoplay(
    State(state): State<AppState>,
    body: Option<Json<AutoplayRecommendationsRequest>>,
) -> Result<Json<AutoplayRecommendationsResponse>, ApiError> {
    let req = body.map(|Json(p)| p).unwrap_or_default();
    let resp = state.discover.recommend_autoplay(&req).await?;
    Ok(Json(resp))
}

// -------------------------------------------------------------------------
// WebSocket Real-Time Events
// -------------------------------------------------------------------------

pub async fn ws_events(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws(socket, state))
}

async fn handle_ws(socket: WebSocket, state: AppState) {
    let mut rx = state.events.subscribe();
    let keepalive = *state.ws_keepalive.read().await;
    let (mut sender, mut receiver) = socket.split();

    let mut ping_interval = tokio::time::interval(keepalive.ping_interval);
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume the immediate first tick so the first Ping fires after one full interval.
    ping_interval.tick().await;

    let mut awaiting_pong_since: Option<tokio::time::Instant> = None;

    loop {
        tokio::select! {
            incoming = receiver.next() => match incoming {
                Some(Ok(Message::Ping(payload))) => {
                    awaiting_pong_since = None;
                    if sender.send(Message::Pong(payload)).await.is_err() {
                        break;
                    }
                }
                Some(Ok(Message::Pong(_))) => {
                    awaiting_pong_since = None;
                }
                Some(Ok(Message::Text(_))) | Some(Ok(Message::Binary(_))) => {
                    awaiting_pong_since = None;
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
            },
            _ = ping_interval.tick() => {
                if let Some(since) = awaiting_pong_since
                    && since.elapsed() >= keepalive.pong_timeout
                {
                    let _ = sender.send(Message::Close(None)).await;
                    break;
                }
                if sender
                    .send(Message::Ping(axum::body::Bytes::from_static(b"resonance-ping")))
                    .await
                    .is_err()
                {
                    break;
                }
                awaiting_pong_since.get_or_insert_with(tokio::time::Instant::now);
            },
            recv_res = rx.recv() => match recv_res {
                Ok(event) => {
                    if let Ok(json) = serde_json::to_string(&event)
                        && sender.send(Message::Text(json.into())).await.is_err()
                    {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    let lag_event = ServerEvent::EventsLagged { skipped };
                    if let Ok(json) = serde_json::to_string(&lag_event)
                        && sender.send(Message::Text(json.into())).await.is_err()
                    {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    }
}
