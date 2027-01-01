use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::bit_perfect::DspTelemetry;
use crate::error::{ResonanceError, Result};
use crate::library::AudioCodec;

/// Current Resonance sandboxed Plugin ABI version.
pub const PLUGIN_ABI_VERSION: u32 = 1;

/// Hard security ceiling on per-plugin sandbox memory (MiB).
pub const MAX_PLUGIN_MEMORY_CEILING_MB: u32 = 64;
/// Minimum valid per-plugin sandbox memory limit (MiB).
pub const MIN_PLUGIN_MEMORY_MB: u32 = 4;
/// Maximum allowed size of a single binary blob uploaded for a plugin/DSP instance (16 MiB).
pub const MAX_PLUGIN_BLOB_BYTES: usize = 16 * 1024 * 1024;

/// Functional capabilities a sandboxed Resonance plugin may implement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginCapability {
    /// Real-time PCM audio processing (e.g. software volume, headphone crossfeed, EQ, room DSP).
    /// Always marks the signal path as modified (non-bit-perfect).
    AudioDsp,
    /// External music library / lossless streaming source (e.g. Qobuz, TIDAL, Apple Music, Spotify).
    MusicSource,
    /// Custom network playback / renderer output protocol.
    RendererProtocol,
    /// Additional lyrics, biography, editorial content, and gallery image provider.
    MetadataProvider,
    /// External music discovery source (e.g. Mastodon `#NowPlaying`, charts, radio feeds).
    DiscoverProvider,
    /// Passive playback lifecycle observer / scrobbler (e.g. Last.fm, ListenBrainz, webhooks).
    PlaybackObserver,
}

impl PluginCapability {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::AudioDsp => "Audio DSP",
            Self::MusicSource => "Music Source",
            Self::RendererProtocol => "Renderer Protocol",
            Self::MetadataProvider => "Metadata Provider",
            Self::DiscoverProvider => "Discover Provider",
            Self::PlaybackObserver => "Playback Observer",
        }
    }
}

/// Isolated execution runtime for a plugin package.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginRuntimeKind {
    /// Portable WebAssembly module running inside a memory-safe, fuel-metered sandbox.
    #[default]
    Wasm,
}

/// Input control type for declarative plugin settings rendered automatically by clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginSettingKind {
    Number,
    Boolean,
    String,
    Select,
    Secret,
    /// Uploaded binary file (for example a `.wav` impulse response or FIR filter coefficient table).
    File,
}

/// Selectable option for `PluginSettingKind::Select`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSettingOption {
    pub value: String,
    pub label: String,
}

/// Numeric control scaling hint for sliders and frequency/Q inputs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginNumberScale {
    #[default]
    Linear,
    Logarithmic,
}

/// Declarative schema for a single user-configurable plugin setting.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginSettingSchema {
    pub key: String,
    pub label: String,
    #[serde(default)]
    pub description: Option<String>,
    pub kind: PluginSettingKind,
    #[serde(default)]
    pub default: Value,
    #[serde(default)]
    pub min: Option<f64>,
    #[serde(default)]
    pub max: Option<f64>,
    #[serde(default)]
    pub step: Option<f64>,
    #[serde(default)]
    pub unit: Option<String>,
    #[serde(default)]
    pub scale: PluginNumberScale,
    #[serde(default)]
    pub options: Vec<PluginSettingOption>,
}

// -----------------------------------------------------------------------------
// Declarative Plugin UI & Interactive Curve Canvas Schema
// -----------------------------------------------------------------------------

/// Visual tone for declarative `Text` helper blocks inside a plugin UI.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginUiTone {
    #[default]
    Muted,
    Info,
    Warning,
}

/// Visual button prominence for declarative plugin UI actions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginUiActionStyle {
    #[default]
    Secondary,
    Primary,
    Danger,
}

/// Binds a draggable handle on a `CurvePlot` canvas to plugin setting keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCurveHandleBinding {
    pub id: String,
    pub label: String,
    /// Hex color string (e.g. `"#38BDF8"`).
    pub color: String,
    /// Setting key updated when dragging horizontally (e.g. `"b1_freq"`).
    pub x_key: String,
    /// Setting key updated when dragging vertically (e.g. `"b1_gain"`).
    pub y_key: String,
    /// Optional setting key updated by mouse wheel or Q adjustment (e.g. `"b1_q"`).
    #[serde(default)]
    pub z_key: Option<String>,
    /// Optional boolean setting key controlling whether this handle is active (e.g. `"b1_enabled"`).
    #[serde(default)]
    pub enabled_key: Option<String>,
}

