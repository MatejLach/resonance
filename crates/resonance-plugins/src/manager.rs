//! Central `PluginManager`: installs `.rplugin` packages, enforces Bit-Perfect Mode,
//! executes isolated DSP chains (`AudioDspPipeline`), bridges `music_source` streaming
//! plugins, and exposes `renderer_protocol` plugins as `resonance_protocol::Renderer`s.

use async_trait::async_trait;
use base64::Engine as _;
use chrono::Utc;
use reqwest::Client;
use resonance_audio::{AudioDspPipeline, DspOutputFormat, DspStageSummary};
use resonance_core::{
    AddZoneDspInstanceRequest, AudioCodec, AudioFormatSpec, BitPerfectModeResponse,
    BitPerfectPolicy, BitPerfectVerdict, DeviceCapabilities, DeviceStatus, DiscoveredDevice,
    DspTelemetry, EditorialImage, EditorialSection, ImportRemotePlaylistRequest,
    MAX_PLUGIN_BLOB_BYTES, PlaybackStatus, PlaylistImportReport, PluginBlobInfo, PluginCapability,
    PluginDiscoverItem, PluginDiscoverShelf, PluginInfo, PluginManagerStatus, PluginSettingKind,
    PluginSourceSearchResult, PluginSourceSyncMode, PluginSourceSyncReport, PluginSourceSyncState,
    PluginSourceSyncStatus, PluginSourceTestResult, PluginSourceTrack, PluginStatus,
    PluginTrackUri, PluginUiActionRequest, PluginUiActionResponse, PluginUiEvaluateRequest,
    PluginUiEvaluateResponse, PluginsConfig, RemotePlaylistSummary, RendererKind,
    ReorderZoneDspRequest, ResonanceError, Result, ServerEvent, SignalPath, SignalPathStage,
    SignalStageStatus, Track, UpdatePluginSettingsRequest, UpdateZoneDspInstanceRequest,
    UploadPluginBlobRequest, ZoneDspChainStatus, ZoneDspInstanceInfo,
};
use resonance_db::{Database, StoredPlugin, StoredZoneDspInstance, UpsertTrackInput};
use resonance_protocol::{
    PlayableStream, Renderer, RendererTransportSnapshot, StreamTransportPlan,
    decide_bit_perfect_stream,
};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, broadcast};
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::metadata_cache::{
    CachedPluginEditorial, CachedPluginLyrics, MAX_IMAGES_PER_ENTITY,
    MAX_PLUGIN_MEDIA_DOWNLOAD_BYTES, MAX_SECTIONS_PER_ENTITY, MAX_SHORT_TEXT_CHARS,
    MAX_SIMILAR_ARTISTS, MAX_TEXT_SECTION_CHARS, MAX_TITLE_CHARS, PluginMetadataCache,
    sanitize_and_reencode_raster_image, sanitize_external_url, sanitize_lyrics_text,
    sanitize_plain_text,
};
use crate::net_bridge::{
    AudioPumpStartConfig, AudioPumpStatus, MdnsDiscoveryEntry, PluginNetworkRegistry,
    SsdpDiscoveryEntry, TcpReadOutcome,
};
use crate::package::{parse_rplugin_bytes, parse_rplugin_file};
use crate::sandbox::{
    CompiledWasmPlugin, HostBridge, PluginHttpRequest, PluginHttpResponse, SandboxLimits,
    WasmDspInstance,
};
use crate::security::{
    ValidatingDnsResolver, effective_permissions_with_settings, read_response_bytes_bounded,
    sanitize_url_for_log, should_bypass_tls_verify_for_url, validate_and_merge_settings,
    validate_outbound_url,
};

/// Maximum HTTP response payload returned to a plugin RPC call (4 MiB).
const MAX_PLUGIN_HTTP_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Maximum raw lossless audio file fetched from a music_source plugin stream URL (512 MiB).
const MAX_SOURCE_AUDIO_BYTES: usize = 512 * 1024 * 1024;

/// Maximum aggregate RAM held by the in-memory binary blob LRU cache (64 MiB).
const MAX_BLOB_CACHE_BYTES: usize = 64 * 1024 * 1024;
/// Global concurrent blocking plugin RPC worker cap.
const MAX_GLOBAL_PLUGIN_RPC_CONCURRENCY: usize = 32;
/// Per-plugin concurrent blocking RPC worker cap so a hung LAN device cannot exhaust Tokio's blocking pool.
const MAX_PER_PLUGIN_RPC_CONCURRENCY: usize = 4;

struct CachedBlobEntry {
    data: Arc<Vec<u8>>,
    last_used_seq: u64,
}

#[derive(Default)]
struct BoundedBlobCacheState {
    seq: u64,
    total_bytes: usize,
    entries: HashMap<(String, String), CachedBlobEntry>,
}

/// Bounded LRU binary blob cache backed by SQLite (`plugin_blobs`).
/// Keeps active convolution IR / DSP blobs hot in memory up to 64 MiB and falls back to SQLite
/// on cache misses from blocking or dedicated audio threads.
struct BoundedBlobCache {
    db: Database,
    rt_handle: tokio::runtime::Handle,
    state: Mutex<BoundedBlobCacheState>,
}

impl BoundedBlobCache {
    fn new(db: Database, rt_handle: tokio::runtime::Handle) -> Self {
        Self {
            db,
            rt_handle,
            state: Mutex::new(BoundedBlobCacheState::default()),
        }
    }

    fn insert(&self, scope_id: String, key: String, bytes: Vec<u8>) {
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        let cache_key = (scope_id, key);
        if let Some(prev) = st.entries.remove(&cache_key) {
            st.total_bytes = st.total_bytes.saturating_sub(prev.data.len());
        }
        let len = bytes.len();
        if len > MAX_BLOB_CACHE_BYTES {
            // Single blob exceeds full cache budget; keep it in SQLite only.
            return;
        }
        st.seq = st.seq.wrapping_add(1);
        let seq = st.seq;
        st.entries.insert(
            cache_key,
            CachedBlobEntry {
                data: Arc::new(bytes),
                last_used_seq: seq,
            },
        );
        st.total_bytes = st.total_bytes.saturating_add(len);
        Self::evict_if_needed(&mut st);
    }

    fn retain_scopes<F>(&self, mut keep_scope: F)
    where
        F: FnMut(&str) -> bool,
    {
        if let Ok(mut st) = self.state.lock() {
            st.entries.retain(|(scope, _), _| keep_scope(scope));
            st.total_bytes = st
                .entries
                .values()
                .map(|e| e.data.len())
                .fold(0usize, usize::saturating_add);
        }
    }

    fn clear(&self) {
        if let Ok(mut st) = self.state.lock() {
            st.entries.clear();
            st.total_bytes = 0;
        }
    }

    fn total_bytes(&self) -> usize {
        self.state.lock().map(|st| st.total_bytes).unwrap_or(0)
    }

    fn evict_if_needed(st: &mut BoundedBlobCacheState) {
        while st.total_bytes > MAX_BLOB_CACHE_BYTES {
            let Some(oldest) = st
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used_seq)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = st.entries.remove(&oldest) {
                st.total_bytes = st.total_bytes.saturating_sub(removed.data.len());
            }
        }
    }

    fn get_cached(&self, scope_id: &str, plugin_id: &str, key: &str) -> Option<Arc<Vec<u8>>> {
        let mut st = self.state.lock().ok()?;
        let scope_key = (scope_id.to_string(), key.to_string());
        let hit_key = if st.entries.contains_key(&scope_key) {
            Some(scope_key)
        } else {
            let plugin_key = (plugin_id.to_string(), key.to_string());
            if st.entries.contains_key(&plugin_key) {
                Some(plugin_key)
            } else {
                None
            }
        }?;
        st.seq = st.seq.wrapping_add(1);
        let seq = st.seq;
        let entry = st.entries.get_mut(&hit_key)?;
        entry.last_used_seq = seq;
        Some(Arc::clone(&entry.data))
    }

    fn get_or_load(&self, scope_id: &str, plugin_id: &str, key: &str) -> Option<Arc<Vec<u8>>> {
        if let Some(hit) = self.get_cached(scope_id, plugin_id, key) {
            return Some(hit);
        }
        // Only perform blocking SQLite reload when not executing directly on a Tokio async worker
        // thread (dedicated audio threads and spawn_blocking workers are safe to block_on).
        if tokio::runtime::Handle::try_current().is_ok() {
            return None;
        }
        let db = self.db.clone();
        let scope = scope_id.to_string();
        let plugin = plugin_id.to_string();
        let k = key.to_string();
        let loaded = self.rt_handle.block_on(async move {
            if let Ok(Some((_, bytes))) = db.get_plugin_blob(&scope, &k).await {
                return Some((scope, bytes));
            }
            if plugin != scope
                && let Ok(Some((_, bytes))) = db.get_plugin_blob(&plugin, &k).await
            {
                return Some((plugin, bytes));
            }
            None
        });
        let (loaded_scope, bytes) = loaded?;
        let arc = Arc::new(bytes.clone());
        self.insert(loaded_scope, key.to_string(), bytes);
        Some(arc)
    }

    async fn warm_scope(&self, scope_id: &str) {
        let Ok(metas) = self.db.list_plugin_blobs(scope_id).await else {
            return;
        };
        for meta in metas {
            if self.total_bytes().saturating_add(meta.byte_len) > MAX_BLOB_CACHE_BYTES {
                break;
            }
            if let Ok(Some((_fname, bytes))) = self.db.get_plugin_blob(scope_id, &meta.key).await {
                self.insert(scope_id.to_string(), meta.key, bytes);
            }
        }
    }
}

type BlobCache = Arc<BoundedBlobCache>;

struct ActiveDspEntry {
    instance_id: Option<String>,
    plugin_id: String,
    label: String,
    settings: Map<String, Value>,
    instance: WasmDspInstance,
}

#[derive(Debug, Clone, Default)]
struct TelemetryAccumulator {
    processing_speed_x: f64,
    clipped_samples: u64,
    peak_abs: f64,
    samples_observed: bool,
}

impl TelemetryAccumulator {
    fn reset_track(&mut self) {
        self.clipped_samples = 0;
        self.peak_abs = 0.0;
    }

    fn record_processing(&mut self, audio_secs: f64, wall_secs: f64) {
        if audio_secs <= 0.0 {
            return;
        }
        let speed = (audio_secs / wall_secs.max(1e-7)).clamp(0.01, 99_999.0);
        if self.processing_speed_x <= 0.0 {
            self.processing_speed_x = speed;
        } else {
            self.processing_speed_x = self.processing_speed_x * 0.8 + speed * 0.2;
        }
        self.samples_observed = true;
    }

    fn record_quantize(&mut self, clipped: u64, peak_abs: f64) {
        self.clipped_samples = self.clipped_samples.saturating_add(clipped);
        if peak_abs.is_finite() {
            // Smooth decay so recent peaks remain visible in live UI
            self.peak_abs = peak_abs.max(self.peak_abs * 0.85);
            self.samples_observed = true;
        }
    }

    fn snapshot(&self) -> Option<DspTelemetry> {
        if !self.samples_observed {
            return None;
        }
        let peak_dbfs = if self.peak_abs <= 1e-9 {
            -144.0
        } else {
            (20.0 * self.peak_abs.log10()).clamp(-144.0, 24.0)
        };
        Some(DspTelemetry {
            processing_speed_x: (self.processing_speed_x * 10.0).round() / 10.0,
            clipped_samples: self.clipped_samples,
            peak_dbfs: (peak_dbfs * 10.0).round() / 10.0,
        })
    }
}

struct ZoneDspRuntime {
    bit_perfect_mode: Option<bool>,
    stored_instances: Vec<StoredZoneDspInstance>,
    active_chain: Vec<ActiveDspEntry>,
    last_sample_rate: u32,
    last_channels: u8,
    last_bit_depth: u8,
    telemetry: TelemetryAccumulator,
}

impl Default for ZoneDspRuntime {
    fn default() -> Self {
        Self {
            bit_perfect_mode: None,
            stored_instances: Vec::new(),
            active_chain: Vec::new(),
            last_sample_rate: 44_100,
            last_channels: 2,
            last_bit_depth: 16,
            telemetry: TelemetryAccumulator::default(),
        }
    }
}

struct PluginRuntimeState {
    compiled: HashMap<String, CompiledWasmPlugin>,
    stored: HashMap<String, StoredPlugin>,
    dsp_chain: Vec<ActiveDspEntry>,
    zones: HashMap<String, ZoneDspRuntime>,
    last_sample_rate: u32,
    last_channels: u8,
    last_bit_depth: u8,
    global_telemetry: TelemetryAccumulator,
}

impl PluginRuntimeState {
    fn zone_entry_mut(&mut self, zone_id: &str) -> &mut ZoneDspRuntime {
        let sr = self.last_sample_rate;
        let ch = self.last_channels;
        let bd = self.last_bit_depth;
        self.zones
            .entry(zone_id.to_string())
            .or_insert_with(|| ZoneDspRuntime {
                last_sample_rate: sr,
                last_channels: ch,
                last_bit_depth: bd,
                ..ZoneDspRuntime::default()
            })
    }
}

struct ActiveSourceSyncJob {
    status: PluginSourceSyncStatus,
    started_instant: Instant,
    cancel: Arc<AtomicBool>,
    done_notify: Arc<Notify>,
}

#[derive(Clone)]
struct PluginHttpClients {
    public_verified: Client,
    public_insecure: Client,
    lan_verified: Client,
    lan_insecure: Client,
}

impl PluginHttpClients {
    fn build_all() -> Result<Self> {
        let make = |allow_lan: bool, insecure_tls: bool| -> Result<Client> {
            let mut b = Client::builder()
                .timeout(Duration::from_secs(15))
                .redirect(reqwest::redirect::Policy::none())
                .dns_resolver(Arc::new(ValidatingDnsResolver { allow_lan }))
                .user_agent(format!(
                    "Resonance/{} (https://resonance-player.org)",
                    env!("CARGO_PKG_VERSION")
                ));
            if insecure_tls {
                b = b.danger_accept_invalid_certs(true);
            }
            b.build()
                .map_err(|e| ResonanceError::Network(format!("failed building plugin HTTP client: {e}")))
        };
        Ok(Self {
            public_verified: make(false, false)?,
            public_insecure: make(false, true)?,
            lan_verified: make(true, false)?,
            lan_insecure: make(true, true)?,
        })
    }

    fn select(&self, allow_lan: bool, insecure_tls: bool) -> Client {
        match (allow_lan, insecure_tls) {
            (false, false) => self.public_verified.clone(),
            (false, true) => self.public_insecure.clone(),
            (true, false) => self.lan_verified.clone(),
            (true, true) => self.lan_insecure.clone(),
        }
    }
}

const MAX_CACHED_REMOTE_TRACKS: usize = 4;
const MAX_CACHED_REMOTE_TRACK_BYTES: u64 = 512 * 1024 * 1024;

/// A verified, disk-backed audio payload fetched from a `music_source` plugin.
/// Opening independent read descriptors via [`CachedRemoteTrack::reopen`] allows concurrent
/// HTTP Range requests, WAV unpacking, metering, and multi-zone playback without full-file RAM copies.
#[derive(Clone)]
pub struct CachedRemoteTrack {
    file: Arc<tempfile::NamedTempFile>,
    total_len: u64,
    label: String,
}

impl CachedRemoteTrack {
    /// Open a fresh, independent read-only descriptor positioned at byte 0.
    pub fn reopen(&self) -> Result<std::fs::File> {
        self.file.reopen().map_err(ResonanceError::from)
    }

    /// Total verified byte length of the cached track on disk.
    pub fn total_len(&self) -> u64 {
        self.total_len
    }

    /// Sanitized source description suitable for Signal Path and diagnostic logs.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Read the full verified payload into memory (used by legacy byte-oriented callers and tests).
    pub async fn read_all_bytes(&self) -> Result<Vec<u8>> {
        let mut f = self.reopen()?;
        tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
            use std::io::Read;
            let mut out = Vec::new();
            f.read_to_end(&mut out)?;
            Ok(out)
        })
        .await
        .map_err(|e| {
            ResonanceError::Io(std::io::Error::other(format!(
                "cached track read task failed: {e}"
            )))
        })?
        .map_err(ResonanceError::from)
    }
}

#[derive(Clone)]
enum CachedFetchError {
    BitPerfectBlocked(String),
    Network(String),
    Protocol { protocol: String, message: String },
    Decode(String),
    Plugin(String),
    PluginNotFound(String),
    InvalidArgument(String),
    Other(String),
}

impl CachedFetchError {
    fn from_err(err: &ResonanceError) -> Self {
        match err {
            ResonanceError::BitPerfectBlocked(m) => Self::BitPerfectBlocked(m.clone()),
            ResonanceError::Network(m) => Self::Network(m.clone()),
            ResonanceError::Protocol { protocol, message } => Self::Protocol {
                protocol: protocol.clone(),
                message: message.clone(),
            },
            ResonanceError::Decode(m) => Self::Decode(m.clone()),
            ResonanceError::Plugin(m) => Self::Plugin(m.clone()),
            ResonanceError::PluginNotFound(m) => Self::PluginNotFound(m.clone()),
            ResonanceError::InvalidArgument(m) => Self::InvalidArgument(m.clone()),
            other => Self::Other(other.to_string()),
        }
    }

    fn into_err(self) -> ResonanceError {
        match self {
            Self::BitPerfectBlocked(m) => ResonanceError::BitPerfectBlocked(m),
            Self::Network(m) => ResonanceError::Network(m),
            Self::Protocol { protocol, message } => ResonanceError::Protocol { protocol, message },
            Self::Decode(m) => ResonanceError::Decode(m),
            Self::Plugin(m) => ResonanceError::Plugin(m),
            Self::PluginNotFound(m) => ResonanceError::PluginNotFound(m),
            Self::InvalidArgument(m) => ResonanceError::InvalidArgument(m),
            Self::Other(m) => ResonanceError::Network(m),
        }
    }
}

type SingleFlightResult = std::result::Result<CachedRemoteTrack, CachedFetchError>;

struct CachedRemoteTrackEntry {
    plugin_id: String,
    cached: CachedRemoteTrack,
    last_used_seq: u64,
}

#[derive(Default)]
struct RemoteTrackCacheState {
    seq: u64,
    generation: u64,
    entries: HashMap<String, CachedRemoteTrackEntry>,
    in_flight: HashMap<String, (u64, tokio::sync::watch::Receiver<Option<SingleFlightResult>>)>,
}

enum RemoteFetchPlan {
    Hit(CachedRemoteTrack),
    Wait(tokio::sync::watch::Receiver<Option<SingleFlightResult>>),
    Lead {
        generation: u64,
        tx: tokio::sync::watch::Sender<Option<SingleFlightResult>>,
    },
}

struct RemoteTrackCache {
    state: tokio::sync::Mutex<RemoteTrackCacheState>,
}

impl RemoteTrackCache {
    fn new() -> Self {
        Self {
            state: tokio::sync::Mutex::new(RemoteTrackCacheState::default()),
        }
    }

    async fn begin_fetch(&self, key: &str) -> RemoteFetchPlan {
        let mut st = self.state.lock().await;
        if st.entries.contains_key(key) {
            let seq = st.seq.wrapping_add(1);
            st.seq = seq;
            if let Some(entry) = st.entries.get_mut(key) {
                entry.last_used_seq = seq;
                return RemoteFetchPlan::Hit(entry.cached.clone());
            }
        }
        if let Some((_, rx)) = st.in_flight.get(key) {
            return RemoteFetchPlan::Wait(rx.clone());
        }
        let (tx, rx) = tokio::sync::watch::channel(None);
        let generation = st.generation;
        st.in_flight.insert(key.to_string(), (generation, rx));
        RemoteFetchPlan::Lead { generation, tx }
    }

    async fn complete_lead(
        &self,
        key: &str,
        plugin_id: &str,
        lead_gen: u64,
        tx: tokio::sync::watch::Sender<Option<SingleFlightResult>>,
        result: Result<CachedRemoteTrack>,
    ) -> Result<CachedRemoteTrack> {
        let mut st = self.state.lock().await;
        if st.in_flight.get(key).is_some_and(|(g, _)| *g == lead_gen) {
            st.in_flight.remove(key);
        }
        match result {
            Ok(cached) => {
                if st.generation == lead_gen && cached.total_len <= MAX_CACHED_REMOTE_TRACK_BYTES {
                    st.seq = st.seq.wrapping_add(1);
                    let seq = st.seq;
                    st.entries.insert(
                        key.to_string(),
                        CachedRemoteTrackEntry {
                            plugin_id: plugin_id.to_string(),
                            cached: cached.clone(),
                            last_used_seq: seq,
                        },
                    );
                    Self::evict_if_needed(&mut st);
                }
                let _ = tx.send(Some(Ok(cached.clone())));
                Ok(cached)
            }
            Err(err) => {
                let _ = tx.send(Some(Err(CachedFetchError::from_err(&err))));
                Err(err)
            }
        }
    }

    async fn abort_lead(&self, key: &str, lead_gen: u64) {
        let mut st = self.state.lock().await;
        if st.in_flight.get(key).is_some_and(|(g, _)| *g == lead_gen) {
            st.in_flight.remove(key);
        }
    }

    async fn invalidate_plugin(&self, plugin_id: &str) {
        let mut st = self.state.lock().await;
        st.generation = st.generation.wrapping_add(1);
        st.entries.retain(|_, e| e.plugin_id != plugin_id);
        let prefix = format!("plugin://{plugin_id}/");
        st.in_flight.retain(|k, _| !k.starts_with(&prefix));
    }

    async fn invalidate_all(&self) {
        let mut st = self.state.lock().await;
        st.generation = st.generation.wrapping_add(1);
        st.entries.clear();
        st.in_flight.clear();
    }

    fn evict_if_needed(st: &mut RemoteTrackCacheState) {
        loop {
            let total_bytes: u64 = st
                .entries
                .values()
                .map(|e| e.cached.total_len)
                .fold(0u64, u64::saturating_add);
            if st.entries.len() <= MAX_CACHED_REMOTE_TRACKS
                && total_bytes <= MAX_CACHED_REMOTE_TRACK_BYTES
            {
                break;
            }
            let Some(oldest_key) = st
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used_seq)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            st.entries.remove(&oldest_key);
        }
    }
}

struct PluginManagerInner {
    db: Database,
    metadata_cache: PluginMetadataCache,
    config: PluginsConfig,
    events: broadcast::Sender<ServerEvent>,
    http_clients: PluginHttpClients,
    strict_bit_perfect_mode: AtomicBool,
    dsp_revision: AtomicU64,
    dsp_volume_revision: AtomicU64,
    dsp_rebuild_lock: Mutex<()>,
    blobs: BlobCache,
    remote_track_cache: Arc<RemoteTrackCache>,
    net: Arc<PluginNetworkRegistry>,
    artwork_cache_dir: RwLock<PathBuf>,
    state: Mutex<PluginRuntimeState>,
    sync_jobs: Mutex<HashMap<String, ActiveSourceSyncJob>>,
    metadata_cooldowns: Mutex<HashMap<String, Instant>>,
    artist_photo_semaphore: Arc<tokio::sync::Semaphore>,
    observer_semaphore: Arc<tokio::sync::Semaphore>,
    rpc_global_semaphore: Arc<tokio::sync::Semaphore>,
    rpc_plugin_semaphores: Mutex<HashMap<String, Arc<tokio::sync::Semaphore>>>,
}

/// Thread-safe coordinator for all isolated Resonance plugins and per-zone DSP chains.
#[derive(Clone)]
pub struct PluginManager {
    inner: Arc<PluginManagerInner>,
}

/// Read-only, strictly offline blob bridge for real-time Audio DSP sandboxes.
/// Serves hot blobs from the 64 MiB LRU cache and lazily reloads evicted blobs from SQLite.
struct DspBlobHostBridge {
    blobs: BlobCache,
}

impl HostBridge for DspBlobHostBridge {
    fn kv_get(&self, _plugin_id: &str, _key: &str) -> Option<Vec<u8>> {
        None
    }

    fn kv_set(&self, _plugin_id: &str, _key: &str, _value: &[u8]) -> Result<()> {
        Err(ResonanceError::Plugin(
            "KV storage is unavailable in offline DSP context".into(),
        ))
    }

    fn http_request(&self, _req: &PluginHttpRequest) -> Result<PluginHttpResponse> {
        Err(ResonanceError::Plugin(
            "HTTP requests are forbidden in offline DSP context".into(),
        ))
    }

    fn blob_len(&self, scope_id: &str, plugin_id: &str, key: &str) -> Option<usize> {
        self.blobs
            .get_or_load(scope_id, plugin_id, key)
            .map(|b| b.len())
    }

    fn blob_read(
        &self,
        scope_id: &str,
        plugin_id: &str,
        key: &str,
        offset: usize,
        max_len: usize,
    ) -> Option<Vec<u8>> {
        let data = self.blobs.get_or_load(scope_id, plugin_id, key)?;
        if offset >= data.len() {
            return Some(Vec::new());
        }
        let end = offset.saturating_add(max_len).min(data.len());
        Some(data[offset..end].to_vec())
    }
}

/// Host capability bridge backed by SQLite `plugin_kv`, blob cache, SSRF-firewalled `reqwest::Client`,
/// and LAN networking & paced audio pump registry.
struct RuntimeHostBridge {
    db: Database,
    blobs: BlobCache,
    http_client: Client,
    http_client_insecure: Client,
    settings: Map<String, Value>,
    last_http_error: Arc<Mutex<Option<String>>>,
    net: Arc<PluginNetworkRegistry>,
    compiled: CompiledWasmPlugin,
    rt_handle: tokio::runtime::Handle,
}

fn format_plugin_http_error(context: &str, err: &reqwest::Error, tls_verified: bool) -> String {
    let mut chain = err.to_string();
    let mut cur: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(err);
    while let Some(src) = cur {
        chain.push_str(": ");
        chain.push_str(&src.to_string());
        cur = src.source();
    }
    let lower = chain.to_ascii_lowercase();
    if tls_verified
        && (lower.contains("certificate")
            || lower.contains("unknownissuer")
            || lower.contains("unknown issuer")
            || lower.contains("self-signed")
            || lower.contains("self signed")
            || lower.contains("tls")
            || lower.contains("handshake"))
    {
        return format!(
            "{context}: HTTPS certificate verification failed — if this server uses a self-signed certificate, disable 'Verify HTTPS Certificates' in the plugin settings ({chain})"
        );
    }
    format!("{context}: {chain}")
}

impl HostBridge for RuntimeHostBridge {
    fn kv_get(&self, plugin_id: &str, key: &str) -> Option<Vec<u8>> {
        let db = self.db.clone();
        let pid = plugin_id.to_string();
        let k = key.to_string();
        self.rt_handle
            .block_on(async move { db.plugin_kv_get(&pid, &k).await.ok().flatten() })
    }

    fn kv_set(&self, plugin_id: &str, key: &str, value: &[u8]) -> Result<()> {
        let db = self.db.clone();
        let pid = plugin_id.to_string();
        let k = key.to_string();
        let v = value.to_vec();
        self.rt_handle
            .block_on(async move { db.plugin_kv_set(&pid, &k, &v).await })
    }

    fn blob_len(&self, scope_id: &str, plugin_id: &str, key: &str) -> Option<usize> {
        self.blobs
            .get_or_load(scope_id, plugin_id, key)
            .map(|b| b.len())
    }

    fn blob_read(
        &self,
        scope_id: &str,
        plugin_id: &str,
        key: &str,
        offset: usize,
        max_len: usize,
    ) -> Option<Vec<u8>> {
        let data = self.blobs.get_or_load(scope_id, plugin_id, key)?;
        if offset >= data.len() {
            return Some(Vec::new());
        }
        let end = offset.saturating_add(max_len).min(data.len());
        Some(data[offset..end].to_vec())
    }

    fn http_request(&self, req: &PluginHttpRequest) -> Result<PluginHttpResponse> {
        let bypass_tls = should_bypass_tls_verify_for_url(&req.url, &self.settings);
        let client = if bypass_tls {
            self.http_client_insecure.clone()
        } else {
            self.http_client.clone()
        };
        let last_err = Arc::clone(&self.last_http_error);
        let req = req.clone();
        self.rt_handle.block_on(async move {
            let method = reqwest::Method::from_bytes(req.method.to_ascii_uppercase().as_bytes())
                .map_err(|_| ResonanceError::Plugin(format!("invalid HTTP method '{}'", req.method)))?;
            let mut builder = client.request(method, &req.url);
            for (k, v) in &req.headers {
                builder = builder.header(k, v);
            }
            if let Some(body) = req.body {
                builder = builder.body(body);
            }
            let resp = builder.send().await.map_err(|e| {
                let detail = format_plugin_http_error("plugin HTTP request failed", &e, !bypass_tls);
                if let Ok(mut slot) = last_err.lock() {
                    *slot = Some(detail.clone());
                }
                ResonanceError::Network(detail)
            })?;
            let status = resp.status().as_u16();
            let mut headers = BTreeMap::new();
            for (k, v) in resp.headers() {
                if let Ok(vs) = v.to_str() {
                    headers.insert(k.as_str().to_ascii_lowercase(), vs.to_string());
                }
            }
            let bytes =
                read_response_bytes_bounded(resp, MAX_PLUGIN_HTTP_BODY_BYTES, "plugin HTTP response")
                    .await?;
            let body = String::from_utf8_lossy(&bytes).into_owned();
            Ok(PluginHttpResponse {
                status,
                headers,
                body,
                error: None,
            })
        })
    }

    fn ssdp_discover(
        &self,
        st: &str,
        timeout_ms: u64,
        perms: &resonance_core::PluginPermissions,
    ) -> Result<Vec<SsdpDiscoveryEntry>> {
        let net = Arc::clone(&self.net);
        let st = st.to_string();
        let perms = perms.clone();
        self.rt_handle
            .block_on(async move { net.ssdp_discover(&st, timeout_ms, &perms).await })
    }

    fn mdns_discover(
        &self,
        service_type: &str,
        timeout_ms: u64,
        perms: &resonance_core::PluginPermissions,
    ) -> Result<Vec<MdnsDiscoveryEntry>> {
        let net = Arc::clone(&self.net);
        let svc = service_type.to_string();
        let perms = perms.clone();
        self.rt_handle
            .block_on(async move { net.mdns_discover(&svc, timeout_ms, &perms).await })
    }

    fn tcp_connect(
        &self,
        plugin_id: &str,
        host: &str,
        port: u16,
        use_tls: bool,
        insecure_lan_tls: bool,
        timeout_ms: u64,
        perms: &resonance_core::PluginPermissions,
    ) -> Result<i32> {
        let net = Arc::clone(&self.net);
        let pid = plugin_id.to_string();
        let host = host.to_string();
        let perms = perms.clone();
        self.rt_handle.block_on(async move {
            net.tcp_connect(
                &pid,
                &host,
                port,
                use_tls,
                insecure_lan_tls,
                timeout_ms,
                &perms,
            )
            .await
        })
    }

    fn tcp_write(&self, plugin_id: &str, handle: i32, data: &[u8]) -> Result<usize> {
        let net = Arc::clone(&self.net);
        let pid = plugin_id.to_string();
        let bytes = data.to_vec();
        self.rt_handle
            .block_on(async move { net.tcp_write(&pid, handle, &bytes).await })
    }

    fn tcp_read(
        &self,
        plugin_id: &str,
        handle: i32,
        max_len: usize,
        timeout_ms: u64,
    ) -> Result<TcpReadOutcome> {
        let net = Arc::clone(&self.net);
        let pid = plugin_id.to_string();
        self.rt_handle
            .block_on(async move { net.tcp_read(&pid, handle, max_len, timeout_ms).await })
    }

    fn tcp_close(&self, plugin_id: &str, handle: i32) -> Result<()> {
        self.net.tcp_close(plugin_id, handle)
    }

    fn udp_bind(
        &self,
        plugin_id: &str,
        local_port: u16,
        perms: &resonance_core::PluginPermissions,
    ) -> Result<i32> {
        let net = Arc::clone(&self.net);
        let pid = plugin_id.to_string();
        let perms = perms.clone();
        self.rt_handle
            .block_on(async move { net.udp_bind(&pid, local_port, &perms).await })
    }

    fn udp_local_port(&self, plugin_id: &str, handle: i32) -> Result<u16> {
        self.net.udp_local_port(plugin_id, handle)
    }

    fn udp_send(
        &self,
        plugin_id: &str,
        handle: i32,
        host: &str,
        port: u16,
        data: &[u8],
        perms: &resonance_core::PluginPermissions,
    ) -> Result<usize> {
        let net = Arc::clone(&self.net);
        let pid = plugin_id.to_string();
        let host = host.to_string();
        let bytes = data.to_vec();
        let perms = perms.clone();
        self.rt_handle
            .block_on(async move { net.udp_send(&pid, handle, &host, port, &bytes, &perms).await })
    }

    fn udp_close(&self, plugin_id: &str, handle: i32) -> Result<()> {
        self.net.udp_close(plugin_id, handle)
    }

    fn audio_pump_start(
        &self,
        plugin_id: &str,
        cfg: AudioPumpStartConfig,
        perms: &resonance_core::PluginPermissions,
    ) -> Result<i32> {
        let net = Arc::clone(&self.net);
        let pid = plugin_id.to_string();
        let compiled = self.compiled.clone();
        let perms = perms.clone();
        let client = self.http_client.clone();
        self.rt_handle.block_on(async move {
            net.audio_pump_start(&pid, compiled, cfg, &perms, &client)
                .await
        })
    }

    fn audio_pump_control(&self, plugin_id: &str, pump_id: i32, op: i32, arg: u64) -> Result<()> {
        self.net.audio_pump_control(plugin_id, pump_id, op, arg)
    }

    fn audio_pump_status(&self, plugin_id: &str, pump_id: i32) -> Result<AudioPumpStatus> {
        self.net.audio_pump_status(plugin_id, pump_id)
    }
}

impl PluginManager {
    /// Initialize the PluginManager, restore installed `.rplugin` packages, per-zone DSP chains,
    /// and binary blobs from SQLite + disk, and enforce `strict_bit_perfect_mode`.
    pub async fn new(
        db: Database,
        config: PluginsConfig,
        events: broadcast::Sender<ServerEvent>,
    ) -> Result<Self> {
        if !config.plugins_dir.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(&config.plugins_dir);
        }

        let http_clients = PluginHttpClients::build_all()?;

        let strict_bp = db
            .get_strict_bit_perfect_mode()
            .await
            .ok()
            .flatten()
            .unwrap_or(config.strict_bit_perfect_mode);

