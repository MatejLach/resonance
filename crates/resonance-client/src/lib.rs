//! Shared async HTTP + WebSocket client SDK for connecting third-party Rust clients,
//! the official `resonance` desktop GUI, and `resonance-cli` to either a local embedded
//! Resonance Core or a remote headless `resonance-server`.
//!
//! For language-agnostic documentation (including **OpenAPI 3.1** specifications, WebSocket event
//! schemas, and the third-party client developer guide), see `docs/api/` in the
//! repository root or fetch `GET /api/v1/openapi.yaml` directly from any running server.
//!
//! # Quick Start
//!
//! ```no_run
//! use resonance_client::ResonanceClient;
//!
//! # async fn demo() -> resonance_core::Result<()> {
//! let client = ResonanceClient::new("http://192.168.1.10:8765");
//! let health = client.health().await?;
//! let zones = client.list_zones().await?;
//! let albums = client.list_albums(None).await?;
//!
//! if let (Some(zone), Some(album)) = (zones.first(), albums.first()) {
//!     let signal_path = client.play_album(&zone.id, &album.id, 0).await?;
//!     println!("Playing {}: {}", album.title, signal_path.summary());
//! }
//!
//! // Subscribe to real-time WebSocket updates (`ws://<host>:8765/api/v1/events`)
//! let mut events = client.spawn_event_listener();
//! while let Some(ev) = events.recv().await {
//!     println!("Event: {ev:?}");
//! }
//! # Ok(())
//! # }
//! ```

pub mod rooms;
pub use rooms::{
    CollaborativeRoomDetail, CollaborativeRoomEntry, CollaborativeRoomSummary,
    CollaborativeRoomSyncResponse, CollaborativeRoomTrack, RoomPeerStatus, RoomsCompanionClient,
    RoomsDaemonStatus,
};

use base64::Engine as _;
use futures_util::StreamExt;
use reqwest::Client;
use resonance_core::{
    AddPlaylistTracksRequest, AddZoneDspInstanceRequest, Album, AlbumDetail, Artist, ArtistDetail,
    ArtistPhotoResponse,
    ArtworkPalette, AudioAnalysisReport, AudioAnalysisStatus, AudioMeterSnapshot,
    AutoplayRecommendationsRequest, AutoplayRecommendationsResponse, BitPerfectModeRequest,
    BitPerfectModeResponse, CreateNetworkShareRequest,
    CreatePlaylistRequest, CreateZoneGroupRequest, DiscoverConfig, DiscoverFeedbackRequest,
    DiscoverLens, DiscoverOverview, DiscoveredDevice, EnablePluginRequest, EnrichLibraryRequest,
    EnrichmentReport, EnrichmentStatus, ErrorResponse, FactoryResetReport, FactoryResetRequest,
    FocusFilter, ImportM3uPlaylistRequest, ImportRemotePlaylistRequest, InstallPluginRequest,
    LibraryScanStatus, LibraryStats, MetadataConfig, NetworkShare, NowPlayingMetadata,
    PaginatedResponse, Playlist, PlaylistDetail, PlaylistImportReport, PluginBlobInfo, PluginInfo,
    PluginManagerStatus, PluginSourceSearchResult, PluginSourceSyncMode, PluginSourceSyncReport,
    PluginSourceSyncRequest, PluginSourceSyncStatus, PluginSourceTestResult,
    PluginUiActionRequest, PluginUiActionResponse, PluginUiEvaluateRequest,
    PluginUiEvaluateResponse, QueueItem, RemotePlaylistSummary, ReorderPlaylistRequest,
    ReorderZoneDspRequest, RepeatMode, ResonanceError, Result, SaveDiscoverPlaylistRequest,
    ScanReport, ScanRequest, SearchResults, ServerEvent, SetMemberSyncOffsetRequest, ShareTestResult,
    SignalPath, Track, TrackEnrichmentRecord, TrackListeningStats, TrackLyricsResponse,
    UpdatePlaylistRequest, UpdatePluginSettingsRequest, UpdateZoneDspInstanceRequest,
    UpdateZoneGroupRequest, UploadPluginBlobRequest, Zone, ZoneDspChainStatus,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, warn};

use std::time::Duration;

pub use reqwest::Response as HttpStreamResponse;

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const LONG_REQUEST_TIMEOUT: Duration = Duration::from_secs(1800);