/// Declarative action button dispatched into the sandbox via `res_ui_action`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginUiAction {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub style: PluginUiActionStyle,
    /// When true, the GUI presents an inline text field (e.g. paste AutoEQ/REW preset text)
    /// and passes its content as `input_text` to `res_ui_action`.
    #[serde(default)]
    pub accepts_text_input: bool,
    #[serde(default)]
    pub input_placeholder: Option<String>,
}

/// Column header definition for a compact declarative `Table`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginUiTableColumn {
    pub label: String,
    #[serde(default)]
    pub width_weight: Option<f32>,
}

/// One row in a compact declarative `Table` (e.g. one parametric EQ band).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginUiTableRow {
    pub label: String,
    #[serde(default)]
    pub color: Option<String>,
    /// Ordered setting keys corresponding to the table columns after the row label.
    pub setting_keys: Vec<String>,
}

/// Declarative UI element rendered natively by Resonance GUI (and third-party clients)
/// without ever running untrusted UI code outside the WebAssembly sandbox.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PluginUiElement {
    /// Interactive GPU-rendered XY curve plot (such as a log-frequency EQ response graph)
    /// evaluated inside the plugin sandbox via `res_ui_evaluate`.
    CurvePlot {
        id: String,
        label: String,
        x_min: f64,
        x_max: f64,
        #[serde(default)]
        x_unit: String,
        #[serde(default)]
        x_log: bool,
        y_min: f64,
        y_max: f64,
        #[serde(default)]
        y_unit: String,
        #[serde(default)]
        height_px: Option<u32>,
        #[serde(default = "default_true")]
        show_zero_line: bool,
        #[serde(default)]
        handles: Vec<PluginCurveHandleBinding>,
    },
    /// Row of plugin-defined quick action buttons (e.g. Flatten, Auto Headroom, Import AutoEQ).
    ActionBar { actions: Vec<PluginUiAction> },
    /// Grouped (optionally collapsible) container of child UI elements.
    Section {
        title: String,
        #[serde(default)]
        description: Option<String>,
        #[serde(default)]
        collapsible: bool,
        #[serde(default)]
        default_collapsed: bool,
        #[serde(default)]
        elements: Vec<PluginUiElement>,
    },
    /// Compact horizontal row of settings.
    Row { setting_keys: Vec<String> },
    /// Compact tabular editor (ideal for multi-band parametric EQ, crossovers, or matrix mixers).
    Table {
        #[serde(default)]
        title: Option<String>,
        columns: Vec<PluginUiTableColumn>,
        rows: Vec<PluginUiTableRow>,
    },
    /// Smooth continuous linear or logarithmic slider for a `number` setting.
    Slider { setting_key: String },
    /// Standard schema-driven control for a single setting key.
    Setting { setting_key: String },
    /// Informational note or tip inside the plugin UI.
    Text {
        content: String,
        #[serde(default)]
        tone: PluginUiTone,
    },
}

/// Optional declarative UI layout declared in `manifest.toml` under `[ui]`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PluginUiSchema {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub elements: Vec<PluginUiElement>,
}

/// Explicit capability permissions declared by a plugin in `manifest.toml`.
///
/// Plugins start with **zero ambient authority**: no filesystem access, no environment variables,
/// and no network access unless explicitly granted below and enforced by the host sandbox.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginPermissions {
    /// Hostnames the plugin is allowed to contact over HTTP/HTTPS (exact host or `*.domain.tld`).
    /// Strictly forbidden for pure `audio_dsp` plugins.
    pub allowed_hosts: Vec<String>,
    /// Allow contacting private LAN devices (required for `renderer_protocol` plugins).
    pub allow_lan: bool,
    /// Allow isolated per-plugin key-value storage inside Resonance's database (max 1 MiB).
    pub kv_storage: bool,
}