        let default_art_dir = config
            .plugins_dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join("artwork"))
            .unwrap_or_else(|| config.plugins_dir.join("artwork"));

        let metadata_cache =
            PluginMetadataCache::open(config.plugins_dir.join("metadata_cache")).await?;

        let rt_handle = tokio::runtime::Handle::current();
        let blobs = Arc::new(BoundedBlobCache::new(db.clone(), rt_handle));
        let manager = Self {
            inner: Arc::new(PluginManagerInner {
                db,
                metadata_cache,
                config,
                events,
                http_clients,
                strict_bit_perfect_mode: AtomicBool::new(strict_bp),
                dsp_revision: AtomicU64::new(1),
                dsp_volume_revision: AtomicU64::new(1),
                dsp_rebuild_lock: Mutex::new(()),
                blobs,
                remote_track_cache: Arc::new(RemoteTrackCache::new()),
                net: Arc::new(PluginNetworkRegistry::new()),
                artwork_cache_dir: RwLock::new(default_art_dir),
                state: Mutex::new(PluginRuntimeState {
                    compiled: HashMap::new(),
                    stored: HashMap::new(),
                    dsp_chain: Vec::new(),
                    zones: HashMap::new(),
                    last_sample_rate: 44_100,
                    last_channels: 2,
                    last_bit_depth: 16,
                    global_telemetry: TelemetryAccumulator::default(),
                }),
                sync_jobs: Mutex::new(HashMap::new()),
                metadata_cooldowns: Mutex::new(HashMap::new()),
                artist_photo_semaphore: Arc::new(tokio::sync::Semaphore::new(2)),
                observer_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
                rpc_global_semaphore: Arc::new(tokio::sync::Semaphore::new(
                    MAX_GLOBAL_PLUGIN_RPC_CONCURRENCY,
                )),
                rpc_plugin_semaphores: Mutex::new(HashMap::new()),
            }),
        };

        manager.restore_installed_plugins().await;
        Ok(manager)
    }

    /// Configure the directory where cover art downloaded from `music_source` plugins is cached.
    pub fn with_artwork_cache_dir(self, dir: PathBuf) -> Self {
        if let Ok(mut guard) = self.inner.artwork_cache_dir.write() {
            *guard = dir;
        }
        self
    }

    async fn restore_installed_plugins(&self) {
        if !self.inner.config.enabled {
            return;
        }
        let Ok(rows) = self.inner.db.list_plugins().await else {
            return;
        };
        let strict_bp = self.is_strict_bit_perfect_mode();
        let mut active_dsp_scopes: Vec<String> = Vec::new();
        for mut stored in rows {
            if strict_bp && stored.affects_bit_perfect && stored.enabled {
                stored.enabled = false;
                let _ = self.inner.db.set_plugin_enabled(&stored.manifest.id, false).await;
            }
            if let Ok(Some((_, bundled_bytes))) =
                crate::reference_plugins::build_reference_rplugin_by_id(&stored.manifest.id)
                && let Ok(bundled_pkg) = parse_rplugin_bytes(&bundled_bytes)
                && bundled_pkg.digest_blake3 != stored.digest_blake3
            {
                let dest_path = if !stored.package_path.is_empty() {
                    PathBuf::from(&stored.package_path)
                } else {
                    self.inner
                        .config
                        .plugins_dir
                        .join(format!("{}.rplugin", bundled_pkg.manifest.id))
                };
                if let Some(parent) = dest_path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if std::fs::write(&dest_path, &bundled_pkg.archive_bytes).is_ok()
                    && let Ok(refreshed) = self
                        .inner
                        .db
                        .upsert_plugin(
                            &bundled_pkg.manifest,
                            &dest_path.to_string_lossy(),
                            &bundled_pkg.digest_blake3,
                            stored.enabled,
                            stored.priority,
                        )
                        .await
                {
                    info!(
                        plugin = %stored.manifest.id,
                        "upgraded installed official plugin package to latest bundled build"
                    );
                    stored = refreshed;
                }
            }
            let path = PathBuf::from(&stored.package_path);
            match parse_rplugin_file(&path).and_then(|pkg| {
                let limits =
                    SandboxLimits::from_config_and_manifest(&self.inner.config, &pkg.manifest);
                CompiledWasmPlugin::compile_and_validate(&pkg.wasm_bytes, pkg.manifest, limits)
            }) {
                Ok(compiled) => {
                    let id = stored.manifest.id.clone();
                    if stored.enabled
                        && stored
                            .manifest
                            .capabilities
                            .contains(&PluginCapability::AudioDsp)
                    {
                        active_dsp_scopes.push(id.clone());
                    }
                    if let Ok(mut st) = self.inner.state.lock() {
                        st.compiled.insert(id.clone(), compiled);
                        st.stored.insert(id, stored);
                    }
                }
                Err(err) => {
                    warn!(
                        plugin = %stored.manifest.id,
                        error = %err,
                        "could not restore installed plugin package; disabling"
                    );
                    let _ = self
                        .inner
                        .db
                        .record_plugin_fault(&stored.manifest.id, &err.to_string(), true)
                        .await;
                    stored.enabled = false;
                    stored.last_error = Some(err.to_string());
                    if let Ok(mut st) = self.inner.state.lock() {
                        st.stored.insert(stored.manifest.id.clone(), stored);
                    }
                }
            }
        }

        // Restore per-zone DSP configs and instances
        if let Ok(zone_cfgs) = self.inner.db.list_all_zone_dsp_configs().await
            && let Ok(mut st) = self.inner.state.lock()
        {
            for (zone_id, bp) in zone_cfgs {
                let z = st.zones.entry(zone_id).or_default();
                z.bit_perfect_mode = Some(bp);
            }
        }
        if let Ok(instances) = self.inner.db.list_all_zone_dsp_instances().await {
            for inst in &instances {
                if inst.enabled && !strict_bp {
                    active_dsp_scopes.push(inst.instance_id.clone());
                }
            }
            if let Ok(mut st) = self.inner.state.lock() {
                for inst in instances {
                    let z = st.zones.entry(inst.zone_id.clone()).or_default();
                    z.stored_instances.push(inst);
                }
            }
        }

        // Selectively warm the 64 MiB LRU blob cache only for active enabled DSP scopes
        // instead of eagerly loading every installed plugin's historical binary blobs at startup.
        for scope_id in active_dsp_scopes {
            self.inner.blobs.warm_scope(&scope_id).await;
        }

        self.rebuild_dsp_chain();
        self.rebuild_all_zone_dsp_chains();
    }

    pub fn is_strict_bit_perfect_mode(&self) -> bool {
        self.inner.strict_bit_perfect_mode.load(Ordering::SeqCst)
    }

    /// Returns `true` if `plugin_id` is currently installed and enabled.
    pub fn is_plugin_enabled(&self, plugin_id: &str) -> bool {
        self.inner
            .state
            .lock()
            .ok()
            .and_then(|st| st.stored.get(plugin_id).map(|p| p.enabled))
            .unwrap_or(false)
    }

    /// Return current Plugin Manager overview and all installed plugins (with secrets redacted).
    pub fn status(&self) -> PluginManagerStatus {
        let strict_bp = self.is_strict_bit_perfect_mode();
        let (mut plugins, mut active_blocking) = self
            .inner
            .state
            .lock()
            .map(|st| {
                let mut list: Vec<&StoredPlugin> = st.stored.values().collect();
                list.sort_by(|a, b| a.priority.cmp(&b.priority).then(a.manifest.id.cmp(&b.manifest.id)));
                let infos: Vec<PluginInfo> = list.into_iter().map(StoredPlugin::to_public_info).collect();
                let mut blocking: Vec<String> = infos
                    .iter()
                    .filter(|p| p.enabled && p.affects_bit_perfect)
                    .map(|p| p.name.clone())
                    .collect();
                if !strict_bp {
                    for z in st.zones.values() {
                        if z.bit_perfect_mode != Some(true) {
                            for entry in &z.active_chain {
                                if !blocking.contains(&entry.label) {
                                    blocking.push(entry.label.clone());
                                }
                            }
                        }
                    }
                }
                (infos, blocking)
            })
            .unwrap_or_default();

        if let Ok(jobs) = self.inner.sync_jobs.lock() {
            for p in &mut plugins {
                if let Some(job) = jobs.get(&p.id) {
                    let mut st = job.status.clone();
                    if st.state.is_active() {
                        st.elapsed_ms = job.started_instant.elapsed().as_millis() as u64;
                    }
                    p.sync_status = Some(st);
                }
            }
        }

        plugins.sort_by(|a, b| a.priority.cmp(&b.priority).then(a.id.cmp(&b.id)));
        active_blocking.sort();
        active_blocking.dedup();

        PluginManagerStatus {
            strict_bit_perfect_mode: strict_bp,
            signal_path_bit_perfect: active_blocking.is_empty(),
            active_bit_perfect_blocking_plugins: active_blocking,
            plugins,
        }
    }

    pub fn get_plugin_info(&self, plugin_id: &str) -> Result<PluginInfo> {
        let mut info = {
            let st = self
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            st.stored
                .get(plugin_id)
                .map(StoredPlugin::to_public_info)
                .ok_or_else(|| ResonanceError::PluginNotFound(plugin_id.to_string()))?
        };
        if let Ok(jobs) = self.inner.sync_jobs.lock()
            && let Some(job) = jobs.get(plugin_id)
        {
            let mut st = job.status.clone();
            if st.state.is_active() {
                st.elapsed_ms = job.started_instant.elapsed().as_millis() as u64;
            }
            info.sync_status = Some(st);
        }
        Ok(info)
    }

    /// Install (or upgrade) a single-file `.rplugin` package from raw bytes.
    pub async fn install_from_bytes(
        &self,
        archive_bytes: &[u8],
        enable: bool,
        allow_non_bit_perfect: bool,
    ) -> Result<PluginInfo> {
        if !self.inner.config.enabled {
            return Err(ResonanceError::Plugin(
                "plugin runtime is disabled in server configuration".into(),
            ));
        }

        let archive_owned = archive_bytes.to_vec();
        let cfg = self.inner.config.clone();
        let (pkg, compiled) = tokio::task::spawn_blocking(move || -> Result<_> {
            let pkg = parse_rplugin_bytes(&archive_owned)?;
            let limits = SandboxLimits::from_config_and_manifest(&cfg, &pkg.manifest);
            let compiled = CompiledWasmPlugin::compile_and_validate(
                &pkg.wasm_bytes,
                pkg.manifest.clone(),
                limits,
            )?;
            Ok((pkg, compiled))
        })
        .await
        .map_err(|e| ResonanceError::Plugin(format!("plugin compilation task failed: {e}")))??;

        let affects_bp = pkg.manifest.effective_affects_bit_perfect();
        let mut will_enable = enable;
        if will_enable && affects_bp && self.is_strict_bit_perfect_mode() {
            if allow_non_bit_perfect {
                self.inner
                    .strict_bit_perfect_mode
                    .store(false, Ordering::SeqCst);
                let _ = self.inner.db.save_strict_bit_perfect_mode(false).await;
                let _ = self.inner.events.send(ServerEvent::BitPerfectModeChanged {
                    strict_bit_perfect_mode: false,
                    disabled_plugin_ids: Vec::new(),
                });
            } else {
                // Install cleanly in disabled state rather than silently violating Bit-Perfect Mode
                will_enable = false;
            }
        }

        // Persist `.rplugin` file cleanly inside plugins_dir
        std::fs::create_dir_all(&self.inner.config.plugins_dir)?;
        let dest_path = self
            .inner
            .config
            .plugins_dir
            .join(format!("{}.rplugin", pkg.manifest.id));
        std::fs::write(&dest_path, &pkg.archive_bytes)?;

        let existing_priority = self
            .inner
            .state
            .lock()
            .ok()
            .and_then(|st| st.stored.get(&pkg.manifest.id).map(|p| p.priority))
            .unwrap_or(100);

        let stored = self
            .inner
            .db
            .upsert_plugin(
                &pkg.manifest,
                &dest_path.to_string_lossy(),
                &pkg.digest_blake3,
                will_enable,
                existing_priority,
            )
            .await?;

        let info = stored.to_public_info();
        {
            let mut st = self
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            st.compiled.insert(pkg.manifest.id.clone(), compiled);
            st.stored.insert(pkg.manifest.id.clone(), stored);
        }

        self.rebuild_dsp_chain();
        let _ = self.inner.events.send(ServerEvent::PluginInstalled {
            plugin: info.clone(),
        });
        info!(
            plugin = %info.id,
            version = %info.version,
            enabled = info.enabled,
            affects_bit_perfect = info.affects_bit_perfect,
            "installed sandboxed plugin package"
        );
        Ok(info)
    }

    /// Install a `.rplugin` archive from a local path on disk.
    pub async fn install_from_path(
        &self,
        path: &Path,
        enable: bool,
        allow_non_bit_perfect: bool,
    ) -> Result<PluginInfo> {
        use tokio::io::AsyncReadExt;

        const MAX_ARCHIVE_BYTES: u64 = 16 * 1024 * 1024;
        let meta = tokio::fs::symlink_metadata(path).await.map_err(|e| {
            ResonanceError::Plugin(format!(
                "failed to stat plugin archive '{}': {e}",
                path.display()
            ))
        })?;
        if !meta.file_type().is_file() {
            return Err(ResonanceError::InvalidArgument(format!(
                "plugin path '{}' must be a regular file",
                path.display()
            )));
        }
        if meta.len() > MAX_ARCHIVE_BYTES {
            return Err(ResonanceError::InvalidArgument(
                "plugin archive exceeds 16 MiB maximum size".into(),
            ));
        }

        let file = tokio::fs::File::open(path).await.map_err(|e| {
            ResonanceError::Plugin(format!(
                "failed to open plugin archive '{}': {e}",
                path.display()
            ))
        })?;
        let mut bytes = Vec::with_capacity((meta.len() as usize).min(1024 * 1024));
        file.take(MAX_ARCHIVE_BYTES + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|e| {
                ResonanceError::Plugin(format!(
                    "failed to read plugin archive '{}': {e}",
                    path.display()
                ))
            })?;
        if bytes.len() as u64 > MAX_ARCHIVE_BYTES {
            return Err(ResonanceError::InvalidArgument(
                "plugin archive exceeds 16 MiB maximum size".into(),
            ));
        }
        self.install_from_bytes(&bytes, enable, allow_non_bit_perfect)
            .await
    }

    /// Enable an installed plugin.
    ///
    /// If the plugin modifies the audio signal (`affects_bit_perfect == true`) and
    /// `strict_bit_perfect_mode` is currently active:
    /// - When `allow_non_bit_perfect == true`, automatically turns off `strict_bit_perfect_mode`.
    /// - When `allow_non_bit_perfect == false`, refuses with `BitPerfectBlocked` so bit-perfect
    ///   mode is never silently violated without user consent.
    pub async fn enable_plugin(
        &self,
        plugin_id: &str,
        allow_non_bit_perfect: bool,
    ) -> Result<PluginInfo> {
        let affects_bp = {
            let st = self
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            let p = st
                .stored
                .get(plugin_id)
                .ok_or_else(|| ResonanceError::PluginNotFound(plugin_id.to_string()))?;
            if !st.compiled.contains_key(plugin_id) {
                return Err(ResonanceError::Plugin(format!(
                    "plugin '{plugin_id}' failed verification and cannot be enabled; reinstall its .rplugin package"
                )));
            }
            p.affects_bit_perfect
        };

        let mut exited_strict_bp = false;
        if affects_bp && self.is_strict_bit_perfect_mode() {
            if !allow_non_bit_perfect {
                return Err(ResonanceError::BitPerfectBlocked(format!(
                    "Bit-Perfect Mode is active. Enabling '{plugin_id}' modifies the audio signal path (no longer bit-perfect). Pass allow_non_bit_perfect=true or disable Bit-Perfect Mode to continue."
                )));
            }
            self.inner
                .strict_bit_perfect_mode
                .store(false, Ordering::SeqCst);
            self.inner.db.save_strict_bit_perfect_mode(false).await?;
            exited_strict_bp = true;
            let _ = self.inner.events.send(ServerEvent::BitPerfectModeChanged {
                strict_bit_perfect_mode: false,
                disabled_plugin_ids: Vec::new(),
            });
        }

        self.inner.db.set_plugin_enabled(plugin_id, true).await?;
        let updated = self.inner.db.get_plugin(plugin_id).await?;
        let info = updated.to_public_info();
        let mut reset_inheriting_zones = Vec::new();
        {
            let mut st = self
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            st.stored.insert(plugin_id.to_string(), updated);
            if exited_strict_bp {
                for (zid, z) in st.zones.iter_mut() {
                    if z.stored_instances.is_empty() && z.bit_perfect_mode == Some(true) {
                        z.bit_perfect_mode = None;
                        reset_inheriting_zones.push(zid.clone());
                    }
                }
            }
        }
        for zid in &reset_inheriting_zones {
            let _ = self.inner.db.delete_zone_dsp_config(zid).await;
        }
        self.inner.blobs.warm_scope(plugin_id).await;

        self.rebuild_dsp_chain();
        if exited_strict_bp {
            self.rebuild_all_zone_dsp_chains();
            for zid in &reset_inheriting_zones {
                self.broadcast_zone_dsp_changed(zid);
            }
        }
        let _ = self.inner.events.send(ServerEvent::PluginUpdated {
            plugin: info.clone(),
        });
        Ok(info)
    }

    /// Disable an installed plugin immediately and update the live DSP chain.
    pub async fn disable_plugin(&self, plugin_id: &str) -> Result<PluginInfo> {
        let _ = self.stop_source_sync(plugin_id);
        self.inner.net.cleanup_plugin(plugin_id);
        self.inner
            .remote_track_cache
            .invalidate_plugin(plugin_id)
            .await;
        self.inner.db.set_plugin_enabled(plugin_id, false).await?;
        let updated = self.inner.db.get_plugin(plugin_id).await?;
        let info = updated.to_public_info();
        {
            let mut st = self
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            st.stored.insert(plugin_id.to_string(), updated);
        }
        self.rebuild_dsp_chain();
        let _ = self.inner.events.send(ServerEvent::PluginUpdated {
            plugin: info.clone(),
        });
        Ok(info)
    }

    /// Permanently uninstall a plugin, remove its `.rplugin` package, and unload its sandbox.
    pub async fn uninstall_plugin(&self, plugin_id: &str) -> Result<()> {
        if let Ok(mut jobs) = self.inner.sync_jobs.lock()
            && let Some(job) = jobs.remove(plugin_id)
        {
            job.cancel.store(true, Ordering::SeqCst);
            job.done_notify.notify_waiters();
        }
        self.inner.net.cleanup_plugin(plugin_id);
        self.inner
            .remote_track_cache
            .invalidate_plugin(plugin_id)
            .await;
        let pkg_path = self.inner.db.delete_plugin(plugin_id).await?;
        if !pkg_path.is_empty() {
            let _ = tokio::fs::remove_file(&pkg_path).await;
        }
        let mut removed_scopes: Vec<String> = vec![plugin_id.to_string()];
        let mut affected_zones: Vec<String> = Vec::new();
        {
            let mut st = self
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            st.compiled.remove(plugin_id);
            st.stored.remove(plugin_id);
            for (zone_id, z) in st.zones.iter_mut() {
                let before = z.stored_instances.len();
                z.stored_instances.retain(|inst| {
                    if inst.plugin_id == plugin_id {
                        removed_scopes.push(inst.instance_id.clone());
                        false
                    } else {
                        true
                    }
                });
                if z.stored_instances.len() != before {
                    affected_zones.push(zone_id.clone());
                }
            }
        }
        self.inner
            .blobs
            .retain_scopes(|scope| !removed_scopes.iter().any(|r| r == scope));
        let _ = self.inner.metadata_cache.purge_plugin(plugin_id).await;
        if let Ok(mut cooldowns) = self.inner.metadata_cooldowns.lock() {
            cooldowns.remove(plugin_id);
        }
        if let Ok(mut sems) = self.inner.rpc_plugin_semaphores.lock() {
            sems.remove(plugin_id);
        }
        let art_dir = self.inner.artwork_cache_dir.read().ok().map(|g| g.clone());
        if let Some(art_dir) = art_dir {
            let _ = self.inner.db.prune_orphaned_artwork_files(&art_dir).await;
        }
        self.rebuild_dsp_chain();
        for zid in affected_zones {
            self.rebuild_zone_dsp_chain(&zid);
        }
        let _ = self.inner.events.send(ServerEvent::PluginUninstalled {
            plugin_id: plugin_id.to_string(),
        });
        Ok(())
    }

    /// Uninstall every installed plugin, remove cached `.rplugin` packages inside `plugins_dir`,
    /// clear all per-zone DSP chains and blobs, and restore bit-perfect defaults.
    pub async fn factory_reset(&self) -> Result<usize> {
        self.inner.remote_track_cache.invalidate_all().await;
        let plugin_ids: Vec<String> = {
            let st = self
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            st.stored.keys().cloned().collect()
        };
        let count = plugin_ids.len();
        for pid in plugin_ids {
            let _ = self.uninstall_plugin(&pid).await;
        }
        {
            let mut st = self
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            st.compiled.clear();
            st.stored.clear();
            st.dsp_chain.clear();
            st.zones.clear();
            st.global_telemetry = TelemetryAccumulator::default();
        }
        self.inner
            .strict_bit_perfect_mode
            .store(true, Ordering::SeqCst);
        self.inner.dsp_revision.fetch_add(1, Ordering::AcqRel);
        self.inner.blobs.clear();
        let _ = self.inner.metadata_cache.clear_all().await;
        if let Ok(mut cooldowns) = self.inner.metadata_cooldowns.lock() {
            cooldowns.clear();
        }
        // Clear all plugin archives and subdirectories except the live `metadata_cache`
        // directory (already emptied via `clear_all()` above) so the active SQLite pool
        // stays intact across live factory resets on Linux, macOS, and Windows.
        if let Ok(entries) = std::fs::read_dir(&self.inner.config.plugins_dir) {
            for entry in entries.flatten() {
                if entry.file_name() == "metadata_cache" {
                    continue;
                }
                let path = entry.path();
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.file_type().is_symlink() || meta.is_file() {
                    let _ = std::fs::remove_file(&path);
                } else if meta.is_dir() {
                    let _ = resonance_core::safe_clear_files_in_dir(&path);
                    let _ = std::fs::remove_dir(&path);
                }
            }
        }
        self.rebuild_dsp_chain();
        let _ = self.inner.events.send(ServerEvent::BitPerfectModeChanged {
            strict_bit_perfect_mode: true,
            disabled_plugin_ids: Vec::new(),
        });
        Ok(count)
    }

    /// Validate, persist, and live-apply updated settings (and optional priority) for a plugin.
    pub async fn update_settings(
        &self,
        plugin_id: &str,
        req: UpdatePluginSettingsRequest,
    ) -> Result<PluginInfo> {
        let (schema, existing) = {
            let st = self
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            let stored = st
                .stored
                .get(plugin_id)
                .ok_or_else(|| ResonanceError::PluginNotFound(plugin_id.to_string()))?;
            (stored.manifest.settings.clone(), stored.raw_settings.clone())
        };

        let (merged, secret_keys) = validate_and_merge_settings(&schema, &existing, &req.settings)?;
        self.inner
            .db
            .save_plugin_settings(plugin_id, &merged, &secret_keys)
            .await?;

        if let Some(prio) = req.priority {
            self.inner.db.set_plugin_priority(plugin_id, prio).await?;
        }

        let updated = self.inner.db.get_plugin(plugin_id).await?;
        let is_discover = updated
            .manifest
            .capabilities
            .contains(&PluginCapability::DiscoverProvider);
        let info = updated.to_public_info();
        {
            let mut st = self
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            st.stored.insert(plugin_id.to_string(), updated);
        }

        self.inner
            .remote_track_cache
            .invalidate_plugin(plugin_id)
            .await;

        if is_discover {
            let _ = self.inner.metadata_cache.purge_plugin(plugin_id).await;
            if let Ok(mut map) = self.inner.metadata_cooldowns.lock() {
                map.remove(plugin_id);
            }
        }

        self.rebuild_dsp_chain();
        let _ = self.inner.events.send(ServerEvent::PluginUpdated {
            plugin: info.clone(),
        });
        Ok(info)
    }

    /// One-click global Bit-Perfect Mode switch ("Restore Bit-Perfect Mode Everywhere").
    ///
    /// When `enabled == true`:
    /// - Sets `strict_bit_perfect_mode = true` and persists to SQLite.
    /// - Immediately disables every currently enabled global plugin with `affects_bit_perfect == true`.
    /// - Sets every zone's per-zone `bit_perfect_mode = true` so all per-zone DSP chains are bypassed.
    /// - Leaves non-signal-modifying plugins (e.g. lossless `music_source` and `renderer_protocol`
    ///   plugins with `affects_bit_perfect == false`) completely untouched
    /// - Flips active playback back to pure zero-touch integer bit-perfect pass-through live
    pub async fn set_bit_perfect_mode(&self, enabled: bool) -> Result<BitPerfectModeResponse> {
        self.inner
            .strict_bit_perfect_mode
            .store(enabled, Ordering::SeqCst);
        self.inner.db.save_strict_bit_perfect_mode(enabled).await?;

        let mut disabled_ids = Vec::new();
        let mut disabled_names = Vec::new();
        let mut cleared_zones = Vec::new();

        if enabled {
            let to_disable: Vec<(String, String)> = self
                .inner
                .state
                .lock()
                .map(|st| {
                    st.stored
                        .values()
                        .filter(|p| p.enabled && p.affects_bit_perfect)
                        .map(|p| (p.manifest.id.clone(), p.manifest.name.clone()))
                        .collect()
                })
                .unwrap_or_default();

            for (id, name) in to_disable {
                let _ = self.inner.db.set_plugin_enabled(&id, false).await;
                if let Ok(updated) = self.inner.db.get_plugin(&id).await {
                    let info = updated.to_public_info();
                    if let Ok(mut st) = self.inner.state.lock() {
                        st.stored.insert(id.clone(), updated);
                    }
                    let _ = self.inner.events.send(ServerEvent::PluginUpdated { plugin: info });
                }
                disabled_ids.push(id);
                disabled_names.push(name);
            }

            let mut lock_zones = Vec::new();
            let mut clear_cfg_zones = Vec::new();
            if let Ok(mut st) = self.inner.state.lock() {
                for (zid, z) in st.zones.iter_mut() {
                    if !z.stored_instances.is_empty() {
                        if z.bit_perfect_mode != Some(true) || !z.active_chain.is_empty() {
                            cleared_zones.push(zid.clone());
                        }
                        z.bit_perfect_mode = Some(true);
                        z.active_chain.clear();
                        lock_zones.push(zid.clone());
                    } else {
                        if z.bit_perfect_mode.is_some() || !z.active_chain.is_empty() {
                            cleared_zones.push(zid.clone());
                            clear_cfg_zones.push(zid.clone());
                        }
                        z.bit_perfect_mode = None;
                        z.active_chain.clear();
                    }
                }
            }
            for zid in &lock_zones {
                let _ = self.inner.db.set_zone_dsp_bit_perfect(zid, true).await;
            }
            for zid in &clear_cfg_zones {
                let _ = self.inner.db.delete_zone_dsp_config(zid).await;
            }
            self.rebuild_dsp_chain();
        } else {
            self.rebuild_dsp_chain();
            self.rebuild_all_zone_dsp_chains();
        }

        for zid in cleared_zones {
            let _ = self.inner.events.send(ServerEvent::ZoneDspChanged {
                zone_id: zid,
                bit_perfect_mode: true,
                active_stage_names: Vec::new(),
            });
        }

        let _ = self.inner.events.send(ServerEvent::BitPerfectModeChanged {
            strict_bit_perfect_mode: enabled,
            disabled_plugin_ids: disabled_ids.clone(),
        });

        Ok(BitPerfectModeResponse {
            strict_bit_perfect_mode: enabled,
            disabled_plugin_ids: disabled_ids,
            disabled_plugin_names: disabled_names,
        })
    }

    /// Pre-validate `enable_plugin` without mutating state.
    ///
    /// Returns `Ok(true)` when enabling this plugin will change the active Audio DSP chain.
    pub fn validate_enable_plugin(
        &self,
        plugin_id: &str,
        allow_non_bit_perfect: bool,
    ) -> Result<bool> {
        let (affects_bp, is_dsp, already_enabled) = {
            let st = self
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            let p = st
                .stored
                .get(plugin_id)
                .ok_or_else(|| ResonanceError::PluginNotFound(plugin_id.to_string()))?;
            if !st.compiled.contains_key(plugin_id) {
                return Err(ResonanceError::Plugin(format!(
                    "plugin '{plugin_id}' failed verification and cannot be enabled; reinstall its .rplugin package"
                )));
            }
            (
                p.affects_bit_perfect,
                p.manifest.capabilities.contains(&PluginCapability::AudioDsp),
                p.enabled,
            )
        };

        if affects_bp && self.is_strict_bit_perfect_mode() && !allow_non_bit_perfect {
            return Err(ResonanceError::BitPerfectBlocked(format!(
                "Bit-Perfect Mode is active. Enabling '{plugin_id}' modifies the audio signal path (no longer bit-perfect). Pass allow_non_bit_perfect=true or disable Bit-Perfect Mode to continue."
            )));
        }

        Ok(is_dsp && !already_enabled)
    }

    /// Pre-validate `disable_plugin` without mutating state.
    ///
    /// Returns `Ok(true)` when disabling this plugin will remove an active global Audio DSP stage.
    pub fn validate_disable_plugin(&self, plugin_id: &str) -> Result<bool> {
        let st = self
            .inner
            .state
            .lock()
            .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
        let p = st
            .stored
            .get(plugin_id)
            .ok_or_else(|| ResonanceError::PluginNotFound(plugin_id.to_string()))?;
        Ok(p.enabled && p.manifest.capabilities.contains(&PluginCapability::AudioDsp))
    }

    /// Pre-validate `uninstall_plugin` without mutating state.
    ///
    /// Returns `Ok(true)` when uninstalling this plugin will remove an active global or per-zone
    /// Audio DSP stage. Non-DSP plugins return `Ok(false)` so playback is not interrupted.
    pub fn validate_uninstall_plugin(&self, plugin_id: &str) -> Result<bool> {
        let st = self
            .inner
            .state
            .lock()
            .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
        let p = st
            .stored
            .get(plugin_id)
            .ok_or_else(|| ResonanceError::PluginNotFound(plugin_id.to_string()))?;
        if !p.manifest.capabilities.contains(&PluginCapability::AudioDsp) {
            return Ok(false);
        }
        if p.enabled && !self.is_strict_bit_perfect_mode() {
            return Ok(true);
        }
        let used_in_zone = st.zones.values().any(|z| {
            z.bit_perfect_mode != Some(true)
                && z.stored_instances
                    .iter()
                    .any(|i| i.plugin_id == plugin_id && i.enabled)
        });
        Ok(used_in_zone)
    }

    /// Pre-validate `update_settings` and report whether applying the change could alter
    /// the output sample rate, channel count, or bit depth of active global DSP streams.
    pub fn validate_update_settings_needs_stop(
        &self,
        plugin_id: &str,
        req: &UpdatePluginSettingsRequest,
    ) -> Result<bool> {
        let (schema, existing, enabled, is_dsp, affects_transform) = {
            let st = self
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            let stored = st
                .stored
                .get(plugin_id)
                .ok_or_else(|| ResonanceError::PluginNotFound(plugin_id.to_string()))?;
            let is_dsp = stored
                .manifest
                .capabilities
                .contains(&PluginCapability::AudioDsp);
            let this_transforms = st
                .dsp_chain
                .iter()
                .any(|e| e.plugin_id == plugin_id && e.instance.supports_transform());
            let any_transforms = st
                .dsp_chain
                .iter()
                .any(|e| e.instance.supports_transform());
            (
                stored.manifest.settings.clone(),
                stored.raw_settings.clone(),
                stored.enabled,
                is_dsp,
                this_transforms || (req.priority.is_some() && any_transforms),
            )
        };
        let _ = validate_and_merge_settings(&schema, &existing, &req.settings)?;
        Ok(is_dsp && enabled && !self.is_strict_bit_perfect_mode() && affects_transform)
    }

    /// Returns `true` when `plugin_id` is currently active in the global DSP chain and exports
    /// a format-transforming stage (e.g. upsampler / sample-rate converter).
    pub fn plugin_has_active_transform_dsp(&self, plugin_id: &str) -> bool {
        if self.is_strict_bit_perfect_mode() {
            return false;
        }
        self.inner
            .state
            .lock()
            .map(|st| {
                st.dsp_chain
                    .iter()
                    .any(|e| e.plugin_id == plugin_id && e.instance.supports_transform())
            })
            .unwrap_or(false)
    }

    /// Returns `true` when `zone_id`'s effective DSP chain contains an active format-transforming
    /// stage (e.g. upsampler / sample-rate converter).
    pub fn zone_has_active_transform_dsp(&self, zone_id: &str) -> bool {
        if self.is_strict_bit_perfect_mode() {
            return false;
        }
        self.inner
            .state
            .lock()
            .map(|st| {
                if self.zone_uses_custom_chain_locked(&st, zone_id) {
                    st.zones.get(zone_id).is_some_and(|z| {
                        z.bit_perfect_mode != Some(true)
                            && z.active_chain
                                .iter()
                                .any(|e| e.instance.supports_transform())
                    })
                } else {
                    st.dsp_chain
                        .iter()
                        .any(|e| e.instance.supports_transform())
                }
            })
            .unwrap_or(false)
    }

    /// Pre-validate `set_zone_bit_perfect_mode` and report whether toggling bit-perfect mode
    /// changes the active DSP stages for `zone_id`.
    pub fn zone_bit_perfect_change_affects_active_chain(&self, zone_id: &str, enabled: bool) -> bool {
        let strict_bp = self.is_strict_bit_perfect_mode();
        let Ok(st) = self.inner.state.lock() else {
            return true;
        };
        let z = st.zones.get(zone_id);
        let currently_active = self.effective_stage_count_locked(&st, zone_id, strict_bp) > 0;
        if enabled {
            return currently_active;
        }
        let will_have_active = if let Some(z) = z
            && !z.stored_instances.is_empty()
        {
            z.stored_instances.iter().any(|i| i.enabled)
        } else {
            st.stored.values().any(|p| {
                p.enabled && p.manifest.capabilities.contains(&PluginCapability::AudioDsp)
            })
        };
        currently_active || will_have_active
    }

    /// Pre-validate `add_zone_dsp_instance` without mutating state.
    ///
    /// Returns `Ok(true)` when adding the instance changes `zone_id`'s effective active DSP chain.
    pub fn validate_add_zone_dsp_instance(
        &self,
        zone_id: &str,
        req: &AddZoneDspInstanceRequest,
    ) -> Result<bool> {
        let (schema, current_zone_bp, had_custom_chain, global_active) = {
            let st = self
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            let stored = st
                .stored
                .get(&req.plugin_id)
                .ok_or_else(|| ResonanceError::PluginNotFound(req.plugin_id.clone()))?;
            if !stored
                .manifest
                .capabilities
                .contains(&PluginCapability::AudioDsp)
            {
                return Err(ResonanceError::InvalidArgument(format!(
                    "plugin '{}' does not provide audio_dsp capability",
                    req.plugin_id
                )));
            }
            if !st.compiled.contains_key(&req.plugin_id) {
                return Err(ResonanceError::Plugin(format!(
                    "plugin '{}' is not loaded; reinstall its .rplugin package",
                    req.plugin_id
                )));
            }
            let z = st.zones.get(zone_id);
            (
                stored.manifest.settings.clone(),
                z.and_then(|z| z.bit_perfect_mode),
                self.zone_uses_custom_chain_locked(&st, zone_id),
                !self.is_strict_bit_perfect_mode() && !st.dsp_chain.is_empty(),
            )
        };

        let zone_currently_bp =
            self.is_strict_bit_perfect_mode() || current_zone_bp == Some(true);
        if req.enabled && zone_currently_bp && !req.allow_non_bit_perfect {
            return Err(ResonanceError::BitPerfectBlocked(format!(
                "Bit-Perfect Mode is active on zone '{zone_id}'. Adding enabled DSP '{}' modifies the audio signal path. Pass allow_non_bit_perfect=true or disable Bit-Perfect Mode on this zone.",
                req.plugin_id
            )));
        }

        let _ = validate_and_merge_settings(&schema, &Map::new(), &req.settings)?;
        // Adding even a disabled first instance switches the zone from inheriting an active
        // global DSP chain to a custom empty chain.
        Ok(req.enabled || (!had_custom_chain && global_active))
    }

    /// Pre-validate `update_zone_dsp_instance` without mutating state.
    ///
    /// Returns `Ok(true)` when the update toggles an instance's enabled state or modifies a
    /// currently active format-transforming stage on `zone_id`.
    pub async fn validate_update_zone_dsp_instance_needs_stop(
        &self,
        zone_id: &str,
        instance_id: &str,
        req: &UpdateZoneDspInstanceRequest,
    ) -> Result<bool> {
        let existing = self.inner.db.get_zone_dsp_instance(instance_id).await?;
        if existing.zone_id != zone_id {
            return Err(ResonanceError::NotFound(format!(
                "zone DSP instance '{instance_id}' not found on zone '{zone_id}'"
            )));
        }

        let (schema, current_zone_bp, active_transform) = {
            let st = self
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            let stored = st
                .stored
                .get(&existing.plugin_id)
                .ok_or_else(|| ResonanceError::PluginNotFound(existing.plugin_id.clone()))?;
            let z = st.zones.get(zone_id);
            let bp = z.and_then(|z| z.bit_perfect_mode);
            let is_transform = z.is_some_and(|z| {
                z.bit_perfect_mode != Some(true)
                    && z.active_chain.iter().any(|e| {
                        e.instance_id.as_deref() == Some(instance_id)
                            && e.instance.supports_transform()
                    })
            });
            (stored.manifest.settings.clone(), bp, is_transform)
        };

        if req.enabled == Some(true)
            && (self.is_strict_bit_perfect_mode() || current_zone_bp == Some(true))
            && !req.allow_non_bit_perfect
        {
            return Err(ResonanceError::BitPerfectBlocked(format!(
                "Bit-Perfect Mode is active on zone '{zone_id}'. Pass allow_non_bit_perfect=true or disable Bit-Perfect Mode on this zone to enable this filter."
            )));
        }

        if let Some(incoming) = &req.settings {
            let _ = validate_and_merge_settings(&schema, &existing.raw_settings, incoming)?;
        }

        let toggled = req.enabled.is_some_and(|next| next != existing.enabled);
        let active_transform_settings_change =
            existing.enabled && !self.is_strict_bit_perfect_mode() && active_transform && req.settings.is_some();
        Ok(toggled || active_transform_settings_change)
    }

    /// Pre-validate `remove_zone_dsp_instance` without mutating state.
    ///
    /// Returns `Ok(true)` when removing the instance changes `zone_id`'s active DSP chain
    /// (either it was enabled, or removing the final instance restores an active global chain).
    pub async fn validate_remove_zone_dsp_instance_needs_stop(
        &self,
        zone_id: &str,
        instance_id: &str,
    ) -> Result<bool> {
        let existing = self.inner.db.get_zone_dsp_instance(instance_id).await?;
        if existing.zone_id != zone_id {
            return Err(ResonanceError::NotFound(format!(
                "zone DSP instance '{instance_id}' not found on zone '{zone_id}'"
            )));
        }
        let st = self
            .inner
            .state
            .lock()
            .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
        let strict_bp = self.is_strict_bit_perfect_mode();
        let z = st.zones.get(zone_id);
        let zone_bp = z.and_then(|z| z.bit_perfect_mode) == Some(true);
        if strict_bp || zone_bp {
            return Ok(false);
        }
        let removing_last = z.is_some_and(|z| z.stored_instances.len() <= 1);
        Ok(existing.enabled || (removing_last && !st.dsp_chain.is_empty()))
    }

    // -------------------------------------------------------------------------
    // Per-Zone DSP Chains & Binary Blobs
    // -------------------------------------------------------------------------

    /// Create a zone-scoped `AudioDspPipeline` handle bound exclusively to `zone_id`.
    pub fn zone_pipeline(&self, zone_id: &str) -> Arc<dyn AudioDspPipeline> {
        Arc::new(ZoneDspHandle {
            manager: self.clone(),
            zone_id: zone_id.to_string(),
        })
    }

    fn dsp_blob_bridge(&self) -> Arc<dyn HostBridge> {
        Arc::new(DspBlobHostBridge {
            blobs: Arc::clone(&self.inner.blobs),
        })
    }

    /// Return the full per-zone DSP chain state, bit-perfect status, and live telemetry.
    pub async fn get_zone_dsp_status(&self, zone_id: &str) -> Result<ZoneDspChainStatus> {
        let strict_bp = self.is_strict_bit_perfect_mode();
        let (bit_perfect_flag, raw_instances, schemas, active_count, telemetry) = {
            let st = self
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            let z = st.zones.get(zone_id);
            let zone_bp = z.and_then(|z| z.bit_perfect_mode);
            let stored_insts: Vec<StoredZoneDspInstance> = z
                .map(|z| z.stored_instances.clone())
                .unwrap_or_default();
            let active_stages = self.effective_stage_count_locked(&st, zone_id, strict_bp);
            let effective_bp = strict_bp || zone_bp == Some(true);
            let telemetry = if active_stages == 0 {
                None
            } else {
                z.and_then(|z| z.telemetry.snapshot())
                    .or_else(|| st.global_telemetry.snapshot())
            };
            let mut schema_map = HashMap::new();
            for inst in &stored_insts {
                if let Some(p) = st.stored.get(&inst.plugin_id) {
                    schema_map.insert(
                        inst.plugin_id.clone(),
                        (
                            p.manifest.name.clone(),
                            p.manifest.settings.clone(),
                            p.manifest.ui.clone(),
                        ),
                    );
                }
            }
            (effective_bp, stored_insts, schema_map, active_stages, telemetry)
        };

        let mut instances = Vec::with_capacity(raw_instances.len());
        for (idx, inst) in raw_instances.into_iter().enumerate() {
            let (plugin_name, schema, ui) = schemas
                .get(&inst.plugin_id)
                .cloned()
                .unwrap_or_else(|| (inst.plugin_id.clone(), Vec::new(), None));
            let uploaded_blobs = self
                .inner
                .db
                .list_plugin_blobs(&inst.instance_id)
                .await
                .unwrap_or_default();

            let mut public_settings = Map::new();
            let mut configured_secrets = Vec::new();
            let secret_keys: HashSet<&str> = schema
                .iter()
                .filter(|s| s.kind == PluginSettingKind::Secret)
                .map(|s| s.key.as_str())
                .collect();
            for s in &schema {
                if s.kind == PluginSettingKind::Secret {
                    if inst
                        .raw_settings
                        .get(&s.key)
                        .and_then(Value::as_str)
                        .is_some_and(|v| !v.is_empty())
                    {
                        configured_secrets.push(s.key.clone());
                    }
                } else if let Some(val) = inst.raw_settings.get(&s.key) {
                    public_settings.insert(s.key.clone(), val.clone());
                } else if !s.default.is_null() {
                    public_settings.insert(s.key.clone(), s.default.clone());
                }
            }
            for (k, v) in &inst.raw_settings {
                if !secret_keys.contains(k.as_str()) && !public_settings.contains_key(k) {
                    public_settings.insert(k.clone(), v.clone());
                }
            }
            let status = if inst.enabled && !bit_perfect_flag {
                PluginStatus::Active
            } else if inst.last_error.is_some() && inst.fault_count > 0 {
                PluginStatus::Faulted
            } else {
                PluginStatus::Disabled
            };

            instances.push(ZoneDspInstanceInfo {
                instance_id: inst.instance_id,
                zone_id: inst.zone_id,
                plugin_id: inst.plugin_id,
                plugin_name,
                label: inst.label,
                enabled: inst.enabled,
                position: idx,
                settings_schema: schema,
                ui,
                settings: public_settings,
                configured_secrets,
                uploaded_blobs,
                status,
                fault_count: inst.fault_count,
                last_error: inst.last_error,
            });
        }

        Ok(ZoneDspChainStatus {
            zone_id: zone_id.to_string(),
            bit_perfect_mode: bit_perfect_flag,
            signal_path_bit_perfect: active_count == 0,
            instances,
            telemetry,
        })
    }

    /// Toggle Bit-Perfect Mode for a single zone without disturbing other zones.
    pub async fn set_zone_bit_perfect_mode(
        &self,
        zone_id: &str,
        enabled: bool,
    ) -> Result<ZoneDspChainStatus> {
        if !enabled && self.is_strict_bit_perfect_mode() {
            self.inner
                .strict_bit_perfect_mode
                .store(false, Ordering::SeqCst);
            let _ = self.inner.db.save_strict_bit_perfect_mode(false).await;
            let _ = self.inner.events.send(ServerEvent::BitPerfectModeChanged {
                strict_bit_perfect_mode: false,
                disabled_plugin_ids: Vec::new(),
            });
        }

        self.inner
            .db
            .set_zone_dsp_bit_perfect(zone_id, enabled)
            .await?;
        let warm_scopes: Vec<String> = if let Ok(mut st) = self.inner.state.lock() {
            let z = st.zone_entry_mut(zone_id);
            z.bit_perfect_mode = Some(enabled);
            if !enabled {
                z.stored_instances
                    .iter()
                    .filter(|i| i.enabled)
                    .flat_map(|i| [i.instance_id.clone(), i.plugin_id.clone()])
                    .collect()
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        for scope in warm_scopes {
            self.inner.blobs.warm_scope(&scope).await;
        }
        self.rebuild_zone_dsp_chain(zone_id);
        self.broadcast_zone_dsp_changed(zone_id);
        self.get_zone_dsp_status(zone_id).await
    }

    /// Add a new DSP plugin filter instance to a specific zone's DSP chain.
    ///
    /// Supports adding multiple instances of the same plugin (e.g. two EQ filters or separate
    /// room + headphone convolution stages) in one zone.
    pub async fn add_zone_dsp_instance(
        &self,
        zone_id: &str,
        req: AddZoneDspInstanceRequest,
    ) -> Result<ZoneDspChainStatus> {
        let (plugin_name, schema, current_zone_bp, next_pos) = {
            let st = self
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            let stored = st
                .stored
                .get(&req.plugin_id)
                .ok_or_else(|| ResonanceError::PluginNotFound(req.plugin_id.clone()))?;
            if !stored.manifest.capabilities.contains(&PluginCapability::AudioDsp) {
                return Err(ResonanceError::InvalidArgument(format!(
                    "plugin '{}' does not provide audio_dsp capability",
                    req.plugin_id
                )));
            }
            if !st.compiled.contains_key(&req.plugin_id) {
                return Err(ResonanceError::Plugin(format!(
                    "plugin '{}' is not loaded; reinstall its .rplugin package",
                    req.plugin_id
                )));
            }
            let z = st.zones.get(zone_id);
            let bp = z.and_then(|z| z.bit_perfect_mode);
            let pos = z.map(|z| z.stored_instances.len()).unwrap_or(0);
            (
                stored.manifest.name.clone(),
                stored.manifest.settings.clone(),
                bp,
                pos,
            )
        };

        let zone_currently_bp =
            self.is_strict_bit_perfect_mode() || current_zone_bp == Some(true);
        if req.enabled && zone_currently_bp && !req.allow_non_bit_perfect {
            return Err(ResonanceError::BitPerfectBlocked(format!(
                "Bit-Perfect Mode is active on zone '{zone_id}'. Adding enabled DSP '{}' modifies the audio signal path. Pass allow_non_bit_perfect=true or disable Bit-Perfect Mode on this zone.",
                req.plugin_id
            )));
        }

        let (merged, _secrets) =
            validate_and_merge_settings(&schema, &Map::new(), &req.settings)?;
        let label = req
            .label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| {
                if next_pos == 0 {
                    plugin_name.clone()
                } else {
                    format!("{plugin_name} #{}", next_pos + 1)
                }
            });

        if req.enabled && req.allow_non_bit_perfect {
            if self.is_strict_bit_perfect_mode() {
                self.inner
                    .strict_bit_perfect_mode
                    .store(false, Ordering::SeqCst);
                let _ = self.inner.db.save_strict_bit_perfect_mode(false).await;
                let _ = self.inner.events.send(ServerEvent::BitPerfectModeChanged {
                    strict_bit_perfect_mode: false,
                    disabled_plugin_ids: Vec::new(),
                });
            }
            self.inner
                .db
                .set_zone_dsp_bit_perfect(zone_id, false)
                .await?;
            if let Ok(mut st) = self.inner.state.lock() {
                st.zone_entry_mut(zone_id).bit_perfect_mode = Some(false);
            }
        }

        let instance_id = format!("dsp-{}", Uuid::new_v4().simple());
        let saved = self
            .inner
            .db
            .insert_zone_dsp_instance(
                &instance_id,
                zone_id,
                &req.plugin_id,
                &label,
                req.enabled,
                next_pos,
                &merged,
            )
            .await?;

        if let Ok(mut st) = self.inner.state.lock() {
            let z = st.zone_entry_mut(zone_id);
            if z.bit_perfect_mode.is_none() && req.enabled {
                z.bit_perfect_mode = Some(false);
            }
            z.stored_instances.push(saved);
        }

        self.rebuild_zone_dsp_chain(zone_id);
        self.broadcast_zone_dsp_changed(zone_id);
        self.get_zone_dsp_status(zone_id).await
    }

    /// Update label, enabled toggle (A/B bypass), or settings on a single zone DSP instance.
    pub async fn update_zone_dsp_instance(
        &self,
        zone_id: &str,
        instance_id: &str,
        req: UpdateZoneDspInstanceRequest,
    ) -> Result<ZoneDspChainStatus> {
        let existing = self.inner.db.get_zone_dsp_instance(instance_id).await?;
        if existing.zone_id != zone_id {
            return Err(ResonanceError::NotFound(format!(
                "zone DSP instance '{instance_id}' not found on zone '{zone_id}'"
            )));
        }

        let (schema, current_zone_bp) = {
            let st = self
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            let stored = st
                .stored
                .get(&existing.plugin_id)
                .ok_or_else(|| ResonanceError::PluginNotFound(existing.plugin_id.clone()))?;
            let bp = st.zones.get(zone_id).and_then(|z| z.bit_perfect_mode);
            (stored.manifest.settings.clone(), bp)
        };

        if req.enabled == Some(true)
            && (self.is_strict_bit_perfect_mode() || current_zone_bp == Some(true))
        {
            if !req.allow_non_bit_perfect {
                return Err(ResonanceError::BitPerfectBlocked(format!(
                    "Bit-Perfect Mode is active on zone '{zone_id}'. Pass allow_non_bit_perfect=true or disable Bit-Perfect Mode on this zone to enable this filter."
                )));
            }
            if self.is_strict_bit_perfect_mode() {
                self.inner
                    .strict_bit_perfect_mode
                    .store(false, Ordering::SeqCst);
                let _ = self.inner.db.save_strict_bit_perfect_mode(false).await;
                let _ = self.inner.events.send(ServerEvent::BitPerfectModeChanged {
                    strict_bit_perfect_mode: false,
                    disabled_plugin_ids: Vec::new(),
                });
            }
            self.inner
                .db
                .set_zone_dsp_bit_perfect(zone_id, false)
                .await?;
            if let Ok(mut st) = self.inner.state.lock() {
                st.zone_entry_mut(zone_id).bit_perfect_mode = Some(false);
            }
        }

        let merged_settings = match &req.settings {
            Some(incoming) => {
                let (m, _) =
                    validate_and_merge_settings(&schema, &existing.raw_settings, incoming)?;
                Some(m)
            }
            None => None,
        };
        let next_label = req.label.as_deref().map(str::trim).filter(|s| !s.is_empty());

        let updated = self
            .inner
            .db
            .update_zone_dsp_instance(instance_id, next_label, req.enabled, merged_settings.as_ref())
            .await?;

        let should_warm = updated.enabled;
        let plugin_id_for_warm = updated.plugin_id.clone();
        if let Ok(mut st) = self.inner.state.lock()
            && let Some(z) = st.zones.get_mut(zone_id)
            && let Some(slot) = z
                .stored_instances
                .iter_mut()
                .find(|i| i.instance_id == instance_id)
        {
            *slot = updated;
        }
        if should_warm {
            self.inner.blobs.warm_scope(instance_id).await;
            self.inner.blobs.warm_scope(&plugin_id_for_warm).await;
        }

        self.rebuild_zone_dsp_chain(zone_id);
        self.broadcast_zone_dsp_changed(zone_id);
        self.get_zone_dsp_status(zone_id).await
    }

    /// Remove a single DSP instance (and any uploaded binary blobs attached to it) from a zone.
    pub async fn remove_zone_dsp_instance(
        &self,
        zone_id: &str,
        instance_id: &str,
    ) -> Result<ZoneDspChainStatus> {
        let existing = self.inner.db.get_zone_dsp_instance(instance_id).await?;
        if existing.zone_id != zone_id {
            return Err(ResonanceError::NotFound(format!(
                "zone DSP instance '{instance_id}' not found on zone '{zone_id}'"
            )));
        }
        self.inner.db.delete_zone_dsp_instance(instance_id).await?;
        self.inner.blobs.retain_scopes(|scope| scope != instance_id);
        if let Ok(mut st) = self.inner.state.lock()
            && let Some(z) = st.zones.get_mut(zone_id)
        {
            z.stored_instances.retain(|i| i.instance_id != instance_id);
            for (idx, inst) in z.stored_instances.iter_mut().enumerate() {
                inst.position = idx;
            }
        }
        self.rebuild_zone_dsp_chain(zone_id);
        self.broadcast_zone_dsp_changed(zone_id);
        self.get_zone_dsp_status(zone_id).await
    }

    /// Reorder all DSP filter instances in a zone's chain.
    pub async fn reorder_zone_dsp_instances(
        &self,
        zone_id: &str,
        req: ReorderZoneDspRequest,
    ) -> Result<ZoneDspChainStatus> {
        self.inner
            .db
            .reorder_zone_dsp_instances(zone_id, &req.instance_ids)
            .await?;
        let reloaded = self.inner.db.list_zone_dsp_instances(zone_id).await?;
        if let Ok(mut st) = self.inner.state.lock() {
            let z = st.zone_entry_mut(zone_id);
            z.stored_instances = reloaded;
        }
        self.rebuild_zone_dsp_chain(zone_id);
        self.broadcast_zone_dsp_changed(zone_id);
        self.get_zone_dsp_status(zone_id).await
    }

    /// Purge all persisted and in-memory DSP settings, filter instances, and uploaded blobs
    /// belonging to a removed zone (e.g. a disbanded synchronized zone group).
    pub async fn remove_zone_dsp_state(&self, zone_id: &str) -> Result<()> {
        let removed_instance_ids = self.inner.db.delete_zone_dsp_state(zone_id).await?;
        if let Ok(mut st) = self.inner.state.lock() {
            st.zones.remove(zone_id);
        }
        if !removed_instance_ids.is_empty() {
            self.inner
                .blobs
                .retain_scopes(|scope| !removed_instance_ids.iter().any(|r| r == scope));
        }
        Ok(())
    }

    /// Upload a binary file (such as a `.wav` impulse response) for a zone DSP instance setting key.
    pub async fn upload_zone_dsp_blob(
        &self,
        zone_id: &str,
        instance_id: &str,
        setting_key: &str,
        req: UploadPluginBlobRequest,
    ) -> Result<PluginBlobInfo> {
        let existing = self.inner.db.get_zone_dsp_instance(instance_id).await?;
        if existing.zone_id != zone_id {
            return Err(ResonanceError::NotFound(format!(
                "zone DSP instance '{instance_id}' not found on zone '{zone_id}'"
            )));
        }
        let stored_plugin = self.inner.db.get_plugin(&existing.plugin_id).await?;
        let valid_file_key = stored_plugin
            .manifest
            .settings
            .iter()
            .any(|s| s.key == setting_key && s.kind == PluginSettingKind::File);
        if !valid_file_key {
            return Err(ResonanceError::InvalidArgument(format!(
                "setting '{setting_key}' is not a declared file setting on plugin '{}'",
                existing.plugin_id
            )));
        }
        let data = base64::engine::general_purpose::STANDARD
            .decode(req.data_base64.trim())
            .map_err(|e| ResonanceError::InvalidArgument(format!("invalid base64 file data: {e}")))?;
        if data.is_empty() {
            return Err(ResonanceError::InvalidArgument(
                "uploaded binary file cannot be empty".into(),
            ));
        }
        if data.len() > MAX_PLUGIN_BLOB_BYTES {
            return Err(ResonanceError::InvalidArgument(format!(
                "uploaded file exceeds {} MiB limit",
                MAX_PLUGIN_BLOB_BYTES / (1024 * 1024)
            )));
        }
        let filename = req.filename.trim();
        let safe_name = if filename.is_empty() {
            format!("{setting_key}.bin")
        } else {
            filename.to_string()
        };

        let info = self
            .inner
            .db
            .upsert_plugin_blob(instance_id, setting_key, &safe_name, &data)
            .await?;

        // Store display filename inside the instance's setting map too
        let mut next_settings = existing.raw_settings.clone();
        next_settings.insert(setting_key.to_string(), Value::String(safe_name));
        let updated = self
            .inner
            .db
            .update_zone_dsp_instance(instance_id, None, None, Some(&next_settings))
            .await?;

        self.inner
            .blobs
            .insert(instance_id.to_string(), setting_key.to_string(), data);
        if let Ok(mut st) = self.inner.state.lock()
            && let Some(z) = st.zones.get_mut(zone_id)
            && let Some(slot) = z
                .stored_instances
                .iter_mut()
                .find(|i| i.instance_id == instance_id)
        {
            *slot = updated;
        }

        // Reconfigure live zone DSP instance so convolution/FIR loads the new IR immediately
        self.rebuild_zone_dsp_chain(zone_id);
        self.broadcast_zone_dsp_changed(zone_id);
        Ok(info)
    }

    /// Upload a binary file (such as a `.wav` impulse response) scoped to a global plugin ID.
    pub async fn upload_plugin_blob(
        &self,
        plugin_id: &str,
        setting_key: &str,
        req: UploadPluginBlobRequest,
    ) -> Result<PluginBlobInfo> {
        let stored = self.inner.db.get_plugin(plugin_id).await?;
        let valid_file_key = stored
            .manifest
            .settings
            .iter()
            .any(|s| s.key == setting_key && s.kind == PluginSettingKind::File);
        if !valid_file_key {
            return Err(ResonanceError::InvalidArgument(format!(
                "setting '{setting_key}' is not a declared file setting on plugin '{plugin_id}'"
            )));
        }
        let data = base64::engine::general_purpose::STANDARD
            .decode(req.data_base64.trim())
            .map_err(|e| ResonanceError::InvalidArgument(format!("invalid base64 file data: {e}")))?;
        if data.is_empty() {
            return Err(ResonanceError::InvalidArgument(
                "uploaded binary file cannot be empty".into(),
            ));
        }
        if data.len() > MAX_PLUGIN_BLOB_BYTES {
            return Err(ResonanceError::InvalidArgument(format!(
                "uploaded file exceeds {} MiB limit",
                MAX_PLUGIN_BLOB_BYTES / (1024 * 1024)
            )));
        }
        let filename = req.filename.trim();
        let safe_name = if filename.is_empty() {
            format!("{setting_key}.bin")
        } else {
            filename.to_string()
        };

        let info = self
            .inner
            .db
            .upsert_plugin_blob(plugin_id, setting_key, &safe_name, &data)
            .await?;

        let mut next_settings = stored.raw_settings.clone();
        next_settings.insert(setting_key.to_string(), Value::String(safe_name));
        let secret_keys: HashSet<String> = stored
            .manifest
            .settings
            .iter()
            .filter(|s| s.kind == PluginSettingKind::Secret)
            .map(|s| s.key.clone())
            .collect();
        let _ = self
            .inner
            .db
            .save_plugin_settings(plugin_id, &next_settings, &secret_keys)
            .await;

        self.inner
            .blobs
            .insert(plugin_id.to_string(), setting_key.to_string(), data);
        if let Ok(mut st) = self.inner.state.lock()
            && let Some(p) = st.stored.get_mut(plugin_id)
        {
            p.raw_settings = next_settings;
        }
        self.rebuild_dsp_chain();
        Ok(info)
    }

    /// Evaluate declarative UI curves (`res_ui_evaluate`) for a globally installed plugin.
    pub async fn evaluate_plugin_ui(
        &self,
        plugin_id: &str,
        req: PluginUiEvaluateRequest,
    ) -> Result<PluginUiEvaluateResponse> {
        let (compiled, effective_settings) = {
            let st = self
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            let stored = st
                .stored
                .get(plugin_id)
                .ok_or_else(|| ResonanceError::NotFound(format!("plugin '{plugin_id}' not found")))?;
            let compiled = st
                .compiled
                .get(plugin_id)
                .cloned()
                .ok_or_else(|| ResonanceError::NotFound(format!("plugin '{plugin_id}' not compiled")))?;
            let mut merged = stored.raw_settings.clone();
            if let Some(patch) = req.settings {
                let (validated, _) = validate_and_merge_settings(
                    &stored.manifest.settings,
                    &merged,
                    &patch,
                )?;
                merged = validated;
            }
            (compiled, merged)
        };

        let sample_rate = req.sample_rate.unwrap_or(48_000).clamp(8_000, 768_000);
        let scope = plugin_id.to_string();
        let host: Arc<dyn HostBridge> = Arc::new(DspBlobHostBridge {
            blobs: Arc::clone(&self.inner.blobs),
        });
        let plots = tokio::task::spawn_blocking(move || {
            compiled.evaluate_ui(scope, sample_rate, &effective_settings, host)
        })
        .await
        .map_err(|e| ResonanceError::Plugin(format!("UI evaluate worker failed: {e}")))??;

        Ok(PluginUiEvaluateResponse {
            plugin_id: plugin_id.to_string(),
            zone_id: None,
            instance_id: None,
            plots,
        })
    }

    /// Execute a declarative UI action (`res_ui_action`) on a globally installed plugin,
    /// validating and persisting any returned setting changes.
    pub async fn execute_plugin_ui_action(
        &self,
        plugin_id: &str,
        req: PluginUiActionRequest,
    ) -> Result<PluginUiActionResponse> {
        let (compiled, stored) = {
            let st = self
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            let stored = st
                .stored
                .get(plugin_id)
                .cloned()
                .ok_or_else(|| ResonanceError::NotFound(format!("plugin '{plugin_id}' not found")))?;
            let compiled = st
                .compiled
                .get(plugin_id)
                .cloned()
                .ok_or_else(|| ResonanceError::NotFound(format!("plugin '{plugin_id}' not compiled")))?;
            (compiled, stored)
        };

        let scope = plugin_id.to_string();
        let action_id = req.action_id.clone();
        let input_text = req.input_text.clone();
        let current_settings = stored.raw_settings.clone();
        let effective_perms =
            effective_permissions_with_settings(&stored.manifest.permissions, &current_settings);
        let last_http_error = Arc::new(Mutex::new(None));
        let host: Arc<dyn HostBridge> = Arc::new(RuntimeHostBridge {
            db: self.inner.db.clone(),
            blobs: Arc::clone(&self.inner.blobs),
            http_client: self.inner.http_clients.select(effective_perms.allow_lan, false),
            http_client_insecure: self.inner.http_clients.select(effective_perms.allow_lan, true),
            settings: current_settings.clone(),
            last_http_error: Arc::clone(&last_http_error),
            net: Arc::clone(&self.inner.net),
            compiled: compiled.clone(),
            rt_handle: tokio::runtime::Handle::current(),
        });
        let (ok, mut message, patch) = tokio::task::spawn_blocking(move || {
            compiled.execute_ui_action_with_permissions(
                scope,
                &action_id,
                input_text.as_deref(),
                &current_settings,
                host,
                effective_perms,
            )
        })
        .await
        .map_err(|e| ResonanceError::Plugin(format!("UI action worker failed: {e}")))??;
        if !ok
            && message.contains("host http_request failed")
            && let Some(detail) = last_http_error.lock().ok().and_then(|mut s| s.take())
        {
            message = detail;
        }

        let mut updated_public = Map::new();
        let mut updated_info = None;
        if ok && !patch.is_empty() {
            let (merged, secret_keys) = validate_and_merge_settings(
                &stored.manifest.settings,
                &stored.raw_settings,
                &patch,
            )?;
            self.inner
                .db
                .save_plugin_settings(plugin_id, &merged, &secret_keys)
                .await?;
            if let Ok(mut st) = self.inner.state.lock()
                && let Some(p) = st.stored.get_mut(plugin_id)
            {
                p.raw_settings = merged.clone();
                let info = p.to_public_info();
                updated_public = info.settings.clone();
                updated_info = Some(info);
            }
            self.rebuild_dsp_chain();
            if let Some(plugin) = updated_info {
                let _ = self.inner.events.send(ServerEvent::PluginUpdated { plugin });
            }
        } else {
            updated_public = stored.to_public_info().settings;
        }

        Ok(PluginUiActionResponse {
            ok,
            message,
            updated_settings: updated_public,
        })
    }

    /// Evaluate declarative UI curves (`res_ui_evaluate`) for a per-zone DSP filter instance.
    pub async fn evaluate_zone_dsp_ui(
        &self,
        zone_id: &str,
        instance_id: &str,
        req: PluginUiEvaluateRequest,
    ) -> Result<PluginUiEvaluateResponse> {
        let (plugin_id, compiled, effective_settings) = {
            let st = self
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            let inst = st
                .zones
                .get(zone_id)
                .and_then(|z| z.stored_instances.iter().find(|i| i.instance_id == instance_id))
                .ok_or_else(|| {
                    ResonanceError::NotFound(format!(
                        "DSP instance '{instance_id}' not found in zone '{zone_id}'"
                    ))
                })?;
            let stored = st
                .stored
                .get(&inst.plugin_id)
                .ok_or_else(|| {
                    ResonanceError::NotFound(format!("plugin '{}' not found", inst.plugin_id))
                })?;
            let compiled = st
                .compiled
                .get(&inst.plugin_id)
                .cloned()
                .ok_or_else(|| {
                    ResonanceError::NotFound(format!("plugin '{}' not compiled", inst.plugin_id))
                })?;
            let mut merged = inst.raw_settings.clone();
            if let Some(patch) = req.settings {
                let (validated, _) = validate_and_merge_settings(
                    &stored.manifest.settings,
                    &merged,
                    &patch,
                )?;
                merged = validated;
            }
            (inst.plugin_id.clone(), compiled, merged)
        };

        let sample_rate = req.sample_rate.unwrap_or(48_000).clamp(8_000, 768_000);
        let scope = instance_id.to_string();
        let host: Arc<dyn HostBridge> = Arc::new(DspBlobHostBridge {
            blobs: Arc::clone(&self.inner.blobs),
        });
        let plots = tokio::task::spawn_blocking(move || {
            compiled.evaluate_ui(scope, sample_rate, &effective_settings, host)
        })
        .await
        .map_err(|e| ResonanceError::Plugin(format!("zone UI evaluate worker failed: {e}")))??;

        Ok(PluginUiEvaluateResponse {
            plugin_id,
            zone_id: Some(zone_id.to_string()),
            instance_id: Some(instance_id.to_string()),
            plots,
        })
    }

    /// Execute a declarative UI action (`res_ui_action`) on a per-zone DSP filter instance,
    /// validating and persisting any returned setting changes and hot-reloading that zone's chain.
    pub async fn execute_zone_dsp_ui_action(
        &self,
        zone_id: &str,
        instance_id: &str,
        req: PluginUiActionRequest,
    ) -> Result<PluginUiActionResponse> {
        let (inst, manifest_settings, compiled) = {
            let st = self
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            let inst = st
                .zones
                .get(zone_id)
                .and_then(|z| z.stored_instances.iter().find(|i| i.instance_id == instance_id))
                .cloned()
                .ok_or_else(|| {
                    ResonanceError::NotFound(format!(
                        "DSP instance '{instance_id}' not found in zone '{zone_id}'"
                    ))
                })?;
            let stored = st
                .stored
                .get(&inst.plugin_id)
                .ok_or_else(|| {
                    ResonanceError::NotFound(format!("plugin '{}' not found", inst.plugin_id))
                })?;
            let compiled = st
                .compiled
                .get(&inst.plugin_id)
                .cloned()
                .ok_or_else(|| {
                    ResonanceError::NotFound(format!("plugin '{}' not compiled", inst.plugin_id))
                })?;
            (inst, stored.manifest.settings.clone(), compiled)
        };

        let scope = instance_id.to_string();
        let action_id = req.action_id.clone();
        let input_text = req.input_text.clone();
        let current_settings = inst.raw_settings.clone();
        let host: Arc<dyn HostBridge> = Arc::new(DspBlobHostBridge {
            blobs: Arc::clone(&self.inner.blobs),
        });
        let (ok, message, patch) = tokio::task::spawn_blocking(move || {
            compiled.execute_ui_action(
                scope,
                &action_id,
                input_text.as_deref(),
                &current_settings,
                host,
            )
        })
        .await
        .map_err(|e| ResonanceError::Plugin(format!("zone UI action worker failed: {e}")))??;

        let mut updated_public = Map::new();
        if ok && !patch.is_empty() {
            let (merged, secret_keys) =
                validate_and_merge_settings(&manifest_settings, &inst.raw_settings, &patch)?;
            self.inner
                .db
                .update_zone_dsp_instance(
                    instance_id,
                    Some(&inst.label),
                    Some(inst.enabled),
                    Some(&merged),
                )
                .await?;
            if let Ok(mut st) = self.inner.state.lock()
                && let Some(z) = st.zones.get_mut(zone_id)
                && let Some(entry) = z
                    .stored_instances
                    .iter_mut()
                    .find(|i| i.instance_id == instance_id)
            {
                entry.raw_settings = merged.clone();
            }
            for (k, v) in &merged {
                if !secret_keys.contains(k.as_str()) {
                    updated_public.insert(k.clone(), v.clone());
                }
            }
            self.rebuild_zone_dsp_chain(zone_id);
            self.broadcast_zone_dsp_changed(zone_id);
        } else {
            let secret_keys: HashSet<&str> = manifest_settings
                .iter()
                .filter(|s| s.kind == PluginSettingKind::Secret)
                .map(|s| s.key.as_str())
                .collect();
            for (k, v) in &inst.raw_settings {
                if !secret_keys.contains(k.as_str()) {
                    updated_public.insert(k.clone(), v.clone());
                }
            }
        }

        Ok(PluginUiActionResponse {
            ok,
            message,
            updated_settings: updated_public,
        })
    }

    fn effective_stage_count_locked(
        &self,
        st: &PluginRuntimeState,
        zone_id: &str,
        strict_bp: bool,
    ) -> usize {
        if strict_bp {
            return 0;
        }
        if let Some(z) = st.zones.get(zone_id) {
            if z.bit_perfect_mode == Some(true) {
                return 0;
            }
            if !z.stored_instances.is_empty() {
                return z.active_chain.len();
            }
        }
        st.dsp_chain.len()
    }

    fn broadcast_zone_dsp_changed(&self, zone_id: &str) {
        let strict_bp = self.is_strict_bit_perfect_mode();
        let (bp, names) = self
            .inner
            .state
            .lock()
            .map(|st| {
                let z = st.zones.get(zone_id);
                let zone_bp = strict_bp || z.and_then(|z| z.bit_perfect_mode) == Some(true);
                let stages = if zone_bp {
                    Vec::new()
                } else if let Some(z) = z
                    && !z.stored_instances.is_empty()
                {
                    z.active_chain.iter().map(|e| e.label.clone()).collect()
                } else {
                    st.dsp_chain.iter().map(|e| e.label.clone()).collect()
                };
                (zone_bp || stages.is_empty(), stages)
            })
            .unwrap_or((true, Vec::new()));

        let _ = self.inner.events.send(ServerEvent::ZoneDspChanged {
            zone_id: zone_id.to_string(),
            bit_perfect_mode: bp,
            active_stage_names: names,
        });
    }

    fn rebuild_all_zone_dsp_chains(&self) {
        let zone_ids: Vec<String> = self
            .inner
            .state
            .lock()
            .map(|st| st.zones.keys().cloned().collect())
            .unwrap_or_default();
        for zid in zone_ids {
            self.rebuild_zone_dsp_chain(&zid);
        }
    }

    fn merge_manifest_defaults(
        schema: &[resonance_core::PluginSettingSchema],
        raw: &Map<String, Value>,
    ) -> Map<String, Value> {
        let mut merged = raw.clone();
        for s in schema {
            if s.kind != PluginSettingKind::Secret
                && !s.default.is_null()
                && !merged.contains_key(&s.key)
            {
                merged.insert(s.key.clone(), s.default.clone());
            }
        }
        merged
    }

    fn rebuild_zone_dsp_chain(&self, zone_id: &str) {
        let _rebuild_guard = self.inner.dsp_rebuild_lock.lock();
        let strict_bp = self.is_strict_bit_perfect_mode();
        let bridge = self.dsp_blob_bridge();

        let snapshot = {
            let Ok(st) = self.inner.state.lock() else {
                return;
            };
            let Some(z) = st.zones.get(zone_id) else {
                return;
            };
            let mut items = Vec::new();
            if !strict_bp && z.bit_perfect_mode != Some(true) {
                for inst in &z.stored_instances {
                    if !inst.enabled {
                        continue;
                    }
                    let Some(compiled) = st.compiled.get(&inst.plugin_id).cloned() else {
                        continue;
                    };
                    let settings = st
                        .stored
                        .get(&inst.plugin_id)
                        .map(|p| {
                            Self::merge_manifest_defaults(&p.manifest.settings, &inst.raw_settings)
                        })
                        .unwrap_or_else(|| inst.raw_settings.clone());
                    items.push((
                        inst.instance_id.clone(),
                        inst.plugin_id.clone(),
                        inst.label.clone(),
                        settings,
                        compiled,
                    ));
                }
            }
            (z.last_sample_rate, z.last_channels, z.last_bit_depth, items)
        };

        let (mut sr, mut ch, mut bd, items) = snapshot;
        let mut new_chain = Vec::with_capacity(items.len());
        let mut faulted: Vec<(String, String, String)> = Vec::new(); // (instance_id, plugin_id, err)

        for (instance_id, plugin_id, label, settings, compiled) in items {
            match compiled
                .instantiate_dsp_with_host(instance_id.clone(), Arc::clone(&bridge))
                .and_then(|mut wasm_inst| {
                    wasm_inst.configure(sr, ch, bd, &settings)?;
                    let out_fmt = wasm_inst.negotiate_output(sr, ch, bd)?;
                    sr = out_fmt.sample_rate;
                    ch = out_fmt.channels;
                    bd = out_fmt.bit_depth;
                    Ok(wasm_inst)
                }) {
                Ok(wasm_inst) => {
                    new_chain.push(ActiveDspEntry {
                        instance_id: Some(instance_id),
                        plugin_id,
                        label,
                        settings,
                        instance: wasm_inst,
                    });
                }
                Err(err) => {
                    error!(
                        zone = %zone_id,
                        instance = %instance_id,
                        plugin = %plugin_id,
                        error = %err,
                        "zone DSP instance failed instantiation/configure; auto-disabling"
                    );
                    faulted.push((instance_id, plugin_id, err.to_string()));
                }
            }
        }

        if let Ok(mut st) = self.inner.state.lock()
            && let Some(z) = st.zones.get_mut(zone_id)
        {
            for (iid, _pid, ferr) in &faulted {
                if let Some(s) = z.stored_instances.iter_mut().find(|i| &i.instance_id == iid) {
                    s.enabled = false;
                    s.fault_count = s.fault_count.saturating_add(1);
                    s.last_error = Some(ferr.clone());
                }
            }
            z.active_chain = new_chain;
        }

        self.inner.dsp_revision.fetch_add(1, Ordering::SeqCst);

        for (iid, pid, ferr) in faulted {
            self.persist_zone_instance_fault_async(iid, pid, ferr, true);
        }
    }

    fn rebuild_dsp_chain(&self) {
        let _rebuild_guard = self.inner.dsp_rebuild_lock.lock();
        let strict_bp = self.is_strict_bit_perfect_mode();
        let bridge = self.dsp_blob_bridge();

        let snapshot = {
            let Ok(st) = self.inner.state.lock() else {
                return;
            };
            type DspRebuildCandidate =
                (i32, String, String, Map<String, Value>, CompiledWasmPlugin);
            let mut candidates: Vec<DspRebuildCandidate> =
                if strict_bp {
                    Vec::new()
                } else {
                    st.stored
                        .values()
                        .filter(|p| {
                            p.enabled
                                && p.manifest.capabilities.contains(&PluginCapability::AudioDsp)
                        })
                        .filter_map(|p| {
                            let compiled = st.compiled.get(&p.manifest.id).cloned()?;
                            Some((
                                p.priority,
                                p.manifest.id.clone(),
                                p.manifest.name.clone(),
                                Self::merge_manifest_defaults(&p.manifest.settings, &p.raw_settings),
                                compiled,
                            ))
                        })
                        .collect()
                };
            candidates.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
            (
                st.last_sample_rate,
                st.last_channels,
                st.last_bit_depth,
                candidates,
            )
        };

        let (mut sr, mut ch, mut bd, candidates) = snapshot;
        let mut new_chain = Vec::with_capacity(candidates.len());
        let mut faulted: Vec<(String, String)> = Vec::new();

        for (_prio, id, name, settings, compiled) in candidates {
            match compiled
                .instantiate_dsp_with_host(id.clone(), Arc::clone(&bridge))
                .and_then(|mut inst| {
                    inst.configure(sr, ch, bd, &settings)?;
                    let out_fmt = inst.negotiate_output(sr, ch, bd)?;
                    sr = out_fmt.sample_rate;
                    ch = out_fmt.channels;
                    bd = out_fmt.bit_depth;
                    Ok(inst)
                }) {
                Ok(instance) => {
                    new_chain.push(ActiveDspEntry {
                        instance_id: None,
                        plugin_id: id,
                        label: name,
                        settings,
                        instance,
                    });
                }
                Err(err) => {
                    error!(plugin = %id, error = %err, "DSP plugin failed instantiation/configure; auto-disabling");
                    faulted.push((id, err.to_string()));
                }
            }
        }

        if let Ok(mut st) = self.inner.state.lock() {
            for (fid, ferr) in &faulted {
                if let Some(p) = st.stored.get_mut(fid) {
                    p.enabled = false;
                    p.fault_count = p.fault_count.saturating_add(1);
                    p.last_error = Some(ferr.clone());
                }
            }
            st.dsp_chain = new_chain;
        }

        self.inner.dsp_revision.fetch_add(1, Ordering::SeqCst);

        for (fid, ferr) in faulted {
            self.persist_fault_async(fid, ferr, true);
        }
    }

    fn build_isolated_stream_chain(
        &self,
        zone_id: Option<&str>,
        sr_override: Option<u32>,
        ch_override: Option<u8>,
        bd_override: Option<u8>,
    ) -> (Vec<ActiveDspEntry>, u32, u8, u8, u64, u64) {
        let strict_bp = self.is_strict_bit_perfect_mode();
        let bridge = self.dsp_blob_bridge();

        let (base_sr, base_ch, base_bd, dsp_rev, vol_rev, specs) = {
            let Ok(st) = self.inner.state.lock() else {
                return (
                    Vec::new(),
                    sr_override.unwrap_or(44_100),
                    ch_override.unwrap_or(2),
                    bd_override.unwrap_or(16),
                    self.revision(),
                    self.inner.dsp_volume_revision.load(Ordering::Acquire),
                );
            };
            let dsp_rev = self.revision();
            let vol_rev = self.inner.dsp_volume_revision.load(Ordering::Acquire);
            if strict_bp {
                return (
                    Vec::new(),
                    sr_override.unwrap_or(st.last_sample_rate),
                    ch_override.unwrap_or(st.last_channels),
                    bd_override.unwrap_or(st.last_bit_depth),
                    dsp_rev,
                    vol_rev,
                );
            }

            if let Some(zid) = zone_id
                && self.zone_uses_custom_chain_locked(&st, zid)
            {
                if let Some(z) = st.zones.get(zid) {
                    if z.bit_perfect_mode == Some(true) {
                        return (
                            Vec::new(),
                            sr_override.unwrap_or(z.last_sample_rate),
                            ch_override.unwrap_or(z.last_channels),
                            bd_override.unwrap_or(z.last_bit_depth),
                            dsp_rev,
                            vol_rev,
                        );
                    }
                    let items: Vec<_> = z
                        .stored_instances
                        .iter()
                        .filter(|inst| inst.enabled)
                        .filter_map(|inst| {
                            let compiled = st.compiled.get(&inst.plugin_id).cloned()?;
                            let settings = st
                                .stored
                                .get(&inst.plugin_id)
                                .map(|p| {
                                    Self::merge_manifest_defaults(
                                        &p.manifest.settings,
                                        &inst.raw_settings,
                                    )
                                })
                                .unwrap_or_else(|| inst.raw_settings.clone());
                            Some((
                                Some(inst.instance_id.clone()),
                                inst.plugin_id.clone(),
                                inst.label.clone(),
                                settings,
                                compiled,
                            ))
                        })
                        .collect();
                    (
                        sr_override.unwrap_or(z.last_sample_rate),
                        ch_override.unwrap_or(z.last_channels),
                        bd_override.unwrap_or(z.last_bit_depth),
                        dsp_rev,
                        vol_rev,
                        items,
                    )
                } else {
                    (
                        sr_override.unwrap_or(st.last_sample_rate),
                        ch_override.unwrap_or(st.last_channels),
                        bd_override.unwrap_or(st.last_bit_depth),
                        dsp_rev,
                        vol_rev,
                        Vec::new(),
                    )
                }
            } else {
                let mut candidates: Vec<_> = st
                    .stored
                    .values()
                    .filter(|p| {
                        p.enabled && p.manifest.capabilities.contains(&PluginCapability::AudioDsp)
                    })
                    .filter_map(|p| {
                        let compiled = st.compiled.get(&p.manifest.id).cloned()?;
                        Some((
                            p.priority,
                            None::<String>,
                            p.manifest.id.clone(),
                            p.manifest.name.clone(),
                            Self::merge_manifest_defaults(&p.manifest.settings, &p.raw_settings),
                            compiled,
                        ))
                    })
                    .collect();
                candidates.sort_by(|a, b| a.0.cmp(&b.0).then(a.2.cmp(&b.2)));
                let items = candidates
                    .into_iter()
                    .map(|(_, iid, pid, label, settings, compiled)| {
                        (iid, pid, label, settings, compiled)
                    })
                    .collect();
                (
                    sr_override.unwrap_or(st.last_sample_rate),
                    ch_override.unwrap_or(st.last_channels),
                    bd_override.unwrap_or(st.last_bit_depth),
                    dsp_rev,
                    vol_rev,
                    items,
                )
            }
        };

        let mut cur_sr = base_sr;
        let mut cur_ch = base_ch;
        let mut cur_bd = base_bd;
        let mut chain = Vec::with_capacity(specs.len());
        for (instance_id, plugin_id, label, settings, compiled) in specs {
            let scope_id = instance_id.clone().unwrap_or_else(|| plugin_id.clone());
            match compiled
                .instantiate_dsp_with_host(scope_id, Arc::clone(&bridge))
                .and_then(|mut wasm_inst| {
                    wasm_inst.configure(cur_sr, cur_ch, cur_bd, &settings)?;
                    let out_fmt = wasm_inst.negotiate_output(cur_sr, cur_ch, cur_bd)?;
                    cur_sr = out_fmt.sample_rate;
                    cur_ch = out_fmt.channels;
                    cur_bd = out_fmt.bit_depth;
                    Ok(wasm_inst)
                }) {
                Ok(instance) => {
                    chain.push(ActiveDspEntry {
                        instance_id,
                        plugin_id,
                        label,
                        settings,
                        instance,
                    });
                }
                Err(err) => {
                    error!(
                        plugin = %plugin_id,
                        error = %err,
                        "isolated DSP stream session failed plugin instantiation/configure"
                    );
                }
            }
        }
        (chain, base_sr, base_ch, base_bd, dsp_rev, vol_rev)
    }

    fn persist_fault_async(&self, plugin_id: String, error: String, auto_disable: bool) {
        let db = self.inner.db.clone();
        let events = self.inner.events.clone();
        let _ = events.send(ServerEvent::PluginFaulted {
            plugin_id: plugin_id.clone(),
            error: error.clone(),
            auto_disabled: auto_disable,
        });
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = db.record_plugin_fault(&plugin_id, &error, auto_disable).await;
            });
        }
    }

    fn persist_zone_instance_fault_async(
        &self,
        instance_id: String,
        plugin_id: String,
        error: String,
        auto_disable: bool,
    ) {
        let db = self.inner.db.clone();
        let events = self.inner.events.clone();
        let _ = events.send(ServerEvent::PluginFaulted {
            plugin_id,
            error: error.clone(),
            auto_disabled: auto_disable,
        });
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = db
                    .record_zone_dsp_instance_fault(&instance_id, &error, auto_disable)
                    .await;
            });
        }
    }

    // -------------------------------------------------------------------------
    // Music Source Plugins (Qobuz, TIDAL, Apple Music, Spotify Lossless, etc.)
    // -------------------------------------------------------------------------

    async fn invoke_plugin_rpc(
        &self,
        plugin_id: &str,
        required_cap: PluginCapability,
        export_name: &'static str,
        mut request: Value,
    ) -> Result<Value> {
        let (compiled, settings, effective_perms) = {
            let st = self
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            let stored = st
                .stored
                .get(plugin_id)
                .ok_or_else(|| ResonanceError::PluginNotFound(plugin_id.to_string()))?;
            if !stored.enabled {
                return Err(ResonanceError::Plugin(format!(
                    "plugin '{plugin_id}' is disabled"
                )));
            }
            if !stored.manifest.capabilities.contains(&required_cap) {
                return Err(ResonanceError::Plugin(format!(
                    "plugin '{plugin_id}' does not declare {:?} capability",
                    required_cap
                )));
            }
            let compiled = st
                .compiled
                .get(plugin_id)
                .cloned()
                .ok_or_else(|| ResonanceError::Plugin(format!("plugin '{plugin_id}' not loaded")))?;
            let effective_perms = effective_permissions_with_settings(
                &stored.manifest.permissions,
                &stored.raw_settings,
            );
            (compiled, stored.raw_settings.clone(), effective_perms)
        };

        let host_settings = settings.clone();
        if let Some(obj) = request.as_object_mut() {
            obj.insert("settings".into(), Value::Object(settings));
        }

        let last_http_error = Arc::new(Mutex::new(None));
        let host: Arc<dyn HostBridge> = Arc::new(RuntimeHostBridge {
            db: self.inner.db.clone(),
            blobs: Arc::clone(&self.inner.blobs),
            http_client: self.inner.http_clients.select(effective_perms.allow_lan, false),
            http_client_insecure: self.inner.http_clients.select(effective_perms.allow_lan, true),
            settings: host_settings,
            last_http_error: Arc::clone(&last_http_error),
            net: Arc::clone(&self.inner.net),
            compiled: compiled.clone(),
            rt_handle: tokio::runtime::Handle::current(),
        });

        let plugin_sem = {
            let mut sems = self
                .inner
                .rpc_plugin_semaphores
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin RPC semaphore lock poisoned".into()))?;
            Arc::clone(
                sems.entry(plugin_id.to_string())
                    .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(MAX_PER_PLUGIN_RPC_CONCURRENCY))),
            )
        };
        let plugin_permit = tokio::time::timeout(
            Duration::from_secs(15),
            plugin_sem.acquire_owned(),
        )
        .await
        .map_err(|_| {
            ResonanceError::Plugin(format!(
                "plugin '{plugin_id}' RPC concurrency limit reached (busy or unresponsive)"
            ))
        })?
        .map_err(|_| ResonanceError::Plugin("plugin RPC limiter closed".into()))?;
        let global_permit = tokio::time::timeout(
            Duration::from_secs(15),
            Arc::clone(&self.inner.rpc_global_semaphore).acquire_owned(),
        )
        .await
        .map_err(|_| {
            ResonanceError::Plugin(
                "global plugin RPC concurrency limit reached; retry shortly".into(),
            )
        })?
        .map_err(|_| ResonanceError::Plugin("global plugin RPC limiter closed".into()))?;

        let pid = plugin_id.to_string();
        let scope = pid.clone();
        let mut res = tokio::task::spawn_blocking(move || {
            let _plugin_permit = plugin_permit;
            let _global_permit = global_permit;
            compiled.invoke_rpc_with_permissions(
                scope,
                export_name,
                &request,
                host,
                effective_perms,
            )
        })
        .await
        .map_err(|e| ResonanceError::Plugin(format!("plugin RPC worker panicked: {e}")))?;

        if let Some(detail) = last_http_error.lock().ok().and_then(|mut s| s.take()) {
            match &mut res {
                Ok(Value::Object(obj)) => {
                    for key in ["message", "error"] {
                        if let Some(Value::String(msg)) = obj.get_mut(key)
                            && msg.contains("host http_request failed")
                        {
                            *msg = detail.clone();
                        }
                    }
                }
                Err(ResonanceError::Plugin(msg)) if msg.contains("host http_request failed") => {
                    *msg = detail;
                }
                _ => {}
            }
        }

        if let Err(ref err) = res
            && !matches!(err, ResonanceError::BitPerfectBlocked(_))
        {
            let msg = err.to_string();
            if let Ok(mut st) = self.inner.state.lock()
                && let Some(p) = st.stored.get_mut(&pid)
            {
                p.fault_count = p.fault_count.saturating_add(1);
                p.last_error = Some(msg.clone());
            }
            let _ = self.inner.db.record_plugin_fault(&pid, &msg, false).await;
            let _ = self.inner.events.send(ServerEvent::PluginFaulted {
                plugin_id: pid,
                error: msg,
                auto_disabled: false,
            });
        }
        res
    }

    pub async fn test_source(&self, plugin_id: &str) -> Result<PluginSourceTestResult> {
        let resp = self
            .invoke_plugin_rpc(
                plugin_id,
                PluginCapability::MusicSource,
                "res_source_call",
                json!({ "op": "test_connection" }),
            )
            .await?;
        Ok(PluginSourceTestResult {
            ok: resp.get("ok").and_then(Value::as_bool).unwrap_or(true),
            message: resp
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Connected")
                .to_string(),
            account: resp.get("account").and_then(Value::as_str).map(ToString::to_string),
        })
    }

    pub async fn search_source(
        &self,
        plugin_id: &str,
        query: &str,
        limit: usize,
    ) -> Result<PluginSourceSearchResult> {
        let resp = self
            .invoke_plugin_rpc(
                plugin_id,
                PluginCapability::MusicSource,
                "res_source_call",
                json!({ "op": "search", "query": query, "limit": limit.clamp(1, 200) }),
            )
            .await?;

        let tracks = parse_source_tracks(resp.get("tracks"));
        Ok(PluginSourceSearchResult {
            plugin_id: plugin_id.to_string(),
            query: query.to_string(),
            tracks,
        })
    }

    /// Return current or last-known catalog sync progress for a `music_source` plugin.
    pub fn get_source_sync_status(&self, plugin_id: &str) -> Result<PluginSourceSyncStatus> {
        let info = self.get_plugin_info(plugin_id)?;
        if let Some(st) = info.sync_status {
            return Ok(st);
        }
        Ok(PluginSourceSyncStatus::idle(info.id, info.name))
    }

    /// Request cooperative cancellation of an active catalog sync for `plugin_id`.
    /// Calling this when no sync is running is a safe no-op.
    pub fn stop_source_sync(&self, plugin_id: &str) -> Result<PluginSourceSyncStatus> {
        let info = self.get_plugin_info(plugin_id)?;
        let updated = {
            let mut jobs = self
                .inner
                .sync_jobs
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin sync lock poisoned".into()))?;
            if let Some(job) = jobs.get_mut(plugin_id) {
                if job.status.state == PluginSourceSyncState::Running {
                    job.cancel.store(true, Ordering::SeqCst);
                    job.status.state = PluginSourceSyncState::Stopping;
                    job.status.elapsed_ms = job.started_instant.elapsed().as_millis() as u64;
                    Some(job.status.clone())
                } else {
                    if job.status.state.is_active() {
                        job.status.elapsed_ms = job.started_instant.elapsed().as_millis() as u64;
                    }
                    return Ok(job.status.clone());
                }
            } else {
                None
            }
        };

        if let Some(status) = updated {
            let _ = self
                .inner
                .events
                .send(ServerEvent::PluginSourceSyncUpdated {
                    status: status.clone(),
                });
            Ok(status)
        } else {
            Ok(PluginSourceSyncStatus::idle(info.id, info.name))
        }
    }

    /// Start a background catalog sync for a `music_source` plugin in either `Incremental`
    /// (add new tracks not already in Resonance's database) or `Full` (re-import all tracks
    /// and prune deleted remote tracks) mode.
    ///
    /// Idempotent: if a sync is already running or stopping for `plugin_id`, this is a no-op
    /// and immediately returns the active job's live status.
    pub fn start_source_sync(
        &self,
        plugin_id: &str,
        mode: PluginSourceSyncMode,
    ) -> Result<PluginSourceSyncStatus> {
        let info = self.get_plugin_info(plugin_id)?;
        if !info.enabled {
            return Err(ResonanceError::Plugin(format!(
                "plugin '{}' is disabled",
                info.name
            )));
        }
        if !info.capabilities.contains(&PluginCapability::MusicSource) {
            return Err(ResonanceError::InvalidArgument(format!(
                "plugin '{}' does not provide music_source capability",
                info.name
            )));
        }

        let (initial_status, cancel, done_notify, started_instant) = {
            let mut jobs = self
                .inner
                .sync_jobs
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin sync lock poisoned".into()))?;
            if let Some(existing) = jobs.get(plugin_id)
                && existing.status.state.is_active()
            {
                let mut st = existing.status.clone();
                st.elapsed_ms = existing.started_instant.elapsed().as_millis() as u64;
                return Ok(st);
            }

            let now = Utc::now().timestamp();
            let started_instant = Instant::now();
            let cancel = Arc::new(AtomicBool::new(false));
            let done_notify = Arc::new(Notify::new());
            let status = PluginSourceSyncStatus {
                plugin_id: info.id.clone(),
                plugin_name: info.name.clone(),
                state: PluginSourceSyncState::Running,
                mode,
                pages_fetched: 0,
                tracks_scanned: 0,
                new_tracks: 0,
                updated_tracks: 0,
                skipped_tracks: 0,
                removed_tracks: 0,
                current_item: None,
                started_at: Some(now),
                finished_at: None,
                elapsed_ms: 0,
                last_error: None,
                last_report: None,
            };
            jobs.insert(
                plugin_id.to_string(),
                ActiveSourceSyncJob {
                    status: status.clone(),
                    started_instant,
                    cancel: Arc::clone(&cancel),
                    done_notify: Arc::clone(&done_notify),
                },
            );
            (status, cancel, done_notify, started_instant)
        };

        let _ = self
            .inner
            .events
            .send(ServerEvent::PluginSourceSyncUpdated {
                status: initial_status.clone(),
            });

        let mgr = self.clone();
        let pid = info.id;
        let pname = info.name;
        tokio::spawn(async move {
            mgr.run_source_sync_job(pid, pname, mode, started_instant, cancel, done_notify)
                .await;
        });

        Ok(initial_status)
    }

    /// Sync a `music_source` plugin's catalog into Resonance's SQLite library and wait for completion.
    pub async fn sync_source(&self, plugin_id: &str) -> Result<PluginSourceSyncReport> {
        self.sync_source_with_mode(plugin_id, PluginSourceSyncMode::Incremental)
            .await
    }

    /// Sync a `music_source` plugin's catalog in the requested mode and wait for completion.
    /// If a sync is already running for `plugin_id`, joins the active job instead of starting a second one.
    pub async fn sync_source_with_mode(
        &self,
        plugin_id: &str,
        mode: PluginSourceSyncMode,
    ) -> Result<PluginSourceSyncReport> {
        let _ = self.start_source_sync(plugin_id, mode)?;

        loop {
            let done_notify = {
                let jobs = self
                    .inner
                    .sync_jobs
                    .lock()
                    .map_err(|_| ResonanceError::Plugin("plugin sync lock poisoned".into()))?;
                let Some(job) = jobs.get(plugin_id) else {
                    return Err(ResonanceError::Plugin(format!(
                        "sync job for '{plugin_id}' was removed"
                    )));
                };
                if !job.status.state.is_active() {
                    if let Some(report) = job.status.last_report.clone() {
                        return Ok(report);
                    }
                    return Err(ResonanceError::Plugin(
                        job.status
                            .last_error
                            .clone()
                            .unwrap_or_else(|| "plugin source sync failed".into()),
                    ));
                }
                Arc::clone(&job.done_notify)
            };

            let notified = done_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            // Re-check after arming the waiter to avoid any missed-notification race.
            {
                let jobs = self
                    .inner
                    .sync_jobs
                    .lock()
                    .map_err(|_| ResonanceError::Plugin("plugin sync lock poisoned".into()))?;
                if let Some(job) = jobs.get(plugin_id)
                    && !job.status.state.is_active()
                {
                    if let Some(report) = job.status.last_report.clone() {
                        return Ok(report);
                    }
                    return Err(ResonanceError::Plugin(
                        job.status
                            .last_error
                            .clone()
                            .unwrap_or_else(|| "plugin source sync failed".into()),
                    ));
                }
            }

            notified.await;
        }
    }

    fn update_sync_job_progress(
        &self,
        plugin_id: &str,
        cancel: &Arc<AtomicBool>,
        mutate: impl FnOnce(&mut PluginSourceSyncStatus, Instant),
    ) {
        let snapshot = {
            let Ok(mut jobs) = self.inner.sync_jobs.lock() else {
                return;
            };
            let Some(job) = jobs.get_mut(plugin_id) else {
                return;
            };
            if !Arc::ptr_eq(&job.cancel, cancel) {
                return;
            }
            mutate(&mut job.status, job.started_instant);
            job.status.elapsed_ms = job.started_instant.elapsed().as_millis() as u64;
            job.status.clone()
        };
        let _ = self
            .inner
            .events
            .send(ServerEvent::PluginSourceSyncUpdated { status: snapshot });
    }

    async fn fetch_and_cache_source_artworks(
        &self,
        plugin_id: &str,
        urls: Vec<String>,
    ) -> HashMap<String, Option<String>> {
        const MAX_SOURCE_ARTWORK_BYTES: usize = 8 * 1024 * 1024;
        const MAX_CONCURRENT_ARTWORK_FETCHES: usize = 6;

        let mut results: HashMap<String, Option<String>> = HashMap::new();
        if urls.is_empty() {
            return results;
        }

        let (permissions, raw_settings) = match self.inner.state.lock() {
            Ok(st) => match st.stored.get(plugin_id) {
                Some(stored) => (
                    effective_permissions_with_settings(
                        &stored.manifest.permissions,
                        &stored.raw_settings,
                    ),
                    stored.raw_settings.clone(),
                ),
                None => return results,
            },
            Err(_) => return results,
        };

        let cache_dir = self
            .inner
            .artwork_cache_dir
            .read()
            .ok()
            .map(|g| g.clone())
            .unwrap_or_else(|| PathBuf::from("artwork_cache"));
        if let Err(e) = tokio::fs::create_dir_all(&cache_dir).await {
            warn!(plugin = %plugin_id, error = %e, "failed to create artwork cache directory");
            return results;
        }

        let mut pending = urls.into_iter();
        let mut join_set: tokio::task::JoinSet<(String, Option<String>)> =
            tokio::task::JoinSet::new();

        let spawn_one = |join_set: &mut tokio::task::JoinSet<(String, Option<String>)>,
                         url: String,
                         permissions: resonance_core::PluginPermissions,
                         raw_settings: Map<String, Value>,
                         http_client: Client,
                         http_client_insecure: Client,
                         cache_dir: PathBuf,
                         db: Database| {
            join_set.spawn(async move {
                if validate_outbound_url(&url, &permissions).is_err() {
                    return (url, None);
                }
                let bypass_tls = should_bypass_tls_verify_for_url(&url, &raw_settings);
                let client = if bypass_tls {
                    &http_client_insecure
                } else {
                    &http_client
                };
                let resp = match client.get(&url).send().await {
                    Ok(r) if r.status().is_success() => r,
                    _ => return (url, None),
                };
                if resp
                    .content_length()
                    .is_some_and(|len| len as usize > MAX_SOURCE_ARTWORK_BYTES)
                {
                    return (url, None);
                }
                let content_type = resp
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .map(ToString::to_string);
                let Ok(bytes) =
                    read_response_bytes_bounded(resp, MAX_SOURCE_ARTWORK_BYTES, "source artwork")
                        .await
                else {
                    return (url, None);
                };
                if bytes.is_empty() {
                    return (url, None);
                }
                let Some((mime, ext)) =
                    detect_image_mime_and_ext(content_type.as_deref(), &bytes)
                else {
                    return (url, None);
                };

                let art_id = if bytes.len() > 64 * 1024 {
                    let bytes_for_hash = bytes.clone();
                    match tokio::task::spawn_blocking(move || {
                        blake3::hash(&bytes_for_hash).to_hex().to_string()
                    })
                    .await
                    {
                        Ok(id) => id,
                        Err(_) => return (url, None),
                    }
                } else {
                    blake3::hash(&bytes).to_hex().to_string()
                };
                let dest_path = cache_dir.join(format!("{art_id}.{ext}"));
                let already_exists = tokio::fs::try_exists(&dest_path).await.unwrap_or(false);
                if !already_exists && tokio::fs::write(&dest_path, &bytes).await.is_err() {
                    return (url, None);
                }
                let path_str = dest_path.to_string_lossy().to_string();
                if db.upsert_artwork(&art_id, mime, &path_str).await.is_err() {
                    return (url, None);
                }
                (url, Some(art_id))
            });
        };

        let verified_client = self.inner.http_clients.select(permissions.allow_lan, false);
        let insecure_client = self.inner.http_clients.select(permissions.allow_lan, true);

        for _ in 0..MAX_CONCURRENT_ARTWORK_FETCHES {
            if let Some(url) = pending.next() {
                spawn_one(
                    &mut join_set,
                    url,
                    permissions.clone(),
                    raw_settings.clone(),
                    verified_client.clone(),
                    insecure_client.clone(),
                    cache_dir.clone(),
                    self.inner.db.clone(),
                );
            } else {
                break;
            }
        }

        while let Some(res) = join_set.join_next().await {
            if let Ok((url, art_id)) = res {
                results.insert(url, art_id);
            }
            if let Some(url) = pending.next() {
                spawn_one(
                    &mut join_set,
                    url,
                    permissions.clone(),
                    raw_settings.clone(),
                    verified_client.clone(),
                    insecure_client.clone(),
                    cache_dir.clone(),
                    self.inner.db.clone(),
                );
            }
        }

        results
    }

    async fn run_source_sync_job(
        &self,
        plugin_id: String,
        plugin_name: String,
        mode: PluginSourceSyncMode,
        started: Instant,
        cancel: Arc<AtomicBool>,
        done_notify: Arc<Notify>,
    ) {
        let mut existing_paths = match mode {
            PluginSourceSyncMode::Incremental => {
                match self.inner.db.list_plugin_track_paths(&plugin_id).await {
                    Ok(paths) => paths,
                    Err(e) => {
                        self.finish_sync_job_failed(
                            &plugin_id,
                            &cancel,
                            e.to_string(),
                            &done_notify,
                        );
                        return;
                    }
                }
            }
            PluginSourceSyncMode::Full => HashSet::new(),
        };
        let mut missing_artwork_paths = match mode {
            PluginSourceSyncMode::Incremental => self
                .inner
                .db
                .list_plugin_tracks_missing_artwork(&plugin_id)
                .await
                .unwrap_or_default(),
            PluginSourceSyncMode::Full => HashSet::new(),
        };

        let mut seen_uris: HashSet<String> = HashSet::new();
        let mut artwork_url_cache: HashMap<String, Option<String>> = HashMap::new();
        let mut cursor: Option<String> = None;
        let mut pages_fetched = 0usize;
        let mut tracks_scanned = 0usize;
        let mut new_tracks = 0usize;
        let mut updated_tracks = 0usize;
        let mut skipped_tracks = 0usize;
        let mut albums_seen = HashSet::new();
        let mut artists_seen = HashSet::new();
        let mut errors = Vec::new();
        let mut current_item: Option<String> = None;
        let mut cancelled = false;
        let now = Utc::now().timestamp();
        let mode_str = match mode {
            PluginSourceSyncMode::Incremental => "incremental",
            PluginSourceSyncMode::Full => "full",
        };

        for _page in 0..50_000 {
            if cancel.load(Ordering::SeqCst) {
                cancelled = true;
                break;
            }
            let prev_cursor = cursor.clone();

            // Retry transient page errors (such as momentary LAN drops) up to 2 times.
            let mut resp_opt = None;
            let mut last_err = None;
            for attempt in 0..3u8 {
                if cancel.load(Ordering::SeqCst) {
                    cancelled = true;
                    break;
                }
                match self
                    .invoke_plugin_rpc(
                        &plugin_id,
                        PluginCapability::MusicSource,
                        "res_source_call",
                        json!({
                            "op": "list_catalog",
                            "cursor": cursor,
                            "limit": 100,
                            "mode": mode_str,
                        }),
                    )
                    .await
                {
                    Ok(r) => {
                        resp_opt = Some(r);
                        break;
                    }
                    Err(e) => {
                        let retryable = matches!(
                            e,
                            ResonanceError::Network(_) | ResonanceError::Plugin(_)
                        ) && !e.to_string().contains("is disabled")
                            && !e.to_string().contains("not loaded");
                        last_err = Some(e);
                        if !retryable || attempt == 2 {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(250 * (attempt as u64 + 1))).await;
                    }
                }
            }
            if cancelled {
                break;
            }
            let resp = match resp_opt {
                Some(r) => r,
                None => {
                    let msg = last_err
                        .map(|e| e.to_string())
                        .unwrap_or_else(|| "plugin catalog sync failed".into());
                    self.finish_sync_job_failed(&plugin_id, &cancel, msg, &done_notify);
                    return;
                }
            };

            pages_fetched += 1;
            let tracks = parse_source_tracks(resp.get("tracks"));

            // Collect unique cover art URLs needed for this page and fetch them concurrently.
            let mut page_art_urls: Vec<String> = Vec::new();
            let mut page_art_seen: HashSet<String> = HashSet::new();
            for t in &tracks {
                let uri = PluginTrackUri::build(&plugin_id, &t.external_id);
                let needs_art = mode == PluginSourceSyncMode::Full
                    || !existing_paths.contains(&uri)
                    || missing_artwork_paths.contains(&uri);
                if needs_art
                    && let Some(url) = t.artwork_url.as_deref().map(str::trim).filter(|u| !u.is_empty())
                    && !artwork_url_cache.contains_key(url)
                    && page_art_seen.insert(url.to_string())
                {
                    page_art_urls.push(url.to_string());
                }
            }
            if !page_art_urls.is_empty() && !cancel.load(Ordering::SeqCst) {
                let fetched = self
                    .fetch_and_cache_source_artworks(&plugin_id, page_art_urls)
                    .await;
                artwork_url_cache.extend(fetched);
            }

            let mut page_inputs: Vec<UpsertTrackInput> = Vec::new();
            let mut page_meta: Vec<(String, String, String)> = Vec::new(); // (uri, album, artist)
            let mut artwork_backfills: Vec<(String, String)> = Vec::new();

            for t in tracks {
                if cancel.load(Ordering::SeqCst) {
                    cancelled = true;
                    break;
                }
                tracks_scanned += 1;
                if !t.album.is_empty() && !t.artist.is_empty() {
                    current_item = Some(format!("{} — {}", t.artist, t.album));
                } else if !t.title.is_empty() {
                    current_item = Some(t.title.clone());
                }

                let uri = PluginTrackUri::build(&plugin_id, &t.external_id);
                if mode == PluginSourceSyncMode::Full {
                    seen_uris.insert(uri.clone());
                }

                let artwork_id = t
                    .artwork_url
                    .as_deref()
                    .map(str::trim)
                    .and_then(|u| artwork_url_cache.get(u))
                    .and_then(|opt| opt.clone());

                if mode == PluginSourceSyncMode::Incremental && existing_paths.contains(&uri) {
                    skipped_tracks += 1;
                    if let Some(art_id) = artwork_id
                        && missing_artwork_paths.remove(&uri)
                    {
                        artwork_backfills.push((uri, art_id));
                    }
                } else {
                    page_meta.push((uri.clone(), t.album.clone(), t.artist.clone()));
                    page_inputs.push(UpsertTrackInput {
                        title: t.title,
                        album_title: Some(t.album),
                        artist_name: Some(t.artist.clone()),
                        album_artist_name: Some(t.artist),
                        track_number: t.track_number,
                        disc_number: t.disc_number,
                        duration_ms: t.duration_ms,
                        composer: None,
                        genre: t.genre,
                        year: t.year,
                        label: Some(plugin_name.clone()),
                        catalog_number: None,
                        codec: t.codec,
                        sample_rate: t.sample_rate,
                        bit_depth: t.bit_depth,
                        channels: t.channels,
                        file_path: uri,
                        file_size_bytes: t.file_size_bytes,
                        file_modified_at: now,
                        content_hash: None,
                        artwork_id,
                    });
                }
            }

            if cancelled || cancel.load(Ordering::SeqCst) {
                cancelled = true;
                break;
            }

            if !page_inputs.is_empty() {
                match self.inner.db.upsert_tracks_batch(&page_inputs).await {
                    Ok(outcomes) => {
                        for ((_, inserted), (uri, album, artist)) in
                            outcomes.into_iter().zip(page_meta)
                        {
                            if inserted {
                                new_tracks += 1;
                                existing_paths.insert(uri);
                            } else {
                                updated_tracks += 1;
                            }
                            albums_seen.insert(album);
                            artists_seen.insert(artist);
                        }
                    }
                    Err(_) => {
                        for (input, (uri, album, artist)) in page_inputs.into_iter().zip(page_meta)
                        {
                            if cancel.load(Ordering::SeqCst) {
                                cancelled = true;
                                break;
                            }
                            match self.inner.db.upsert_track(&input).await {
                                Ok((_, inserted)) => {
                                    if inserted {
                                        new_tracks += 1;
                                        existing_paths.insert(uri);
                                    } else {
                                        updated_tracks += 1;
                                    }
                                    albums_seen.insert(album);
                                    artists_seen.insert(artist);
                                }
                                Err(e) => errors.push(e.to_string()),
                            }
                        }
                    }
                }
            }

            if cancelled || cancel.load(Ordering::SeqCst) {
                cancelled = true;
                break;
            }

            if !artwork_backfills.is_empty()
                && let Err(e) = self
                    .inner
                    .db
                    .backfill_artwork_for_track_paths(&artwork_backfills)
                    .await
            {
                warn!(plugin = %plugin_id, error = %e, "failed to backfill source artwork");
            }

            if let Some(err) = resp.get("error").and_then(Value::as_str)
                && !err.trim().is_empty()
            {
                errors.push(err.trim().to_string());
            }

            let item_clone = current_item.clone();
            self.update_sync_job_progress(&plugin_id, &cancel, |st, _| {
                st.pages_fetched = pages_fetched;
                st.tracks_scanned = tracks_scanned;
                st.new_tracks = new_tracks;
                st.updated_tracks = updated_tracks;
                st.skipped_tracks = skipped_tracks;
                st.current_item = item_clone;
            });

            cursor = resp
                .get("next_cursor")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            if cursor.is_none() || cursor == prev_cursor {
                break;
            }
        }

        // Prune tracks removed from the remote source only after a clean, uncancelled Full resync.
        let mut removed_tracks = 0usize;
        if mode == PluginSourceSyncMode::Full && !cancelled && errors.is_empty() {
            match self
                .inner
                .db
                .delete_plugin_tracks_not_in(&plugin_id, &seen_uris)
                .await
            {
                Ok(n) => {
                    removed_tracks = n;
                    if n > 0 {
                        let art_dir = self.inner.artwork_cache_dir.read().ok().map(|g| g.clone());
                        if let Some(art_dir) = art_dir {
                            let _ = self.inner.db.prune_orphaned_artwork_files(&art_dir).await;
                        }
                    }
                }
                Err(e) => errors.push(e.to_string()),
            }
        }

        let duration_ms = started.elapsed().as_millis() as u64;
        let synced_tracks = new_tracks + updated_tracks;
        let report = PluginSourceSyncReport {
            plugin_id: plugin_id.clone(),
            plugin_name: plugin_name.clone(),
            mode,
            synced_tracks,
            new_tracks,
            updated_tracks,
            skipped_tracks,
            removed_tracks,
            synced_albums: albums_seen.len(),
            synced_artists: artists_seen.len(),
            duration_ms,
            cancelled,
            errors: errors.clone(),
        };

        let finished_at = Utc::now().timestamp();
        let final_state = if cancelled {
            PluginSourceSyncState::Cancelled
        } else {
            PluginSourceSyncState::Completed
        };
        let last_err = if errors.is_empty() {
            None
        } else {
            Some(errors.join("; "))
        };

        self.update_sync_job_progress(&plugin_id, &cancel, |st, _| {
            st.state = final_state;
            st.pages_fetched = pages_fetched;
            st.tracks_scanned = tracks_scanned;
            st.new_tracks = new_tracks;
            st.updated_tracks = updated_tracks;
            st.skipped_tracks = skipped_tracks;
            st.removed_tracks = removed_tracks;
            st.current_item = None;
            st.finished_at = Some(finished_at);
            st.elapsed_ms = duration_ms;
            st.last_error = last_err;
            st.last_report = Some(report);
        });
        done_notify.notify_waiters();
    }

    fn finish_sync_job_failed(
        &self,
        plugin_id: &str,
        cancel: &Arc<AtomicBool>,
        error: String,
        done_notify: &Arc<Notify>,
    ) {
        let finished_at = Utc::now().timestamp();
        self.update_sync_job_progress(plugin_id, cancel, |st, started| {
            st.state = PluginSourceSyncState::Failed;
            st.current_item = None;
            st.finished_at = Some(finished_at);
            st.elapsed_ms = started.elapsed().as_millis() as u64;
            st.last_error = Some(error);
        });
        done_notify.notify_waiters();
    }

    /// List playlists exposed by a `music_source` plugin (optional `list_playlists` RPC op).
    pub async fn list_source_playlists(&self, plugin_id: &str) -> Result<Vec<RemotePlaylistSummary>> {
        let resp = match self
            .invoke_plugin_rpc(
                plugin_id,
                PluginCapability::MusicSource,
                "res_source_call",
                json!({ "op": "list_playlists" }),
            )
            .await
        {
            Ok(v) => v,
            Err(ResonanceError::Plugin(msg))
                if is_unsupported_rpc_error(&msg) =>
            {
                return Ok(Vec::new());
            }
            Err(e) => return Err(e),
        };

        if resp.get("ok").and_then(Value::as_bool) == Some(false) {
            let msg = resp
                .get("error")
                .or_else(|| resp.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("plugin rejected list_playlists");
            if is_unsupported_rpc_error(msg) {
                return Ok(Vec::new());
            }
            return Err(ResonanceError::Plugin(msg.to_string()));
        }

        let playlists = resp
            .get("playlists")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| {
                        let external_id = v
                            .get("external_id")
                            .or_else(|| v.get("id"))
                            .and_then(Value::as_str)?
                            .trim()
                            .to_string();
                        if external_id.is_empty() {
                            return None;
                        }
                        let name = v
                            .get("name")
                            .or_else(|| v.get("title"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("Untitled Playlist")
                            .to_string();
                        let description = v
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string);
                        let track_count = v
                            .get("track_count")
                            .and_then(Value::as_u64)
                            .unwrap_or(0) as u32;
                        let duration_ms = v.get("duration_ms").and_then(Value::as_u64);
                        Some(RemotePlaylistSummary {
                            external_id,
                            name,
                            description,
                            track_count,
                            duration_ms,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        Ok(playlists)
    }

    /// Import a playlist from a `music_source` plugin (e.g. Subsonic, Jellyfin, Emby, Plex) into Resonance.
    pub async fn import_source_playlist(
        &self,
        plugin_id: &str,
        req: &ImportRemotePlaylistRequest,
    ) -> Result<PlaylistImportReport> {
        let ext_id = req.external_id.trim();
        if ext_id.is_empty() {
            return Err(ResonanceError::InvalidArgument(
                "external_id cannot be empty".into(),
            ));
        }

        let plugin_name = self.get_plugin_info(plugin_id)?.name;
        let resp = self
            .invoke_plugin_rpc(
                plugin_id,
                PluginCapability::MusicSource,
                "res_source_call",
                json!({ "op": "get_playlist_tracks", "playlist_id": ext_id }),
            )
            .await?;

        if resp.get("ok").and_then(Value::as_bool) == Some(false) {
            let msg = resp
                .get("error")
                .or_else(|| resp.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("plugin failed to fetch playlist tracks");
            return Err(ResonanceError::Plugin(msg.to_string()));
        }

        let remote_name = resp
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let remote_desc = resp
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let tracks = parse_source_tracks(resp.get("tracks"));

        let now = Utc::now().timestamp();
        let mut track_ids = Vec::with_capacity(tracks.len());
        let mut unmatched_entries = Vec::new();

        for t in tracks {
            let uri = PluginTrackUri::build(plugin_id, &t.external_id);
            if let Some(existing) = self.inner.db.find_track_by_file_path(&uri).await? {
                track_ids.push(existing.id);
                continue;
            }
            let input = UpsertTrackInput {
                title: t.title.clone(),
                album_title: Some(t.album.clone()),
                artist_name: Some(t.artist.clone()),
                album_artist_name: Some(t.artist.clone()),
                track_number: t.track_number,
                disc_number: t.disc_number,
                duration_ms: t.duration_ms,
                composer: None,
                genre: t.genre,
                year: t.year,
                label: Some(plugin_name.clone()),
                catalog_number: None,
                codec: t.codec,
                sample_rate: t.sample_rate,
                bit_depth: t.bit_depth,
                channels: t.channels,
                file_path: uri,
                file_size_bytes: t.file_size_bytes,
                file_modified_at: now,
                content_hash: None,
                artwork_id: None,
            };
            match self.inner.db.upsert_track(&input).await {
                Ok((tid, _)) => track_ids.push(tid),
                Err(_) => unmatched_entries.push(t.title),
            }
        }

        let playlist = if let Some(target_id) = req
            .playlist_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !track_ids.is_empty() {
                self.inner
                    .db
                    .add_tracks_to_playlist(target_id, &track_ids, None)
                    .await?
                    .playlist
            } else {
                self.inner.db.get_playlist(target_id).await?
            }
        } else {
            let name = req
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or(remote_name.as_deref())
                .unwrap_or("Imported Playlist");
            let source_tag = format!("plugin:{plugin_id}");
            self.inner
                .db
                .create_playlist(
                    name,
                    remote_desc.as_deref(),
                    Some(&source_tag),
                    Some(ext_id),
                    &track_ids,
                )
                .await?
        };

        let _ = self.inner.events.send(ServerEvent::PlaylistCreated {
            playlist: playlist.clone(),
        });

        Ok(PlaylistImportReport {
            playlist,
            imported_tracks: track_ids.len(),
            skipped_entries: unmatched_entries.len(),
            unmatched_entries,
        })
    }

    /// Resolve, stream to a disk-backed cache file, and verify unmodified lossless audio for a
    /// `plugin://<plugin_id>/<external_id>` track. Concurrent requests for the same track coalesce
    /// onto a single upstream download and share the verified LRU-cached file (up to 4 tracks / 512 MiB).
    pub async fn fetch_plugin_track_file(&self, track: &Track) -> Result<CachedRemoteTrack> {
        let parsed = PluginTrackUri::parse(&track.file_path).ok_or_else(|| {
            ResonanceError::InvalidArgument(format!("invalid plugin track URI: {}", track.file_path))
        })?;
        let cache_key = format!(
            "{}|{}|{}|{}|{}",
            track.file_path,
            track.codec.file_extension(),
            track.file_size_bytes,
            track.sample_rate,
            track.bit_depth
        );

        loop {
            match self.inner.remote_track_cache.begin_fetch(&cache_key).await {
                RemoteFetchPlan::Hit(cached) => return Ok(cached),
                RemoteFetchPlan::Wait(mut rx) => {
                    loop {
                        if let Some(res) = rx.borrow().clone() {
                            return res.map_err(CachedFetchError::into_err);
                        }
                        if rx.changed().await.is_err() {
                            // Leader dropped or was invalidated before completing; retry loop.
                            break;
                        }
                    }
                }
                RemoteFetchPlan::Lead { generation, tx } => {
                    struct RemoteFetchLeadGuard {
                        cache: Arc<RemoteTrackCache>,
                        key: String,
                        lead_gen: u64,
                        completed: bool,
                    }
                    impl Drop for RemoteFetchLeadGuard {
                        fn drop(&mut self) {
                            if !self.completed {
                                let cache = Arc::clone(&self.cache);
                                let key = std::mem::take(&mut self.key);
                                let lead_gen = self.lead_gen;
                                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                                    handle.spawn(async move {
                                        cache.abort_lead(&key, lead_gen).await;
                                    });
                                }
                            }
                        }
                    }
                    let mut guard = RemoteFetchLeadGuard {
                        cache: Arc::clone(&self.inner.remote_track_cache),
                        key: cache_key.clone(),
                        lead_gen: generation,
                        completed: false,
                    };
                    let res = self.fetch_plugin_track_file_uncached(track, &parsed).await;
                    guard.completed = true;
                    return self
                        .inner
                        .remote_track_cache
                        .complete_lead(&cache_key, &parsed.plugin_id, generation, tx, res)
                        .await;
                }
            }
        }
    }

    async fn fetch_plugin_track_file_uncached(
        &self,
        track: &Track,
        parsed: &PluginTrackUri,
    ) -> Result<CachedRemoteTrack> {
        use tokio::io::AsyncWriteExt;

        let (permissions, raw_settings) = {
            let st = self
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            let stored = st
                .stored
                .get(&parsed.plugin_id)
                .ok_or_else(|| ResonanceError::PluginNotFound(parsed.plugin_id.clone()))?;
            (
                effective_permissions_with_settings(
                    &stored.manifest.permissions,
                    &stored.raw_settings,
                ),
                stored.raw_settings.clone(),
            )
        };

        let resp = self
            .invoke_plugin_rpc(
                &parsed.plugin_id,
                PluginCapability::MusicSource,
                "res_source_call",
                json!({
                    "op": "resolve_stream",
                    "external_track_id": parsed.external_track_id,
                }),
            )
            .await?;

        if let Some(b64) = resp.get("inline_base64").and_then(Value::as_str) {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| ResonanceError::Plugin(format!("invalid inline_base64 audio: {e}")))?;
            let total_len = bytes.len() as u64;
            let track_for_verify = track.clone();
            let named = tokio::task::spawn_blocking(move || -> Result<tempfile::NamedTempFile> {
                use std::io::Write;
                let mut named = tempfile::NamedTempFile::new().map_err(ResonanceError::from)?;
                named
                    .as_file_mut()
                    .write_all(&bytes)
                    .map_err(ResonanceError::from)?;
                named.as_file_mut().flush().map_err(ResonanceError::from)?;
                verify_fetched_plugin_audio_file(&track_for_verify, "", &named)?;
                Ok(named)
            })
            .await
            .map_err(|e| ResonanceError::Decode(format!("inline audio verify task failed: {e}")))??;
            return Ok(CachedRemoteTrack {
                file: Arc::new(named),
                total_len,
                label: format!("plugin://{} (inline lossless)", parsed.plugin_id),
            });
        }

        let stream_url = resp
            .get("stream_url")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ResonanceError::Plugin(
                    "music_source resolve_stream returned neither stream_url nor inline_base64"
                        .into(),
                )
            })?;
        validate_outbound_url(stream_url, &permissions)?;

        let bypass_tls = should_bypass_tls_verify_for_url(stream_url, &raw_settings);
        let http_client = self
            .inner
            .http_clients
            .select(permissions.allow_lan, bypass_tls);
        let mut builder = http_client.get(stream_url);
        if let Some(hdrs) = resp.get("headers").and_then(Value::as_object) {
            for (k, v) in hdrs {
                if let Some(vs) = v.as_str() {
                    builder = builder.header(k, vs);
                }
            }
        }
        let mut http_resp = builder.send().await.map_err(|e| {
            ResonanceError::Network(format_plugin_http_error(
                "plugin stream fetch failed",
                &e,
                !bypass_tls,
            ))
        })?;
        if !http_resp.status().is_success() {
            return Err(ResonanceError::Network(format!(
                "plugin stream URL returned HTTP {}",
                http_resp.status()
            )));
        }

        let content_type = http_resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(';').next().unwrap_or(s).trim().to_ascii_lowercase())
            .unwrap_or_default();

        if matches!(
            content_type.as_str(),
            "application/json" | "text/xml" | "application/xml"
        ) {
            let body_bytes = read_response_bytes_bounded(http_resp, 64 * 1024, "stream error payload")
                .await
                .unwrap_or_default();
            let body = String::from_utf8_lossy(&body_bytes);
            return Err(ResonanceError::Protocol {
                protocol: parsed.plugin_id.clone(),
                message: format!("upstream stream returned {content_type} error payload: {body}"),
            });
        }

        let accept_ranges = http_resp
            .headers()
            .get(reqwest::header::ACCEPT_RANGES)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().to_ascii_lowercase());
        if accept_ranges.as_deref() == Some("none") {
            return Err(ResonanceError::BitPerfectBlocked(
                "Upstream server returned Accept-Ranges: none (live transcoding detected); refusing playback".into(),
            ));
        }

        if track.codec.is_lossless() && is_disallowed_lossless_mime(&content_type, track.codec) {
            return Err(ResonanceError::BitPerfectBlocked(format!(
                "Upstream server transcoded lossless {} track to '{}'; refusing playback",
                track.codec.display_name(),
                content_type
            )));
        }

        let header_content_length = http_resp
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok());
        if let Some(cl) = header_content_length {
            if cl > MAX_SOURCE_AUDIO_BYTES as u64 {
                return Err(ResonanceError::Network(format!(
                    "plugin stream exceeded {} byte safety limit",
                    MAX_SOURCE_AUDIO_BYTES
                )));
            }
            if track.file_size_bytes > 0 && cl != track.file_size_bytes {
                return Err(ResonanceError::BitPerfectBlocked(format!(
                    "Stream Content-Length ({cl} bytes) does not match original file size ({} bytes); possible server transcode",
                    track.file_size_bytes
                )));
            }
        }

        let named = tokio::task::spawn_blocking(tempfile::NamedTempFile::new)
            .await
            .map_err(|e| ResonanceError::Network(format!("temp file task failed: {e}")))?
            .map_err(ResonanceError::from)?;
        let (std_file, temp_path) = named.into_parts();
        let mut async_file = tokio::fs::File::from_std(std_file);

        let mut total_written: u64 = 0;
        while let Some(chunk) = http_resp
            .chunk()
            .await
            .map_err(|e| ResonanceError::Network(format!("plugin stream read failed: {e}")))?
        {
            let next = total_written.saturating_add(chunk.len() as u64);
            if next > MAX_SOURCE_AUDIO_BYTES as u64 {
                return Err(ResonanceError::Network(format!(
                    "plugin stream exceeded {} byte safety limit",
                    MAX_SOURCE_AUDIO_BYTES
                )));
            }
            async_file
                .write_all(&chunk)
                .await
                .map_err(ResonanceError::from)?;
            total_written = next;
        }
        if total_written == 0 {
            return Err(ResonanceError::BitPerfectBlocked(
                "Upstream server returned an empty audio stream".into(),
            ));
        }
        if track.file_size_bytes > 0 && total_written != track.file_size_bytes {
            return Err(ResonanceError::BitPerfectBlocked(format!(
                "Stream length mismatch (expected {} bytes, received {} bytes); possible server transcode",
                track.file_size_bytes, total_written
            )));
        }
        async_file.flush().await.map_err(ResonanceError::from)?;
        let std_file = async_file.into_std().await;
        let named = tempfile::NamedTempFile::from_parts(std_file, temp_path);

        let track_for_verify = track.clone();
        let ct_for_verify = content_type.clone();
        let named = tokio::task::spawn_blocking(move || -> Result<tempfile::NamedTempFile> {
            verify_fetched_plugin_audio_file(&track_for_verify, &ct_for_verify, &named)?;
            Ok(named)
        })
        .await
        .map_err(|e| ResonanceError::Decode(format!("audio verification task failed: {e}")))??;

        let safe_url = sanitize_url_for_log(stream_url);
        Ok(CachedRemoteTrack {
            file: Arc::new(named),
            total_len: total_written,
            label: format!("plugin://{} ({safe_url})", parsed.plugin_id),
        })
    }

    /// Resolve and fetch unmodified lossless bytes for a `plugin://<plugin_id>/<external_id>` track.
    pub async fn fetch_plugin_track_bytes(&self, track: &Track) -> Result<(Vec<u8>, String)> {
        let cached = self.fetch_plugin_track_file(track).await?;
        let bytes = cached.read_all_bytes().await?;
        Ok((bytes, cached.label().to_string()))
    }

    // -------------------------------------------------------------------------
    // Renderer Protocol Plugins
    // -------------------------------------------------------------------------

    /// Discover devices from a specific enabled `renderer_protocol` plugin.
    pub async fn discover_renderer_devices(
        &self,
        plugin_id: &str,
    ) -> Result<Vec<(DiscoveredDevice, Arc<dyn Renderer>)>> {
        let plugin_name = self.get_plugin_info(plugin_id)?.name;
        let resp = self
            .invoke_plugin_rpc(
                plugin_id,
                PluginCapability::RendererProtocol,
                "res_renderer_call",
                json!({ "op": "discover" }),
            )
            .await?;

        let mut out = Vec::new();
        let Some(arr) = resp.get("devices").and_then(Value::as_array) else {
            return Ok(out);
        };

        for item in arr {
            let raw_id = item
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim();
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("Plugin Device")
                .to_string();
            let address = item
                .get("address")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if raw_id.is_empty() || address.is_empty() {
                continue;
            }
            let full_id = format!("plugin:{plugin_id}:{raw_id}");
            let mut caps: DeviceCapabilities = item
                .get("capabilities")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let live_state = PluginRendererLiveState::from_discover_item(item);
            if live_state.native_group_sync
                && !caps.protocol_info.iter().any(|p| p == "native-group-sync")
            {
                caps.protocol_info.push("native-group-sync".to_string());
            }

            let dev = DiscoveredDevice {
                id: full_id.clone(),
                name,
                manufacturer: item
                    .get("manufacturer")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .or_else(|| Some(plugin_name.clone())),
                model: item.get("model").and_then(Value::as_str).map(ToString::to_string),
                address: address.clone(),
                renderer_kind: RendererKind::Plugin,
                status: DeviceStatus::Online,
                capabilities: caps,
                discovery_method: format!("plugin:{plugin_id}"),
                control_url: Some(address),
                rendering_control_url: None,
                connection_manager_url: None,
                openhome_playlist_url: None,
                openhome_volume_url: None,
                openhome_time_url: None,
                last_error: None,
            };

            let renderer: Arc<dyn Renderer> = Arc::new(PluginRenderer {
                manager: self.clone(),
                plugin_id: plugin_id.to_string(),
                plugin_name: plugin_name.clone(),
                remote_device_id: raw_id.to_string(),
                device: dev.clone(),
                live_state: Arc::new(Mutex::new(live_state)),
            });
            out.push((dev, renderer));
        }

        Ok(out)
    }

    /// Discover devices across ALL currently enabled `renderer_protocol` plugins.
    pub async fn discover_all_renderer_devices(&self) -> Vec<(DiscoveredDevice, Arc<dyn Renderer>)> {
        let plugin_ids: Vec<String> = self
            .inner
            .state
            .lock()
            .map(|st| {
                st.stored
                    .values()
                    .filter(|p| {
                        p.enabled
                            && p.manifest
                                .capabilities
                                .contains(&PluginCapability::RendererProtocol)
                    })
                    .map(|p| p.manifest.id.clone())
                    .collect()
            })
            .unwrap_or_default();

        let sem = Arc::new(tokio::sync::Semaphore::new(4));
        let mut set = tokio::task::JoinSet::new();
        for pid in plugin_ids {
            let mgr = self.clone();
            let permit_sem = Arc::clone(&sem);
            set.spawn(async move {
                let Ok(_permit) = permit_sem.acquire_owned().await else {
                    return Vec::new();
                };
                match mgr.discover_renderer_devices(&pid).await {
                    Ok(found) => found,
                    Err(e) => {
                        warn!(plugin = %pid, error = %e, "renderer plugin discovery failed");
                        Vec::new()
                    }
                }
            });
        }

        let mut all = Vec::new();
        while let Some(res) = set.join_next().await {
            if let Ok(found) = res {
                all.extend(found);
            }
        }
        all
    }
}

