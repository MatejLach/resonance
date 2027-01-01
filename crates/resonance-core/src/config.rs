use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::bit_perfect::BitPerfectPolicy;
use crate::error::{ResonanceError, Result};

/// Complete configuration for `resonance-server` (also used in Desktop All-in-One mode).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ResonanceConfig {
    pub server: ServerConfig,
    pub library: LibraryConfig,
    pub playback: PlaybackConfig,
    pub protocols: ProtocolsConfig,
    pub metadata: MetadataConfig,
    pub discover: DiscoverConfig,
    pub plugins: PluginsConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// Address to bind HTTP API, WebSocket, and audio streaming server.
    /// Defaults to `0.0.0.0` so LAN renderers (Volumio/Eversolo) can pull streams.
    pub bind_address: String,
    pub port: u16,
    /// Optional explicit LAN IP/hostname advertised in HTTP stream URLs for UPnP/OpenHome renderers.
    /// If `None`, automatically detects the primary LAN IPv4 address.
    pub advertise_host: Option<String>,
    /// Allow remote GUI/CLI clients on the LAN to connect to `/api/v1/*`.
    pub enable_lan_api: bool,
    /// Optional bearer token required for remote control API calls.
    pub auth_token: Option<String>,
    /// Path to SQLite database file.
    pub database_path: PathBuf,
    /// Directory for cached album artwork.
    pub artwork_cache_dir: PathBuf,
    /// Base directory where SMB/NFS NAS shares are mounted by default.
    #[serde(default = "default_mounts_dir")]
    pub mounts_dir: PathBuf,
}

fn default_mounts_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("resonance")
        .join("mounts")
}