/// Optional resource limit requests inside `manifest.toml` (always clamped to host ceilings).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginResourceLimits {
    pub max_memory_mb: Option<u32>,
    pub max_fuel_per_call: Option<u64>,
}

fn default_plugin_entry() -> String {
    "plugin.wasm".to_string()
}

/// Complete manifest stored inside `manifest.toml` of a `.rplugin` archive.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub api_version: u32,
    pub author: String,
    pub description: String,
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default)]
    pub homepage: Option<String>,
    #[serde(default)]
    pub runtime: PluginRuntimeKind,
    #[serde(default = "default_plugin_entry")]
    pub entry: String,
    pub capabilities: Vec<PluginCapability>,
    /// True if enabling this plugin modifies PCM samples or prevents bit-perfect pass-through.
    /// Note: The host always forces this to `true` for any plugin with `audio_dsp` capability.
    #[serde(default)]
    pub affects_bit_perfect: bool,
    #[serde(default)]
    pub permissions: PluginPermissions,
    #[serde(default)]
    pub limits: PluginResourceLimits,
    #[serde(default)]
    pub settings: Vec<PluginSettingSchema>,
    /// Optional declarative rich UI schema (curves, sliders, tables, action bars).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui: Option<PluginUiSchema>,
}

impl PluginManifest {
    /// Non-spoofable bit-perfect impact determination.
    /// Any `audio_dsp` plugin always affects bit-perfect playback regardless of manifest flag.
    pub fn effective_affects_bit_perfect(&self) -> bool {
        self.affects_bit_perfect || self.capabilities.contains(&PluginCapability::AudioDsp)
    }

    /// True if this plugin declares only `audio_dsp` capability.
    pub fn is_pure_dsp(&self) -> bool {
        self.capabilities.len() == 1 && self.capabilities[0] == PluginCapability::AudioDsp
    }

    /// Strict schema and security validation before installing or loading a plugin package.
    pub fn validate(&self) -> Result<()> {
        if self.api_version != PLUGIN_ABI_VERSION {
            return Err(ResonanceError::Plugin(format!(
                "unsupported plugin api_version {} (host supports v{})",
                self.api_version, PLUGIN_ABI_VERSION
            )));
        }
        let id = self.id.as_str();
        if id != id.trim()
            || id.len() < 3
            || id.len() > 96
            || !id
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '-' | '_'))
            || !id.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
            || !id.chars().last().is_some_and(|c| c.is_ascii_alphanumeric())
            || id.contains("..")
        {
            return Err(ResonanceError::Plugin(format!(
                "invalid plugin id '{}': must be 3-96 lowercase ASCII [a-z0-9._-]",
                self.id
            )));
        }
        if self.name.trim().is_empty() {
            return Err(ResonanceError::Plugin("plugin name cannot be empty".into()));
        }
        if self.version.trim().is_empty() {
            return Err(ResonanceError::Plugin(
                "plugin version cannot be empty".into(),
            ));
        }
        if self.author.trim().is_empty() {
            return Err(ResonanceError::Plugin(
                "plugin author cannot be empty".into(),
            ));
        }
        if self.capabilities.is_empty() {
            return Err(ResonanceError::Plugin(
                "plugin must declare at least one capability".into(),
            ));
        }
        if self.entry.is_empty()
            || self.entry.contains("..")
            || self.entry.starts_with('/')
            || self.entry.starts_with('\\')
        {
            return Err(ResonanceError::Plugin(format!(
                "invalid plugin entry path '{}'",
                self.entry
            )));
        }
        // Security isolation invariant: pure DSP plugins must remain offline.
        if self.is_pure_dsp()
            && (!self.permissions.allowed_hosts.is_empty() || self.permissions.allow_lan)
        {
            return Err(ResonanceError::Plugin(
                "audio_dsp plugins cannot request network permissions (allowed_hosts or allow_lan)"
                    .into(),
            ));
        }
        for host in &self.permissions.allowed_hosts {
            let trimmed = host.trim();
            let normalized = trimmed.trim_end_matches('.').to_ascii_lowercase();
            let invalid_wildcard = trimmed.strip_prefix("*.").is_some_and(|suffix| {
                suffix.is_empty()
                    || suffix.starts_with('.')
                    || suffix.ends_with('.')
                    || suffix.contains('*')
                    || !suffix.contains('.')
            });
            let stray_wildcard = !trimmed.starts_with("*.") && trimmed.contains('*');
            let is_metadata = matches!(
                normalized.as_str(),
                "169.254.169.254"
                    | "100.100.100.200"
                    | "metadata"
                    | "metadata.goog"
                    | "metadata.google.internal"
            ) || normalized.ends_with(".metadata.google.internal")
                || normalized.ends_with(".metadata.goog");
            if trimmed.is_empty()
                || trimmed.ends_with('.')
                || trimmed == "*"
                || trimmed == "*.*"
                || invalid_wildcard
                || stray_wildcard
                || is_metadata
                || trimmed.contains('/')
                || trimmed.contains(':')
                || trimmed.contains(' ')
            {
                return Err(ResonanceError::Plugin(format!(
                    "invalid allowed_hosts pattern '{}': specify exact hostnames or '*.domain.tld'",
                    host
                )));
            }
        }
        // Validate setting keys are unique and safe
        let mut seen_keys = std::collections::HashSet::new();
        for s in &self.settings {
            if s.key.trim().is_empty()
                || !s
                    .key
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
            {
                return Err(ResonanceError::Plugin(format!(
                    "invalid setting key '{}'",
                    s.key
                )));
            }
            if !seen_keys.insert(s.key.clone()) {
                return Err(ResonanceError::Plugin(format!(
                    "duplicate setting key '{}' in manifest",
                    s.key
                )));
            }
        }
        Ok(())
    }
}