/// Helper executing ABI v1 negotiation sequentially across a slice of DSP entries.
fn negotiate_chain_output(
    chain: &mut [ActiveDspEntry],
    in_rate: u32,
    in_channels: u8,
    in_bit_depth: u8,
) -> DspOutputFormat {
    let mut fmt = DspOutputFormat {
        sample_rate: in_rate,
        channels: in_channels,
        bit_depth: in_bit_depth,
    };
    for entry in chain.iter_mut() {
        if let Ok(next) = entry
            .instance
            .negotiate_output(fmt.sample_rate, fmt.channels, fmt.bit_depth)
        {
            fmt = next;
        }
    }
    fmt
}

type DspChainFault = (Option<String>, String, String);

/// Helper executing ABI v1 processing/transforming sequentially across a DSP chain,
/// measuring live real-time processing speed and returning any faulted entries to auto-disable.
fn run_chain_transform(
    chain: &mut Vec<ActiveDspEntry>,
    telemetry: &mut TelemetryAccumulator,
    input: &[f64],
    in_channels: u8,
    in_sample_rate: u32,
    in_bit_depth: u8,
    output: &mut Vec<f64>,
) -> ((u8, u32), Vec<DspChainFault>) {
    output.clear();
    output.extend_from_slice(input);
    let mut faulted: Vec<DspChainFault> = Vec::new();
    if chain.is_empty() || input.is_empty() || in_channels == 0 {
        return ((in_channels, in_sample_rate), faulted);
    }

    let in_frames = input.len() / in_channels as usize;
    let audio_secs = (in_frames as f64) / (in_sample_rate.max(1) as f64);
    let started = Instant::now();

    let mut cur_ch = in_channels;
    let mut cur_rate = in_sample_rate;
    let mut cur_bd = in_bit_depth.max(16);
    let mut scratch = Vec::with_capacity(input.len());

    let mut i = 0;
    while i < chain.len() {
        let negotiated = chain[i]
            .instance
            .negotiate_output(cur_rate, cur_ch, cur_bd)
            .unwrap_or(DspOutputFormat {
                sample_rate: cur_rate,
                channels: cur_ch,
                bit_depth: cur_bd,
            });
        let is_transform = chain[i].instance.supports_transform()
            || negotiated.sample_rate != cur_rate
            || negotiated.channels != cur_ch
            || negotiated.bit_depth != cur_bd;
        let res = if chain[i].instance.supports_transform()
            || negotiated.sample_rate != cur_rate
            || negotiated.channels != cur_ch
        {
            let r = chain[i].instance.transform_f64(
                output,
                cur_ch,
                cur_rate,
                negotiated.channels,
                negotiated.sample_rate,
                &mut scratch,
            );
            if r.is_ok() {
                std::mem::swap(output, &mut scratch);
                cur_ch = negotiated.channels;
                cur_rate = negotiated.sample_rate;
                cur_bd = negotiated.bit_depth;
            }
            r
        } else {
            let r = chain[i].instance.process_f64(output, cur_ch, cur_rate);
            if r.is_ok() {
                cur_bd = negotiated.bit_depth;
            }
            r
        };

        if let Err(err) = res {
            let removed = chain.remove(i);
            let msg = err.to_string();
            error!(
                plugin = %removed.plugin_id,
                instance = ?removed.instance_id,
                error = %msg,
                "isolated DSP plugin trapped during audio processing; auto-disabling without crashing core"
            );
            faulted.push((removed.instance_id, removed.plugin_id, msg));

            // If a format-transforming stage faulted, downstream filters were previously
            // configured for its transformed rate/channels; reconfigure them for the fallback format.
            if is_transform && i < chain.len() {
                let mut d_sr = cur_rate;
                let mut d_ch = cur_ch;
                let mut d_bd = cur_bd;
                let mut j = i;
                while j < chain.len() {
                    let cfg_res = {
                        let settings = chain[j].settings.clone();
                        chain[j].instance.configure(d_sr, d_ch, d_bd, &settings)
                    };
                    match cfg_res {
                        Ok(()) => {
                            if let Ok(out) = chain[j].instance.negotiate_output(d_sr, d_ch, d_bd) {
                                d_sr = out.sample_rate;
                                d_ch = out.channels;
                                d_bd = out.bit_depth;
                            }
                            j += 1;
                        }
                        Err(reconf_err) => {
                            let dropped = chain.remove(j);
                            let rmsg = reconf_err.to_string();
                            error!(
                                plugin = %dropped.plugin_id,
                                instance = ?dropped.instance_id,
                                error = %rmsg,
                                "downstream DSP plugin failed reconfigure after upstream fault; auto-disabling"
                            );
                            faulted.push((dropped.instance_id, dropped.plugin_id, rmsg));
                        }
                    }
                }
            }
        } else {
            i += 1;
        }
    }

    telemetry.record_processing(audio_secs, started.elapsed().as_secs_f64());
    ((cur_ch, cur_rate), faulted)
}