fn default_plugins_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("resonance")
        .join("plugins")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LibraryConfig {
    pub folders: Vec<PathBuf>,
    pub watch_folders: bool,
    pub scan_on_startup: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PlaybackConfig {
    /// Bit-perfect policy enforced across ALL zones.
    pub bit_perfect_policy: BitPerfectPolicy,
    /// Optional preferred local direct-hardware audio device (e.g. ALSA `hw:1,0` on Linux,
    /// CoreAudio device UID on macOS, or WASAPI endpoint ID on Windows).
    pub preferred_local_device: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProtocolsConfig {
    pub enable_local_audio: bool,
    pub enable_upnp: bool,
    pub enable_openhome: bool,
    /// Enable SlimProto (Squeezelite) server for Eversolo, WiiM, Volumio, piCorePlayer, Moode, etc.
    #[serde(default = "default_true")]
    pub enable_slimproto: bool,
    /// TCP/UDP port for the SlimProto control server (standard Squeezelite port: 3483).
    #[serde(default = "default_slimproto_port")]
    pub slimproto_port: u16,
    /// Enable MPD Direct TCP control discovery and hi-res lossless playback (Volumio, Moode, Pi streamers).
    #[serde(default = "default_true")]
    pub enable_mpd: bool,
    /// Enable Resonance Bridge (`_resonance-bridge._tcp`) remote hardware DAC endpoint discovery.
    #[serde(default = "default_true")]
    pub enable_resonance_bridge: bool,
    /// Optional static open-protocol network renderers to register on startup
    /// (e.g. `mpd://192.168.1.50:6600`, `bridge://192.168.1.54:8766`, or UPnP/OpenHome XML description URLs).
    /// Proprietary protocols (Sonos, Google Cast, AirPlay) are provided via official standalone `.rplugin` packages.
    #[serde(default)]
    pub manual_devices: Vec<String>,
    /// Seconds between LAN discovery sweeps (SSDP + mDNS + enabled renderer plugins).
    pub discovery_interval_secs: u64,
}

fn default_slimproto_port() -> u16 {
    3483
}

fn default_true() -> bool {
    true
}

fn default_lrclib_url() -> String {
    "https://lrclib.net".to_string()
}

fn default_musicbrainz_url() -> String {
    "https://musicbrainz.org".to_string()
}

/// Server-side open metadata & lyrics enrichment settings (LRCLIB + MusicBrainz).
///
/// Online providers (`enable_lrclib_lyrics` and `enable_musicbrainz`) are strictly opt-in
/// (`false` by default) so Resonance makes no outbound enrichment requests until enabled.
/// When enabled, fetched lyrics and metadata are stored server-side in SQLite and audio
/// files on disk are never modified unless `write_enriched_metadata_to_files` is enabled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MetadataConfig {
    /// Automatically fetch missing lyrics and metadata when new tracks are imported
    /// (only queries providers explicitly enabled below).
    #[serde(default = "default_true")]
    pub enrich_on_import: bool,
    /// **Opt-in (default `false`).** Pull missing (or richer time-synced) lyrics from LRCLIB (`https://lrclib.net`).
    #[serde(default)]
    pub enable_lrclib_lyrics: bool,
    /// Base URL for LRCLIB API (defaults to `https://lrclib.net`).
    #[serde(default = "default_lrclib_url")]
    pub lrclib_base_url: String,
    /// **Opt-in (default `false`).** Enrich album, artist, and track metadata from MusicBrainz (`https://musicbrainz.org`).
    #[serde(default)]
    pub enable_musicbrainz: bool,
    /// Base URL for MusicBrainz WS/2 API (defaults to `https://musicbrainz.org`).
    #[serde(default = "default_musicbrainz_url")]
    pub musicbrainz_base_url: String,
    /// **OFF by default.** When explicitly set to `true`, write enriched lyrics and richer
    /// MusicBrainz metadata tags back into local audio files on disk (strictly preserving
    /// existing richer tags and never altering PCM audio frames).
    #[serde(default)]
    pub write_enriched_metadata_to_files: bool,
}

impl Default for MetadataConfig {
    fn default() -> Self {
        Self {
            enrich_on_import: true,
            enable_lrclib_lyrics: false,
            lrclib_base_url: default_lrclib_url(),
            enable_musicbrainz: false,
            musicbrainz_base_url: default_musicbrainz_url(),
            write_enriched_metadata_to_files: false,
        }
    }
}

fn default_listenbrainz_labs_url() -> String {
    "https://labs.api.listenbrainz.org".to_string()
}

fn default_forgotten_days_threshold() -> u32 {
    60
}

/// Library discovery, optional ListenBrainz Labs similarity, and local audio feature extraction settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscoverConfig {
    /// **Opt-in (default `false`).** Query ListenBrainz Labs artist similarity using cached
    /// MusicBrainz artist IDs to discover unplayed tracks in your library.
    #[serde(default)]
    pub enable_listenbrainz_similarity: bool,
    /// Base URL for the ListenBrainz Labs API (defaults to `https://labs.api.listenbrainz.org`).
    #[serde(default = "default_listenbrainz_labs_url")]
    pub listenbrainz_labs_base_url: String,
    /// **On by default (`true`).** Extract local acoustic features (tempo, brightness, warmth,
    /// energy, dynamic range) strictly locally and read-only. Disable to save CPU/disk I/O.
    #[serde(default = "default_true")]
    pub enable_audio_analysis: bool,
    /// Automatically analyze newly imported local tracks in the background when audio analysis is enabled.
    #[serde(default = "default_true")]
    pub analyze_on_import: bool,
    /// Days without a play before previously enjoyed tracks are surfaced as forgotten (default: 60).
    #[serde(default = "default_forgotten_days_threshold")]
    pub forgotten_days_threshold: u32,
}

impl Default for DiscoverConfig {
    fn default() -> Self {
        Self {
            enable_listenbrainz_similarity: false,
            listenbrainz_labs_base_url: default_listenbrainz_labs_url(),
            enable_audio_analysis: true,
            analyze_on_import: true,
            forgotten_days_threshold: default_forgotten_days_threshold(),
        }
    }
}