/// Live operational status of an installed plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginStatus {
    Disabled,
    Active,
    Faulted,
}

/// Public representation of an installed plugin returned by REST API and WebSocket events.
///
/// Secret setting values are never returned in plaintext; their keys appear in
/// `configured_secrets` while their values are omitted from `settings`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    pub api_version: u32,
    pub author: String,
    pub description: String,
    pub license: Option<String>,
    pub homepage: Option<String>,
    pub runtime: PluginRuntimeKind,
    pub capabilities: Vec<PluginCapability>,
    pub affects_bit_perfect: bool,
    pub permissions: PluginPermissions,
    pub settings_schema: Vec<PluginSettingSchema>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui: Option<PluginUiSchema>,
    pub settings: Map<String, Value>,
    pub configured_secrets: Vec<String>,
    pub enabled: bool,
    pub status: PluginStatus,
    pub priority: i32,
    pub digest_blake3: String,
    pub installed_at: i64,
    pub fault_count: u32,
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_status: Option<PluginSourceSyncStatus>,
}

/// Summary of the Plugin Manager and global Bit-Perfect Mode state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginManagerStatus {
    /// When true, all signal-modifying plugins are locked off to preserve bit-perfect output.
    pub strict_bit_perfect_mode: bool,
    /// True when zero signal-modifying plugins are currently active.
    pub signal_path_bit_perfect: bool,
    /// Names of currently active plugins that modify the audio signal path.
    pub active_bit_perfect_blocking_plugins: Vec<String>,
    pub plugins: Vec<PluginInfo>,
}

/// Install a `.rplugin` package either from a local file path or base64-encoded archive upload.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InstallPluginRequest {
    #[serde(default)]
    pub file_path: Option<String>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub archive_base64: Option<String>,
    #[serde(default)]
    pub enable: bool,
}

/// Optional options when enabling a plugin.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EnablePluginRequest {
    /// Set `true` to acknowledge disabling strict bit-perfect mode when enabling a DSP plugin.
    #[serde(default)]
    pub allow_non_bit_perfect: bool,
}

/// Update configuration settings (and optional DSP chain priority) for an installed plugin.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdatePluginSettingsRequest {
    #[serde(default)]
    pub settings: Map<String, Value>,
    #[serde(default)]
    pub priority: Option<i32>,
}

/// Toggle global Bit-Perfect Mode.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BitPerfectModeRequest {
    pub enabled: bool,
}

/// Result of toggling global Bit-Perfect Mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BitPerfectModeResponse {
    pub strict_bit_perfect_mode: bool,
    pub disabled_plugin_ids: Vec<String>,
    pub disabled_plugin_names: Vec<String>,
}

/// Result of testing connectivity / authentication on a `music_source` plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSourceTestResult {
    pub ok: bool,
    pub message: String,
    pub account: Option<String>,
}