/// Percent-encode a single URL path segment so characters like `/`, `?`, `#`, `%`,
/// whitespace, or non-ASCII bytes cannot truncate or escape the intended route segment.
pub(crate) fn encode_path_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b':' | b',') {
            out.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Response returned when creating or mounting a NAS share, pairing updated share state
/// with any immediate library scan report.
#[derive(Debug, Clone, Deserialize)]
pub struct ShareActionResponse {
    pub share: NetworkShare,
    pub scan_report: Option<ScanReport>,
}

/// Async HTTP + WebSocket client for the Resonance Core REST API v1 and `/api/v1/events`.
#[derive(Debug, Clone)]
pub struct ResonanceClient {
    base_url: String,
    auth_token: Option<String>,
    http: Client,
}

pub(crate) const MAX_API_JSON_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_ARTWORK_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const MAX_STREAM_AUDIO_BYTES: usize = 512 * 1024 * 1024;

pub(crate) async fn read_response_bytes_bounded(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Err(ResonanceError::Network(format!(
            "HTTP response exceeded {max_bytes} byte safety limit"
        )));
    }
    let cap = resp
        .content_length()
        .map(|l| usize::try_from(l).unwrap_or(max_bytes).min(max_bytes))
        .unwrap_or(0)
        .min(256 * 1024);
    let mut buf = Vec::with_capacity(cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| ResonanceError::Network(format!("HTTP body read failed: {e}")))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(ResonanceError::Network(format!(
                "HTTP response exceeded {max_bytes} byte safety limit"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

pub(crate) async fn read_response_text_bounded(
    resp: reqwest::Response,
    max_bytes: usize,
) -> Result<String> {
    let bytes = read_response_bytes_bounded(resp, max_bytes).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

impl ResonanceClient {
    /// Create an unauthenticated client targeting `base_url` (e.g. `http://127.0.0.1:8765`).
    pub fn new(base_url: impl Into<String>) -> Self {
        Self::with_auth_token(base_url, None)
    }

    /// Create a client with an optional Bearer token, returning an error if the token
    /// contains characters that are invalid in an HTTP `Authorization` header.
    pub fn try_with_auth_token(
        base_url: impl Into<String>,
        auth_token: Option<String>,
    ) -> Result<Self> {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        let auth_token = auth_token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        let mut builder = Client::builder()
            .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
            .timeout(DEFAULT_REQUEST_TIMEOUT);
        if let Some(ref token) = auth_token {
            let val = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|_| {
                    ResonanceError::InvalidArgument(
                        "auth token contains invalid HTTP header characters".into(),
                    )
                })?;
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert(reqwest::header::AUTHORIZATION, val);
            builder = builder.default_headers(headers);
        }
        let http = builder
            .build()
            .map_err(|e| ResonanceError::Network(format!("failed building HTTP client: {e}")))?;
        Ok(Self {
            base_url,
            auth_token,
            http,
        })
    }

    /// Create a client with an optional Bearer token. Logs a warning if `auth_token` contains
    /// invalid HTTP header characters; use [`Self::try_with_auth_token`] to handle validation errors.
    pub fn with_auth_token(base_url: impl Into<String>, auth_token: Option<String>) -> Self {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        match Self::try_with_auth_token(base_url.clone(), auth_token) {
            Ok(client) => client,
            Err(err) => {
                warn!(error = %err, "failed applying ResonanceClient auth token");
                let http = Client::builder()
                    .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
                    .timeout(DEFAULT_REQUEST_TIMEOUT)
                    .build()
                    .unwrap_or_else(|_| Client::new());
                Self {
                    base_url,
                    auth_token: None,
                    http,
                }
            }
        }
    }

    /// Return the normalized base URL (without trailing slash) targeted by this client.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Build the URL for fetching raw album artwork bytes for `artwork_id`.
    pub fn artwork_url(&self, artwork_id: &str) -> String {
        let id = encode_path_segment(artwork_id);
        format!("{}/api/v1/artwork/{id}", self.base_url)
    }

    /// Build the URL for fetching a sanitized plugin media image for `media_id`.
    pub fn plugin_media_url(&self, media_id: &str) -> String {
        let id = encode_path_segment(media_id);
        format!("{}/api/v1/plugin-media/{id}", self.base_url)
    }

    /// Download cached cover art bytes and MIME type (bounded to 32 MiB).
    pub async fn fetch_artwork_bytes(&self, artwork_id: &str) -> Result<(String, Vec<u8>)> {
        let url = self.artwork_url(artwork_id);
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(format!("GET {url} failed: {e}")))?;
        let status = resp.status();
        if !status.is_success() {
            let text = read_response_text_bounded(resp, MAX_ERROR_BODY_BYTES)
                .await
                .unwrap_or_default();
            return Err(Self::http_error_from_response(status, &text));
        }
        let mime = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("image/jpeg")
            .split(';')
            .next()
            .unwrap_or("image/jpeg")
            .trim()
            .to_string();
        let bytes = read_response_bytes_bounded(resp, MAX_ARTWORK_BYTES).await?;
        Ok((mime, bytes))
    }

    /// Download a sanitized, re-encoded plugin gallery image from the isolated plugin media cache.
    pub async fn fetch_plugin_media_bytes(&self, media_id: &str) -> Result<(String, Vec<u8>)> {
        let url = self.plugin_media_url(media_id);
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(format!("GET {url} failed: {e}")))?;
        let status = resp.status();
        if !status.is_success() {
            let text = read_response_text_bounded(resp, MAX_ERROR_BODY_BYTES)
                .await
                .unwrap_or_default();
            return Err(Self::http_error_from_response(status, &text));
        }
        let mime = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("image/jpeg")
            .split(';')
            .next()
            .unwrap_or("image/jpeg")
            .trim()
            .to_string();
        let bytes = read_response_bytes_bounded(resp, MAX_ARTWORK_BYTES).await?;
        Ok((mime, bytes))
    }

    /// Fetch the extracted dynamic album-art color palette for an artwork ID.
    pub async fn get_artwork_palette(&self, artwork_id: &str) -> Result<ArtworkPalette> {
        let id = encode_path_segment(artwork_id);
        let resp = self
            .http
            .get(format!("{}/api/v1/artwork/{id}/palette", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Fetch lyrics for a track across local sources, LRCLIB, and enabled `metadata_provider` plugins.
    /// Pass `provider = Some("lrclib" | "<plugin_id>" | ...)` to select a specific provider.
    pub async fn get_track_lyrics(
        &self,
        track_id: &str,
        provider: Option<&str>,
        refresh: bool,
    ) -> Result<TrackLyricsResponse> {
        let tid = encode_path_segment(track_id);
        let mut req = self
            .http
            .get(format!("{}/api/v1/tracks/{tid}/lyrics", self.base_url));
        let mut params: Vec<(&str, String)> = Vec::new();
        if let Some(p) = provider
            && !p.trim().is_empty()
        {
            params.push(("provider", p.trim().to_string()));
        }
        if refresh {
            params.push(("refresh", "true".into()));
        }
        if !params.is_empty() {
            req = req.query(&params);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Fetch rich Now Playing showcase metadata: synced lyrics, dynamic color palette,
    /// artist bio, album notes, plugin editorial sections & galleries, credits, and discography.
    pub async fn get_now_playing_metadata(&self, track_id: &str) -> Result<NowPlayingMetadata> {
        self.get_now_playing_metadata_with_options(track_id, None, false)
            .await
    }

    /// Fetch Now Playing showcase metadata with optional explicit `lyrics_provider` override
    /// and cache-bypassing `refresh` flag.
    pub async fn get_now_playing_metadata_with_options(
        &self,
        track_id: &str,
        lyrics_provider: Option<&str>,
        refresh: bool,
    ) -> Result<NowPlayingMetadata> {
        let tid = encode_path_segment(track_id);
        let mut req = self
            .http
            .get(format!("{}/api/v1/tracks/{tid}/now-playing", self.base_url));
        let mut params: Vec<(&str, String)> = Vec::new();
        if let Some(p) = lyrics_provider
            && !p.trim().is_empty()
        {
            params.push(("lyrics_provider", p.trim().to_string()));
        }
        if refresh {
            params.push(("refresh", "true".into()));
        }
        if !params.is_empty() {
            req = req.query(&params);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Fetch live passive read-only PCM metering data (VU, Peak, 24-band spectrum, waveform) for a zone.
    pub async fn get_zone_meters(&self, zone_id: &str) -> Result<AudioMeterSnapshot> {
        let zid = encode_path_segment(zone_id);
        let resp = self
            .http
            .get(format!("{}/api/v1/zones/{zid}/meters", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Fetch current server-side open metadata & lyrics enrichment configuration (LRCLIB + MusicBrainz).
    pub async fn get_metadata_config(&self) -> Result<MetadataConfig> {
        let resp = self
            .http
            .get(format!("{}/api/v1/settings/metadata", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Update server-side open metadata & lyrics enrichment settings (persisted in SQLite).
    pub async fn update_metadata_config(&self, cfg: &MetadataConfig) -> Result<MetadataConfig> {
        let resp = self
            .http
            .post(format!("{}/api/v1/settings/metadata", self.base_url))
            .json(cfg)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Trigger server-side LRCLIB lyrics + MusicBrainz metadata enrichment across library tracks.
    pub async fn enrich_library(
        &self,
        req: &EnrichLibraryRequest,
    ) -> Result<EnrichmentReport> {
        let resp = self
            .http
            .post(format!("{}/api/v1/metadata/enrich", self.base_url))
            .timeout(LONG_REQUEST_TIMEOUT)
            .json(req)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Fetch live enrichment progress and any active provider rate-limit cooldowns.
    pub async fn get_enrichment_status(&self) -> Result<EnrichmentStatus> {
        let resp = self
            .http
            .get(format!("{}/api/v1/metadata/status", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Inspect cached server-side enrichment metadata for a specific track.
    pub async fn get_track_enrichment(
        &self,
        track_id: &str,
    ) -> Result<Option<TrackEnrichmentRecord>> {
        let tid = encode_path_segment(track_id);
        let resp = self
            .http
            .get(format!("{}/api/v1/tracks/{tid}/enrichment", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// URL serving the exact original unmodified lossless bytes for `track` from the Core server.
    pub fn raw_stream_url(&self, track: &Track) -> String {
        let tid = encode_path_segment(&track.id);
        format!(
            "{}/stream/track/{tid}.{}",
            self.base_url,
            track.codec.file_extension()
        )
    }

    /// Open a progressive HTTP stream of the exact unmodified lossless bytes of `track` so local
    /// DAC playback can begin as soon as the first chunks arrive instead of buffering the entire file.
    pub async fn open_raw_track_stream(
        &self,
        track: &Track,
    ) -> Result<(reqwest::Response, String)> {
        let url = self.raw_stream_url(track);
        let resp = self
            .http
            .get(&url)
            .timeout(LONG_REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(format!("GET {url} failed: {e}")))?;
        let status = resp.status();
        if !status.is_success() {
            let text = read_response_text_bounded(resp, MAX_ERROR_BODY_BYTES)
                .await
                .unwrap_or_default();
            return Err(Self::http_error_from_response(status, &text));
        }
        Ok((resp, url))
    }

    /// Fetch the exact unmodified lossless audio bytes of `track` from the remote Core server
    /// for bit-perfect local DAC playback on a GUI-only client machine.
    pub async fn fetch_raw_track_bytes(&self, track: &Track) -> Result<(Vec<u8>, String)> {
        let (resp, url) = self.open_raw_track_stream(track).await?;
        let bytes = read_response_bytes_bounded(resp, MAX_STREAM_AUDIO_BYTES).await?;
        Ok((bytes, url))
    }

    /// URL serving a bit-exact uncompressed linear PCM WAV unpack at native rate & bit depth,
    /// optionally starting at `start_ms` milliseconds.
    pub fn lossless_wav_stream_url(&self, track_id: &str, start_ms: Option<u64>) -> String {
        let tid = encode_path_segment(track_id);
        let base = format!("{}/stream/track/{tid}/lossless.wav", self.base_url);
        match start_ms.filter(|&ms| ms > 0) {
            Some(ms) => format!("{base}?start_ms={ms}"),
            None => base,
        }
    }

    /// Open a progressive HTTP stream of a bit-exact uncompressed WAV unpack for `track_id`.
    pub async fn open_lossless_wav_stream(
        &self,
        track_id: &str,
        start_ms: Option<u64>,
    ) -> Result<(reqwest::Response, String)> {
        let url = self.lossless_wav_stream_url(track_id, start_ms);
        let resp = self
            .http
            .get(&url)
            .timeout(LONG_REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(format!("GET {url} failed: {e}")))?;
        let status = resp.status();
        if !status.is_success() {
            let text = read_response_text_bounded(resp, MAX_ERROR_BODY_BYTES)
                .await
                .unwrap_or_default();
            return Err(Self::http_error_from_response(status, &text));
        }
        Ok((resp, url))
    }

    /// URL serving uncompressed PCM WAV processed through `zone_id`'s server-side DSP chain.
    pub fn dsp_wav_stream_url(&self, track: &Track, zone_id: &str) -> String {
        let tid = encode_path_segment(&track.id);
        let mut parsed = reqwest::Url::parse(&format!(
            "{}/stream/track/{tid}/dsp.wav",
            self.base_url
        ))
        .ok();
        if let Some(ref mut u) = parsed {
            u.query_pairs_mut().append_pair("zone_id", zone_id);
            return u.to_string();
        }
        let zid = encode_path_segment(zone_id);
        format!("{}/stream/track/{tid}/dsp.wav?zone_id={zid}", self.base_url)
    }

    /// Open a progressive HTTP stream of uncompressed PCM WAV processed through `zone_id`'s DSP
    /// chain on the remote server so playback starts on the first audio chunks.
    pub async fn open_dsp_wav_stream(
        &self,
        track: &Track,
        zone_id: &str,
    ) -> Result<(reqwest::Response, String)> {
        let url = self.dsp_wav_stream_url(track, zone_id);
        let resp = self
            .http
            .get(&url)
            .timeout(LONG_REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(format!("GET {url} failed: {e}")))?;
        let status = resp.status();
        if !status.is_success() {
            let text = read_response_text_bounded(resp, MAX_ERROR_BODY_BYTES)
                .await
                .unwrap_or_default();
            return Err(Self::http_error_from_response(status, &text));
        }
        Ok((resp, url))
    }

    /// Fetch uncompressed PCM WAV processed through `zone_id`'s DSP chain on the remote server.
    pub async fn fetch_dsp_wav_bytes(
        &self,
        track: &Track,
        zone_id: &str,
    ) -> Result<(Vec<u8>, String)> {
        let (resp, url) = self.open_dsp_wav_stream(track, zone_id).await?;
        let bytes = read_response_bytes_bounded(resp, MAX_STREAM_AUDIO_BYTES).await?;
        Ok((bytes, url))
    }

    /// Fetch full metadata for a single library track by ID.
    pub async fn get_track(&self, id: &str) -> Result<Track> {
        let tid = encode_path_segment(id);
        let resp = self
            .http
            .get(format!("{}/api/v1/tracks/{tid}", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    fn http_error_from_response(status: reqwest::StatusCode, text: &str) -> ResonanceError {
        let trimmed = text.trim();
        let parsed_err = serde_json::from_str::<ErrorResponse>(trimmed).ok();
        let (code, extracted) = if let Some(err) = parsed_err {
            let msg = err.error.trim().to_string();
            (
                Some(err.code),
                if msg.is_empty() { None } else { Some(msg) },
            )
        } else {
            let fallback = serde_json::from_str::<serde_json::Value>(trimmed)
                .ok()
                .and_then(|v| {
                    v.get("error")
                        .or_else(|| v.get("message"))
                        .and_then(|m| m.as_str())
                        .map(|s| s.trim().to_string())
                })
                .filter(|s| !s.is_empty());
            (None, fallback)
        };

        let lower = trimmed.to_ascii_lowercase();
        let msg = match extracted {
            Some(m) => m,
            None if trimmed.is_empty()
                || lower.starts_with("<!doctype")
                || lower.starts_with("<html")
                || lower.starts_with("<?xml")
                || lower.starts_with("<s:envelope")
                || lower.starts_with("<soap:envelope")
                || lower.starts_with("<soap-env:envelope") =>
            {
                let sanitized = resonance_core::sanitize_user_error(trimmed);
                if trimmed.is_empty() || sanitized == "The server returned an unexpected response." {
                    format!(
                        "Request failed ({} {})",
                        status.as_u16(),
                        status.canonical_reason().unwrap_or("Error")
                    )
                } else {
                    sanitized
                }
            }
            None => trimmed.to_string(),
        };

        if let Some(ref c) = code {
            return match c.as_str() {
                "bit_perfect_blocked" => ResonanceError::BitPerfectBlocked(msg),
                "unsupported_format" => ResonanceError::UnsupportedFormat(msg),
                "device_not_found" => ResonanceError::DeviceNotFound(msg),
                "zone_not_found" => ResonanceError::ZoneNotFound(msg),
                "track_not_found" => ResonanceError::TrackNotFound(msg),
                "album_not_found" => ResonanceError::AlbumNotFound(msg),
                "artist_not_found" => ResonanceError::ArtistNotFound(msg),
                "playlist_not_found" => ResonanceError::PlaylistNotFound(msg),
                "plugin_not_found" => ResonanceError::PluginNotFound(msg),
                "not_found" => ResonanceError::NotFound(msg),
                "invalid_argument" => ResonanceError::InvalidArgument(msg),
                "plugin_error" => ResonanceError::Plugin(msg),
                _ => match status.as_u16() {
                    422 => ResonanceError::BitPerfectBlocked(msg),
                    404 => ResonanceError::NotFound(msg),
                    400 => ResonanceError::InvalidArgument(msg),
                    _ => ResonanceError::Network(msg),
                },
            };
        }

        match status.as_u16() {
            422 => ResonanceError::BitPerfectBlocked(msg),
            404 => ResonanceError::NotFound(msg),
            400 => ResonanceError::InvalidArgument(msg),
            _ => ResonanceError::Network(msg),
        }
    }

    async fn parse_json<T: DeserializeOwned>(&self, resp: reqwest::Response) -> Result<T> {
        let status = resp.status();
        if !status.is_success() {
            let text = read_response_text_bounded(resp, MAX_ERROR_BODY_BYTES)
                .await
                .unwrap_or_default();
            return Err(Self::http_error_from_response(status, &text));
        }
        let bytes = read_response_bytes_bounded(resp, MAX_API_JSON_BYTES).await?;
        serde_json::from_slice::<T>(&bytes)
            .map_err(|e| ResonanceError::Network(format!("JSON decode error: {e}")))
    }

    async fn check_empty(&self, resp: reqwest::Response) -> Result<()> {
        let status = resp.status();
        if !status.is_success() {
            let text = read_response_text_bounded(resp, MAX_ERROR_BODY_BYTES)
                .await
                .unwrap_or_default();
            return Err(Self::http_error_from_response(status, &text));
        }
        Ok(())
    }

    /// Query `GET /api/v1/health` for server status, version, and capabilities.
    pub async fn health(&self) -> Result<serde_json::Value> {
        let resp = self
            .http
            .get(format!("{}/api/v1/health", self.base_url))
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Fetch aggregate counts of tracks, albums, artists, and storage usage.
    pub async fn library_stats(&self) -> Result<LibraryStats> {
        let resp = self
            .http
            .get(format!("{}/api/v1/stats", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// List configured local music library folder paths.
    pub async fn list_folders(&self) -> Result<Vec<String>> {
        let resp = self
            .http
            .get(format!("{}/api/v1/folders", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Register a local music folder and start a background scan.
    pub async fn add_folder(&self, path: &str) -> Result<ScanReport> {
        let resp = self
            .http
            .post(format!("{}/api/v1/folders", self.base_url))
            .json(&json!({ "path": path }))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Register a local music folder and wait until the initial scan finishes.
    pub async fn add_folder_wait(&self, path: &str) -> Result<ScanReport> {
        let resp = self
            .http
            .post(format!("{}/api/v1/folders", self.base_url))
            .timeout(LONG_REQUEST_TIMEOUT)
            .json(&json!({ "path": path, "background": false }))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Remove a local music folder from the library configuration.
    pub async fn remove_folder(&self, path: &str) -> Result<Vec<String>> {
        let resp = self
            .http
            .post(format!("{}/api/v1/folders/remove", self.base_url))
            .json(&json!({ "path": path }))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Start an incremental background library scan.
    pub async fn trigger_scan(&self) -> Result<ScanReport> {
        let resp = self
            .http
            .post(format!("{}/api/v1/scan", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Run an incremental library scan and wait for completion.
    pub async fn trigger_scan_wait(&self) -> Result<ScanReport> {
        let resp = self
            .http
            .post(format!("{}/api/v1/scan", self.base_url))
            .timeout(LONG_REQUEST_TIMEOUT)
            .json(&ScanRequest {
                full: false,
                background: false,
            })
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Start a full background library rescan that re-reads all metadata.
    pub async fn trigger_full_scan(&self) -> Result<ScanReport> {
        let resp = self
            .http
            .post(format!("{}/api/v1/scan", self.base_url))
            .json(&ScanRequest {
                full: true,
                background: true,
            })
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Run a full library rescan and wait for completion.
    pub async fn trigger_full_scan_wait(&self) -> Result<ScanReport> {
        let resp = self
            .http
            .post(format!("{}/api/v1/scan", self.base_url))
            .timeout(LONG_REQUEST_TIMEOUT)
            .json(&ScanRequest {
                full: true,
                background: false,
            })
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Fetch the current status and progress counters of the library scanner.
    pub async fn get_scan_status(&self) -> Result<LibraryScanStatus> {
        let resp = self
            .http
            .get(format!("{}/api/v1/scan/status", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Request cancellation of an in-progress library scan.
    pub async fn stop_scan(&self) -> Result<LibraryScanStatus> {
        let resp = self
            .http
            .post(format!("{}/api/v1/scan/stop", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// List configured SMB/NFS network shares and their mount state.
    pub async fn list_shares(&self) -> Result<Vec<NetworkShare>> {
        let resp = self
            .http
            .get(format!("{}/api/v1/shares", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Add and optionally mount a new SMB/NFS network share.
    pub async fn add_share(
        &self,
        req: &CreateNetworkShareRequest,
    ) -> Result<ShareActionResponse> {
        let resp = self
            .http
            .post(format!("{}/api/v1/shares", self.base_url))
            .timeout(LONG_REQUEST_TIMEOUT)
            .json(req)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Mount a configured SMB/NFS network share by ID.
    pub async fn mount_share(&self, id: &str) -> Result<ShareActionResponse> {
        let id = encode_path_segment(id);
        let resp = self
            .http
            .post(format!("{}/api/v1/shares/{id}/mount", self.base_url))
            .timeout(LONG_REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Unmount an active SMB/NFS network share by ID.
    pub async fn unmount_share(&self, id: &str) -> Result<NetworkShare> {
        let id = encode_path_segment(id);
        let resp = self
            .http
            .post(format!("{}/api/v1/shares/{id}/unmount", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Remove a configured SMB/NFS network share and prune its tracks from the library.
    pub async fn remove_share(&self, id: &str) -> Result<()> {
        let id = encode_path_segment(id);
        let resp = self
            .http
            .delete(format!("{}/api/v1/shares/{id}", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.check_empty(resp).await
    }

    /// Verify network reachability and mount health of a configured SMB/NFS share.
    pub async fn test_share(&self, id: &str) -> Result<ShareTestResult> {
        let id = encode_path_segment(id);
        let resp = self
            .http
            .post(format!("{}/api/v1/shares/{id}/verify", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Trigger a library scan scoped to a single mounted SMB/NFS network share.
    pub async fn scan_share(&self, id: &str, full: bool) -> Result<ScanReport> {
        let id = encode_path_segment(id);
        let resp = self
            .http
            .post(format!("{}/api/v1/shares/{id}/scan", self.base_url))
            .timeout(LONG_REQUEST_TIMEOUT)
            .json(&ScanRequest {
                full,
                background: false,
            })
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Fetch a paginated slice of library albums with optional Focus filtering.
    pub async fn list_albums_page(
        &self,
        filter: Option<&FocusFilter>,
        limit: i64,
        offset: i64,
    ) -> Result<PaginatedResponse<Album>> {
        let mut req = self.http.get(format!("{}/api/v1/albums", self.base_url));
        let mut params: Vec<(&str, String)> = vec![
            ("limit", limit.to_string()),
            ("offset", offset.to_string()),
        ];
        if let Some(f) = filter {
            if let Some(c) = f.codec {
                params.push(("codec", c.as_db_str().to_string()));
            }
            if let Some(sr) = f.min_sample_rate {
                params.push(("min_sample_rate", sr.to_string()));
            }
            if let Some(bd) = f.min_bit_depth {
                params.push(("min_bit_depth", bd.to_string()));
            }
            if let Some(ref g) = f.genre {
                params.push(("genre", g.clone()));
            }
            if f.lossless_only {
                params.push(("lossless_only", "true".to_string()));
            }
            if let Some(ref q) = f.query {
                params.push(("q", q.clone()));
            }
        }
        req = req.query(&params);
        let resp = req
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Fetch up to 2,000 library albums matching the optional Focus filter.
    pub async fn list_albums(&self, filter: Option<&FocusFilter>) -> Result<Vec<Album>> {
        Ok(self.list_albums_page(filter, 2000, 0).await?.items)
    }

    /// Fetch the most recently played albums, clamped to `1..=100`.
    pub async fn list_recently_played_albums(&self, limit: usize) -> Result<Vec<Album>> {
        let resp = self
            .http
            .get(format!("{}/api/v1/albums/recent", self.base_url))
            .query(&[("limit", limit.clamp(1, 100))])
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Record a completed playback event for `track_id` in server listening history.
    pub async fn mark_track_played(&self, track_id: &str) -> Result<()> {
        let tid = encode_path_segment(track_id);
        let resp = self
            .http
            .post(format!("{}/api/v1/tracks/{tid}/played", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.check_empty(resp).await
    }

    /// Fetch an album along with its ordered track listing.
    pub async fn get_album(&self, id: &str) -> Result<AlbumDetail> {
        let id = encode_path_segment(id);
        let resp = self
            .http
            .get(format!("{}/api/v1/albums/{id}", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Fetch a paginated slice of library artists.
    pub async fn list_artists_page(
        &self,
        limit: i64,
        offset: i64,
    ) -> Result<PaginatedResponse<Artist>> {
        let resp = self
            .http
            .get(format!("{}/api/v1/artists", self.base_url))
            .query(&[("limit", limit), ("offset", offset)])
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Fetch up to 2,000 library artists.
    pub async fn list_artists(&self) -> Result<Vec<Artist>> {
        Ok(self.list_artists_page(2000, 0).await?.items)
    }

    /// Fetch an artist along with their albums and tracks.
    pub async fn get_artist(&self, id: &str) -> Result<ArtistDetail> {
        let id = encode_path_segment(id);
        let resp = self
            .http
            .get(format!("{}/api/v1/artists/{id}", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Fetch the resolved artist portrait metadata / media ID for `id`.
    pub async fn get_artist_photo(&self, id: &str) -> Result<ArtistPhotoResponse> {
        let id = encode_path_segment(id);
        let resp = self
            .http
            .get(format!("{}/api/v1/artists/{id}/photo", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Fetch a paginated slice of library tracks.
    pub async fn list_tracks_page(
        &self,
        limit: i64,
        offset: i64,
    ) -> Result<PaginatedResponse<Track>> {
        let resp = self
            .http
            .get(format!("{}/api/v1/tracks", self.base_url))
            .query(&[("limit", limit), ("offset", offset)])
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Fetch a slice of library tracks.
    pub async fn list_tracks(&self, limit: i64, offset: i64) -> Result<Vec<Track>> {
        Ok(self.list_tracks_page(limit, offset).await?.items)
    }

    /// Run a full-text search across albums, artists, and tracks.
    pub async fn search(&self, query: &str) -> Result<SearchResults> {
        let resp = self
            .http
            .get(format!("{}/api/v1/search", self.base_url))
            .query(&[("q", query)])
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Fetch a paginated slice of discovered output audio devices.
    pub async fn list_devices_page(
        &self,
        limit: i64,
        offset: i64,
    ) -> Result<PaginatedResponse<DiscoveredDevice>> {
        let resp = self
            .http
            .get(format!("{}/api/v1/devices", self.base_url))
            .query(&[("limit", limit), ("offset", offset)])
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Fetch all discovered output audio devices.
    pub async fn list_devices(&self) -> Result<Vec<DiscoveredDevice>> {
        Ok(self.list_devices_page(2000, 0).await?.items)
    }

    /// Trigger an immediate local + LAN multi-protocol audio device discovery sweep.
    pub async fn discover_devices(&self) -> Result<Vec<DiscoveredDevice>> {
        let resp = self
            .http
            .post(format!("{}/api/v1/devices/discover", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Register a manual network audio renderer by URI (e.g. `mpd://host:6600`, `bridge://host:8766`, or UPnP XML URL).
    pub async fn add_manual_device(&self, description_url: &str) -> Result<DiscoveredDevice> {
        let resp = self
            .http
            .post(format!("{}/api/v1/devices/manual", self.base_url))
            .json(&json!({ "description_url": description_url }))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Fetch a paginated slice of playback zones (single renderers and synchronized groups).
    pub async fn list_zones_page(
        &self,
        limit: i64,
        offset: i64,
    ) -> Result<PaginatedResponse<Zone>> {
        let resp = self
            .http
            .get(format!("{}/api/v1/zones", self.base_url))
            .query(&[("limit", limit), ("offset", offset)])
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Fetch all playback zones.
    pub async fn list_zones(&self) -> Result<Vec<Zone>> {
        Ok(self.list_zones_page(2000, 0).await?.items)
    }

    /// Create a synchronized multi-room playback zone group.
    pub async fn create_zone_group(&self, req: &CreateZoneGroupRequest) -> Result<Zone> {
        let resp = self
            .http
            .post(format!("{}/api/v1/zones/groups", self.base_url))
            .json(req)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Update the name, members, or per-member sync offsets of an existing zone group.
    pub async fn update_zone_group(
        &self,
        group_id: &str,
        req: &UpdateZoneGroupRequest,
    ) -> Result<Zone> {
        let gid = encode_path_segment(group_id);
        let resp = self
            .http
            .post(format!("{}/api/v1/zones/groups/{gid}", self.base_url))
            .json(req)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Adjust the manual acoustic sync delay offset (`-5000..=5000` ms) for a member inside a zone group.
    pub async fn set_group_member_sync_offset(
        &self,
        group_id: &str,
        member_id: &str,
        offset_ms: i32,
    ) -> Result<Zone> {
        let gid = encode_path_segment(group_id);
        let mid = encode_path_segment(member_id);
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/zones/groups/{gid}/members/{mid}/offset",
                self.base_url
            ))
            .json(&SetMemberSyncOffsetRequest { offset_ms })
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Trigger an immediate synchronized re-alignment across all members of a zone group.
    pub async fn resync_zone_group(&self, group_id: &str) -> Result<Zone> {
        let gid = encode_path_segment(group_id);
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/zones/groups/{gid}/resync",
                self.base_url
            ))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Disband a synchronized zone group, releasing its member zones for independent playback.
    pub async fn disband_zone_group(&self, group_id: &str) -> Result<()> {
        let gid = encode_path_segment(group_id);
        let resp = self
            .http
            .delete(format!("{}/api/v1/zones/groups/{gid}", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.check_empty(resp).await
    }

    /// Fetch the current state, capabilities, and Signal Path of a single playback zone.
    pub async fn get_zone(&self, zone_id: &str) -> Result<Zone> {
        let zid = encode_path_segment(zone_id);
        let resp = self
            .http
            .get(format!("{}/api/v1/zones/{zid}", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Fetch the ordered playback queue for a zone.
    pub async fn get_queue(&self, zone_id: &str) -> Result<Vec<QueueItem>> {
        let zid = encode_path_segment(zone_id);
        let resp = self
            .http
            .get(format!("{}/api/v1/zones/{zid}/queue", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Replace a zone's queue with `track_ids` and start playback at `start_index`.
    pub async fn play_tracks(
        &self,
        zone_id: &str,
        track_ids: Vec<String>,
        start_index: usize,
    ) -> Result<SignalPath> {
        let zid = encode_path_segment(zone_id);
        let resp = self
            .http
            .post(format!("{}/api/v1/zones/{zid}/play", self.base_url))
            .json(&json!({ "track_ids": track_ids, "start_index": start_index }))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Load an entire album into `zone_id` and start playback at `start_index`.
    pub async fn play_album(
        &self,
        zone_id: &str,
        album_id: &str,
        start_index: usize,
    ) -> Result<SignalPath> {
        let zid = encode_path_segment(zone_id);
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/zones/{zid}/play-album",
                self.base_url
            ))
            .json(&json!({ "album_id": album_id, "start_index": start_index }))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Append tracks to a zone's queue (or insert them immediately after the current track when `play_next` is `true`).
    pub async fn enqueue_tracks(
        &self,
        zone_id: &str,
        track_ids: Vec<String>,
        play_next: bool,
    ) -> Result<Vec<QueueItem>> {
        let zid = encode_path_segment(zone_id);
        let resp = self
            .http
            .post(format!("{}/api/v1/zones/{zid}/queue", self.base_url))
            .json(&json!({ "track_ids": track_ids, "play_next": play_next }))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Clear all items from a zone's playback queue.
    pub async fn clear_queue(&self, zone_id: &str) -> Result<()> {
        let zid = encode_path_segment(zone_id);
        let resp = self
            .http
            .delete(format!("{}/api/v1/zones/{zid}/queue", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.check_empty(resp).await
    }

    /// Jump directly to a 0-based queue index on `zone_id` and start playback.
    pub async fn jump_queue(&self, zone_id: &str, index: usize) -> Result<SignalPath> {
        let zid = encode_path_segment(zone_id);
        let resp = self
            .http
            .post(format!("{}/api/v1/zones/{zid}/jump", self.base_url))
            .json(&json!({ "index": index }))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Pause playback on `zone_id`.
    pub async fn pause(&self, zone_id: &str) -> Result<()> {
        let zid = encode_path_segment(zone_id);
        let resp = self
            .http
            .post(format!("{}/api/v1/zones/{zid}/pause", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.check_empty(resp).await
    }

    /// Resume paused playback on `zone_id`.
    pub async fn resume(&self, zone_id: &str) -> Result<()> {
        let zid = encode_path_segment(zone_id);
        let resp = self
            .http
            .post(format!("{}/api/v1/zones/{zid}/resume", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.check_empty(resp).await
    }

    /// Stop playback on `zone_id`.
    pub async fn stop(&self, zone_id: &str) -> Result<()> {
        let zid = encode_path_segment(zone_id);
        let resp = self
            .http
            .post(format!("{}/api/v1/zones/{zid}/stop", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.check_empty(resp).await
    }

    /// Advance to the next track in `zone_id`'s queue.
    pub async fn next_track(&self, zone_id: &str) -> Result<()> {
        let zid = encode_path_segment(zone_id);
        let resp = self
            .http
            .post(format!("{}/api/v1/zones/{zid}/next", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.check_empty(resp).await
    }

    /// Restart the current track or move to the previous track in `zone_id`'s queue.
    pub async fn previous_track(&self, zone_id: &str) -> Result<()> {
        let zid = encode_path_segment(zone_id);
        let resp = self
            .http
            .post(format!("{}/api/v1/zones/{zid}/previous", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.check_empty(resp).await
    }

    /// Seek to an absolute timestamp (`position_ms`) within the active track on `zone_id`.
    pub async fn seek(&self, zone_id: &str, position_ms: u64) -> Result<()> {
        let zid = encode_path_segment(zone_id);
        let resp = self
            .http
            .post(format!("{}/api/v1/zones/{zid}/seek", self.base_url))
            .json(&json!({ "position_ms": position_ms }))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.check_empty(resp).await
    }

    /// Set the output volume (`0..=100`) on a zone.
    ///
    /// Succeeds when `zone.capabilities.supports_hardware_volume` is `true` (either
    /// device hardware volume or an active software-volume DSP plugin). Returns a
    /// `422` error on fixed-output zones.
    pub async fn set_volume(&self, zone_id: &str, volume: u8) -> Result<()> {
        let zid = encode_path_segment(zone_id);
        let resp = self
            .http
            .post(format!("{}/api/v1/zones/{zid}/volume", self.base_url))
            .json(&json!({ "volume": volume }))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.check_empty(resp).await
    }

    /// Mute or unmute output on a zone.
    ///
    /// Succeeds when `zone.capabilities.supports_hardware_volume` is `true` (either
    /// device hardware mute or an active software-volume DSP plugin). Returns a
    /// `422` error on fixed-output zones.
    pub async fn set_mute(&self, zone_id: &str, muted: bool) -> Result<()> {
        let zid = encode_path_segment(zone_id);
        let resp = self
            .http
            .post(format!("{}/api/v1/zones/{zid}/mute", self.base_url))
            .json(&json!({ "muted": muted }))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.check_empty(resp).await
    }

    /// Set the queue repeat mode (`Off`, `Track`, `Queue`) on `zone_id`.
    pub async fn set_repeat(&self, zone_id: &str, mode: RepeatMode) -> Result<()> {
        let zid = encode_path_segment(zone_id);
        let resp = self
            .http
            .post(format!("{}/api/v1/zones/{zid}/repeat", self.base_url))
            .json(&json!({ "mode": mode }))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.check_empty(resp).await
    }

    /// Enable or disable queue shuffle mode on `zone_id`.
    pub async fn set_shuffle(&self, zone_id: &str, shuffle: bool) -> Result<()> {
        let zid = encode_path_segment(zone_id);
        let resp = self
            .http
            .post(format!("{}/api/v1/zones/{zid}/shuffle", self.base_url))
            .json(&json!({ "shuffle": shuffle }))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.check_empty(resp).await
    }

    /// Enable or disable Autoplay (automatic continuation after the user's queue finishes) on `zone_id`.
    pub async fn set_autoplay(&self, zone_id: &str, autoplay: bool) -> Result<()> {
        let zid = encode_path_segment(zone_id);
        let resp = self
            .http
            .post(format!("{}/api/v1/zones/{zid}/autoplay", self.base_url))
            .json(&json!({ "autoplay": autoplay }))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.check_empty(resp).await
    }

    /// Request blended acoustic-similarity and Discover-feed Autoplay continuation picks.
    pub async fn recommend_autoplay(
        &self,
        req: &AutoplayRecommendationsRequest,
    ) -> Result<AutoplayRecommendationsResponse> {
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/discover/autoplay-recommendations",
                self.base_url
            ))
            .json(req)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    // -------------------------------------------------------------------------
    // Isolated Plugin Manager & Bit-Perfect Mode
    // -------------------------------------------------------------------------

    /// Fetch installed WASM plugins, available bundled reference plugins, and global Bit-Perfect Mode state.
    pub async fn list_plugins(&self) -> Result<PluginManagerStatus> {
        let resp = self
            .http
            .get(format!("{}/api/v1/plugins", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Fetch manifest, permissions, settings, and live status for a single installed plugin.
    pub async fn get_plugin(&self, plugin_id: &str) -> Result<PluginInfo> {
        let pid = encode_path_segment(plugin_id);
        let resp = self
            .http
            .get(format!("{}/api/v1/plugins/{pid}", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Install a `.rplugin` archive from raw bytes (base64-encoded over REST).
    pub async fn install_plugin_bytes(
        &self,
        filename: Option<String>,
        archive_bytes: &[u8],
        enable: bool,
    ) -> Result<PluginInfo> {
        let b64 = base64::engine::general_purpose::STANDARD.encode(archive_bytes);
        let req = InstallPluginRequest {
            file_path: None,
            filename,
            archive_base64: Some(b64),
            enable,
        };
        let resp = self
            .http
            .post(format!("{}/api/v1/plugins/install", self.base_url))
            .json(&req)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Install a `.rplugin` archive from a filesystem path accessible to the server.
    pub async fn install_plugin_path(&self, path: &str, enable: bool) -> Result<PluginInfo> {
        let req = InstallPluginRequest {
            file_path: Some(path.to_string()),
            filename: None,
            archive_base64: None,
            enable,
        };
        let resp = self
            .http
            .post(format!("{}/api/v1/plugins/install", self.base_url))
            .json(&req)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Install one of the bundled official reference plugins by ID.
    pub async fn install_reference_plugin(&self, plugin_id: &str) -> Result<PluginInfo> {
        let pid = encode_path_segment(plugin_id);
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/plugins/reference/{pid}",
                self.base_url
            ))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Enable an installed plugin (pass `allow_non_bit_perfect = true` when enabling audio-modifying DSP).
    pub async fn enable_plugin(
        &self,
        plugin_id: &str,
        allow_non_bit_perfect: bool,
    ) -> Result<PluginInfo> {
        let pid = encode_path_segment(plugin_id);
        let resp = self
            .http
            .post(format!("{}/api/v1/plugins/{pid}/enable", self.base_url))
            .json(&EnablePluginRequest {
                allow_non_bit_perfect,
            })
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Disable an installed plugin without removing its configuration.
    pub async fn disable_plugin(&self, plugin_id: &str) -> Result<PluginInfo> {
        let pid = encode_path_segment(plugin_id);
        let resp = self
            .http
            .post(format!("{}/api/v1/plugins/{pid}/disable", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Permanently uninstall a plugin and remove its sandbox state.
    pub async fn uninstall_plugin(&self, plugin_id: &str) -> Result<()> {
        let pid = encode_path_segment(plugin_id);
        let resp = self
            .http
            .delete(format!("{}/api/v1/plugins/{pid}", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.check_empty(resp).await
    }

    /// Validate and update settings for an installed plugin.
    pub async fn update_plugin_settings(
        &self,
        plugin_id: &str,
        req: UpdatePluginSettingsRequest,
    ) -> Result<PluginInfo> {
        let pid = encode_path_segment(plugin_id);
        let resp = self
            .http
            .put(format!(
                "{}/api/v1/plugins/{pid}/settings",
                self.base_url
            ))
            .json(&req)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Run connectivity and authentication verification for a `music_source` plugin.
    pub async fn test_plugin_source(&self, plugin_id: &str) -> Result<PluginSourceTestResult> {
        let pid = encode_path_segment(plugin_id);
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/plugins/{pid}/source/verify",
                self.base_url
            ))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Run connectivity verification for a `metadata_provider` plugin.
    pub async fn test_plugin_metadata(&self, plugin_id: &str) -> Result<PluginSourceTestResult> {
        let pid = encode_path_segment(plugin_id);
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/plugins/{pid}/metadata/verify",
                self.base_url
            ))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Run connectivity verification for a `discover_provider` plugin.
    pub async fn test_plugin_discover(&self, plugin_id: &str) -> Result<PluginSourceTestResult> {
        let pid = encode_path_segment(plugin_id);
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/plugins/{pid}/discover/verify",
                self.base_url
            ))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Run connectivity verification for a `playback_observer` plugin.
    pub async fn test_plugin_observer(&self, plugin_id: &str) -> Result<PluginSourceTestResult> {
        let pid = encode_path_segment(plugin_id);
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/plugins/{pid}/observer/verify",
                self.base_url
            ))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Purge cached editorial metadata and media assets stored for `plugin_id`.
    pub async fn clear_plugin_metadata_cache(&self, plugin_id: &str) -> Result<()> {
        let pid = encode_path_segment(plugin_id);
        let resp = self
            .http
            .delete(format!(
                "{}/api/v1/plugins/{pid}/metadata/cache",
                self.base_url
            ))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.check_empty(resp).await
    }

    /// Synchronize a `music_source` plugin catalog incrementally.
    pub async fn sync_plugin_source(&self, plugin_id: &str) -> Result<PluginSourceSyncReport> {
        self.sync_plugin_source_with_mode(plugin_id, PluginSourceSyncMode::Incremental)
            .await
    }

    /// Synchronize a `music_source` plugin catalog using the requested `mode` (`Incremental` or `Full`).
    pub async fn sync_plugin_source_with_mode(
        &self,
        plugin_id: &str,
        mode: PluginSourceSyncMode,
    ) -> Result<PluginSourceSyncReport> {
        let pid = encode_path_segment(plugin_id);
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/plugins/{pid}/source/sync",
                self.base_url
            ))
            .timeout(LONG_REQUEST_TIMEOUT)
            .json(&PluginSourceSyncRequest { mode })
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Start a background catalog sync job for a `music_source` plugin and return immediately.
    pub async fn start_plugin_source_sync(
        &self,
        plugin_id: &str,
        mode: PluginSourceSyncMode,
    ) -> Result<PluginSourceSyncStatus> {
        let pid = encode_path_segment(plugin_id);
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/plugins/{pid}/source/sync/start",
                self.base_url
            ))
            .json(&PluginSourceSyncRequest { mode })
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Fetch live background sync progress for a `music_source` plugin.
    pub async fn get_plugin_source_sync_status(
        &self,
        plugin_id: &str,
    ) -> Result<PluginSourceSyncStatus> {
        let pid = encode_path_segment(plugin_id);
        let resp = self
            .http
            .get(format!(
                "{}/api/v1/plugins/{pid}/source/sync",
                self.base_url
            ))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Request cooperative cancellation of a running `music_source` plugin catalog sync.
    pub async fn stop_plugin_source_sync(
        &self,
        plugin_id: &str,
    ) -> Result<PluginSourceSyncStatus> {
        let pid = encode_path_segment(plugin_id);
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/plugins/{pid}/source/sync/stop",
                self.base_url
            ))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Query a `music_source` plugin's remote search API.
    pub async fn search_plugin_source(
        &self,
        plugin_id: &str,
        query: &str,
    ) -> Result<PluginSourceSearchResult> {
        let pid = encode_path_segment(plugin_id);
        let resp = self
            .http
            .get(format!(
                "{}/api/v1/plugins/{pid}/source/search",
                self.base_url
            ))
            .query(&[("q", query)])
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Trigger LAN renderer discovery inside a specific `renderer_protocol` plugin.
    pub async fn discover_plugin_renderers(
        &self,
        plugin_id: &str,
    ) -> Result<Vec<DiscoveredDevice>> {
        let pid = encode_path_segment(plugin_id);
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/plugins/{pid}/renderer/discover",
                self.base_url
            ))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Toggle global Bit-Perfect Mode (disabling signal-modifying DSP plugins when `enabled = true`).
    pub async fn set_bit_perfect_mode(&self, enabled: bool) -> Result<BitPerfectModeResponse> {
        let resp = self
            .http
            .post(format!("{}/api/v1/playback/bit-perfect-mode", self.base_url))
            .json(&BitPerfectModeRequest { enabled })
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Upload a binary asset blob (such as a convolution impulse response `.wav`) for a plugin setting `key`.
    pub async fn upload_plugin_blob(
        &self,
        plugin_id: &str,
        key: &str,
        filename: &str,
        bytes: &[u8],
    ) -> Result<PluginBlobInfo> {
        let pid = encode_path_segment(plugin_id);
        let key = encode_path_segment(key);
        let req = UploadPluginBlobRequest {
            filename: filename.to_string(),
            data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        };
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/plugins/{pid}/blobs/{key}",
                self.base_url
            ))
            .json(&req)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Inspect the active per-zone DSP plugin chain and bit-perfect status for `zone_id`.
    pub async fn get_zone_dsp(&self, zone_id: &str) -> Result<ZoneDspChainStatus> {
        let zid = encode_path_segment(zone_id);
        let resp = self
            .http
            .get(format!("{}/api/v1/zones/{zid}/dsp", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Toggle bit-perfect bypass for `zone_id`'s per-zone DSP chain.
    pub async fn set_zone_dsp_bit_perfect(
        &self,
        zone_id: &str,
        enabled: bool,
    ) -> Result<ZoneDspChainStatus> {
        let zid = encode_path_segment(zone_id);
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/zones/{zid}/dsp/bit-perfect",
                self.base_url
            ))
            .json(&BitPerfectModeRequest { enabled })
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Append a new DSP plugin instance to `zone_id`'s processing chain.
    pub async fn add_zone_dsp_instance(
        &self,
        zone_id: &str,
        req: AddZoneDspInstanceRequest,
    ) -> Result<ZoneDspChainStatus> {
        let zid = encode_path_segment(zone_id);
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/zones/{zid}/dsp/instances",
                self.base_url
            ))
            .json(&req)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Update enable state, label, or settings of a per-zone DSP instance.
    pub async fn update_zone_dsp_instance(
        &self,
        zone_id: &str,
        instance_id: &str,
        req: UpdateZoneDspInstanceRequest,
    ) -> Result<ZoneDspChainStatus> {
        let zid = encode_path_segment(zone_id);
        let iid = encode_path_segment(instance_id);
        let resp = self
            .http
            .put(format!(
                "{}/api/v1/zones/{zid}/dsp/instances/{iid}",
                self.base_url
            ))
            .json(&req)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Remove a DSP instance from `zone_id`'s processing chain.
    pub async fn remove_zone_dsp_instance(
        &self,
        zone_id: &str,
        instance_id: &str,
    ) -> Result<ZoneDspChainStatus> {
        let zid = encode_path_segment(zone_id);
        let iid = encode_path_segment(instance_id);
        let resp = self
            .http
            .delete(format!(
                "{}/api/v1/zones/{zid}/dsp/instances/{iid}",
                self.base_url
            ))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Reorder the execution sequence of DSP instances in `zone_id`.
    pub async fn reorder_zone_dsp(
        &self,
        zone_id: &str,
        instance_ids: Vec<String>,
    ) -> Result<ZoneDspChainStatus> {
        let zid = encode_path_segment(zone_id);
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/zones/{zid}/dsp/reorder",
                self.base_url
            ))
            .json(&ReorderZoneDspRequest { instance_ids })
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Upload a binary asset blob scoped to a single per-zone DSP instance.
    pub async fn upload_zone_dsp_blob(
        &self,
        zone_id: &str,
        instance_id: &str,
        key: &str,
        filename: &str,
        bytes: &[u8],
    ) -> Result<PluginBlobInfo> {
        let zid = encode_path_segment(zone_id);
        let iid = encode_path_segment(instance_id);
        let key = encode_path_segment(key);
        let req = UploadPluginBlobRequest {
            filename: filename.to_string(),
            data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        };
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/zones/{zid}/dsp/instances/{iid}/blobs/{key}",
                self.base_url
            ))
            .json(&req)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Evaluate a plugin's declarative UI plots and curves (`res_ui_evaluate`).
    pub async fn evaluate_plugin_ui(
        &self,
        plugin_id: &str,
        req: PluginUiEvaluateRequest,
    ) -> Result<PluginUiEvaluateResponse> {
        let pid = encode_path_segment(plugin_id);
        let resp = self
            .http
            .post(format!("{}/api/v1/plugins/{pid}/ui/evaluate", self.base_url))
            .json(&req)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Execute a declarative UI action (`res_ui_action`) on an installed plugin.
    pub async fn execute_plugin_ui_action(
        &self,
        plugin_id: &str,
        req: PluginUiActionRequest,
    ) -> Result<PluginUiActionResponse> {
        let pid = encode_path_segment(plugin_id);
        let resp = self
            .http
            .post(format!("{}/api/v1/plugins/{pid}/ui/action", self.base_url))
            .json(&req)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Evaluate declarative UI plots and curves for a per-zone DSP plugin instance.
    pub async fn evaluate_zone_dsp_ui(
        &self,
        zone_id: &str,
        instance_id: &str,
        req: PluginUiEvaluateRequest,
    ) -> Result<PluginUiEvaluateResponse> {
        let zid = encode_path_segment(zone_id);
        let iid = encode_path_segment(instance_id);
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/zones/{zid}/dsp/instances/{iid}/ui/evaluate",
                self.base_url
            ))
            .json(&req)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Execute a declarative UI action on a per-zone DSP plugin instance.
    pub async fn execute_zone_dsp_ui_action(
        &self,
        zone_id: &str,
        instance_id: &str,
        req: PluginUiActionRequest,
    ) -> Result<PluginUiActionResponse> {
        let zid = encode_path_segment(zone_id);
        let iid = encode_path_segment(instance_id);
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/zones/{zid}/dsp/instances/{iid}/ui/action",
                self.base_url
            ))
            .json(&req)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    // -------------------------------------------------------------------------
    // Server-Side Mixed-Source Playlists, M3U8 & Third-Party Source Imports
    // -------------------------------------------------------------------------

    /// Fetch a paginated slice of server-side playlists.
    pub async fn list_playlists_page(
        &self,
        limit: i64,
        offset: i64,
    ) -> Result<PaginatedResponse<Playlist>> {
        let resp = self
            .http
            .get(format!("{}/api/v1/playlists", self.base_url))
            .query(&[("limit", limit), ("offset", offset)])
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Fetch up to 2,000 server-side playlists.
    pub async fn list_playlists(&self) -> Result<Vec<Playlist>> {
        Ok(self.list_playlists_page(2000, 0).await?.items)
    }

    /// Create a new server-side playlist.
    pub async fn create_playlist(&self, req: CreatePlaylistRequest) -> Result<Playlist> {
        let resp = self
            .http
            .post(format!("{}/api/v1/playlists", self.base_url))
            .json(&req)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Fetch a playlist and its ordered track items.
    pub async fn get_playlist(&self, playlist_id: &str) -> Result<PlaylistDetail> {
        let pid = encode_path_segment(playlist_id);
        let resp = self
            .http
            .get(format!("{}/api/v1/playlists/{pid}", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Update a playlist's name and/or description.
    pub async fn update_playlist(
        &self,
        playlist_id: &str,
        req: UpdatePlaylistRequest,
    ) -> Result<Playlist> {
        let pid = encode_path_segment(playlist_id);
        let resp = self
            .http
            .put(format!("{}/api/v1/playlists/{pid}", self.base_url))
            .json(&req)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Delete a server-side playlist permanently.
    pub async fn delete_playlist(&self, playlist_id: &str) -> Result<()> {
        let pid = encode_path_segment(playlist_id);
        let resp = self
            .http
            .delete(format!("{}/api/v1/playlists/{pid}", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.check_empty(resp).await
    }

    /// Append tracks (local, NAS, or plugin-sourced) to a playlist.
    pub async fn add_playlist_tracks(
        &self,
        playlist_id: &str,
        req: AddPlaylistTracksRequest,
    ) -> Result<PlaylistDetail> {
        let pid = encode_path_segment(playlist_id);
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/playlists/{pid}/tracks",
                self.base_url
            ))
            .json(&req)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Remove a single entry (`item_id`) from a playlist.
    pub async fn remove_playlist_item(
        &self,
        playlist_id: &str,
        item_id: &str,
    ) -> Result<PlaylistDetail> {
        let pid = encode_path_segment(playlist_id);
        let iid = encode_path_segment(item_id);
        let resp = self
            .http
            .delete(format!(
                "{}/api/v1/playlists/{pid}/tracks/{iid}",
                self.base_url
            ))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Reorder playlist entries according to the supplied `item_ids` sequence.
    pub async fn reorder_playlist(
        &self,
        playlist_id: &str,
        item_ids: Vec<String>,
    ) -> Result<PlaylistDetail> {
        let pid = encode_path_segment(playlist_id);
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/playlists/{pid}/reorder",
                self.base_url
            ))
            .json(&ReorderPlaylistRequest { item_ids })
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Export a playlist as an extended M3U8 document (`#EXTM3U`).
    pub async fn export_playlist_m3u8(&self, playlist_id: &str) -> Result<String> {
        let pid = encode_path_segment(playlist_id);
        let resp = self
            .http
            .get(format!(
                "{}/api/v1/playlists/{pid}/export.m3u8",
                self.base_url
            ))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        let status = resp.status();
        if !status.is_success() {
            let text = read_response_text_bounded(resp, MAX_ERROR_BODY_BYTES)
                .await
                .unwrap_or_default();
            return Err(Self::http_error_from_response(status, &text));
        }
        read_response_text_bounded(resp, MAX_API_JSON_BYTES).await
    }

    /// Import an M3U/M3U8 playlist by matching entries against the local Resonance library.
    pub async fn import_m3u_playlist(
        &self,
        req: ImportM3uPlaylistRequest,
    ) -> Result<PlaylistImportReport> {
        let resp = self
            .http
            .post(format!("{}/api/v1/playlists/import/m3u", self.base_url))
            .json(&req)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// List remote playlists exposed by a `music_source` plugin.
    pub async fn list_plugin_source_playlists(
        &self,
        plugin_id: &str,
    ) -> Result<Vec<RemotePlaylistSummary>> {
        let pid = encode_path_segment(plugin_id);
        let resp = self
            .http
            .get(format!(
                "{}/api/v1/plugins/{pid}/source/playlists",
                self.base_url
            ))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Import a remote playlist from a `music_source` plugin into a Resonance playlist.
    pub async fn import_plugin_source_playlist(
        &self,
        plugin_id: &str,
        req: ImportRemotePlaylistRequest,
    ) -> Result<PlaylistImportReport> {
        let pid = encode_path_segment(plugin_id);
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/plugins/{pid}/source/playlists/import",
                self.base_url
            ))
            .json(&req)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Load a playlist into `zone_id`'s queue and begin playback at `start_index`.
    pub async fn play_playlist(
        &self,
        zone_id: &str,
        playlist_id: &str,
        start_index: usize,
        shuffle: bool,
    ) -> Result<SignalPath> {
        let zid = encode_path_segment(zone_id);
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/zones/{zid}/play-playlist",
                self.base_url
            ))
            .json(&json!({
                "playlist_id": playlist_id,
                "start_index": start_index,
                "shuffle": shuffle,
            }))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    // -------------------------------------------------------------------------
    // In-Library Discovery, Smart Mixes & Local Audio Feature Analysis
    // -------------------------------------------------------------------------

    /// Fetch personalized in-library discovery shelves for `lens`.
    pub async fn get_discover(
        &self,
        lens: DiscoverLens,
        limit: Option<usize>,
        seed: Option<u64>,
        seed_track_id: Option<&str>,
    ) -> Result<DiscoverOverview> {
        self.get_discover_with_refresh(lens, limit, seed, seed_track_id, false)
            .await
    }

    /// Fetch personalized discovery shelves with an optional cache-bypassing `refresh` flag.
    pub async fn get_discover_with_refresh(
        &self,
        lens: DiscoverLens,
        limit: Option<usize>,
        seed: Option<u64>,
        seed_track_id: Option<&str>,
        refresh: bool,
    ) -> Result<DiscoverOverview> {
        let mut params: Vec<(&str, String)> = vec![("lens", lens.as_str().to_string())];
        if let Some(l) = limit {
            params.push(("limit", l.to_string()));
        }
        if let Some(s) = seed {
            params.push(("seed", s.to_string()));
        }
        if let Some(tid) = seed_track_id {
            params.push(("seed_track_id", tid.to_string()));
        }
        if refresh {
            params.push(("refresh", "true".to_string()));
        }
        let resp = self
            .http
            .get(format!("{}/api/v1/discover", self.base_url))
            .query(&params)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Record explicit user taste feedback (love / skip / less-like-this) for discovery scoring.
    pub async fn submit_discover_feedback(
        &self,
        req: &DiscoverFeedbackRequest,
    ) -> Result<TrackListeningStats> {
        let resp = self
            .http
            .post(format!("{}/api/v1/discover/feedback", self.base_url))
            .json(req)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Persist a generated discovery mix as a regular server-side playlist.
    pub async fn save_discover_playlist(
        &self,
        req: &SaveDiscoverPlaylistRequest,
    ) -> Result<PlaylistDetail> {
        let resp = self
            .http
            .post(format!("{}/api/v1/discover/save-playlist", self.base_url))
            .json(req)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Fetch current discovery engine settings (local audio analysis and opt-in ListenBrainz similarity).
    pub async fn get_discover_config(&self) -> Result<DiscoverConfig> {
        let resp = self
            .http
            .get(format!("{}/api/v1/settings/discover", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Update discovery engine settings.
    pub async fn update_discover_config(&self, cfg: &DiscoverConfig) -> Result<DiscoverConfig> {
        let resp = self
            .http
            .post(format!("{}/api/v1/settings/discover", self.base_url))
            .json(cfg)
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Trigger local acoustic feature extraction (BPM, timbre, energy) across library tracks.
    pub async fn trigger_audio_analysis(
        &self,
        force: bool,
        track_ids: Option<Vec<String>>,
    ) -> Result<AudioAnalysisReport> {
        let resp = self
            .http
            .post(format!("{}/api/v1/discover/analyze-audio", self.base_url))
            .timeout(LONG_REQUEST_TIMEOUT)
            .json(&json!({
                "force": force,
                "track_ids": track_ids,
            }))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Fetch live progress of background local audio feature analysis.
    pub async fn get_audio_analysis_status(&self) -> Result<AudioAnalysisStatus> {
        let resp = self
            .http
            .get(format!(
                "{}/api/v1/discover/analyze-audio/status",
                self.base_url
            ))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Perform a confirmed server-side factory reset (wipes database, plugins, shares, and caches; never touches user music files).
    pub async fn factory_reset(&self) -> Result<FactoryResetReport> {
        let resp = self
            .http
            .post(format!("{}/api/v1/system/factory-reset", self.base_url))
            .json(&FactoryResetRequest { confirm: true })
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        self.parse_json(resp).await
    }

    /// Connect to the server's `/api/v1/events` WebSocket and forward events to a bounded channel.
    pub fn spawn_event_listener(&self) -> mpsc::Receiver<ServerEvent> {
        self.spawn_event_listener_with_status().0
    }

    /// Connect to the server's `/api/v1/events` WebSocket and return both the bounded event
    /// channel and a live `AtomicBool` indicating whether the WebSocket stream is currently
    /// connected (allowing clients such as the desktop GUI to back off fallback HTTP polling
    /// while push delivery is healthy).
    pub fn spawn_event_listener_with_status(
        &self,
    ) -> (
        mpsc::Receiver<ServerEvent>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;

        let (tx, rx) = mpsc::channel(256);
        let connected = Arc::new(AtomicBool::new(false));
        let connected_task = Arc::clone(&connected);
        let ws_url = build_events_ws_url(&self.base_url);
        let auth_token = self.auth_token.clone();

        tokio::spawn(async move {
            let mut dropped_events: u64 = 0;
            loop {
                connected_task.store(false, Ordering::Release);
                if tx.is_closed() {
                    return;
                }

                let mut req = match ws_url.as_str().into_client_request() {
                    Ok(r) => r,
                    Err(e) => {
                        warn!(url = %ws_url, error = %e, "invalid WebSocket URL");
                        return;
                    }
                };
                if let Some(ref token) = auth_token
                    && let Ok(val) =
                        tokio_tungstenite::tungstenite::http::HeaderValue::from_str(&format!(
                            "Bearer {token}"
                        ))
                {
                    req.headers_mut().insert(
                        tokio_tungstenite::tungstenite::http::header::AUTHORIZATION,
                        val,
                    );
                }

                let connect_res = tokio::select! {
                    _ = tx.closed() => return,
                    res = tokio::time::timeout(
                        DEFAULT_CONNECT_TIMEOUT,
                        tokio_tungstenite::connect_async(req),
                    ) => res,
                };

                match connect_res {
                    Ok(Ok((ws_stream, _))) => {
                        use futures_util::SinkExt as _;
                        connected_task.store(true, Ordering::Release);
                        debug!(url = %ws_url, "connected to Resonance event stream");
                        let (mut write, mut read) = ws_stream.split();
                        loop {
                            let next_msg = tokio::select! {
                                _ = tx.closed() => {
                                    connected_task.store(false, Ordering::Release);
                                    return;
                                }
                                msg = read.next() => msg,
                            };
                            let Some(msg_res) = next_msg else {
                                break;
                            };
                            match msg_res {
                                Ok(Message::Text(txt)) => {
                                    if let Ok(ev) = serde_json::from_str::<ServerEvent>(&txt) {
                                        if dropped_events > 0 {
                                            match tx.try_send(ServerEvent::EventsLagged {
                                                skipped: dropped_events,
                                            }) {
                                                Ok(()) => dropped_events = 0,
                                                Err(mpsc::error::TrySendError::Closed(_)) => {
                                                    connected_task.store(false, Ordering::Release);
                                                    return;
                                                }
                                                Err(mpsc::error::TrySendError::Full(_)) => {
                                                    dropped_events = dropped_events.saturating_add(1);
                                                    continue;
                                                }
                                            }
                                        }
                                        match tx.try_send(ev) {
                                            Ok(()) => {}
                                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                                connected_task.store(false, Ordering::Release);
                                                return;
                                            }
                                            Err(mpsc::error::TrySendError::Full(_)) => {
                                                dropped_events = dropped_events.saturating_add(1);
                                                debug!("dropping event for slow WebSocket consumer");
                                            }
                                        }
                                    }
                                }
                                Ok(Message::Ping(payload)) => {
                                    if write.send(Message::Pong(payload)).await.is_err() {
                                        break;
                                    }
                                }
                                Ok(Message::Close(_)) | Err(_) => break,
                                _ => {}
                            }
                        }
                        connected_task.store(false, Ordering::Release);
                    }
                    Ok(Err(e)) => {
                        warn!(url = %ws_url, error = %e, "WebSocket reconnect in 2s");
                    }
                    Err(_) => {
                        warn!(url = %ws_url, "WebSocket connect timed out; reconnect in 2s");
                    }
                }

                tokio::select! {
                    _ = tx.closed() => return,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
            }
        });

        (rx, connected)
    }
}

fn build_events_ws_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 8 && bytes[..8].eq_ignore_ascii_case(b"https://") {
        format!("wss://{}/api/v1/events", &trimmed[8..])
    } else if bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"http://") {
        format!("ws://{}/api/v1/events", &trimmed[7..])
    } else {
        format!("{trimmed}/api/v1/events")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn test_path_encoding_ws_url_upgrade_and_token_validation() {
        assert_eq!(encode_path_segment("local:hw:0,0"), "local:hw:0,0");
        assert_eq!(
            encode_path_segment("a/b?c=1#frag%20space"),
            "a%2Fb%3Fc%3D1%23frag%2520space"
        );
        assert_eq!(
            build_events_ws_url("HTTP://127.0.0.1:8765/"),
            "ws://127.0.0.1:8765/api/v1/events"
        );
        assert_eq!(
            build_events_ws_url("HTTPS://music.lan:8765"),
            "wss://music.lan:8765/api/v1/events"
        );
        // Multi-byte UTF-8 hostnames/prefixes must never panic on byte-index slicing.
        assert_eq!(
            build_events_ws_url("hudbáček.lan:8765"),
            "hudbáček.lan:8765/api/v1/events"
        );
        assert_eq!(
            build_events_ws_url("音楽.local:8765/"),
            "音楽.local:8765/api/v1/events"
        );
        assert_eq!(
            build_events_ws_url("https://héllo.test:8443/"),
            "wss://héllo.test:8443/api/v1/events"
        );
        assert_eq!(build_events_ws_url("🎵"), "🎵/api/v1/events");
        assert_eq!(build_events_ws_url(""), "/api/v1/events");

        assert!(ResonanceClient::try_with_auth_token("http://127.0.0.1:8765", Some("bad\ntoken".into())).is_err());
        assert!(ResonanceClient::try_with_auth_token("http://127.0.0.1:8765", Some("valid-token".into())).is_ok());
        assert!(RoomsCompanionClient::try_with_auth_token("http://127.0.0.1:8767", Some("bad\rtoken".into())).is_err());
        assert!(RoomsCompanionClient::try_with_auth_token("http://127.0.0.1:8767", Some("ok-token".into())).is_ok());

        let c = ResonanceClient::new("http://127.0.0.1:8765/");
        assert_eq!(
            c.lossless_wav_stream_url("trk#1/a", None),
            "http://127.0.0.1:8765/stream/track/trk%231%2Fa/lossless.wav"
        );
        assert_eq!(
            c.lossless_wav_stream_url("trk-1", Some(12_500)),
            "http://127.0.0.1:8765/stream/track/trk-1/lossless.wav?start_ms=12500"
        );
    }

    #[tokio::test]
    async fn test_client_http_bearer_encoding_shuffle_and_error_mapping() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen_requests);

        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = req.lines().next().unwrap_or("").to_string();
                log.lock().unwrap().push(req.clone());

                let (status, ct, body) = if first_line.starts_with("POST /api/v1/zones/zone%231/shuffle ") {
                    if !req.contains("authorization: Bearer tok-xyz")
                        && !req.contains("Authorization: Bearer tok-xyz")
                    {
                        (
                            "401 Unauthorized",
                            "application/json",
                            r#"{"code":"unauthorized","error":"missing token"}"#.to_string(),
                        )
                    } else {
                        ("204 No Content", "application/json", String::new())
                    }
                } else if first_line.starts_with("GET /api/v1/artwork/bad%3Fid ") {
                    (
                        "404 Not Found",
                        "application/json",
                        r#"{"code":"not_found","error":"artwork missing"}"#.to_string(),
                    )
                } else if first_line.starts_with("GET /api/v1/playlists/pl%231/export.m3u8 ") {
                    (
                        "422 Unprocessable Entity",
                        "application/json",
                        r#"{"code":"bit_perfect_blocked","error":"policy rejected"}"#.to_string(),
                    )
                } else if first_line.starts_with("GET /api/v1/status ") {
                    (
                        "200 OK",
                        "application/json",
                        r#"{"version":"0.1.0","api_version":1,"peer_id":"p1","display_name":"Alice","resonance_server_url":"http://127.0.0.1:8765","resonance_connected":true,"relay_mode":"disabled","relay_url":null,"direct_addrs":[],"room_count":0}"#.to_string(),
                    )
                } else {
                    ("404 Not Found", "application/json", r#"{"code":"not_found","error":"unknown"}"#.to_string())
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let base = format!("http://{addr}");
        let client = ResonanceClient::try_with_auth_token(&base, Some("tok-xyz".into())).unwrap();

        // Encodes `#` in zone ID and sends Bearer header + `{"shuffle":true}` body
        client.set_shuffle("zone#1", true).await.unwrap();

        // Binary/text helpers map ErrorResponse envelopes cleanly into typed ResonanceError
        let art_err = client.fetch_artwork_bytes("bad?id").await.unwrap_err();
        assert!(matches!(art_err, ResonanceError::NotFound(ref m) if m.contains("artwork missing")));

        let m3u_err = client.export_playlist_m3u8("pl#1").await.unwrap_err();
        assert!(matches!(m3u_err, ResonanceError::BitPerfectBlocked(ref m) if m.contains("policy rejected")));

        // RoomsCompanionClient parses status with Bearer header
        let rooms = RoomsCompanionClient::try_with_auth_token(&base, Some("tok-xyz".into())).unwrap();
        let st = rooms.status().await.unwrap();
        assert_eq!(st.display_name, "Alice");
        assert!(st.resonance_connected);

        let reqs = seen_requests.lock().unwrap();
        assert!(
            reqs.iter()
                .any(|r| r.contains("POST /api/v1/zones/zone%231/shuffle") && r.contains("\"shuffle\":true")),
            "expected encoded shuffle request with JSON payload"
        );
        srv.abort();
    }

    #[tokio::test]
    async fn test_bounded_http_response_readers_enforce_limits() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("GET /declared-too-big ") {
                    let resp = "HTTP/1.1 200 OK\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else if req.starts_with("GET /chunked-too-big ") {
                    let hdr = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let chunk = format!("{:x}\r\n{}\r\n0\r\n\r\n", 512, "x".repeat(512));
                    let _ = sock.write_all(chunk.as_bytes()).await;
                } else {
                    let body = "hello-bounded";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let http = Client::new();
        let r1 = http
            .get(format!("http://{addr}/declared-too-big"))
            .send()
            .await
            .unwrap();
        assert!(read_response_bytes_bounded(r1, 256).await.is_err());

        let r2 = http
            .get(format!("http://{addr}/chunked-too-big"))
            .send()
            .await
            .unwrap();
        assert!(read_response_bytes_bounded(r2, 256).await.is_err());

        let r3 = http
            .get(format!("http://{addr}/small"))
            .send()
            .await
            .unwrap();
        let text = read_response_text_bounded(r3, 256).await.unwrap();
        assert_eq!(text, "hello-bounded");

        srv.abort();
    }
}