/// Sandboxed plugin runtime & Bit-Perfect Mode configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginsConfig {
    /// Directory where installed `.rplugin` packages are stored.
    #[serde(default = "default_plugins_dir")]
    pub plugins_dir: PathBuf,
    /// Enable the isolated plugin runtime.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// When `true` (default), all signal-modifying plugins (DSP, software volume, crossfeed)
    /// are disabled so playback remains strictly bit-perfect.
    #[serde(default = "default_true")]
    pub strict_bit_perfect_mode: bool,
    /// Hard memory ceiling per plugin sandbox in MiB (clamped to 4..=64 MiB).
    #[serde(default = "default_plugin_max_memory_mb")]
    pub max_plugin_memory_mb: u32,
    /// Hard instruction fuel budget per real-time DSP audio packet invocation.
    #[serde(default = "default_plugin_dsp_fuel")]
    pub max_dsp_fuel_per_packet: u64,
    /// Hard instruction fuel budget per music-source or renderer-protocol RPC call.
    #[serde(default = "default_plugin_rpc_fuel")]
    pub max_rpc_fuel_per_call: u64,
}

fn default_plugin_max_memory_mb() -> u32 {
    32
}

fn default_plugin_dsp_fuel() -> u64 {
    100_000_000
}

fn default_plugin_rpc_fuel() -> u64 {
    500_000_000
}

impl Default for PluginsConfig {
    fn default() -> Self {
        Self {
            plugins_dir: default_plugins_dir(),
            enabled: true,
            strict_bit_perfect_mode: true,
            max_plugin_memory_mb: default_plugin_max_memory_mb(),
            max_dsp_fuel_per_packet: default_plugin_dsp_fuel(),
            max_rpc_fuel_per_call: default_plugin_rpc_fuel(),
        }
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        let data_dir = dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("resonance");
        Self {
            bind_address: "0.0.0.0".to_string(),
            port: 8765,
            advertise_host: None,
            enable_lan_api: false,
            auth_token: None,
            database_path: data_dir.join("resonance.db"),
            artwork_cache_dir: data_dir.join("artwork"),
            mounts_dir: data_dir.join("mounts"),
        }
    }
}

impl Default for LibraryConfig {
    fn default() -> Self {
        Self {
            folders: Vec::new(),
            watch_folders: true,
            scan_on_startup: true,
        }
    }
}

impl Default for ProtocolsConfig {
    fn default() -> Self {
        Self {
            enable_local_audio: true,
            enable_upnp: true,
            enable_openhome: true,
            enable_slimproto: true,
            slimproto_port: default_slimproto_port(),
            enable_mpd: true,
            enable_resonance_bridge: true,
            manual_devices: Vec::new(),
            discovery_interval_secs: 30,
        }
    }
}