/// How a `music_source` plugin catalog sync updates Resonance's database.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginSourceSyncMode {
    /// Add tracks not already present in the server database without rewriting or removing existing ones.
    #[default]
    Incremental,
    /// Re-import all tracks from the source, update existing metadata, and remove tracks no longer present on the source.
    Full,
}

/// Lifecycle state of a `music_source` plugin catalog sync job.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginSourceSyncState {
    #[default]
    Idle,
    Running,
    Stopping,
    Completed,
    Cancelled,
    Failed,
}

impl PluginSourceSyncState {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Running | Self::Stopping)
    }
}

/// Request options when starting a `music_source` plugin catalog sync.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSourceSyncRequest {
    #[serde(default)]
    pub mode: PluginSourceSyncMode,
}

/// Summary returned after syncing catalog tracks from a `music_source` plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSourceSyncReport {
    pub plugin_id: String,
    pub plugin_name: String,
    #[serde(default)]
    pub mode: PluginSourceSyncMode,
    pub synced_tracks: usize,
    #[serde(default)]
    pub new_tracks: usize,
    #[serde(default)]
    pub updated_tracks: usize,
    #[serde(default)]
    pub skipped_tracks: usize,
    #[serde(default)]
    pub removed_tracks: usize,
    pub synced_albums: usize,
    pub synced_artists: usize,
    pub duration_ms: u64,
    #[serde(default)]
    pub cancelled: bool,
    pub errors: Vec<String>,
}

/// Live progress and outcome snapshot for a `music_source` plugin catalog sync job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSourceSyncStatus {
    pub plugin_id: String,
    pub plugin_name: String,
    pub state: PluginSourceSyncState,
    pub mode: PluginSourceSyncMode,
    pub pages_fetched: usize,
    pub tracks_scanned: usize,
    pub new_tracks: usize,
    pub updated_tracks: usize,
    pub skipped_tracks: usize,
    pub removed_tracks: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_item: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_report: Option<PluginSourceSyncReport>,
}

impl PluginSourceSyncStatus {
    pub fn idle(plugin_id: impl Into<String>, plugin_name: impl Into<String>) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            plugin_name: plugin_name.into(),
            state: PluginSourceSyncState::Idle,
            mode: PluginSourceSyncMode::Incremental,
            pages_fetched: 0,
            tracks_scanned: 0,
            new_tracks: 0,
            updated_tracks: 0,
            skipped_tracks: 0,
            removed_tracks: 0,
            current_item: None,
            started_at: None,
            finished_at: None,
            elapsed_ms: 0,
            last_error: None,
            last_report: None,
        }
    }
}

/// Track item returned by a `music_source` plugin search or catalog listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSourceTrack {
    pub external_id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    #[serde(default)]
    pub track_number: Option<u32>,
    #[serde(default)]
    pub disc_number: Option<u32>,
    pub duration_ms: u64,
    #[serde(default)]
    pub year: Option<i32>,
    #[serde(default)]
    pub genre: Option<String>,
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub bit_depth: u8,
    pub channels: u8,
    #[serde(default)]
    pub file_size_bytes: u64,
    #[serde(default)]
    pub artwork_url: Option<String>,
}

/// Search response returned by a `music_source` plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSourceSearchResult {
    pub plugin_id: String,
    pub query: String,
    pub tracks: Vec<PluginSourceTrack>,
}

/// Structured URI identifying a track provided by a `music_source` plugin:
/// `plugin://<plugin_id>/<external_track_id>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginTrackUri {
    pub plugin_id: String,
    pub external_track_id: String,
}

impl PluginTrackUri {
    pub const PREFIX: &'static str = "plugin://";

    pub fn is_plugin_uri(path: &str) -> bool {
        path.starts_with(Self::PREFIX)
    }

    pub fn build(plugin_id: &str, external_track_id: &str) -> String {
        format!("{}{plugin_id}/{external_track_id}", Self::PREFIX)
    }

    pub fn parse(uri: &str) -> Option<Self> {
        let rest = uri.strip_prefix(Self::PREFIX)?;
        let (plugin_id, external_track_id) = rest.split_once('/')?;
        if plugin_id.is_empty() || external_track_id.is_empty() {
            return None;
        }
        Some(Self {
            plugin_id: plugin_id.to_string(),
            external_track_id: external_track_id.to_string(),
        })
    }
}