impl PluginManager {
    fn zone_uses_custom_chain_locked(&self, st: &PluginRuntimeState, zone_id: &str) -> bool {
        st.zones
            .get(zone_id)
            .is_some_and(|z| z.bit_perfect_mode == Some(true) || !z.stored_instances.is_empty())
    }

    fn apply_global_faults(&self, st: &mut PluginRuntimeState, faults: &[(Option<String>, String, String)]) {
        for (_iid, pid, ferr) in faults {
            if let Some(p) = st.stored.get_mut(pid) {
                p.enabled = false;
                p.fault_count = p.fault_count.saturating_add(1);
                p.last_error = Some(ferr.clone());
            }
        }
    }

    fn apply_zone_faults(
        &self,
        st: &mut PluginRuntimeState,
        zone_id: &str,
        faults: &[(Option<String>, String, String)],
    ) {
        if let Some(z) = st.zones.get_mut(zone_id) {
            for (iid, _pid, ferr) in faults {
                if let Some(id) = iid
                    && let Some(s) = z.stored_instances.iter_mut().find(|s| &s.instance_id == id)
                {
                    s.enabled = false;
                    s.fault_count = s.fault_count.saturating_add(1);
                    s.last_error = Some(ferr.clone());
                }
            }
        }
    }
}

impl AudioDspPipeline for PluginManager {
    fn active_stages(&self) -> Vec<DspStageSummary> {
        if self.is_strict_bit_perfect_mode() {
            return Vec::new();
        }
        self.inner
            .state
            .lock()
            .map(|st| {
                st.dsp_chain
                    .iter()
                    .map(|e| DspStageSummary {
                        plugin_id: e.plugin_id.clone(),
                        plugin_name: e.label.clone(),
                        detail: e.instance.detail().to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn revision(&self) -> u64 {
        self.inner.dsp_revision.load(Ordering::SeqCst)
    }

    fn negotiate_output_format(
        &self,
        sample_rate: u32,
        channels: u8,
        bit_depth: u8,
    ) -> Result<DspOutputFormat> {
        if self.is_strict_bit_perfect_mode() {
            return Ok(DspOutputFormat {
                sample_rate,
                channels,
                bit_depth,
            });
        }
        let Ok(mut st) = self.inner.state.lock() else {
            return Ok(DspOutputFormat {
                sample_rate,
                channels,
                bit_depth,
            });
        };
        Ok(negotiate_chain_output(
            &mut st.dsp_chain,
            sample_rate,
            channels,
            bit_depth,
        ))
    }

    fn prepare_stream(&self, sample_rate: u32, channels: u8, bit_depth: u8) -> Result<()> {
        let mut faulted: Vec<(String, String)> = Vec::new();
        if let Ok(mut st) = self.inner.state.lock() {
            st.last_sample_rate = sample_rate;
            st.last_channels = channels;
            st.last_bit_depth = bit_depth;
            st.global_telemetry.reset_track();

            let mut cur_sr = sample_rate;
            let mut cur_ch = channels;
            let mut cur_bd = bit_depth;
            let mut keep = Vec::with_capacity(st.dsp_chain.len());
            for mut entry in st.dsp_chain.drain(..) {
                match entry
                    .instance
                    .configure(cur_sr, cur_ch, cur_bd, &entry.settings)
                {
                    Ok(()) => {
                        if let Ok(out) = entry.instance.negotiate_output(cur_sr, cur_ch, cur_bd) {
                            cur_sr = out.sample_rate;
                            cur_ch = out.channels;
                            cur_bd = out.bit_depth;
                        }
                        keep.push(entry);
                    }
                    Err(e) => {
                        error!(plugin = %entry.plugin_id, error = %e, "DSP configure failed; auto-disabling");
                        faulted.push((entry.plugin_id, e.to_string()));
                    }
                }
            }
            st.dsp_chain = keep;
            for (fid, ferr) in &faulted {
                if let Some(p) = st.stored.get_mut(fid) {
                    p.enabled = false;
                    p.fault_count = p.fault_count.saturating_add(1);
                    p.last_error = Some(ferr.clone());
                }
            }
        }
        if !faulted.is_empty() {
            self.inner.dsp_revision.fetch_add(1, Ordering::SeqCst);
            for (fid, ferr) in faulted {
                self.persist_fault_async(fid, ferr, true);
            }
        }
        Ok(())
    }

    fn reset(&self) {
        if let Ok(mut st) = self.inner.state.lock() {
            st.global_telemetry.reset_track();
            for entry in &mut st.dsp_chain {
                entry.instance.reset();
            }
        }
    }

    fn process_interleaved_f64(
        &self,
        samples: &mut [f64],
        channels: u8,
        sample_rate: u32,
    ) -> Result<()> {
        let mut out = Vec::with_capacity(samples.len());
        self.process_or_transform_f64(samples, channels, sample_rate, &mut out)?;
        if out.len() == samples.len() {
            samples.copy_from_slice(&out);
        }
        Ok(())
    }

    fn process_or_transform_f64(
        &self,
        input: &[f64],
        in_channels: u8,
        in_sample_rate: u32,
        output: &mut Vec<f64>,
    ) -> Result<(u8, u32)> {
        if self.is_strict_bit_perfect_mode() {
            output.clear();
            output.extend_from_slice(input);
            return Ok((in_channels, in_sample_rate));
        }
        let mut faulted: Vec<(Option<String>, String, String)> = Vec::new();
        let mut out_fmt = (in_channels, in_sample_rate);
        if let Ok(mut st) = self.inner.state.lock() {
            let PluginRuntimeState {
                ref mut dsp_chain,
                ref mut global_telemetry,
                last_bit_depth,
                ..
            } = *st;
            let (fmt, faults) = run_chain_transform(
                dsp_chain,
                global_telemetry,
                input,
                in_channels,
                in_sample_rate,
                last_bit_depth,
                output,
            );
            out_fmt = fmt;
            if !faults.is_empty() {
                self.apply_global_faults(&mut st, &faults);
                faulted = faults;
            }
        }
        if !faulted.is_empty() {
            self.inner.dsp_revision.fetch_add(1, Ordering::SeqCst);
            for (_iid, pid, ferr) in faulted {
                self.persist_fault_async(pid, ferr, true);
            }
        }
        Ok(out_fmt)
    }

    fn record_quantize_stats(&self, clipped_samples: u64, peak_abs: f64) {
        if let Ok(mut st) = self.inner.state.lock() {
            st.global_telemetry.record_quantize(clipped_samples, peak_abs);
        }
    }

    fn telemetry(&self) -> Option<DspTelemetry> {
        let st = self.inner.state.lock().ok()?;
        if st.dsp_chain.is_empty() {
            return None;
        }
        st.global_telemetry.snapshot()
    }

    fn for_zone(&self, zone_id: &str) -> Option<Arc<dyn AudioDspPipeline>> {
        Some(self.zone_pipeline(zone_id))
    }

    fn new_stream_session(&self) -> Option<Arc<dyn AudioDspPipeline>> {
        Some(Arc::new(StreamDspSession::new(self.clone(), None)))
    }

    fn software_volume(&self) -> Option<u8> {
        if self.is_strict_bit_perfect_mode() {
            return None;
        }
        let st = self.inner.state.lock().ok()?;
        for entry in &st.dsp_chain {
            if let Some(v) = entry.settings.get("volume").and_then(Value::as_f64) {
                return Some(v.round().clamp(0.0, 100.0) as u8);
            }
        }
        None
    }

    fn set_software_volume(&self, volume: u8) -> Result<bool> {
        if self.is_strict_bit_perfect_mode() {
            return Ok(false);
        }
        let target_id = {
            let mut st = self
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            let mut cur_sr = st.last_sample_rate;
            let mut cur_ch = st.last_channels;
            let mut cur_bd = st.last_bit_depth;
            let mut found_id = None;
            for entry in &mut st.dsp_chain {
                if entry.settings.contains_key("volume") {
                    entry
                        .settings
                        .insert("volume".into(), Value::from(volume.min(100)));
                    let _ = entry
                        .instance
                        .configure(cur_sr, cur_ch, cur_bd, &entry.settings);
                    found_id = Some((entry.plugin_id.clone(), entry.settings.clone()));
                    break;
                }
                if let Ok(out) = entry.instance.negotiate_output(cur_sr, cur_ch, cur_bd) {
                    cur_sr = out.sample_rate;
                    cur_ch = out.channels;
                    cur_bd = out.bit_depth;
                }
            }
            if let Some((ref pid, ref new_settings)) = found_id
                && let Some(p) = st.stored.get_mut(pid)
            {
                p.raw_settings = new_settings.clone();
            }
            found_id
        };

        if let Some((pid, new_settings)) = target_id {
            self.inner.dsp_volume_revision.fetch_add(1, Ordering::AcqRel);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let db = self.inner.db.clone();
                handle.spawn(async move {
                    let _ = db
                        .save_plugin_settings(&pid, &new_settings, &HashSet::new())
                        .await;
                });
            }
            return Ok(true);
        }
        Ok(false)
    }

    fn software_muted(&self) -> Option<bool> {
        if self.is_strict_bit_perfect_mode() {
            return None;
        }
        let st = self.inner.state.lock().ok()?;
        for entry in &st.dsp_chain {
            if let Some(m) = entry.settings.get("muted").and_then(Value::as_bool) {
                return Some(m);
            }
        }
        None
    }

    fn set_software_mute(&self, muted: bool) -> Result<bool> {
        if self.is_strict_bit_perfect_mode() {
            return Ok(false);
        }
        let target_id = {
            let mut st = self
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            let mut cur_sr = st.last_sample_rate;
            let mut cur_ch = st.last_channels;
            let mut cur_bd = st.last_bit_depth;
            let mut found_id = None;
            for entry in &mut st.dsp_chain {
                if entry.settings.contains_key("muted") {
                    entry.settings.insert("muted".into(), Value::Bool(muted));
                    let _ = entry
                        .instance
                        .configure(cur_sr, cur_ch, cur_bd, &entry.settings);
                    found_id = Some((entry.plugin_id.clone(), entry.settings.clone()));
                    break;
                }
                if let Ok(out) = entry.instance.negotiate_output(cur_sr, cur_ch, cur_bd) {
                    cur_sr = out.sample_rate;
                    cur_ch = out.channels;
                    cur_bd = out.bit_depth;
                }
            }
            if let Some((ref pid, ref new_settings)) = found_id
                && let Some(p) = st.stored.get_mut(pid)
            {
                p.raw_settings = new_settings.clone();
            }
            found_id
        };

        if let Some((pid, new_settings)) = target_id {
            self.inner.dsp_volume_revision.fetch_add(1, Ordering::AcqRel);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let db = self.inner.db.clone();
                handle.spawn(async move {
                    let _ = db
                        .save_plugin_settings(&pid, &new_settings, &HashSet::new())
                        .await;
                });
            }
            return Ok(true);
        }
        Ok(false)
    }
}

/// Zone-scoped `AudioDspPipeline` handle allowing independent per-zone DSP chains & Bit-Perfect Mode.
#[derive(Clone)]
pub struct ZoneDspHandle {
    manager: PluginManager,
    zone_id: String,
}

impl AudioDspPipeline for ZoneDspHandle {
    fn active_stages(&self) -> Vec<DspStageSummary> {
        if self.manager.is_strict_bit_perfect_mode() {
            return Vec::new();
        }
        let Ok(st) = self.manager.inner.state.lock() else {
            return Vec::new();
        };
        if let Some(z) = st.zones.get(&self.zone_id) {
            if z.bit_perfect_mode == Some(true) {
                return Vec::new();
            }
            if !z.stored_instances.is_empty() {
                return z
                    .active_chain
                    .iter()
                    .map(|e| DspStageSummary {
                        plugin_id: e.plugin_id.clone(),
                        plugin_name: e.label.clone(),
                        detail: e.instance.detail().to_string(),
                    })
                    .collect();
            }
        }
        st.dsp_chain
            .iter()
            .map(|e| DspStageSummary {
                plugin_id: e.plugin_id.clone(),
                plugin_name: e.label.clone(),
                detail: e.instance.detail().to_string(),
            })
            .collect()
    }

    fn revision(&self) -> u64 {
        self.manager.revision()
    }

    fn negotiate_output_format(
        &self,
        sample_rate: u32,
        channels: u8,
        bit_depth: u8,
    ) -> Result<DspOutputFormat> {
        if self.manager.is_strict_bit_perfect_mode() {
            return Ok(DspOutputFormat {
                sample_rate,
                channels,
                bit_depth,
            });
        }
        let Ok(mut st) = self.manager.inner.state.lock() else {
            return Ok(DspOutputFormat {
                sample_rate,
                channels,
                bit_depth,
            });
        };
        if self.manager.zone_uses_custom_chain_locked(&st, &self.zone_id)
            && let Some(z) = st.zones.get_mut(&self.zone_id)
        {
            if z.bit_perfect_mode == Some(true) {
                return Ok(DspOutputFormat {
                    sample_rate,
                    channels,
                    bit_depth,
                });
            }
            return Ok(negotiate_chain_output(
                &mut z.active_chain,
                sample_rate,
                channels,
                bit_depth,
            ));
        }
        Ok(negotiate_chain_output(
            &mut st.dsp_chain,
            sample_rate,
            channels,
            bit_depth,
        ))
    }

    fn prepare_stream(&self, sample_rate: u32, channels: u8, bit_depth: u8) -> Result<()> {
        let mut zone_faults: Vec<(String, String, String)> = Vec::new();
        let fallback_global = {
            let Ok(mut st) = self.manager.inner.state.lock() else {
                return Ok(());
            };
            if self.manager.zone_uses_custom_chain_locked(&st, &self.zone_id) {
                if let Some(z) = st.zones.get_mut(&self.zone_id) {
                    z.last_sample_rate = sample_rate;
                    z.last_channels = channels;
                    z.last_bit_depth = bit_depth;
                    z.telemetry.reset_track();

                    let mut cur_sr = sample_rate;
                    let mut cur_ch = channels;
                    let mut cur_bd = bit_depth;
                    let mut keep = Vec::with_capacity(z.active_chain.len());
                    for mut entry in z.active_chain.drain(..) {
                        match entry
                            .instance
                            .configure(cur_sr, cur_ch, cur_bd, &entry.settings)
                        {
                            Ok(()) => {
                                if let Ok(out) =
                                    entry.instance.negotiate_output(cur_sr, cur_ch, cur_bd)
                                {
                                    cur_sr = out.sample_rate;
                                    cur_ch = out.channels;
                                    cur_bd = out.bit_depth;
                                }
                                keep.push(entry);
                            }
                            Err(e) => {
                                error!(
                                    zone = %self.zone_id,
                                    plugin = %entry.plugin_id,
                                    error = %e,
                                    "zone DSP configure failed; auto-disabling"
                                );
                                if let Some(iid) = entry.instance_id {
                                    zone_faults.push((iid, entry.plugin_id, e.to_string()));
                                }
                            }
                        }
                    }
                    z.active_chain = keep;
                    for (iid, _pid, ferr) in &zone_faults {
                        if let Some(s) = z.stored_instances.iter_mut().find(|s| &s.instance_id == iid)
                        {
                            s.enabled = false;
                            s.fault_count = s.fault_count.saturating_add(1);
                            s.last_error = Some(ferr.clone());
                        }
                    }
                }
                false
            } else {
                true
            }
        };

        if fallback_global {
            return self.manager.prepare_stream(sample_rate, channels, bit_depth);
        }
        if !zone_faults.is_empty() {
            self.manager.inner.dsp_revision.fetch_add(1, Ordering::SeqCst);
            for (iid, pid, ferr) in zone_faults {
                self.manager
                    .persist_zone_instance_fault_async(iid, pid, ferr, true);
            }
        }
        Ok(())
    }

    fn reset(&self) {
        let use_global = {
            let Ok(mut st) = self.manager.inner.state.lock() else {
                return;
            };
            if self.manager.zone_uses_custom_chain_locked(&st, &self.zone_id) {
                if let Some(z) = st.zones.get_mut(&self.zone_id) {
                    z.telemetry.reset_track();
                    for entry in &mut z.active_chain {
                        entry.instance.reset();
                    }
                }
                false
            } else {
                true
            }
        };
        if use_global {
            self.manager.reset();
        }
    }

    fn process_interleaved_f64(
        &self,
        samples: &mut [f64],
        channels: u8,
        sample_rate: u32,
    ) -> Result<()> {
        let mut out = Vec::with_capacity(samples.len());
        self.process_or_transform_f64(samples, channels, sample_rate, &mut out)?;
        if out.len() == samples.len() {
            samples.copy_from_slice(&out);
        }
        Ok(())
    }

    fn process_or_transform_f64(
        &self,
        input: &[f64],
        in_channels: u8,
        in_sample_rate: u32,
        output: &mut Vec<f64>,
    ) -> Result<(u8, u32)> {
        if self.manager.is_strict_bit_perfect_mode() {
            output.clear();
            output.extend_from_slice(input);
            return Ok((in_channels, in_sample_rate));
        }

        let mut zone_faults: Vec<(Option<String>, String, String)> = Vec::new();
        let mut out_fmt = (in_channels, in_sample_rate);
        let fallback_global = {
            let Ok(mut st) = self.manager.inner.state.lock() else {
                output.clear();
                output.extend_from_slice(input);
                return Ok((in_channels, in_sample_rate));
            };
            if self.manager.zone_uses_custom_chain_locked(&st, &self.zone_id) {
                if let Some(z) = st.zones.get_mut(&self.zone_id) {
                    if z.bit_perfect_mode == Some(true) || z.active_chain.is_empty() {
                        output.clear();
                        output.extend_from_slice(input);
                        return Ok((in_channels, in_sample_rate));
                    }
                    let (fmt, faults) = run_chain_transform(
                        &mut z.active_chain,
                        &mut z.telemetry,
                        input,
                        in_channels,
                        in_sample_rate,
                        z.last_bit_depth,
                        output,
                    );
                    out_fmt = fmt;
                    zone_faults = faults;
                }
                if !zone_faults.is_empty() {
                    self.manager
                        .apply_zone_faults(&mut st, &self.zone_id, &zone_faults);
                }
                false
            } else {
                true
            }
        };

        if fallback_global {
            return self
                .manager
                .process_or_transform_f64(input, in_channels, in_sample_rate, output);
        }
        if !zone_faults.is_empty() {
            self.manager.inner.dsp_revision.fetch_add(1, Ordering::SeqCst);
            for (iid, pid, ferr) in zone_faults {
                if let Some(id) = iid {
                    self.manager
                        .persist_zone_instance_fault_async(id, pid, ferr, true);
                }
            }
        }
        Ok(out_fmt)
    }

    fn record_quantize_stats(&self, clipped_samples: u64, peak_abs: f64) {
        if let Ok(mut st) = self.manager.inner.state.lock() {
            if self.manager.zone_uses_custom_chain_locked(&st, &self.zone_id) {
                if let Some(z) = st.zones.get_mut(&self.zone_id) {
                    z.telemetry.record_quantize(clipped_samples, peak_abs);
                }
            } else {
                st.global_telemetry.record_quantize(clipped_samples, peak_abs);
            }
        }
    }

    fn telemetry(&self) -> Option<DspTelemetry> {
        if self.manager.is_strict_bit_perfect_mode() {
            return None;
        }
        let st = self.manager.inner.state.lock().ok()?;
        if self.manager.zone_uses_custom_chain_locked(&st, &self.zone_id) {
            let z = st.zones.get(&self.zone_id)?;
            if z.bit_perfect_mode == Some(true) || z.active_chain.is_empty() {
                return None;
            }
            return z.telemetry.snapshot();
        }
        if st.dsp_chain.is_empty() {
            return None;
        }
        st.global_telemetry.snapshot()
    }

    fn for_zone(&self, zone_id: &str) -> Option<Arc<dyn AudioDspPipeline>> {
        Some(self.manager.zone_pipeline(zone_id))
    }

    fn new_stream_session(&self) -> Option<Arc<dyn AudioDspPipeline>> {
        Some(Arc::new(StreamDspSession::new(
            self.manager.clone(),
            Some(self.zone_id.clone()),
        )))
    }

    fn software_volume(&self) -> Option<u8> {
        if self.manager.is_strict_bit_perfect_mode() {
            return None;
        }
        let st = self.manager.inner.state.lock().ok()?;
        if self.manager.zone_uses_custom_chain_locked(&st, &self.zone_id) {
            let z = st.zones.get(&self.zone_id)?;
            if z.bit_perfect_mode == Some(true) {
                return None;
            }
            for entry in &z.active_chain {
                if let Some(v) = entry.settings.get("volume").and_then(Value::as_f64) {
                    return Some(v.round().clamp(0.0, 100.0) as u8);
                }
            }
            return None;
        }
        drop(st);
        self.manager.software_volume()
    }

    fn set_software_volume(&self, volume: u8) -> Result<bool> {
        if self.manager.is_strict_bit_perfect_mode() {
            return Ok(false);
        }
        let zone_target = {
            let mut st = self
                .manager
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            if self.manager.zone_uses_custom_chain_locked(&st, &self.zone_id) {
                let mut found = None;
                if let Some(z) = st.zones.get_mut(&self.zone_id) {
                    if z.bit_perfect_mode == Some(true) {
                        return Ok(false);
                    }
                    let mut cur_sr = z.last_sample_rate;
                    let mut cur_ch = z.last_channels;
                    let mut cur_bd = z.last_bit_depth;
                    for entry in &mut z.active_chain {
                        if entry.settings.contains_key("volume") {
                            entry
                                .settings
                                .insert("volume".into(), Value::from(volume.min(100)));
                            let _ = entry
                                .instance
                                .configure(cur_sr, cur_ch, cur_bd, &entry.settings);
                            if let Some(ref iid) = entry.instance_id {
                                found = Some((iid.clone(), entry.settings.clone()));
                            }
                            break;
                        }
                        if let Ok(out) = entry.instance.negotiate_output(cur_sr, cur_ch, cur_bd) {
                            cur_sr = out.sample_rate;
                            cur_ch = out.channels;
                            cur_bd = out.bit_depth;
                        }
                    }
                    if let Some((ref iid, ref new_settings)) = found
                        && let Some(s) = z.stored_instances.iter_mut().find(|s| &s.instance_id == iid)
                    {
                        s.raw_settings = new_settings.clone();
                    }
                }
                Some(found)
            } else {
                None
            }
        };

        match zone_target {
            Some(Some((iid, new_settings))) => {
                self.manager
                    .inner
                    .dsp_volume_revision
                    .fetch_add(1, Ordering::AcqRel);
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let db = self.manager.inner.db.clone();
                    handle.spawn(async move {
                        let _ = db
                            .update_zone_dsp_instance(&iid, None, None, Some(&new_settings))
                            .await;
                    });
                }
                Ok(true)
            }
            Some(None) => Ok(false),
            None => self.manager.set_software_volume(volume),
        }
    }

    fn software_muted(&self) -> Option<bool> {
        if self.manager.is_strict_bit_perfect_mode() {
            return None;
        }
        let st = self.manager.inner.state.lock().ok()?;
        if self.manager.zone_uses_custom_chain_locked(&st, &self.zone_id) {
            let z = st.zones.get(&self.zone_id)?;
            if z.bit_perfect_mode == Some(true) {
                return None;
            }
            for entry in &z.active_chain {
                if let Some(m) = entry.settings.get("muted").and_then(Value::as_bool) {
                    return Some(m);
                }
            }
            return None;
        }
        drop(st);
        self.manager.software_muted()
    }

    fn set_software_mute(&self, muted: bool) -> Result<bool> {
        if self.manager.is_strict_bit_perfect_mode() {
            return Ok(false);
        }
        let zone_target = {
            let mut st = self
                .manager
                .inner
                .state
                .lock()
                .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?;
            if self.manager.zone_uses_custom_chain_locked(&st, &self.zone_id) {
                let mut found = None;
                if let Some(z) = st.zones.get_mut(&self.zone_id) {
                    if z.bit_perfect_mode == Some(true) {
                        return Ok(false);
                    }
                    let mut cur_sr = z.last_sample_rate;
                    let mut cur_ch = z.last_channels;
                    let mut cur_bd = z.last_bit_depth;
                    for entry in &mut z.active_chain {
                        if entry.settings.contains_key("muted") {
                            entry.settings.insert("muted".into(), Value::Bool(muted));
                            let _ = entry
                                .instance
                                .configure(cur_sr, cur_ch, cur_bd, &entry.settings);
                            if let Some(ref iid) = entry.instance_id {
                                found = Some((iid.clone(), entry.settings.clone()));
                            }
                            break;
                        }
                        if let Ok(out) = entry.instance.negotiate_output(cur_sr, cur_ch, cur_bd) {
                            cur_sr = out.sample_rate;
                            cur_ch = out.channels;
                            cur_bd = out.bit_depth;
                        }
                    }
                    if let Some((ref iid, ref new_settings)) = found
                        && let Some(s) = z.stored_instances.iter_mut().find(|s| &s.instance_id == iid)
                    {
                        s.raw_settings = new_settings.clone();
                    }
                }
                Some(found)
            } else {
                None
            }
        };

        match zone_target {
            Some(Some((iid, new_settings))) => {
                self.manager
                    .inner
                    .dsp_volume_revision
                    .fetch_add(1, Ordering::AcqRel);
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let db = self.manager.inner.db.clone();
                    handle.spawn(async move {
                        let _ = db
                            .update_zone_dsp_instance(&iid, None, None, Some(&new_settings))
                            .await;
                    });
                }
                Ok(true)
            }
            Some(None) => Ok(false),
            None => self.manager.set_software_mute(muted),
        }
    }
}

struct StreamDspState {
    chain: Vec<ActiveDspEntry>,
    last_sample_rate: u32,
    last_channels: u8,
    last_bit_depth: u8,
    built_revision: u64,
    synced_volume_revision: u64,
    telemetry: TelemetryAccumulator,
}

/// Isolated per-stream DSP pipeline session owning private `WasmDspInstance` filter state.
///
/// Multiple concurrent `/dsp.wav` streams or local DAC workers each operate under their own
/// `StreamDspSession`, eliminating shared IIR/FIR/SRC delay-line corruption and mutex contention
/// on `PluginManager`'s global state lock.
struct StreamDspSession {
    manager: PluginManager,
    zone_id: Option<String>,
    local: Mutex<StreamDspState>,
}

impl StreamDspSession {
    fn new(manager: PluginManager, zone_id: Option<String>) -> Self {
        let (chain, sr, ch, bd, built_revision, synced_volume_revision) =
            manager.build_isolated_stream_chain(zone_id.as_deref(), None, None, None);
        Self {
            manager,
            zone_id,
            local: Mutex::new(StreamDspState {
                chain,
                last_sample_rate: sr,
                last_channels: ch,
                last_bit_depth: bd,
                built_revision,
                synced_volume_revision,
                telemetry: TelemetryAccumulator::default(),
            }),
        }
    }