impl ResonanceConfig {
    pub fn default_config_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("resonance")
            .join("config.toml")
    }

    pub fn load_from_file(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)?;
        toml::from_str(&raw).map_err(|e| ResonanceError::Config(e.to_string()))
    }

    pub fn save_to_file(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let raw =
            toml::to_string_pretty(self).map_err(|e| ResonanceError::Config(e.to_string()))?;
        std::fs::write(path, raw)?;
        Ok(())
    }

    pub fn load_or_default(path: Option<&Path>) -> Result<Self> {
        match path {
            Some(p) => Self::load_from_file(p),
            None => {
                let default_path = Self::default_config_path();
                if default_path.exists() {
                    Self::load_from_file(&default_path)
                } else {
                    Ok(Self::default())
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn collect_leaf_keys(prefix: &str, val: &toml::Value, out: &mut BTreeSet<String>) {
        if let Some(tbl) = val.as_table() {
            for (k, v) in tbl {
                let path = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                if v.is_table() {
                    collect_leaf_keys(&path, v, out);
                } else {
                    out.insert(path);
                }
            }
        }
    }

    /// Parse both active keys AND commented-out `# key = ...` example assignments inside each TOML section.
    fn collect_documented_keys(raw: &str) -> BTreeSet<String> {
        let mut keys = BTreeSet::new();
        let mut section = String::new();
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('[') && trimmed.ends_with(']') {
                section = trimmed[1..trimmed.len() - 1].trim().to_string();
                continue;
            }
            let candidate = trimmed.strip_prefix('#').map(str::trim).unwrap_or(trimmed);
            if let Some((lhs, _rhs)) = candidate.split_once('=') {
                let key = lhs.trim();
                if !key.is_empty()
                    && key
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    let full = if section.is_empty() {
                        key.to_string()
                    } else {
                        format!("{section}.{key}")
                    };
                    keys.insert(full);
                }
            }
        }
        keys
    }

    #[test]
    fn test_example_configs_parse_and_document_every_config_option() {
        // Populate every Option<T> field so toml::Value exposes the complete schema of ResonanceConfig.
        let mut full_schema = ResonanceConfig::default();
        full_schema.server.advertise_host = Some("192.168.1.50".into());
        full_schema.server.auth_token = Some("example-token".into());
        full_schema.playback.preferred_local_device = Some("hw:1,0".into());

        let schema_val = toml::Value::try_from(&full_schema).expect("serialize full schema");
        let mut expected_keys = BTreeSet::new();
        collect_leaf_keys("", &schema_val, &mut expected_keys);
        assert!(
            expected_keys.contains("metadata.write_enriched_metadata_to_files"),
            "schema must include metadata.write_enriched_metadata_to_files"
        );

        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();

        let rel = "config.example.toml";
        let path = workspace_root.join(rel);
        let raw = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read {rel}: {e}"));

        // Must parse cleanly into ResonanceConfig
        let parsed: ResonanceConfig = toml::from_str(&raw)
            .unwrap_or_else(|e| panic!("{rel} failed to parse as ResonanceConfig: {e}"));

        // Safety invariants: on-disk writes and online enrichment providers default to false
        assert!(
            !parsed.metadata.enable_lrclib_lyrics,
            "{rel} MUST default metadata.enable_lrclib_lyrics to false (opt-in)"
        );
        assert!(
            !parsed.metadata.enable_musicbrainz,
            "{rel} MUST default metadata.enable_musicbrainz to false (opt-in)"
        );
        assert!(
            !parsed.metadata.write_enriched_metadata_to_files,
            "{rel} MUST default write_enriched_metadata_to_files to false"
        );
        assert!(
            !parsed.discover.enable_listenbrainz_similarity,
            "{rel} MUST default discover.enable_listenbrainz_similarity to false (opt-in)"
        );
        assert!(
            parsed.discover.enable_audio_analysis,
            "{rel} MUST default discover.enable_audio_analysis to true"
        );
        assert!(parsed.playback.bit_perfect_policy.require_hardware_exclusive);
        assert!(parsed.playback.bit_perfect_policy.forbid_software_volume);

        // Every active key in the file must belong to ResonanceConfig
        let raw_val: toml::Value = toml::from_str(&raw).unwrap();
        let mut active_keys = BTreeSet::new();
        collect_leaf_keys("", &raw_val, &mut active_keys);
        let unknown: Vec<_> = active_keys.difference(&expected_keys).cloned().collect();
        assert!(
            unknown.is_empty(),
            "{rel} contains unknown config keys not in ResonanceConfig: {unknown:?}"
        );

        // Every field of ResonanceConfig (active or commented example) must be documented
        let documented_keys = collect_documented_keys(&raw);
        let missing: Vec<_> = expected_keys
            .difference(&documented_keys)
            .cloned()
            .collect();
        assert!(
            missing.is_empty(),
            "{rel} is missing ResonanceConfig options: {missing:?}"
        );
    }

    #[test]
    fn test_default_library_config_has_no_auto_added_folders() {
        let cfg = ResonanceConfig::default();
        assert!(
            cfg.library.folders.is_empty(),
            "default config must not auto-add any local music folders"
        );
    }

    #[test]
    fn test_online_enrichment_providers_are_opt_in_by_default() {
        let cfg = ResonanceConfig::default();
        assert!(!cfg.metadata.enable_lrclib_lyrics);
        assert!(!cfg.metadata.enable_musicbrainz);
        assert!(!cfg.discover.enable_listenbrainz_similarity);

        let from_empty_toml: ResonanceConfig = toml::from_str("").unwrap();
        assert!(!from_empty_toml.metadata.enable_lrclib_lyrics);
        assert!(!from_empty_toml.metadata.enable_musicbrainz);
        assert!(!from_empty_toml.discover.enable_listenbrainz_similarity);

        let from_empty_json: MetadataConfig = serde_json::from_str("{}").unwrap();
        assert!(!from_empty_json.enable_lrclib_lyrics);
        assert!(!from_empty_json.enable_musicbrainz);
    }
}