fn default_true() -> bool {
    true
}

/// Metadata for an uploaded binary file (e.g. a `.wav` impulse response) attached to a DSP instance or plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginBlobInfo {
    pub key: String,
    pub filename: String,
    pub byte_len: usize,
    pub updated_at: i64,
}

/// One configured DSP filter instance inside a specific zone's DSP chain.
///
/// Multiple instances of the same plugin (for example two EQ stages or separate room/headphone
/// convolution stages) may coexist in a single zone with independent labels, enable/disable
/// switches, settings, and uploaded binary files.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ZoneDspInstanceInfo {
    pub instance_id: String,
    pub zone_id: String,
    pub plugin_id: String,
    pub plugin_name: String,
    pub label: String,
    pub enabled: bool,
    pub position: usize,
    pub settings_schema: Vec<PluginSettingSchema>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui: Option<PluginUiSchema>,
    pub settings: Map<String, Value>,
    pub configured_secrets: Vec<String>,
    pub uploaded_blobs: Vec<PluginBlobInfo>,
    pub status: PluginStatus,
    pub fault_count: u32,
    pub last_error: Option<String>,
}

/// Complete per-zone DSP chain state, bit-perfect flag, and live engine telemetry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ZoneDspChainStatus {
    pub zone_id: String,
    /// When true, all DSP instances in this zone are bypassed for bit-perfect playback.
    pub bit_perfect_mode: bool,
    /// True when this zone's effective signal path is bit-perfect (global strict mode on,
    /// zone bit-perfect mode on, or zero active DSP stages in this zone).
    pub signal_path_bit_perfect: bool,
    /// Ordered DSP filter instances belonging to this zone.
    pub instances: Vec<ZoneDspInstanceInfo>,
    /// Live DSP engine telemetry for this zone while active, or `None` when idle/bit-perfect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<DspTelemetry>,
}

/// Add a new DSP plugin filter instance to a specific zone's DSP chain.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AddZoneDspInstanceRequest {
    pub plugin_id: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub settings: Map<String, Value>,
    /// Set true to acknowledge turning off Bit-Perfect Mode for this zone when adding an enabled DSP stage.
    #[serde(default)]
    pub allow_non_bit_perfect: bool,
}

/// Update label, enabled toggle, or settings on a single zone DSP filter instance.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateZoneDspInstanceRequest {
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub settings: Option<Map<String, Value>>,
    /// Set true to acknowledge turning off Bit-Perfect Mode for this zone when enabling a DSP stage.
    #[serde(default)]
    pub allow_non_bit_perfect: bool,
}

/// Reorder all DSP filter instances within a zone's chain.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReorderZoneDspRequest {
    pub instance_ids: Vec<String>,
}

/// Upload a binary file (such as a `.wav` impulse response) for a `file`-kind setting key.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UploadPluginBlobRequest {
    /// Original filename (e.g. `"room_correction_48k.wav"`).
    pub filename: String,
    /// Standard base64-encoded binary file bytes (up to 16 MiB decoded).
    pub data_base64: String,
}

// -----------------------------------------------------------------------------
// Live Curve Evaluation & Declarative Action DTOs
// -----------------------------------------------------------------------------

/// Single plotted polyline curve returned by a plugin's sandboxed `res_ui_evaluate` callback.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginCurveSeries {
    pub id: String,
    pub label: String,
    pub color: String,
    #[serde(default = "default_stroke_width")]
    pub stroke_width: f32,
    #[serde(default)]
    pub dashed: bool,
    #[serde(default)]
    pub fill_opacity: f32,
    /// Ordered `[x, y]` coordinate pairs (e.g. `[freq_hz, gain_db]`).
    pub points: Vec<[f64; 2]>,
}

fn default_stroke_width() -> f32 {
    2.0
}