    fn refresh_chain_if_needed(
        &self,
        local: &mut StreamDspState,
        sr: u32,
        ch: u8,
        bd: u8,
    ) {
        let cur_rev = self.manager.revision();
        if local.built_revision != cur_rev {
            let (chain, base_sr, base_ch, base_bd, built_rev, vol_rev) = self
                .manager
                .build_isolated_stream_chain(self.zone_id.as_deref(), Some(sr), Some(ch), Some(bd));
            local.chain = chain;
            local.last_sample_rate = base_sr;
            local.last_channels = base_ch;
            local.last_bit_depth = base_bd;
            local.built_revision = built_rev;
            local.synced_volume_revision = vol_rev;
        }
    }

    fn sync_volume_settings_if_needed(&self, local: &mut StreamDspState) {
        let cur_vol_rev = self.manager.inner.dsp_volume_revision.load(Ordering::Acquire);
        if cur_vol_rev == local.synced_volume_revision {
            return;
        }
        type VolumeSettingPatch = (Option<String>, String, Option<Value>, Option<Value>);
        let updated: Vec<VolumeSettingPatch> = {
            let Ok(st) = self.manager.inner.state.lock() else {
                return;
            };
            let source_chain = if let Some(ref zid) = self.zone_id
                && self.manager.zone_uses_custom_chain_locked(&st, zid)
            {
                st.zones.get(zid).map(|z| z.active_chain.as_slice())
            } else {
                Some(st.dsp_chain.as_slice())
            };
            source_chain
                .unwrap_or(&[])
                .iter()
                .filter(|e| e.settings.contains_key("volume") || e.settings.contains_key("muted"))
                .map(|e| {
                    (
                        e.instance_id.clone(),
                        e.plugin_id.clone(),
                        e.settings.get("volume").cloned(),
                        e.settings.get("muted").cloned(),
                    )
                })
                .collect()
        };

        let mut cur_sr = local.last_sample_rate;
        let mut cur_ch = local.last_channels;
        let mut cur_bd = local.last_bit_depth;
        for entry in &mut local.chain {
            if let Some((_, _, new_vol, new_muted)) = updated
                .iter()
                .find(|(iid, pid, _, _)| *iid == entry.instance_id && *pid == entry.plugin_id)
            {
                let mut changed = false;
                if let Some(v) = new_vol
                    && entry.settings.get("volume") != Some(v)
                {
                    entry.settings.insert("volume".into(), v.clone());
                    changed = true;
                }
                if let Some(m) = new_muted
                    && entry.settings.get("muted") != Some(m)
                {
                    entry.settings.insert("muted".into(), m.clone());
                    changed = true;
                }
                if changed {
                    let _ = entry
                        .instance
                        .configure(cur_sr, cur_ch, cur_bd, &entry.settings);
                }
            }
            if let Ok(out) = entry.instance.negotiate_output(cur_sr, cur_ch, cur_bd) {
                cur_sr = out.sample_rate;
                cur_ch = out.channels;
                cur_bd = out.bit_depth;
            }
        }
        local.synced_volume_revision = cur_vol_rev;
    }

    fn report_faults(&self, faults: Vec<(Option<String>, String, String)>) {
        if faults.is_empty() {
            return;
        }
        if let Some(ref zid) = self.zone_id {
            let is_custom = {
                if let Ok(mut st) = self.manager.inner.state.lock() {
                    if self.manager.zone_uses_custom_chain_locked(&st, zid) {
                        self.manager.apply_zone_faults(&mut st, zid, &faults);
                        true
                    } else {
                        self.manager.apply_global_faults(&mut st, &faults);
                        false
                    }
                } else {
                    false
                }
            };
            self.manager.inner.dsp_revision.fetch_add(1, Ordering::SeqCst);
            for (iid, pid, ferr) in faults {
                if is_custom {
                    if let Some(id) = iid {
                        self.manager
                            .persist_zone_instance_fault_async(id, pid, ferr, true);
                    }
                } else {
                    self.manager.persist_fault_async(pid, ferr, true);
                }
            }
        } else {
            if let Ok(mut st) = self.manager.inner.state.lock() {
                self.manager.apply_global_faults(&mut st, &faults);
            }
            self.manager.inner.dsp_revision.fetch_add(1, Ordering::SeqCst);
            for (_iid, pid, ferr) in faults {
                self.manager.persist_fault_async(pid, ferr, true);
            }
        }
    }
}

impl AudioDspPipeline for StreamDspSession {
    fn active_stages(&self) -> Vec<DspStageSummary> {
        match self.zone_id.as_deref() {
            Some(zid) => self.manager.zone_pipeline(zid).active_stages(),
            None => self.manager.active_stages(),
        }
    }

    fn revision(&self) -> u64 {
        self.manager.revision()
    }

    fn negotiate_output_format(
        &self,
        sample_rate: u32,
        channels: u8,
        bit_depth: u8,
    ) -> Result<DspOutputFormat> {
        if self.manager.is_strict_bit_perfect_mode() {
            return Ok(DspOutputFormat {
                sample_rate,
                channels,
                bit_depth,
            });
        }
        let Ok(mut local) = self.local.lock() else {
            return Ok(DspOutputFormat {
                sample_rate,
                channels,
                bit_depth,
            });
        };
        self.refresh_chain_if_needed(&mut local, sample_rate, channels, bit_depth);
        Ok(negotiate_chain_output(
            &mut local.chain,
            sample_rate,
            channels,
            bit_depth,
        ))
    }

    fn prepare_stream(&self, sample_rate: u32, channels: u8, bit_depth: u8) -> Result<()> {
        let mut faults: Vec<(Option<String>, String, String)> = Vec::new();
        {
            let Ok(mut local) = self.local.lock() else {
                return Ok(());
            };
            local.telemetry.reset_track();
            let cur_rev = self.manager.revision();
            if local.built_revision != cur_rev {
                self.refresh_chain_if_needed(&mut local, sample_rate, channels, bit_depth);
            } else {
                local.last_sample_rate = sample_rate;
                local.last_channels = channels;
                local.last_bit_depth = bit_depth;
                let mut cur_sr = sample_rate;
                let mut cur_ch = channels;
                let mut cur_bd = bit_depth;
                let mut keep = Vec::with_capacity(local.chain.len());
                for mut entry in local.chain.drain(..) {
                    match entry
                        .instance
                        .configure(cur_sr, cur_ch, cur_bd, &entry.settings)
                    {
                        Ok(()) => {
                            if let Ok(out) =
                                entry.instance.negotiate_output(cur_sr, cur_ch, cur_bd)
                            {
                                cur_sr = out.sample_rate;
                                cur_ch = out.channels;
                                cur_bd = out.bit_depth;
                            }
                            keep.push(entry);
                        }
                        Err(e) => {
                            error!(plugin = %entry.plugin_id, error = %e, "stream DSP configure failed; auto-disabling");
                            faults.push((entry.instance_id, entry.plugin_id, e.to_string()));
                        }
                    }
                }
                local.chain = keep;
            }
        }
        if let Ok(mut st) = self.manager.inner.state.lock() {
            if let Some(ref zid) = self.zone_id
                && self.manager.zone_uses_custom_chain_locked(&st, zid)
            {
                if let Some(z) = st.zones.get_mut(zid) {
                    z.last_sample_rate = sample_rate;
                    z.last_channels = channels;
                    z.last_bit_depth = bit_depth;
                    z.telemetry.reset_track();
                }
            } else {
                st.last_sample_rate = sample_rate;
                st.last_channels = channels;
                st.last_bit_depth = bit_depth;
                st.global_telemetry.reset_track();
            }
        }
        self.report_faults(faults);
        Ok(())
    }

    fn reset(&self) {
        if let Ok(mut local) = self.local.lock() {
            local.telemetry.reset_track();
            for entry in &mut local.chain {
                entry.instance.reset();
            }
        }
    }

    fn process_interleaved_f64(
        &self,
        samples: &mut [f64],
        channels: u8,
        sample_rate: u32,
    ) -> Result<()> {
        let mut out = Vec::with_capacity(samples.len());
        self.process_or_transform_f64(samples, channels, sample_rate, &mut out)?;
        if out.len() == samples.len() {
            samples.copy_from_slice(&out);
        }
        Ok(())
    }

    fn process_or_transform_f64(
        &self,
        input: &[f64],
        in_channels: u8,
        in_sample_rate: u32,
        output: &mut Vec<f64>,
    ) -> Result<(u8, u32)> {
        if self.manager.is_strict_bit_perfect_mode() {
            output.clear();
            output.extend_from_slice(input);
            return Ok((in_channels, in_sample_rate));
        }

        let started = Instant::now();
        let (out_fmt, faults, did_process) = {
            let Ok(mut local) = self.local.lock() else {
                output.clear();
                output.extend_from_slice(input);
                return Ok((in_channels, in_sample_rate));
            };
            let bd = local.last_bit_depth;
            self.refresh_chain_if_needed(&mut local, in_sample_rate, in_channels, bd);
            self.sync_volume_settings_if_needed(&mut local);
            if local.chain.is_empty() {
                output.clear();
                output.extend_from_slice(input);
                return Ok((in_channels, in_sample_rate));
            }
            let StreamDspState {
                ref mut chain,
                ref mut telemetry,
                last_bit_depth,
                ..
            } = *local;
            let (fmt, faults) = run_chain_transform(
                chain,
                telemetry,
                input,
                in_channels,
                in_sample_rate,
                last_bit_depth,
                output,
            );
            (fmt, faults, true)
        };

        if did_process {
            let frames = input.len() / (in_channels.max(1) as usize);
            let audio_secs = frames as f64 / (in_sample_rate.max(1) as f64);
            let wall_secs = started.elapsed().as_secs_f64();
            if let Ok(mut st) = self.manager.inner.state.lock() {
                if let Some(ref zid) = self.zone_id
                    && self.manager.zone_uses_custom_chain_locked(&st, zid)
                {
                    if let Some(z) = st.zones.get_mut(zid) {
                        z.telemetry.record_processing(audio_secs, wall_secs);
                    }
                } else {
                    st.global_telemetry.record_processing(audio_secs, wall_secs);
                }
            }
        }

        self.report_faults(faults);
        Ok(out_fmt)
    }

    fn record_quantize_stats(&self, clipped_samples: u64, peak_abs: f64) {
        if let Ok(mut local) = self.local.lock() {
            local.telemetry.record_quantize(clipped_samples, peak_abs);
        }
        match self.zone_id.as_deref() {
            Some(zid) => self
                .manager
                .zone_pipeline(zid)
                .record_quantize_stats(clipped_samples, peak_abs),
            None => self.manager.record_quantize_stats(clipped_samples, peak_abs),
        }
    }

    fn telemetry(&self) -> Option<DspTelemetry> {
        if let Ok(local) = self.local.lock()
            && let Some(snap) = local.telemetry.snapshot()
        {
            return Some(snap);
        }
        match self.zone_id.as_deref() {
            Some(zid) => self.manager.zone_pipeline(zid).telemetry(),
            None => self.manager.telemetry(),
        }
    }

    fn for_zone(&self, zone_id: &str) -> Option<Arc<dyn AudioDspPipeline>> {
        Some(self.manager.zone_pipeline(zone_id))
    }

    fn new_stream_session(&self) -> Option<Arc<dyn AudioDspPipeline>> {
        Some(Arc::new(StreamDspSession::new(
            self.manager.clone(),
            self.zone_id.clone(),
        )))
    }

    fn software_volume(&self) -> Option<u8> {
        match self.zone_id.as_deref() {
            Some(zid) => self.manager.zone_pipeline(zid).software_volume(),
            None => self.manager.software_volume(),
        }
    }

    fn set_software_volume(&self, volume: u8) -> Result<bool> {
        match self.zone_id.as_deref() {
            Some(zid) => self.manager.zone_pipeline(zid).set_software_volume(volume),
            None => self.manager.set_software_volume(volume),
        }
    }

    fn software_muted(&self) -> Option<bool> {
        match self.zone_id.as_deref() {
            Some(zid) => self.manager.zone_pipeline(zid).software_muted(),
            None => self.manager.software_muted(),
        }
    }

    fn set_software_mute(&self, muted: bool) -> Result<bool> {
        match self.zone_id.as_deref() {
            Some(zid) => self.manager.zone_pipeline(zid).set_software_mute(muted),
            None => self.manager.set_software_mute(muted),
        }
    }
}

const METADATA_PLUGIN_TIMEOUT: Duration = Duration::from_secs(12);
const DEFAULT_METADATA_COOLDOWN_SECS: u64 = 60;
const MIN_METADATA_COOLDOWN_SECS: u64 = 10;
const MAX_METADATA_COOLDOWN_SECS: u64 = 600;

impl PluginManager {
    fn is_metadata_plugin_cooling_down(&self, plugin_id: &str) -> bool {
        let Ok(mut map) = self.inner.metadata_cooldowns.lock() else {
            return false;
        };
        if let Some(&until) = map.get(plugin_id) {
            if Instant::now() < until {
                return true;
            }
            map.remove(plugin_id);
        }
        false
    }

    fn record_metadata_rate_limit(&self, plugin_id: &str, val: &Value) -> bool {
        if val.get("rate_limited").and_then(Value::as_bool) != Some(true) {
            return false;
        }
        let secs = val
            .get("retry_after_secs")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_METADATA_COOLDOWN_SECS)
            .clamp(MIN_METADATA_COOLDOWN_SECS, MAX_METADATA_COOLDOWN_SECS);
        if let Ok(mut map) = self.inner.metadata_cooldowns.lock() {
            map.insert(plugin_id.to_string(), Instant::now() + Duration::from_secs(secs));
        }
        let msg = val
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("upstream rate limit");
        warn!(plugin = %plugin_id, retry_after_secs = secs, detail = %msg, "metadata plugin rate-limited; entering cooldown");
        true
    }

    /// Read a sanitized, re-encoded image from the isolated plugin metadata cache.
    pub async fn get_plugin_media(&self, media_id: &str) -> Result<Option<(String, Vec<u8>)>> {
        self.inner.metadata_cache.get_media(media_id).await
    }

    /// Purge all cached lyrics, editorial sections, and gallery images for a metadata plugin.
    pub async fn clear_plugin_metadata_cache(&self, plugin_id: &str) -> Result<()> {
        let exists = self
            .inner
            .state
            .lock()
            .map_err(|_| ResonanceError::Plugin("plugin state lock poisoned".into()))?
            .stored
            .contains_key(plugin_id);
        if !exists {
            return Err(ResonanceError::PluginNotFound(plugin_id.to_string()));
        }
        if let Ok(mut map) = self.inner.metadata_cooldowns.lock() {
            map.remove(plugin_id);
        }
        self.inner.metadata_cache.purge_plugin(plugin_id).await
    }

    /// List enabled `metadata_provider` plugins ordered by priority as `(plugin_id, plugin_name)`.
    pub fn list_enabled_metadata_providers(&self) -> Vec<(String, String)> {
        let Ok(st) = self.inner.state.lock() else {
            return Vec::new();
        };
        let mut providers: Vec<(i32, String, String)> = st
            .stored
            .values()
            .filter(|p| {
                p.enabled
                    && p.manifest
                        .capabilities
                        .contains(&PluginCapability::MetadataProvider)
            })
            .map(|p| (p.priority, p.manifest.id.clone(), p.manifest.name.clone()))
            .collect();
        providers.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        providers.into_iter().map(|(_, id, name)| (id, name)).collect()
    }

    /// Test connectivity/configuration on a `metadata_provider` plugin (`op = "test_connection"`).
    pub async fn test_metadata_provider(&self, plugin_id: &str) -> Result<PluginSourceTestResult> {
        let resp = tokio::time::timeout(
            METADATA_PLUGIN_TIMEOUT,
            self.invoke_plugin_rpc(
                plugin_id,
                PluginCapability::MetadataProvider,
                "res_metadata_call",
                json!({ "op": "test_connection" }),
            ),
        )
        .await
        .map_err(|_| ResonanceError::Plugin("metadata provider test timed out".into()))??;

        let _ = self.record_metadata_rate_limit(plugin_id, &resp);
        let ok = resp.get("ok").and_then(Value::as_bool).unwrap_or(false);
        let message = resp
            .get("message")
            .or_else(|| resp.get("error"))
            .and_then(Value::as_str)
            .map(|s| sanitize_plain_text(s, MAX_SHORT_TEXT_CHARS))
            .unwrap_or_else(|| if ok { "Connected".into() } else { "Check failed".into() });
        let account = resp
            .get("account")
            .and_then(Value::as_str)
            .map(|s| sanitize_plain_text(s, MAX_SHORT_TEXT_CHARS))
            .filter(|s| !s.is_empty());
        Ok(PluginSourceTestResult {
            ok,
            message,
            account,
        })
    }

    /// Query enabled `metadata_provider` plugins for track lyrics (isolated cache first).
    pub async fn fetch_plugin_lyrics_for_track(
        &self,
        track: &Track,
        mb_recording_id: Option<&str>,
        isrc: Option<&str>,
        requested_provider: Option<&str>,
        refresh: bool,
    ) -> Vec<(String, String, CachedPluginLyrics)> {
        let providers = self.list_enabled_metadata_providers();
        if providers.is_empty() {
            return Vec::new();
        }
        let mut results = Vec::new();
        for (pid, pname) in providers {
            if let Some(req) = requested_provider
                && req != pid
            {
                continue;
            }
            if !refresh
                && let Some(cached) = self
                    .inner
                    .metadata_cache
                    .get_entry::<CachedPluginLyrics>(&pid, "lyrics", &track.id)
                    .await
            {
                results.push((pid, pname, cached));
                continue;
            }
            if self.is_metadata_plugin_cooling_down(&pid) {
                continue;
            }

            let req = json!({
                "op": "fetch_lyrics",
                "track": {
                    "id": track.id,
                    "title": track.title,
                    "artist": track.artist_name,
                    "album": track.album_title,
                    "duration_ms": track.duration_ms,
                    "year": track.year,
                    "track_number": track.track_number,
                    "isrc": isrc,
                    "musicbrainz_recording_id": mb_recording_id,
                }
            });

            let call = tokio::time::timeout(
                METADATA_PLUGIN_TIMEOUT,
                self.invoke_plugin_rpc(
                    &pid,
                    PluginCapability::MetadataProvider,
                    "res_metadata_call",
                    req,
                ),
            )
            .await;

            match call {
                Ok(Ok(val)) => {
                    if self.record_metadata_rate_limit(&pid, &val) {
                        continue;
                    }
                    if val.get("unsupported").and_then(Value::as_bool) == Some(true) {
                        let empty = CachedPluginLyrics {
                            found: false,
                            unsupported: true,
                            ..Default::default()
                        };
                        let _ = self
                            .inner
                            .metadata_cache
                            .put_entry(&pid, "lyrics", &track.id, false, &empty)
                            .await;
                        results.push((pid, pname, empty));
                        continue;
                    }
                    let synced = val
                        .get("synced_lyrics")
                        .and_then(Value::as_str)
                        .and_then(sanitize_lyrics_text);
                    let plain = val
                        .get("plain_lyrics")
                        .and_then(Value::as_str)
                        .and_then(sanitize_lyrics_text);
                    let found = val.get("found").and_then(Value::as_bool).unwrap_or(false)
                        && (synced.is_some() || plain.is_some())
                        || synced.is_some()
                        || plain.is_some();
                    let entry = CachedPluginLyrics {
                        found,
                        unsupported: false,
                        synced_lyrics: synced,
                        plain_lyrics: plain,
                        attribution: val
                            .get("attribution")
                            .and_then(Value::as_str)
                            .map(|s| sanitize_plain_text(s, MAX_SHORT_TEXT_CHARS))
                            .filter(|s| !s.is_empty()),
                        source_url: sanitize_external_url(
                            val.get("source_url").and_then(Value::as_str),
                        ),
                    };
                    let _ = self
                        .inner
                        .metadata_cache
                        .put_entry(&pid, "lyrics", &track.id, entry.found, &entry)
                        .await;
                    results.push((pid, pname, entry));
                }
                Ok(Err(e)) => {
                    warn!(plugin = %pid, track_id = %track.id, error = %e, "metadata plugin fetch_lyrics failed");
                }
                Err(_) => {
                    warn!(plugin = %pid, track_id = %track.id, "metadata plugin fetch_lyrics timed out");
                }
            }
        }
        results
    }

    /// Query enabled `metadata_provider` plugins for artist and album editorial content & galleries.
    ///
    /// Return already-cached artist photo `media_id`s from currently enabled metadata provider plugins.
    /// Performs zero outbound network traffic.
    pub async fn cached_artist_photos_for(
        &self,
        artist_ids: &[String],
    ) -> HashMap<String, String> {
        let providers = self.list_enabled_metadata_providers();
        if providers.is_empty() || artist_ids.is_empty() {
            return HashMap::new();
        }
        let pids: Vec<String> = providers.into_iter().map(|(pid, _)| pid).collect();
        self.inner
            .metadata_cache
            .get_cached_artist_photo_media_ids(&pids, artist_ids)
            .await
    }

    /// Resolve a band/artist photo `media_id` from enabled `metadata_provider` plugins (e.g. Wikipedia).
    ///
    /// Serves immediately from cache when present; otherwise performs a bounded, rate-limit-aware
    /// `fetch_artist_info` call and caches both hits and misses in the isolated plugin metadata cache.
    pub async fn fetch_artist_photo(
        &self,
        artist_id: &str,
        artist_name: &str,
        mb_artist_id: Option<&str>,
    ) -> Option<String> {
        let trimmed_name = artist_name.trim();
        if trimmed_name.is_empty() {
            return None;
        }
        let providers = self.list_enabled_metadata_providers();
        if providers.is_empty() {
            return None;
        }

        let mut uncached_providers = Vec::new();
        for (pid, pname) in providers {
            if let Some(cached) = self
                .inner
                .metadata_cache
                .get_entry::<CachedPluginEditorial>(&pid, "artist", artist_id)
                .await
            {
                if let Some(img) = cached.images.first()
                    && !img.media_id.is_empty()
                {
                    return Some(img.media_id.clone());
                }
            } else {
                uncached_providers.push((pid, pname));
            }
        }

        if uncached_providers.is_empty() {
            return None;
        }

        let Ok(_permit) = self.inner.artist_photo_semaphore.acquire().await else {
            return None;
        };

        for (pid, pname) in uncached_providers {
            // Re-check cache after acquiring semaphore in case a concurrent caller populated it.
            if let Some(cached) = self
                .inner
                .metadata_cache
                .get_entry::<CachedPluginEditorial>(&pid, "artist", artist_id)
                .await
            {
                if let Some(img) = cached.images.first()
                    && !img.media_id.is_empty()
                {
                    return Some(img.media_id.clone());
                }
                continue;
            }
            if self.is_metadata_plugin_cooling_down(&pid) {
                continue;
            }

            let req = json!({
                "op": "fetch_artist_info",
                "artist": {
                    "id": artist_id,
                    "name": trimmed_name,
                    "musicbrainz_artist_id": mb_artist_id,
                }
            });
            match tokio::time::timeout(
                METADATA_PLUGIN_TIMEOUT,
                self.invoke_plugin_rpc(
                    &pid,
                    PluginCapability::MetadataProvider,
                    "res_metadata_call",
                    req,
                ),
            )
            .await
            {
                Ok(Ok(val)) => {
                    if self.record_metadata_rate_limit(&pid, &val) {
                        continue;
                    }
                    let parsed = self
                        .sanitize_and_cache_editorial_response(&pid, &pname, &val)
                        .await;
                    let _ = self
                        .inner
                        .metadata_cache
                        .put_entry(&pid, "artist", artist_id, parsed.found, &parsed)
                        .await;
                    if let Some(img) = parsed.images.first()
                        && !img.media_id.is_empty()
                    {
                        return Some(img.media_id.clone());
                    }
                }
                Ok(Err(e)) => {
                    warn!(plugin = %pid, artist = %trimmed_name, error = %e, "metadata plugin artist photo lookup failed");
                }
                Err(_) => {
                    warn!(plugin = %pid, artist = %trimmed_name, "metadata plugin artist photo lookup timed out");
                }
            }
        }

        None
    }