/// Evaluated position of a draggable control handle on a `CurvePlot`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginCurveHandlePoint {
    pub id: String,
    pub label: String,
    pub color: String,
    pub x: f64,
    pub y: f64,
    #[serde(default)]
    pub z: Option<f64>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// Complete evaluated plot payload for one `CurvePlot` widget.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginUiCurveData {
    pub plot_id: String,
    #[serde(default)]
    pub curves: Vec<PluginCurveSeries>,
    #[serde(default)]
    pub handles: Vec<PluginCurveHandlePoint>,
    #[serde(default)]
    pub summary_badges: Vec<String>,
}

/// Request to evaluate declarative UI curves inside the plugin sandbox.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginUiEvaluateRequest {
    /// Optional unsaved preview settings override (e.g. while dragging a handle); uses persisted settings if `None`.
    #[serde(default)]
    pub settings: Option<Map<String, Value>>,
    /// Sample rate in Hz used to evaluate frequency response (defaults to `48000`).
    #[serde(default)]
    pub sample_rate: Option<u32>,
}

/// Response containing all evaluated plot curves for a plugin or zone DSP instance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginUiEvaluateResponse {
    pub plugin_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zone_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    pub plots: Vec<PluginUiCurveData>,
}

/// Request to execute a plugin-declared UI action inside the sandbox (`res_ui_action`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginUiActionRequest {
    pub action_id: String,
    #[serde(default)]
    pub input_text: Option<String>,
}

/// Response from executing a plugin-declared UI action.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginUiActionResponse {
    pub ok: bool,
    pub message: String,
    #[serde(default)]
    pub updated_settings: Map<String, Value>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_manifest_forces_affects_bit_perfect_for_dsp_and_blocks_network() {
        let mut m = PluginManifest {
            id: "org.example.dsp".into(),
            name: "Example DSP".into(),
            version: "1.0.0".into(),
            api_version: PLUGIN_ABI_VERSION,
            author: "Tester".into(),
            description: "DSP".into(),
            license: Some("MIT".into()),
            homepage: None,
            runtime: PluginRuntimeKind::Wasm,
            entry: "plugin.wasm".into(),
            capabilities: vec![PluginCapability::AudioDsp],
            affects_bit_perfect: false, // maliciously claims false
            permissions: PluginPermissions::default(),
            limits: PluginResourceLimits::default(),
            settings: vec![],
            ui: None,
        };
        assert!(m.validate().is_ok());
        // Host always overrides bit-perfect impact for AudioDsp
        assert!(m.effective_affects_bit_perfect());

        // Pure DSP requesting network hosts must be rejected
        m.permissions.allowed_hosts = vec!["evil.example.com".into()];
        assert!(m.validate().is_err());
    }

    #[test]
    fn test_plugin_track_uri_roundtrip() {
        let uri = PluginTrackUri::build("org.example.qobuz", "track/12345");
        assert!(PluginTrackUri::is_plugin_uri(&uri));
        let parsed = PluginTrackUri::parse(&uri).unwrap();
        assert_eq!(parsed.plugin_id, "org.example.qobuz");
        assert_eq!(parsed.external_track_id, "track/12345");
    }

    #[test]
    fn test_manifest_rejects_cloud_metadata_and_trailing_dot_allowed_hosts() {
        let base_manifest = |host: &str| PluginManifest {
            id: "org.example.source".into(),
            name: "Example Source".into(),
            version: "1.0.0".into(),
            api_version: PLUGIN_ABI_VERSION,
            author: "Tester".into(),
            description: "Source".into(),
            license: Some("MIT".into()),
            homepage: None,
            runtime: PluginRuntimeKind::Wasm,
            entry: "plugin.wasm".into(),
            capabilities: vec![PluginCapability::MusicSource],
            affects_bit_perfect: false,
            permissions: PluginPermissions {
                allowed_hosts: vec![host.into()],
                ..Default::default()
            },
            limits: PluginResourceLimits::default(),
            settings: vec![],
            ui: None,
        };

        for bad in [
            "169.254.169.254",
            "100.100.100.200",
            "metadata.google.internal",
            "metadata.google.internal.",
            "metadata.goog",
            "sub.metadata.goog",
            "metadata",
            "api.example.com.",
        ] {
            assert!(
                base_manifest(bad).validate().is_err(),
                "expected allowed_hosts entry '{bad}' to be rejected"
            );
        }
        assert!(base_manifest("api.example.com").validate().is_ok());
        assert!(base_manifest("*.example.com").validate().is_ok());
    }
}