    /// All text is sanitized, all external image URLs are validated against `allowed_hosts`,
    /// downloaded, re-encoded into clean raster JPEG/PNG bytes, and stored strictly in the
    /// isolated plugin metadata cache.
    pub async fn fetch_plugin_editorial_for_track(
        &self,
        track: &Track,
        mb_artist_id: Option<&str>,
        mb_release_id: Option<&str>,
        refresh: bool,
    ) -> Vec<(String, String, CachedPluginEditorial)> {
        let providers = self.list_enabled_metadata_providers();
        if providers.is_empty() {
            return Vec::new();
        }

        let artist_key = track
            .artist_id
            .clone()
            .or_else(|| {
                track
                    .artist_name
                    .as_deref()
                    .map(|n| format!("name:{}", n.trim().to_ascii_lowercase()))
            });
        let album_key = track.album_id.clone().or_else(|| {
            track.album_title.as_deref().map(|t| {
                let a = track
                    .artist_name
                    .as_deref()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
                format!("title:{a}::{}", t.trim().to_ascii_lowercase())
            })
        });

        let mut out = Vec::new();
        for (pid, pname) in providers {
            let mut merged = CachedPluginEditorial::default();

            if let (Some(artist_name), Some(akey)) =
                (track.artist_name.as_deref().filter(|s| !s.trim().is_empty()), artist_key.as_deref())
            {
                let artist_data = if !refresh
                    && let Some(cached) = self
                        .inner
                        .metadata_cache
                        .get_entry::<CachedPluginEditorial>(&pid, "artist", akey)
                        .await
                {
                    Some(cached)
                } else if self.is_metadata_plugin_cooling_down(&pid) {
                    None
                } else {
                    let req = json!({
                        "op": "fetch_artist_info",
                        "artist": {
                            "id": track.artist_id,
                            "name": artist_name,
                            "album_title": track.album_title,
                            "musicbrainz_artist_id": mb_artist_id,
                        }
                    });
                    match tokio::time::timeout(
                        METADATA_PLUGIN_TIMEOUT,
                        self.invoke_plugin_rpc(
                            &pid,
                            PluginCapability::MetadataProvider,
                            "res_metadata_call",
                            req,
                        ),
                    )
                    .await
                    {
                        Ok(Ok(val)) => {
                            if self.record_metadata_rate_limit(&pid, &val) {
                                None
                            } else {
                                let parsed = self
                                    .sanitize_and_cache_editorial_response(&pid, &pname, &val)
                                    .await;
                                let _ = self
                                    .inner
                                    .metadata_cache
                                    .put_entry(&pid, "artist", akey, parsed.found, &parsed)
                                    .await;
                                Some(parsed)
                            }
                        }
                        Ok(Err(e)) => {
                            warn!(plugin = %pid, artist = %artist_name, error = %e, "metadata plugin fetch_artist_info failed");
                            None
                        }
                        Err(_) => {
                            warn!(plugin = %pid, artist = %artist_name, "metadata plugin fetch_artist_info timed out");
                            None
                        }
                    }
                };
                if let Some(a) = artist_data {
                    merge_cached_editorial(&mut merged, a);
                }
            }

            if let (Some(album_title), Some(alk)) =
                (track.album_title.as_deref().filter(|s| !s.trim().is_empty()), album_key.as_deref())
            {
                let album_data = if !refresh
                    && let Some(cached) = self
                        .inner
                        .metadata_cache
                        .get_entry::<CachedPluginEditorial>(&pid, "album", alk)
                        .await
                {
                    Some(cached)
                } else if self.is_metadata_plugin_cooling_down(&pid) {
                    None
                } else {
                    let req = json!({
                        "op": "fetch_album_info",
                        "album": {
                            "id": track.album_id,
                            "title": album_title,
                            "artist": track.artist_name,
                            "year": track.year,
                            "musicbrainz_release_id": mb_release_id,
                        }
                    });
                    match tokio::time::timeout(
                        METADATA_PLUGIN_TIMEOUT,
                        self.invoke_plugin_rpc(
                            &pid,
                            PluginCapability::MetadataProvider,
                            "res_metadata_call",
                            req,
                        ),
                    )
                    .await
                    {
                        Ok(Ok(val)) => {
                            if self.record_metadata_rate_limit(&pid, &val) {
                                None
                            } else {
                                let parsed = self
                                    .sanitize_and_cache_editorial_response(&pid, &pname, &val)
                                    .await;
                                let _ = self
                                    .inner
                                    .metadata_cache
                                    .put_entry(&pid, "album", alk, parsed.found, &parsed)
                                    .await;
                                Some(parsed)
                            }
                        }
                        Ok(Err(e)) => {
                            warn!(plugin = %pid, album = %album_title, error = %e, "metadata plugin fetch_album_info failed");
                            None
                        }
                        Err(_) => {
                            warn!(plugin = %pid, album = %album_title, "metadata plugin fetch_album_info timed out");
                            None
                        }
                    }
                };
                if let Some(al) = album_data {
                    merge_cached_editorial(&mut merged, al);
                }
            }

            if merged.found {
                out.push((pid, pname, merged));
            }
        }
        out
    }

    async fn sanitize_and_cache_editorial_response(
        &self,
        plugin_id: &str,
        plugin_name: &str,
        val: &Value,
    ) -> CachedPluginEditorial {
        if val.get("unsupported").and_then(Value::as_bool) == Some(true) {
            return CachedPluginEditorial::default();
        }

        let bio = val
            .get("bio")
            .and_then(Value::as_str)
            .map(|s| sanitize_plain_text(s, MAX_TEXT_SECTION_CHARS))
            .filter(|s| !s.is_empty());
        let album_notes = val
            .get("album_notes")
            .and_then(Value::as_str)
            .map(|s| sanitize_plain_text(s, MAX_TEXT_SECTION_CHARS))
            .filter(|s| !s.is_empty());
        let record_label = val
            .get("record_label")
            .and_then(Value::as_str)
            .map(|s| sanitize_plain_text(s, MAX_TITLE_CHARS))
            .filter(|s| !s.is_empty());
        let catalog_number = val
            .get("catalog_number")
            .and_then(Value::as_str)
            .map(|s| sanitize_plain_text(s, MAX_TITLE_CHARS))
            .filter(|s| !s.is_empty());
        let release_date = val
            .get("release_date")
            .and_then(Value::as_str)
            .map(|s| sanitize_plain_text(s, 32))
            .filter(|s| !s.is_empty());

        let similar_artists: Vec<String> = val
            .get("similar_artists")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| sanitize_plain_text(s, MAX_TITLE_CHARS))
                    .filter(|s| !s.is_empty())
                    .take(MAX_SIMILAR_ARTISTS)
                    .collect()
            })
            .unwrap_or_default();

        let sections: Vec<EditorialSection> = val
            .get("sections")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .take(MAX_SECTIONS_PER_ENTITY)
                    .filter_map(|item| {
                        let title = sanitize_plain_text(
                            item.get("title").and_then(Value::as_str)?,
                            MAX_TITLE_CHARS,
                        );
                        let body = sanitize_plain_text(
                            item.get("body").and_then(Value::as_str)?,
                            MAX_TEXT_SECTION_CHARS,
                        );
                        if title.is_empty() || body.is_empty() {
                            return None;
                        }
                        Some(EditorialSection {
                            provider_id: plugin_id.to_string(),
                            provider_name: plugin_name.to_string(),
                            title,
                            body,
                            source_url: sanitize_external_url(
                                item.get("source_url").and_then(Value::as_str),
                            ),
                            attribution: item
                                .get("attribution")
                                .and_then(Value::as_str)
                                .map(|s| sanitize_plain_text(s, MAX_SHORT_TEXT_CHARS))
                                .filter(|s| !s.is_empty()),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let raw_images = val
            .get("images")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let images = self
            .proxy_and_cache_plugin_images(plugin_id, plugin_name, raw_images)
            .await;

        let has_any = bio.is_some()
            || album_notes.is_some()
            || record_label.is_some()
            || catalog_number.is_some()
            || release_date.is_some()
            || !similar_artists.is_empty()
            || !sections.is_empty()
            || !images.is_empty();

        CachedPluginEditorial {
            found: val.get("found").and_then(Value::as_bool).unwrap_or(has_any) && has_any,
            bio,
            album_notes,
            record_label,
            catalog_number,
            release_date,
            similar_artists,
            sections,
            images,
        }
    }

    async fn proxy_and_cache_plugin_images(
        &self,
        plugin_id: &str,
        plugin_name: &str,
        raw_images: Vec<Value>,
    ) -> Vec<EditorialImage> {
        if raw_images.is_empty() {
            return Vec::new();
        }
        let (effective_perms, raw_settings) = {
            let Ok(st) = self.inner.state.lock() else {
                return Vec::new();
            };
            let Some(stored) = st.stored.get(plugin_id) else {
                return Vec::new();
            };
            (
                effective_permissions_with_settings(
                    &stored.manifest.permissions,
                    &stored.raw_settings,
                ),
                stored.raw_settings.clone(),
            )
        };

        let http_verified = self.inner.http_clients.select(effective_perms.allow_lan, false);
        let http_insecure = self.inner.http_clients.select(effective_perms.allow_lan, true);

        let mut cached = Vec::new();
        let mut seen_urls = HashSet::new();

        for item in raw_images.into_iter().take(MAX_IMAGES_PER_ENTITY) {
            let Some(url) = item.get("url").and_then(Value::as_str).map(str::trim) else {
                continue;
            };
            if url.is_empty() || !seen_urls.insert(url.to_string()) {
                continue;
            }
            if validate_outbound_url(url, &effective_perms).is_err() {
                warn!(
                    plugin = %plugin_id,
                    url = %sanitize_url_for_log(url),
                    "blocked plugin gallery image URL outside allowed_hosts"
                );
                continue;
            }
            let bypass_tls = should_bypass_tls_verify_for_url(url, &raw_settings);
            let client = if bypass_tls {
                &http_insecure
            } else {
                &http_verified
            };
            let resp = match client.get(url).send().await {
                Ok(r) if r.status().is_success() => r,
                _ => continue,
            };
            if resp
                .content_length()
                .is_some_and(|len| len as usize > MAX_PLUGIN_MEDIA_DOWNLOAD_BYTES)
            {
                continue;
            }
            let Ok(raw_bytes) = read_response_bytes_bounded(
                resp,
                MAX_PLUGIN_MEDIA_DOWNLOAD_BYTES,
                "plugin gallery image",
            )
            .await
            else {
                continue;
            };

            let sanitized = tokio::task::spawn_blocking(move || {
                sanitize_and_reencode_raster_image(&raw_bytes)
            })
            .await;

            let Ok(Ok((reencoded, mime, width, height))) = sanitized else {
                continue;
            };

            let Ok(media_id) = self
                .inner
                .metadata_cache
                .store_sanitized_media(plugin_id, mime, &reencoded, width, height)
                .await
            else {
                continue;
            };

            cached.push(EditorialImage {
                media_id,
                provider_id: plugin_id.to_string(),
                provider_name: plugin_name.to_string(),
                caption: item
                    .get("caption")
                    .and_then(Value::as_str)
                    .map(|s| sanitize_plain_text(s, MAX_SHORT_TEXT_CHARS))
                    .filter(|s| !s.is_empty()),
                attribution: item
                    .get("attribution")
                    .and_then(Value::as_str)
                    .map(|s| sanitize_plain_text(s, MAX_SHORT_TEXT_CHARS))
                    .filter(|s| !s.is_empty()),
                license: item
                    .get("license")
                    .and_then(Value::as_str)
                    .map(|s| sanitize_plain_text(s, 80))
                    .filter(|s| !s.is_empty()),
                source_url: sanitize_external_url(
                    item.get("source_url").and_then(Value::as_str),
                ),
                width,
                height,
            });
        }
        cached
    }

    async fn proxy_single_plugin_image(&self, plugin_id: &str, url: &str) -> Option<String> {
        let trimmed = url.trim();
        if trimmed.is_empty() {
            return None;
        }
        let (effective_perms, raw_settings) = {
            let st = self.inner.state.lock().ok()?;
            let stored = st.stored.get(plugin_id)?;
            (
                effective_permissions_with_settings(
                    &stored.manifest.permissions,
                    &stored.raw_settings,
                ),
                stored.raw_settings.clone(),
            )
        };
        if validate_outbound_url(trimmed, &effective_perms).is_err() {
            warn!(
                plugin = %plugin_id,
                url = %sanitize_url_for_log(trimmed),
                "blocked plugin discover image URL outside allowed_hosts"
            );
            return None;
        }
        let bypass_tls = should_bypass_tls_verify_for_url(trimmed, &raw_settings);
        let client = self
            .inner
            .http_clients
            .select(effective_perms.allow_lan, bypass_tls);
        let resp = client.get(trimmed).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        if resp
            .content_length()
            .is_some_and(|len| len as usize > MAX_PLUGIN_MEDIA_DOWNLOAD_BYTES)
        {
            return None;
        }
        let raw_bytes = read_response_bytes_bounded(
            resp,
            MAX_PLUGIN_MEDIA_DOWNLOAD_BYTES,
            "plugin discover image",
        )
        .await
        .ok()?;
        let (reencoded, mime, width, height) = tokio::task::spawn_blocking(move || {
            sanitize_and_reencode_raster_image(&raw_bytes)
        })
        .await
        .ok()?
        .ok()?;
        self.inner
            .metadata_cache
            .store_sanitized_media(plugin_id, mime, &reencoded, width, height)
            .await
            .ok()
    }

    /// List enabled `discover_provider` plugins ordered by priority as `(plugin_id, plugin_name)`.
    pub fn list_enabled_discover_providers(&self) -> Vec<(String, String)> {
        let Ok(st) = self.inner.state.lock() else {
            return Vec::new();
        };
        let mut providers: Vec<(i32, String, String)> = st
            .stored
            .values()
            .filter(|p| {
                p.enabled
                    && p.manifest
                        .capabilities
                        .contains(&PluginCapability::DiscoverProvider)
            })
            .map(|p| (p.priority, p.manifest.id.clone(), p.manifest.name.clone()))
            .collect();
        providers.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        providers.into_iter().map(|(_, id, name)| (id, name)).collect()
    }

    /// List enabled `playback_observer` plugins ordered by priority as `(plugin_id, plugin_name)`.
    pub fn list_enabled_playback_observers(&self) -> Vec<(String, String)> {
        let Ok(st) = self.inner.state.lock() else {
            return Vec::new();
        };
        let mut observers: Vec<(i32, String, String)> = st
            .stored
            .values()
            .filter(|p| {
                p.enabled
                    && p.manifest
                        .capabilities
                        .contains(&PluginCapability::PlaybackObserver)
            })
            .map(|p| (p.priority, p.manifest.id.clone(), p.manifest.name.clone()))
            .collect();
        observers.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        observers.into_iter().map(|(_, id, name)| (id, name)).collect()
    }

    /// Test connectivity/configuration on a `discover_provider` plugin (`op = "test_connection"`).
    pub async fn test_discover_provider(&self, plugin_id: &str) -> Result<PluginSourceTestResult> {
        let resp = tokio::time::timeout(
            DISCOVER_PLUGIN_TIMEOUT,
            self.invoke_plugin_rpc(
                plugin_id,
                PluginCapability::DiscoverProvider,
                "res_discover_call",
                json!({ "op": "test_connection" }),
            ),
        )
        .await
        .map_err(|_| ResonanceError::Plugin("discover provider test timed out".into()))??;

        let _ = self.record_metadata_rate_limit(plugin_id, &resp);
        let ok = resp.get("ok").and_then(Value::as_bool).unwrap_or(false);
        let message = resp
            .get("message")
            .or_else(|| resp.get("error"))
            .and_then(Value::as_str)
            .map(|s| sanitize_plain_text(s, MAX_SHORT_TEXT_CHARS))
            .unwrap_or_else(|| if ok { "Connected".into() } else { "Check failed".into() });
        let account = resp
            .get("account")
            .and_then(Value::as_str)
            .map(|s| sanitize_plain_text(s, MAX_SHORT_TEXT_CHARS))
            .filter(|s| !s.is_empty());
        Ok(PluginSourceTestResult {
            ok,
            message,
            account,
        })
    }

    /// Test connectivity/configuration on a `playback_observer` plugin (`op = "test_connection"`).
    pub async fn test_playback_observer(&self, plugin_id: &str) -> Result<PluginSourceTestResult> {
        let resp = tokio::time::timeout(
            OBSERVER_PLUGIN_TIMEOUT,
            self.invoke_plugin_rpc(
                plugin_id,
                PluginCapability::PlaybackObserver,
                "res_event_call",
                json!({ "op": "test_connection" }),
            ),
        )
        .await
        .map_err(|_| ResonanceError::Plugin("playback observer test timed out".into()))??;

        let _ = self.record_metadata_rate_limit(plugin_id, &resp);
        let ok = resp.get("ok").and_then(Value::as_bool).unwrap_or(false);
        let message = resp
            .get("message")
            .or_else(|| resp.get("error"))
            .and_then(Value::as_str)
            .map(|s| sanitize_plain_text(s, MAX_SHORT_TEXT_CHARS))
            .unwrap_or_else(|| if ok { "Connected".into() } else { "Check failed".into() });
        let account = resp
            .get("account")
            .and_then(Value::as_str)
            .map(|s| sanitize_plain_text(s, MAX_SHORT_TEXT_CHARS))
            .filter(|s| !s.is_empty());
        Ok(PluginSourceTestResult {
            ok,
            message,
            account,
        })
    }

    /// Query enabled `discover_provider` plugins for recommendation shelves.
    ///
    /// Responses are sanitized, optional item images are re-encoded into the isolated
    /// plugin cache, and shelves are cached for 15 minutes unless `refresh` is set.
    pub async fn fetch_plugin_discover_shelves(
        &self,
        context: Value,
        cache_key: &str,
        refresh: bool,
    ) -> Vec<PluginDiscoverShelf> {
        let providers = self.list_enabled_discover_providers();
        if providers.is_empty() {
            return Vec::new();
        }

        let mut all_shelves = Vec::new();
        for (pid, pname) in providers {
            if !refresh
                && let Some(cached) = self
                    .inner
                    .metadata_cache
                    .get_entry::<Vec<PluginDiscoverShelf>>(&pid, "discover", cache_key)
                    .await
            {
                all_shelves.extend(cached);
                continue;
            }
            if self.is_metadata_plugin_cooling_down(&pid) {
                continue;
            }

            let req = json!({
                "op": "fetch_discover",
                "context": context,
            });
            match tokio::time::timeout(
                DISCOVER_PLUGIN_TIMEOUT,
                self.invoke_plugin_rpc(
                    &pid,
                    PluginCapability::DiscoverProvider,
                    "res_discover_call",
                    req,
                ),
            )
            .await
            {
                Ok(Ok(val)) => {
                    if self.record_metadata_rate_limit(&pid, &val) {
                        continue;
                    }
                    let shelves = self
                        .sanitize_discover_shelves_response(&pid, &pname, &val)
                        .await;
                    let ttl = if shelves.is_empty() {
                        DISCOVER_EMPTY_CACHE_TTL_SECS
                    } else {
                        DISCOVER_CACHE_TTL_SECS
                    };
                    let _ = self
                        .inner
                        .metadata_cache
                        .put_entry_with_ttl(&pid, "discover", cache_key, !shelves.is_empty(), ttl, &shelves)
                        .await;
                    all_shelves.extend(shelves);
                }
                Ok(Err(e)) => {
                    warn!(plugin = %pid, error = %e, "discover provider plugin fetch_discover failed");
                }
                Err(_) => {
                    warn!(plugin = %pid, "discover provider plugin fetch_discover timed out");
                }
            }
        }
        all_shelves
    }

    async fn sanitize_discover_shelves_response(
        &self,
        plugin_id: &str,
        plugin_name: &str,
        val: &Value,
    ) -> Vec<PluginDiscoverShelf> {
        let mut raw_shelves: Vec<(String, Option<String>, Vec<Value>)> = Vec::new();
        if let Some(arr) = val.get("shelves").and_then(Value::as_array) {
            for s in arr.iter().take(MAX_DISCOVER_SHELVES_PER_PLUGIN) {
                let title = s
                    .get("title")
                    .and_then(Value::as_str)
                    .map(|t| sanitize_plain_text(t, MAX_TITLE_CHARS))
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| plugin_name.to_string());
                let subtitle = s
                    .get("subtitle")
                    .and_then(Value::as_str)
                    .map(|t| sanitize_plain_text(t, MAX_SHORT_TEXT_CHARS))
                    .filter(|t| !t.is_empty());
                let items = s
                    .get("items")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                raw_shelves.push((title, subtitle, items));
            }
        } else if let Some(items) = val.get("items").and_then(Value::as_array) {
            let title = val
                .get("title")
                .and_then(Value::as_str)
                .map(|t| sanitize_plain_text(t, MAX_TITLE_CHARS))
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| plugin_name.to_string());
            let subtitle = val
                .get("subtitle")
                .and_then(Value::as_str)
                .map(|t| sanitize_plain_text(t, MAX_SHORT_TEXT_CHARS))
                .filter(|t| !t.is_empty());
            raw_shelves.push((title, subtitle, items.clone()));
        }

        let mut shelves = Vec::new();
        let mut proxied_images = 0usize;
        for (title, subtitle, raw_items) in raw_shelves {
            let mut items = Vec::new();
            for item in raw_items.into_iter().take(MAX_DISCOVER_ITEMS_PER_SHELF) {
                let artist = item
                    .get("artist")
                    .and_then(Value::as_str)
                    .map(|s| sanitize_plain_text(s, MAX_TITLE_CHARS))
                    .unwrap_or_default();
                if artist.is_empty() {
                    continue;
                }
                let track_title = item
                    .get("title")
                    .and_then(Value::as_str)
                    .map(|s| sanitize_plain_text(s, MAX_TITLE_CHARS))
                    .filter(|s| !s.is_empty());
                let album = item
                    .get("album")
                    .and_then(Value::as_str)
                    .map(|s| sanitize_plain_text(s, MAX_TITLE_CHARS))
                    .filter(|s| !s.is_empty());
                let reason = item
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(|s| sanitize_plain_text(s, MAX_SHORT_TEXT_CHARS))
                    .filter(|s| !s.is_empty());
                let author = item
                    .get("author")
                    .and_then(Value::as_str)
                    .map(|s| sanitize_plain_text(s, 80))
                    .filter(|s| !s.is_empty());
                let source_url = sanitize_external_url(
                    item.get("source_url").and_then(Value::as_str),
                );
                let media_id = if proxied_images < MAX_IMAGES_PER_ENTITY
                    && let Some(img_url) = item.get("image_url").and_then(Value::as_str)
                {
                    let id = self.proxy_single_plugin_image(plugin_id, img_url).await;
                    if id.is_some() {
                        proxied_images += 1;
                    }
                    id
                } else {
                    None
                };

                items.push(PluginDiscoverItem {
                    provider_id: plugin_id.to_string(),
                    provider_name: plugin_name.to_string(),
                    artist,
                    title: track_title,
                    album,
                    reason,
                    author,
                    source_url,
                    media_id,
                    matched_artist_id: None,
                    matched_album_id: None,
                    matched_track_id: None,
                    matched_artwork_id: None,
                });
            }
            if !items.is_empty() {
                shelves.push(PluginDiscoverShelf {
                    provider_id: plugin_id.to_string(),
                    provider_name: plugin_name.to_string(),
                    title,
                    subtitle,
                    items,
                });
            }
        }
        shelves
    }

    /// Dispatch a playback or feedback event synchronously to all enabled `playback_observer` plugins.
    pub async fn dispatch_playback_event_now(
        &self,
        op: &str,
        event: Value,
    ) -> Vec<(String, Result<Value>)> {
        let observers = self.list_enabled_playback_observers();
        if observers.is_empty() {
            return Vec::new();
        }
        let payload = match event {
            Value::Object(mut map) => {
                map.insert("op".into(), Value::String(op.to_string()));
                Value::Object(map)
            }
            other => json!({ "op": op, "event": other }),
        };

        let mut results = Vec::with_capacity(observers.len());
        for (pid, _pname) in observers {
            if self.is_metadata_plugin_cooling_down(&pid) {
                continue;
            }
            let call = tokio::time::timeout(
                OBSERVER_PLUGIN_TIMEOUT,
                self.invoke_plugin_rpc(
                    &pid,
                    PluginCapability::PlaybackObserver,
                    "res_event_call",
                    payload.clone(),
                ),
            )
            .await;

            match call {
                Ok(Ok(val)) => {
                    let _ = self.record_metadata_rate_limit(&pid, &val);
                    results.push((pid, Ok(val)));
                }
                Ok(Err(e)) => {
                    warn!(plugin = %pid, op = %op, error = %e, "playback observer event failed");
                    results.push((pid, Err(e)));
                }
                Err(_) => {
                    warn!(plugin = %pid, op = %op, "playback observer event timed out");
                    results.push((
                        pid,
                        Err(ResonanceError::Plugin(format!(
                            "playback observer '{op}' timed out"
                        ))),
                    ));
                }
            }
        }
        results
    }

    /// Fire-and-forget async dispatch of a playback or feedback event to enabled `playback_observer` plugins.
    /// Never blocks the audio path; concurrency is bounded by `observer_semaphore`.
    pub fn dispatch_playback_event(&self, op: &'static str, event: Value) {
        if self.list_enabled_playback_observers().is_empty() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let mgr = self.clone();
        handle.spawn(async move {
            let Ok(_permit) = mgr.inner.observer_semaphore.clone().acquire_owned().await else {
                return;
            };
            let _ = mgr.dispatch_playback_event_now(op, event).await;
        });
    }
}

const DISCOVER_PLUGIN_TIMEOUT: Duration = Duration::from_secs(12);
const DISCOVER_CACHE_TTL_SECS: i64 = 15 * 60;
const DISCOVER_EMPTY_CACHE_TTL_SECS: i64 = 180;
const OBSERVER_PLUGIN_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_DISCOVER_ITEMS_PER_SHELF: usize = 24;
const MAX_DISCOVER_SHELVES_PER_PLUGIN: usize = 4;

fn merge_cached_editorial(dst: &mut CachedPluginEditorial, src: CachedPluginEditorial) {
    if !src.found {
        return;
    }
    dst.found = true;
    if dst.bio.is_none() {
        dst.bio = src.bio;
    }
    if dst.album_notes.is_none() {
        dst.album_notes = src.album_notes;
    }
    if dst.record_label.is_none() {
        dst.record_label = src.record_label;
    }
    if dst.catalog_number.is_none() {
        dst.catalog_number = src.catalog_number;
    }
    if dst.release_date.is_none() {
        dst.release_date = src.release_date;
    }
    for sim in src.similar_artists {
        if dst.similar_artists.len() >= MAX_SIMILAR_ARTISTS {
            break;
        }
        if !dst
            .similar_artists
            .iter()
            .any(|s| s.eq_ignore_ascii_case(&sim))
        {
            dst.similar_artists.push(sim);
        }
    }
    for sec in src.sections {
        if dst.sections.len() >= MAX_SECTIONS_PER_ENTITY {
            break;
        }
        dst.sections.push(sec);
    }
    for img in src.images {
        if dst.images.len() >= MAX_IMAGES_PER_ENTITY {
            break;
        }
        if !dst.images.iter().any(|i| i.media_id == img.media_id) {
            dst.images.push(img);
        }
    }
}

struct PluginRendererLiveState {
    base_signal_path: Option<SignalPath>,
    current_signal_path: Option<SignalPath>,
    audio_latency_ms: u32,
    position_resolution_ms: u32,
    seek_resolution_ms: u32,
    position_reporting_lead_ms: u32,
    supports_prepare: bool,
    native_group_sync: bool,
    supports_poll_clock: bool,
    prepared_pending: bool,
}

impl Default for PluginRendererLiveState {
    fn default() -> Self {
        Self {
            base_signal_path: None,
            current_signal_path: None,
            audio_latency_ms: 0,
            position_resolution_ms: 1_000,
            seek_resolution_ms: 1_000,
            position_reporting_lead_ms: 0,
            supports_prepare: false,
            native_group_sync: false,
            supports_poll_clock: true,
            prepared_pending: false,
        }
    }
}

impl PluginRendererLiveState {
    fn from_discover_item(item: &Value) -> Self {
        let mut st = Self::default();
        st.apply_timing_json(item);
        st
    }

    fn apply_timing_json(&mut self, val: &Value) {
        if let Some(lat_ms) = val
            .get("audio_latency_ms")
            .and_then(Value::as_u64)
            .map(|v| v.min(10_000) as u32)
        {
            self.audio_latency_ms = lat_ms;
        }
        if let Some(pos_res) = val
            .get("position_resolution_ms")
            .and_then(Value::as_u64)
            .map(|v| v.clamp(1, 10_000) as u32)
        {
            self.position_resolution_ms = pos_res;
        }
        if let Some(seek_res) = val
            .get("seek_resolution_ms")
            .and_then(Value::as_u64)
            .map(|v| v.clamp(1, 10_000) as u32)
        {
            self.seek_resolution_ms = seek_res;
        }
        if let Some(lead_ms) = val
            .get("position_reporting_lead_ms")
            .and_then(Value::as_u64)
            .map(|v| v.min(5_000) as u32)
        {
            self.position_reporting_lead_ms = lead_ms;
        }
        if let Some(prep) = val.get("supports_prepare").and_then(Value::as_bool) {
            self.supports_prepare = prep;
        }
        if let Some(native_sync) = val.get("native_group_sync").and_then(Value::as_bool) {
            self.native_group_sync = native_sync;
        }
    }
}

pub(crate) fn resolve_plugin_renderer_dsp_url(
    lossless_wav_url: &str,
    device_id: &str,
) -> (bool, Option<String>, String) {
    if lossless_wav_url.contains("/dsp.wav") {
        let existing_zone_id = reqwest::Url::parse(lossless_wav_url).ok().and_then(|u| {
            u.query_pairs()
                .find(|(k, _)| k == "zone_id")
                .map(|(_, v)| v.into_owned())
        });
        return (true, existing_zone_id, lossless_wav_url.to_string());
    }

    let base = lossless_wav_url.replace("/lossless.wav", "/dsp.wav");
    if let Ok(mut parsed) = reqwest::Url::parse(&base) {
        parsed.query_pairs_mut().append_pair("zone_id", device_id);
        return (false, None, parsed.to_string());
    }
    let sep = if base.contains('?') { '&' } else { '?' };
    (false, None, format!("{base}{sep}zone_id={device_id}"))
}

/// Adapts an isolated `renderer_protocol` WASM plugin into a Resonance `Renderer`.
pub struct PluginRenderer {
    manager: PluginManager,
    plugin_id: String,
    plugin_name: String,
    remote_device_id: String,
    device: DiscoveredDevice,
    live_state: Arc<Mutex<PluginRendererLiveState>>,
}

impl PluginRenderer {
    fn update_timing_from_response(&self, resp: &Value) {
        if let Ok(mut guard) = self.live_state.lock() {
            guard.apply_timing_json(resp);
        }
    }

    fn apply_volume_attenuation(
        &self,
        base: &SignalPath,
        attenuated: bool,
        volume: Option<u8>,
        muted: bool,
    ) -> SignalPath {
        let mut sp = base.clone();
        if attenuated {
            sp.software_volume_bypassed = false;
            let detail = if muted {
                format!("Output muted via {}", self.plugin_name)
            } else if let Some(v) = volume {
                format!("Digital volume attenuation ({v}%) via {}", self.plugin_name)
            } else {
                format!("Digital volume attenuation active via {}", self.plugin_name)
            };
            let insert_idx = sp.stages.len().saturating_sub(1);
            sp.stages.insert(
                insert_idx,
                SignalPathStage {
                    name: format!("{} Volume", self.plugin_name),
                    detail,
                    status: SignalStageStatus::NonBitPerfect,
                },
            );
        }
        sp.enforce_bit_perfect_invariants();
        sp
    }

    fn update_live_attenuation(&self, attenuated: bool, volume: Option<u8>, muted: bool) {
        if let Ok(mut guard) = self.live_state.lock()
            && let Some(base) = guard.base_signal_path.clone()
        {
            guard.current_signal_path =
                Some(self.apply_volume_attenuation(&base, attenuated, volume, muted));
        }
    }

    async fn load_stream_with_op(
        &self,
        op: &str,
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
    ) -> Result<SignalPath> {
        let (pre_routed_dsp, pre_routed_zone_id, routed_dsp_url) =
            resolve_plugin_renderer_dsp_url(&stream.lossless_wav_url, &self.device.id);
        let effective_zone_id = pre_routed_zone_id.as_deref().unwrap_or(&self.device.id);
        let zone_dsp = self.manager.zone_pipeline(effective_zone_id);
        let active_dsp = zone_dsp.active_stages();
        let out_fmt = if pre_routed_dsp {
            // Stream track format was already negotiated by PlaybackManager for the group DSP chain;
            // do not double-negotiate (e.g. avoid 2x -> 4x upsampling mismatch).
            DspOutputFormat {
                sample_rate: stream.track.sample_rate,
                channels: stream.track.channels,
                bit_depth: stream.track.bit_depth,
            }
        } else if !active_dsp.is_empty() {
            zone_dsp
                .negotiate_output_format(
                    stream.track.sample_rate,
                    stream.track.channels,
                    stream.track.bit_depth,
                )
                .unwrap_or(DspOutputFormat {
                    sample_rate: stream.track.sample_rate,
                    channels: stream.track.channels,
                    bit_depth: stream.track.bit_depth,
                })
        } else {
            DspOutputFormat {
                sample_rate: stream.track.sample_rate,
                channels: stream.track.channels,
                bit_depth: stream.track.bit_depth,
            }
        };

        let eval_stream = if !pre_routed_dsp && !active_dsp.is_empty() {
            let mut s = stream.clone();
            s.track.codec = AudioCodec::Wav;
            s.track.sample_rate = out_fmt.sample_rate;
            s.track.bit_depth = out_fmt.bit_depth;
            s.track.channels = out_fmt.channels;
            s
        } else {
            stream.clone()
        };

        let (plan, mut signal_path) = decide_bit_perfect_stream(
            &eval_stream,
            &self.device.capabilities,
            policy,
            &self.device.name,
            &format!("Plugin ({})", self.plugin_name),
        )?;

        if !pre_routed_dsp && !active_dsp.is_empty() {
            signal_path.source_format = AudioFormatSpec {
                codec: stream.track.codec,
                sample_rate: stream.track.sample_rate,
                bit_depth: stream.track.bit_depth,
                channels: stream.track.channels,
            };
        }

        let (stream_url, mime_type) = if pre_routed_dsp || !active_dsp.is_empty() {
            (routed_dsp_url, "audio/wav")
        } else {
            match &plan {
                StreamTransportPlan::OriginalPassThrough { url, mime_type, .. } => {
                    (url.clone(), *mime_type)
                }
                StreamTransportPlan::BitExactLosslessWavUnpack { url, .. } => {
                    (url.clone(), "audio/wav")
                }
            }
        };

        let resp = self
            .manager
            .invoke_plugin_rpc(
                &self.plugin_id,
                PluginCapability::RendererProtocol,
                "res_renderer_call",
                json!({
                    "op": op,
                    "device_id": self.remote_device_id,
                    "address": self.device.address,
                    "stream": {
                        "url": stream_url,
                        "mime_type": mime_type,
                        "raw_stream_url": stream.raw_stream_url,
                        "lossless_wav_url": stream.lossless_wav_url,
                        "artwork_url": stream.artwork_url,
                        "effective_sample_rate": out_fmt.sample_rate,
                        "effective_bit_depth": out_fmt.bit_depth,
                        "effective_channels": out_fmt.channels,
                        "track": stream.track,
                    }
                }),
            )
            .await?;

        if resp.get("ok") == Some(&Value::Bool(false)) {
            let reason = resp
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("renderer plugin refused playback");
            if resp.get("bit_perfect_blocked") == Some(&Value::Bool(true)) {
                return Err(ResonanceError::BitPerfectBlocked(reason.to_string()));
            }
            return Err(ResonanceError::Protocol {
                protocol: self.plugin_name.clone(),
                message: reason.to_string(),
            });
        }

        if !active_dsp.is_empty() {
            signal_path.verdict = BitPerfectVerdict::EnhancedByPlugins {
                plugin_names: active_dsp.iter().map(|s| s.plugin_name.clone()).collect(),
            };
            signal_path.software_volume_bypassed = zone_dsp.software_volume().is_none();
            let mut new_stages = vec![SignalPathStage {
                name: "Source".into(),
                detail: format!(
                    "{} — {}",
                    stream.track.codec.display_name(),
                    signal_path.source_format.display_badge()
                ),
                status: if stream.track.codec.is_lossless() {
                    SignalStageStatus::BitPerfect
                } else {
                    SignalStageStatus::NonBitPerfect
                },
            }];
            for d in &active_dsp {
                new_stages.push(SignalPathStage {
                    name: format!("Plugin DSP: {}", d.plugin_name),
                    detail: format!("{} (modifies audio samples — not bit-perfect)", d.detail),
                    status: SignalStageStatus::Enhanced,
                });
            }
            new_stages.push(SignalPathStage {
                name: format!("Plugin Renderer ({})", self.plugin_name),
                detail: format!(
                    "{} — receiving processed WAV @ {} Hz ({} ch)",
                    self.device.name, out_fmt.sample_rate, out_fmt.channels
                ),
                status: SignalStageStatus::HardwareExclusive,
            });
            signal_path.stages = new_stages;
            signal_path.hardware_clock_rate_hz = out_fmt.sample_rate;
            signal_path.output_format = AudioFormatSpec {
                codec: AudioCodec::Wav,
                sample_rate: out_fmt.sample_rate,
                bit_depth: out_fmt.bit_depth,
                channels: out_fmt.channels,
            };
            signal_path.dsp_telemetry = zone_dsp.telemetry();
        }

        let plugin_marked_modified = resp.get("signal_path_modified") == Some(&Value::Bool(true));
        if plugin_marked_modified {
            let conv_rate = resp
                .get("output_sample_rate")
                .and_then(Value::as_u64)
                .map(|r| r as u32)
                .unwrap_or(signal_path.output_format.sample_rate);
            let conv_bits = resp
                .get("output_bit_depth")
                .and_then(Value::as_u64)
                .map(|b| b as u8)
                .unwrap_or(signal_path.output_format.bit_depth);
            let conv_codec = resp
                .get("output_codec")
                .and_then(Value::as_str)
                .and_then(|c| serde_json::from_value::<AudioCodec>(Value::String(c.to_string())).ok())
                .unwrap_or(signal_path.output_format.codec);
            let conv_name = resp
                .get("conversion_stage_name")
                .and_then(Value::as_str)
                .unwrap_or("Plugin Format Conversion");
            let conv_detail = resp
                .get("conversion_stage_detail")
                .and_then(Value::as_str)
                .unwrap_or("Converted audio format inside plugin sandbox (not bit-perfect)");

            let mut plugin_names = match &signal_path.verdict {
                BitPerfectVerdict::EnhancedByPlugins { plugin_names } => plugin_names.clone(),
                _ => Vec::new(),
            };
            if !plugin_names.contains(&self.plugin_name) {
                plugin_names.push(self.plugin_name.clone());
            }
            signal_path.verdict = BitPerfectVerdict::EnhancedByPlugins { plugin_names };
            signal_path.hardware_clock_rate_hz = conv_rate;
            signal_path.output_format = AudioFormatSpec {
                codec: conv_codec,
                sample_rate: conv_rate,
                bit_depth: conv_bits,
                channels: signal_path.output_format.channels,
            };
            let insert_idx = signal_path.stages.len().saturating_sub(1);
            signal_path.stages.insert(
                insert_idx,
                SignalPathStage {
                    name: conv_name.to_string(),
                    detail: conv_detail.to_string(),
                    status: SignalStageStatus::Enhanced,
                },
            );
        } else if let Some(pump_reason) = self
            .manager
            .inner
            .net
            .plugin_pump_signal_alteration(&self.plugin_id, Some(&self.device.address))
        {
            let insert_idx = signal_path.stages.len().saturating_sub(1);
            signal_path.stages.insert(
                insert_idx,
                SignalPathStage {
                    name: "Host Audio Pump".into(),
                    detail: pump_reason.to_string(),
                    status: SignalStageStatus::NonBitPerfect,
                },
            );
        }

        if let Some(detail) = resp.get("signal_path_detail").and_then(Value::as_str)
            && !detail.is_empty()
            && let Some(last) = signal_path.stages.last_mut()
        {
            last.detail = detail.to_string();
        }

        signal_path.enforce_bit_perfect_invariants();
        let base_path = signal_path.clone();

        let attenuated = resp
            .get("volume_attenuated")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let vol = resp.get("volume").and_then(Value::as_u64).map(|v| v.min(100) as u8);
        let muted = resp.get("muted").and_then(Value::as_bool).unwrap_or(false);
        let final_path = self.apply_volume_attenuation(&base_path, attenuated, vol, muted);

        if let Ok(mut guard) = self.live_state.lock() {
            guard.base_signal_path = Some(base_path);
            guard.current_signal_path = Some(final_path.clone());
            guard.prepared_pending = op == "prepare";
            guard.apply_timing_json(&resp);
        }

        Ok(final_path)
    }
}

#[async_trait]
impl Renderer for PluginRenderer {
    fn id(&self) -> &str {
        &self.device.id
    }

    fn name(&self) -> &str {
        &self.device.name
    }

    fn kind(&self) -> RendererKind {
        RendererKind::Plugin
    }

    fn capabilities(&self) -> DeviceCapabilities {
        self.device.capabilities.clone()
    }

    fn position_resolution_ms(&self) -> u32 {
        self.live_state
            .lock()
            .map(|g| g.position_resolution_ms)
            .unwrap_or(1_000)
    }

    fn seek_resolution_ms(&self) -> u32 {
        self.live_state
            .lock()
            .map(|g| g.seek_resolution_ms)
            .unwrap_or(1_000)
    }

    fn output_latency_ms(&self) -> u32 {
        self.live_state
            .lock()
            .map(|g| g.audio_latency_ms)
            .unwrap_or(0)
    }

    fn position_reporting_lead_ms(&self) -> u32 {
        self.live_state
            .lock()
            .map(|g| g.position_reporting_lead_ms)
            .unwrap_or(0)
    }

    fn current_signal_path(&self) -> Option<SignalPath> {
        self.live_state
            .lock()
            .ok()
            .and_then(|g| g.current_signal_path.clone())
    }

    fn sync_group_domain(&self) -> Option<resonance_protocol::SyncGroupDomain> {
        let native = self
            .live_state
            .lock()
            .map(|g| g.native_group_sync)
            .unwrap_or(false);
        if native {
            Some(resonance_protocol::SyncGroupDomain::NativeEcosystem {
                domain_id: self.plugin_id.clone(),
                display_name: self.plugin_name.clone(),
            })
        } else {
            None
        }
    }

    fn native_group_member_id(&self) -> Option<String> {
        let native = self
            .live_state
            .lock()
            .map(|g| g.native_group_sync)
            .unwrap_or(false);
        if native {
            Some(self.remote_device_id.clone())
        } else {
            None
        }
    }

    async fn join_native_group(&self, coordinator_member_id: &str) -> Result<()> {
        let resp = self
            .manager
            .invoke_plugin_rpc(
                &self.plugin_id,
                PluginCapability::RendererProtocol,
                "res_renderer_call",
                json!({
                    "op": "join_group",
                    "device_id": self.remote_device_id,
                    "address": self.device.address,
                    "coordinator_id": coordinator_member_id,
                }),
            )
            .await?;
        if resp.get("ok") == Some(&Value::Bool(false)) {
            let reason = resp
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("renderer plugin failed to bond speaker into native group");
            return Err(ResonanceError::Protocol {
                protocol: self.plugin_name.clone(),
                message: reason.to_string(),
            });
        }
        Ok(())
    }

    async fn leave_native_group(&self) -> Result<()> {
        let resp = self
            .manager
            .invoke_plugin_rpc(
                &self.plugin_id,
                PluginCapability::RendererProtocol,
                "res_renderer_call",
                json!({
                    "op": "leave_group",
                    "device_id": self.remote_device_id,
                    "address": self.device.address,
                }),
            )
            .await?;
        if resp.get("ok") == Some(&Value::Bool(false)) {
            let reason = resp
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("renderer plugin failed to release speaker from native group");
            return Err(ResonanceError::Protocol {
                protocol: self.plugin_name.clone(),
                message: reason.to_string(),
            });
        }
        Ok(())
    }

    async fn load_and_play(
        &self,
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
    ) -> Result<SignalPath> {
        self.load_stream_with_op("load_and_play", stream, policy)
            .await
    }

    async fn prepare(
        &self,
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
    ) -> Result<SignalPath> {
        let supports_prepare = self
            .live_state
            .lock()
            .map(|g| g.supports_prepare)
            .unwrap_or(false);
        if supports_prepare {
            match self.load_stream_with_op("prepare", stream, policy).await {
                Ok(sp) => return Ok(sp),
                Err(ResonanceError::Protocol { ref message, .. })
                | Err(ResonanceError::Plugin(ref message))
                    if is_unsupported_rpc_error(message) =>
                {
                    if let Ok(mut guard) = self.live_state.lock() {
                        guard.supports_prepare = false;
                    }
                }
                Err(e) => return Err(e),
            }
        }
        self.load_stream_with_op("load_and_play", stream, policy)
            .await
    }

    async fn trigger_prepared_at(&self, start_at: std::time::Instant) -> Result<()> {
        let prepared = self
            .live_state
            .lock()
            .map(|g| g.prepared_pending)
            .unwrap_or(false);
        if !prepared {
            return Ok(());
        }
        resonance_protocol::sleep_until_precise(start_at).await;
        let trigger_res = self
            .manager
            .invoke_plugin_rpc(
                &self.plugin_id,
                PluginCapability::RendererProtocol,
                "res_renderer_call",
                json!({
                    "op": "trigger_prepared",
                    "device_id": self.remote_device_id,
                    "address": self.device.address,
                }),
            )
            .await;
        let need_resume_fallback = match trigger_res {
            Ok(resp) => {
                if resp.get("ok") == Some(&Value::Bool(false)) {
                    true
                } else {
                    self.update_timing_from_response(&resp);
                    false
                }
            }
            Err(ResonanceError::Plugin(ref msg)) if is_unsupported_rpc_error(msg) => true,
            Err(e) => return Err(e),
        };
        if need_resume_fallback {
            let resume_resp = self
                .manager
                .invoke_plugin_rpc(
                    &self.plugin_id,
                    PluginCapability::RendererProtocol,
                    "res_renderer_call",
                    json!({
                        "op": "resume",
                        "device_id": self.remote_device_id,
                        "address": self.device.address,
                    }),
                )
                .await?;
            self.update_timing_from_response(&resume_resp);
        }
        if let Ok(mut guard) = self.live_state.lock() {
            guard.prepared_pending = false;
        }
        Ok(())
    }

    async fn pause(&self) -> Result<()> {
        if let Ok(mut guard) = self.live_state.lock() {
            guard.prepared_pending = false;
        }
        self.manager
            .invoke_plugin_rpc(
                &self.plugin_id,
                PluginCapability::RendererProtocol,
                "res_renderer_call",
                json!({ "op": "pause", "device_id": self.remote_device_id, "address": self.device.address }),
            )
            .await?;
        Ok(())
    }

    async fn resume(&self) -> Result<()> {
        let resp = self
            .manager
            .invoke_plugin_rpc(
                &self.plugin_id,
                PluginCapability::RendererProtocol,
                "res_renderer_call",
                json!({ "op": "resume", "device_id": self.remote_device_id, "address": self.device.address }),
            )
            .await?;
        if let Ok(mut guard) = self.live_state.lock() {
            guard.prepared_pending = false;
            guard.apply_timing_json(&resp);
        }
        Ok(())
    }

    async fn stop(&self) -> Result<()> {
        self.manager
            .invoke_plugin_rpc(
                &self.plugin_id,
                PluginCapability::RendererProtocol,
                "res_renderer_call",
                json!({ "op": "stop", "device_id": self.remote_device_id, "address": self.device.address }),
            )
            .await?;
        if let Ok(mut guard) = self.live_state.lock() {
            guard.base_signal_path = None;
            guard.current_signal_path = None;
            guard.prepared_pending = false;
        }
        Ok(())
    }

    async fn seek(&self, position_ms: u64) -> Result<()> {
        self.manager
            .invoke_plugin_rpc(
                &self.plugin_id,
                PluginCapability::RendererProtocol,
                "res_renderer_call",
                json!({
                    "op": "seek",
                    "device_id": self.remote_device_id,
                    "address": self.device.address,
                    "position_ms": position_ms,
                }),
            )
            .await?;
        Ok(())
    }

    async fn set_volume(&self, volume: u8) -> Result<()> {
        let resp = self
            .manager
            .invoke_plugin_rpc(
                &self.plugin_id,
                PluginCapability::RendererProtocol,
                "res_renderer_call",
                json!({
                    "op": "set_volume",
                    "device_id": self.remote_device_id,
                    "address": self.device.address,
                    "volume": volume,
                }),
            )
            .await?;
        if resp.get("ok") == Some(&Value::Bool(false)) {
            let reason = resp
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("renderer plugin rejected volume change");
            return Err(ResonanceError::Protocol {
                protocol: self.plugin_name.clone(),
                message: reason.to_string(),
            });
        }
        if let Some(attenuated) = resp.get("volume_attenuated").and_then(Value::as_bool) {
            let vol = resp
                .get("volume")
                .and_then(Value::as_u64)
                .map(|v| v.min(100) as u8)
                .or(Some(volume));
            let muted = resp.get("muted").and_then(Value::as_bool).unwrap_or(false);
            self.update_live_attenuation(attenuated, vol, muted);
        }
        Ok(())
    }

    async fn set_mute(&self, muted: bool) -> Result<()> {
        let resp = self
            .manager
            .invoke_plugin_rpc(
                &self.plugin_id,
                PluginCapability::RendererProtocol,
                "res_renderer_call",
                json!({
                    "op": "set_mute",
                    "device_id": self.remote_device_id,
                    "address": self.device.address,
                    "muted": muted,
                }),
            )
            .await?;
        if resp.get("ok") == Some(&Value::Bool(false)) {
            let reason = resp
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("renderer plugin rejected mute change");
            return Err(ResonanceError::Protocol {
                protocol: self.plugin_name.clone(),
                message: reason.to_string(),
            });
        }
        if let Some(attenuated) = resp.get("volume_attenuated").and_then(Value::as_bool) {
            let vol = resp
                .get("volume")
                .and_then(Value::as_u64)
                .map(|v| v.min(100) as u8);
            self.update_live_attenuation(attenuated, vol, muted);
        }
        Ok(())
    }

    async fn poll_state(&self) -> Result<RendererTransportSnapshot> {
        let t0 = std::time::Instant::now();
        let resp = self
            .manager
            .invoke_plugin_rpc(
                &self.plugin_id,
                PluginCapability::RendererProtocol,
                "res_renderer_call",
                json!({ "op": "poll_state", "device_id": self.remote_device_id, "address": self.device.address }),
            )
            .await?;
        let elapsed = t0.elapsed();

        self.update_timing_from_response(&resp);

        let status = match resp.get("status").and_then(Value::as_str).unwrap_or("stopped") {
            "playing" => PlaybackStatus::Playing,
            "paused" => PlaybackStatus::Paused,
            "buffering" => PlaybackStatus::Buffering,
            "error" => PlaybackStatus::Error,
            _ => PlaybackStatus::Stopped,
        };
        let position_ms = resp.get("position_ms").and_then(Value::as_u64).unwrap_or(0);
        let hardware_volume = resp
            .get("hardware_volume")
            .and_then(Value::as_u64)
            .map(|v| v.min(100) as u8);
        let muted = resp.get("muted").and_then(Value::as_bool).unwrap_or(false);
        if let Some(attenuated) = resp.get("volume_attenuated").and_then(Value::as_bool) {
            self.update_live_attenuation(attenuated, hardware_volume, muted);
        }
        let clock_sample = Some(resonance_protocol::RendererClockSample {
            status,
            position_ms,
            output_buffer_delay_ms: self.position_reporting_lead_ms(),
            sampled_at: t0 + elapsed / 2,
            rtt_ms: elapsed.as_millis().min(5_000) as u32,
        });
        Ok(RendererTransportSnapshot {
            status,
            position_ms,
            duration_ms: resp.get("duration_ms").and_then(Value::as_u64).unwrap_or(0),
            hardware_volume,
            muted,
            track_finished: resp
                .get("track_finished")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            gapless_advanced: resp
                .get("gapless_advanced")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            clock_sample,
            position_unavailable: false,
        })
    }

    async fn poll_clock(&self) -> Result<resonance_protocol::RendererClockSample> {
        let use_fast = self
            .live_state
            .lock()
            .map(|g| g.supports_poll_clock)
            .unwrap_or(false);
        if use_fast {
            let t0 = std::time::Instant::now();
            match self
                .manager
                .invoke_plugin_rpc(
                    &self.plugin_id,
                    PluginCapability::RendererProtocol,
                    "res_renderer_call",
                    json!({
                        "op": "poll_clock",
                        "device_id": self.remote_device_id,
                        "address": self.device.address,
                    }),
                )
                .await
            {
                Ok(resp) => {
                    let elapsed = t0.elapsed();
                    if resp.get("ok") == Some(&Value::Bool(false)) {
                        let err_msg = resp
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("plugin poll_clock failed");
                        if is_unsupported_rpc_error(err_msg) {
                            if let Ok(mut guard) = self.live_state.lock() {
                                guard.supports_poll_clock = false;
                            }
                        } else {
                            return Err(ResonanceError::Protocol {
                                protocol: self.plugin_id.clone(),
                                message: err_msg.to_string(),
                            });
                        }
                    } else {
                        self.update_timing_from_response(&resp);
                        let status = match resp
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("stopped")
                        {
                            "playing" => PlaybackStatus::Playing,
                            "paused" => PlaybackStatus::Paused,
                            "buffering" => PlaybackStatus::Buffering,
                            "error" => PlaybackStatus::Error,
                            _ => PlaybackStatus::Stopped,
                        };
                        let position_ms =
                            resp.get("position_ms").and_then(Value::as_u64).unwrap_or(0);
                        return Ok(resonance_protocol::RendererClockSample {
                            status,
                            position_ms,
                            output_buffer_delay_ms: self.position_reporting_lead_ms(),
                            sampled_at: t0 + elapsed / 2,
                            rtt_ms: elapsed.as_millis().min(5_000) as u32,
                        });
                    }
                }
                Err(ResonanceError::Plugin(ref msg)) if is_unsupported_rpc_error(msg) => {
                    if let Ok(mut guard) = self.live_state.lock() {
                        guard.supports_poll_clock = false;
                    }
                }
                Err(e) => return Err(e),
            }
        }
        let t0 = std::time::Instant::now();
        let snap = self.poll_state().await?;
        let elapsed = t0.elapsed();
        Ok(resonance_protocol::RendererClockSample {
            status: snap.status,
            position_ms: snap.position_ms,
            output_buffer_delay_ms: self.position_reporting_lead_ms(),
            sampled_at: t0 + elapsed / 2,
            rtt_ms: elapsed.as_millis().min(5_000) as u32,
        })
    }
}

fn is_unsupported_rpc_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("unsupported") || lower.contains("unknown op")
}

fn parse_source_tracks(val: Option<&Value>) -> Vec<PluginSourceTrack> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let external_id = item
            .get("external_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Untitled")
            .to_string();
        if external_id.is_empty() {
            continue;
        }
        let codec_str = item
            .get("codec")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let codec = AudioCodec::from_db_str(&codec_str.to_ascii_lowercase());
        out.push(PluginSourceTrack {
            external_id,
            title,
            artist: item
                .get("artist")
                .and_then(Value::as_str)
                .unwrap_or("Unknown Artist")
                .to_string(),
            album: item
                .get("album")
                .and_then(Value::as_str)
                .unwrap_or("Unknown Album")
                .to_string(),
            track_number: item
                .get("track_number")
                .and_then(Value::as_u64)
                .map(|v| v as u32),
            disc_number: item
                .get("disc_number")
                .and_then(Value::as_u64)
                .map(|v| v as u32),
            duration_ms: item.get("duration_ms").and_then(Value::as_u64).unwrap_or(0),
            year: item.get("year").and_then(Value::as_i64).map(|v| v as i32),
            genre: item.get("genre").and_then(Value::as_str).map(ToString::to_string),
            codec,
            sample_rate: item
                .get("sample_rate")
                .and_then(Value::as_u64)
                .unwrap_or(44_100) as u32,
            bit_depth: item.get("bit_depth").and_then(Value::as_u64).unwrap_or(16) as u8,
            channels: item.get("channels").and_then(Value::as_u64).unwrap_or(2) as u8,
            file_size_bytes: item
                .get("file_size_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            artwork_url: item
                .get("artwork_url")
                .and_then(Value::as_str)
                .map(ToString::to_string),
        });
    }
    out
}

fn is_disallowed_lossless_mime(mime: &str, expected_codec: AudioCodec) -> bool {
    if matches!(
        mime,
        "audio/mpeg"
            | "audio/mp3"
            | "audio/ogg"
            | "audio/vorbis"
            | "audio/opus"
            | "audio/aac"
            | "audio/aacp"
            | "audio/mp4a-latm"
            | "audio/webm"
            | "application/vnd.apple.mpegurl"
            | "application/x-mpegurl"
            | "audio/mpegurl"
            | "text/html"
            | "text/plain"
    ) {
        return true;
    }
    if matches!(mime, "audio/mp4" | "audio/m4a" | "audio/x-m4a")
        && expected_codec != AudioCodec::Alac
    {
        return true;
    }
    false
}

fn verify_fetched_plugin_audio_file(
    track: &Track,
    content_type: &str,
    named: &tempfile::NamedTempFile,
) -> Result<()> {
    use std::io::Read;

    if !track.codec.is_lossless() {
        return Ok(());
    }
    let mut header_file = named.reopen().map_err(ResonanceError::from)?;
    let mut header_buf = [0u8; 16];
    let header_len = header_file.read(&mut header_buf).unwrap_or(0);
    let bytes = &header_buf[..header_len];

    if bytes.starts_with(b"#EXTM3U")
        || bytes.starts_with(b"<!DOCTYPE")
        || bytes.starts_with(b"<html")
        || bytes.starts_with(b"<HTML")
    {
        return Err(ResonanceError::BitPerfectBlocked(
            "Upstream server returned a playlist or HTML document instead of lossless audio".into(),
        ));
    }
    if bytes.len() >= 4 && &bytes[..4] == b"\x1A\x45\xDF\xA3" {
        return Err(ResonanceError::BitPerfectBlocked(
            "Upstream server returned WebM/Matroska stream for lossless track; refusing playback"
                .into(),
        ));
    }
    if bytes.len() >= 2 && bytes[0] == 0xFF && matches!(bytes[1] & 0xF6, 0xF0 | 0xF2) {
        let is_adts_or_mp3 = matches!(bytes[1], 0xF1 | 0xF9 | 0xFB | 0xF3 | 0xF2 | 0xFA);
        if is_adts_or_mp3 {
            return Err(ResonanceError::BitPerfectBlocked(
                "Upstream server returned raw MP3/ADTS-AAC audio for lossless track; refusing playback".into(),
            ));
        }
    }

    let hint_codec = match content_type {
        "audio/flac" | "audio/x-flac" => AudioCodec::Flac,
        "audio/wav" | "audio/x-wav" | "audio/wave" => AudioCodec::Wav,
        "audio/aiff" | "audio/x-aiff" => AudioCodec::Aiff,
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => AudioCodec::Alac,
        "audio/mpeg" | "audio/mp3" => AudioCodec::Mp3,
        "audio/ogg" | "audio/vorbis" => AudioCodec::OggVorbis,
        _ => track.codec,
    };

    let probe_file = named.reopen().map_err(ResonanceError::from)?;
    if let Ok(dec) = resonance_audio::decoder::BitPerfectDecoder::open_media_source(
        Box::new(probe_file),
        Some(hint_codec.file_extension()),
        hint_codec,
        "plugin-verify",
    ) {
        if !dec.is_bit_exact_integer_source() {
            return Err(ResonanceError::BitPerfectBlocked(format!(
                "Upstream server returned {} ({}-bit) instead of lossless integer {} audio; refusing playback",
                dec.spec.codec.display_name(),
                dec.spec.bit_depth,
                track.codec.display_name(),
            )));
        }
        if track.sample_rate > 0
            && dec.spec.sample_rate > 0
            && dec.spec.sample_rate != track.sample_rate
        {
            return Err(ResonanceError::BitPerfectBlocked(format!(
                "Upstream server resampled track from {} Hz to {} Hz; refusing playback",
                track.sample_rate,
                dec.spec.sample_rate,
            )));
        }
        if track.bit_depth > 0
            && dec.spec.bit_depth > 0
            && dec.spec.bit_depth < track.bit_depth
        {
            return Err(ResonanceError::BitPerfectBlocked(format!(
                "Upstream server truncated track from {}-bit to {}-bit; refusing playback",
                track.bit_depth,
                dec.spec.bit_depth,
            )));
        }
    }
    Ok(())
}

fn detect_image_mime_and_ext(
    content_type: Option<&str>,
    bytes: &[u8],
) -> Option<(&'static str, &'static str)> {
    if bytes.len() < 12 {
        return None;
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(("image/jpeg", "jpg"));
    }
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some(("image/png", "png"));
    }
    if bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        return Some(("image/webp", "webp"));
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some(("image/gif", "gif"));
    }
    if &bytes[4..8] == b"ftyp" {
        let box_end = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
        let end = if box_end >= 12 {
            box_end.min(bytes.len()).min(64)
        } else {
            bytes.len().min(64)
        };
        if &bytes[8..12] == b"avif"
            || &bytes[8..12] == b"avis"
            || (end >= 16
                && bytes[16..end]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|b| b == b"avif" || b == b"avis"))
        {
            return Some(("image/avif", "avif"));
        }
    }
    // Reject non-image payloads (e.g. Subsonic JSON/XML error envelopes with HTTP 200).
    let ct = content_type?
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match ct.as_str() {
        "image/jpeg" | "image/jpg" => Some(("image/jpeg", "jpg")),
        "image/png" => Some(("image/png", "png")),
        "image/webp" => Some(("image/webp", "webp")),
        "image/avif" => Some(("image/avif", "avif")),
        _ => None,
    }
}

#[cfg(test)]
mod plugin_renderer_timing_tests {
    use super::PluginRendererLiveState;
    use serde_json::json;

    #[test]
    fn test_plugin_renderer_timing_metadata_and_legacy_defaults() {
        // Legacy plugin omitting timing metadata keeps 1 s quantized defaults and no prepare.
        let legacy = PluginRendererLiveState::from_discover_item(&json!({
            "id": "old-dev",
            "name": "Legacy",
            "address": "192.168.1.10:8080"
        }));
        assert_eq!(legacy.position_resolution_ms, 1_000);
        assert_eq!(legacy.seek_resolution_ms, 1_000);
        assert_eq!(legacy.audio_latency_ms, 0);
        assert_eq!(legacy.position_reporting_lead_ms, 0);
        assert!(!legacy.supports_prepare);

        // AirPlay-style plugin declaring 10 ms resolution, 2000 ms RAOP buffer, and silent prepare.
        let mut airplay = PluginRendererLiveState::from_discover_item(&json!({
            "id": "airplay:aa",
            "audio_latency_ms": 2_000,
            "position_resolution_ms": 10,
            "seek_resolution_ms": 10,
            "position_reporting_lead_ms": 0,
            "supports_prepare": true
        }));
        assert_eq!(airplay.position_resolution_ms, 10);
        assert_eq!(airplay.seek_resolution_ms, 10);
        assert_eq!(airplay.audio_latency_ms, 2_000);
        assert!(airplay.supports_prepare);

        // Runtime RECORD header update overrides default Audio-Latency dynamically.
        airplay.apply_timing_json(&json!({ "audio_latency_ms": 2_250 }));
        assert_eq!(airplay.audio_latency_ms, 2_250);

        // Sonos-style quantized plugin declaring 200 ms reporting lead and silent prepare.
        let sonos = PluginRendererLiveState::from_discover_item(&json!({
            "id": "sonos:1",
            "position_resolution_ms": 1_000,
            "seek_resolution_ms": 1_000,
            "position_reporting_lead_ms": 200,
            "supports_prepare": true
        }));
        assert_eq!(sonos.position_resolution_ms, 1_000);
        assert_eq!(sonos.position_reporting_lead_ms, 200);
        assert!(sonos.supports_prepare);
    }

    #[test]
    fn test_is_unsupported_rpc_error_distinguishes_capability_from_transient_errors() {
        assert!(super::is_unsupported_rpc_error("unknown op 'clock'"));
        assert!(super::is_unsupported_rpc_error("Unsupported operation: list_playlists"));
        assert!(super::is_unsupported_rpc_error("op 'trigger_prepared_at' is UNSUPPORTED"));
        // Transient network/device failures must NOT permanently disable plugin capabilities
        assert!(!super::is_unsupported_rpc_error("connection refused"));
        assert!(!super::is_unsupported_rpc_error("request timed out after 5s"));
        assert!(!super::is_unsupported_rpc_error("HTTP 503 Service Unavailable"));
        assert!(!super::is_unsupported_rpc_error("device busy"));
    }

    #[test]
    fn test_resolve_plugin_renderer_dsp_url_prevents_duplicate_zone_id_and_encodes_query() {
        // Pre-routed group stream must keep the group's single zone_id without appending device_id.
        let group_url = "http://127.0.0.1:8765/stream/track/t1/dsp.wav?zone_id=group-living";
        let (pre_routed, group_zid, resolved) =
            super::resolve_plugin_renderer_dsp_url(group_url, "airplay:aa:bb");
        assert!(pre_routed);
        assert_eq!(group_zid.as_deref(), Some("group-living"));
        assert_eq!(resolved, group_url);
        assert_eq!(resolved.matches("zone_id=").count(), 1);

        // Standalone /lossless.wav must rewrite to /dsp.wav and percent-encode special characters.
        let standalone_url = "http://127.0.0.1:8765/stream/track/t1/lossless.wav";
        let (pre_routed_2, group_zid_2, resolved_2) =
            super::resolve_plugin_renderer_dsp_url(standalone_url, "airplay:aa:bb/room 1");
        assert!(!pre_routed_2);
        assert!(group_zid_2.is_none());
        let parsed = reqwest::Url::parse(&resolved_2).expect("valid resolved URL");
        assert_eq!(parsed.path(), "/stream/track/t1/dsp.wav");
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(
            pairs,
            vec![("zone_id".to_string(), "airplay:aa:bb/room 1".to_string())]
        );
    }

    #[tokio::test]
    async fn test_remote_track_cache_single_flight_lru_and_plugin_invalidation() {
        use super::{
            Arc, CachedRemoteTrack, MAX_CACHED_REMOTE_TRACKS, RemoteFetchPlan, RemoteTrackCache,
        };
        let cache = Arc::new(RemoteTrackCache::new());

        // 1. Single-flight coalescing: first caller leads, subsequent callers wait on watch channel.
        let key = "plugin://demo.src/track-1";
        let lead = cache.begin_fetch(key).await;
        let (lead_gen, tx) = match lead {
            RemoteFetchPlan::Lead { generation, tx } => (generation, tx),
            _ => panic!("expected first caller to lead"),
        };
        let mut waiters = Vec::new();
        for _ in 0..4 {
            match cache.begin_fetch(key).await {
                RemoteFetchPlan::Wait(mut rx) => {
                    waiters.push(tokio::spawn(async move {
                        let _ = rx.changed().await;
                        rx.borrow().clone()
                    }));
                }
                _ => panic!("expected concurrent callers to wait on in-flight fetch"),
            }
        }

        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), b"FLAC-test-payload").unwrap();
        let cached = CachedRemoteTrack {
            file: Arc::new(tmp),
            total_len: 17,
            label: "demo://track-1".into(),
        };
        cache
            .complete_lead(key, "demo.src", lead_gen, tx, Ok(cached.clone()))
            .await
            .unwrap();

        for w in waiters {
            let res = w.await.unwrap().expect("waiter should receive result");
            let hit = match res {
                Ok(h) => h,
                Err(_) => panic!("waiter should receive Ok CachedRemoteTrack"),
            };
            assert_eq!(hit.total_len, 17);
            assert_eq!(hit.label, "demo://track-1");
        }

        // Subsequent call hits cache directly.
        assert!(matches!(cache.begin_fetch(key).await, RemoteFetchPlan::Hit(_)));

        // 2. LRU eviction when exceeding MAX_CACHED_REMOTE_TRACKS (4).
        for idx in 2..=6 {
            let k = format!("plugin://demo.src/track-{idx}");
            if let RemoteFetchPlan::Lead { generation, tx } = cache.begin_fetch(&k).await {
                let tf = tempfile::NamedTempFile::new().unwrap();
                std::fs::write(tf.path(), b"abc").unwrap();
                cache
                    .complete_lead(
                        &k,
                        "demo.src",
                        generation,
                        tx,
                        Ok(CachedRemoteTrack {
                            file: Arc::new(tf),
                            total_len: 3,
                            label: format!("demo://track-{idx}"),
                        }),
                    )
                    .await
                    .unwrap();
            }
        }
        assert_eq!(
            cache.state.lock().await.entries.len(),
            MAX_CACHED_REMOTE_TRACKS,
            "cache must evict oldest entries down to MAX_CACHED_REMOTE_TRACKS"
        );
        assert!(
            !cache.state.lock().await.entries.contains_key(key),
            "oldest track-1 entry should have been evicted"
        );

        // 3. Plugin-scoped invalidation removes only that plugin's entries and bumps generation.
        let other_key = "plugin://other.src/track-9";
        if let RemoteFetchPlan::Lead { generation, tx } = cache.begin_fetch(other_key).await {
            let tf = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(tf.path(), b"xyz").unwrap();
            cache
                .complete_lead(
                    other_key,
                    "other.src",
                    generation,
                    tx,
                    Ok(CachedRemoteTrack {
                        file: Arc::new(tf),
                        total_len: 3,
                        label: "other://track-9".into(),
                    }),
                )
                .await
                .unwrap();
        }
        cache.invalidate_plugin("demo.src").await;
        let st = cache.state.lock().await;
        assert_eq!(st.entries.len(), 1);
        assert!(st.entries.contains_key(other_key));
    }

    #[tokio::test]
    async fn test_bounded_blob_cache_eviction_and_lazy_sqlite_reload() {
        use super::{Arc, BoundedBlobCache, MAX_BLOB_CACHE_BYTES};
        let db = resonance_db::Database::connect_in_memory().await.unwrap();
        db.upsert_plugin_blob("scope-a", "ir-1", "ir1.wav", &[1u8; 32])
            .await
            .unwrap();
        let cache = Arc::new(BoundedBlobCache::new(
            db,
            tokio::runtime::Handle::current(),
        ));

        // 1. LRU eviction keeps total_bytes <= MAX_BLOB_CACHE_BYTES (64 MiB).
        let chunk_size = 24 * 1024 * 1024;
        cache.insert("s1".into(), "b1".into(), vec![1u8; chunk_size]);
        cache.insert("s1".into(), "b2".into(), vec![2u8; chunk_size]);
        cache.insert("s1".into(), "b3".into(), vec![3u8; chunk_size]);
        assert!(
            cache.total_bytes() <= MAX_BLOB_CACHE_BYTES,
            "blob cache must stay within 64 MiB budget (got {})",
            cache.total_bytes()
        );
        assert!(cache.get_cached("s1", "s1", "b1").is_none());
        assert!(cache.get_cached("s1", "s1", "b2").is_some());
        assert!(cache.get_cached("s1", "s1", "b3").is_some());

        // 2. Lazy reload on cache miss succeeds from a non-Tokio audio/worker OS thread.
        cache.clear();
        assert!(cache.get_cached("scope-a", "scope-a", "ir-1").is_none());
        let cache_bg = Arc::clone(&cache);
        let reloaded = tokio::task::spawn_blocking(move || {
            std::thread::spawn(move || cache_bg.get_or_load("scope-a", "scope-a", "ir-1"))
                .join()
                .unwrap()
        })
        .await
        .unwrap()
        .expect("non-Tokio thread should lazily reload blob from SQLite");
        assert_eq!(reloaded.as_slice(), &[1u8; 32]);
        assert!(cache.get_cached("scope-a", "scope-a", "ir-1").is_some());
    }
}

