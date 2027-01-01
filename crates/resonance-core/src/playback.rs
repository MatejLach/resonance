use serde::{Deserialize, Serialize};

use crate::bit_perfect::{BitPerfectPolicy, SignalPath};
use crate::library::{AudioCodec, Track};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RendererKind {
    LocalAlsa,
    LocalCoreAudio,
    LocalWasapi,
    UpnpAv,
    OpenHome,
    SlimProto,
    Mpd,
    ResonanceBridge,
    Plugin,
}

impl RendererKind {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::LocalAlsa => "ALSA Direct Hardware",
            Self::LocalCoreAudio => "CoreAudio Exclusive",
            Self::LocalWasapi => "WASAPI Exclusive",
            Self::UpnpAv => "UPnP / DLNA",
            Self::OpenHome => "OpenHome",
            Self::SlimProto => "SlimProto (Squeezelite)",
            Self::Mpd => "MPD Direct",
            Self::ResonanceBridge => "Resonance Bridge",
            Self::Plugin => "Plugin Renderer",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceStatus {
    Online,
    Offline,
    Sleeping,
    Unknown,
}

/// Hardware or protocol-advertised playback capabilities for a renderer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceCapabilities {
    pub supported_codecs: Vec<AudioCodec>,
    /// Native sample rates supported without resampling. Empty means unknown/unconstrained
    /// (up to `max_sample_rate`).
    pub native_sample_rates: Vec<u32>,
    /// Native integer bit depths supported (e.g. `[16, 24, 32]`).
    pub native_bit_depths: Vec<u8>,
    pub max_sample_rate: Option<u32>,
    pub max_bit_depth: Option<u8>,
    pub supports_gapless: bool,
    pub supports_seek: bool,
    /// True if hardware DAC/amp or network renderer supports lossless hardware volume control.
    pub supports_hardware_volume: bool,
    /// True if output bypasses OS mixer (ALSA `hw:X,Y`, CoreAudio Hog, WASAPI Exclusive, or network streamer).
    pub exclusive_hardware_path: bool,
    /// Raw MIME types / protocolInfo strings reported by the device (for diagnostics).
    pub protocol_info: Vec<String>,
}

impl Default for DeviceCapabilities {
    fn default() -> Self {
        Self {
            supported_codecs: vec![AudioCodec::Flac, AudioCodec::Wav],
            native_sample_rates: vec![44_100, 48_000, 88_200, 96_000, 176_400, 192_000],
            native_bit_depths: vec![16, 24],
            max_sample_rate: Some(192_000),
            max_bit_depth: Some(24),
            supports_gapless: false,
            supports_seek: true,
            supports_hardware_volume: false,
            exclusive_hardware_path: true,
            protocol_info: Vec::new(),
        }
    }
}

impl DeviceCapabilities {
    pub fn supports_codec(&self, codec: AudioCodec) -> bool {
        self.supported_codecs.contains(&codec)
    }

    pub fn supports_sample_rate(&self, rate: u32) -> bool {
        if rate == 0 {
            return false;
        }
        if !self.native_sample_rates.is_empty() {
            return self.native_sample_rates.contains(&rate);
        }
        match self.max_sample_rate {
            Some(max) => rate <= max,
            None => true,
        }
    }

    pub fn supports_bit_depth(&self, bits: u8) -> bool {
        if bits == 0 {
            return false;
        }
        if !self.native_bit_depths.is_empty() {
            // Bit-perfect transport allows equal or wider zero-padded integer containers.
            return self.native_bit_depths.iter().any(|&d| d >= bits);
        }
        match self.max_bit_depth {
            Some(max) => bits <= max,
            None => true,
        }
    }

    /// Compute the strict bit-perfect capability intersection across a slice of grouped devices.
    ///
    /// Guarantees that a grouped zone only advertises sample rates and bit depths natively
    /// supported by every member without resampling or bit-depth truncation.
    pub fn intersect(all: &[DeviceCapabilities]) -> Self {
        let Some(first) = all.first() else {
            return Self::default();
        };
        if all.len() == 1 {
            return first.clone();
        }

        let supported_codecs: Vec<AudioCodec> = first
            .supported_codecs
            .iter()
            .copied()
            .filter(|c| all[1..].iter().all(|caps| caps.supports_codec(*c)))
            .collect();

        let any_rate_constrained = all
            .iter()
            .any(|c| !c.native_sample_rates.is_empty() || c.max_sample_rate.is_some());
        let mut candidate_rates: Vec<u32> = first.native_sample_rates.clone();
        if candidate_rates.is_empty() {
            candidate_rates = vec![
                44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000, 705_600,
                768_000,
            ];
        }
        let native_sample_rates: Vec<u32> = candidate_rates
            .into_iter()
            .filter(|&r| all.iter().all(|caps| caps.supports_sample_rate(r)))
            .collect();

        let any_depth_constrained = all
            .iter()
            .any(|c| !c.native_bit_depths.is_empty() || c.max_bit_depth.is_some());
        let mut candidate_depths: Vec<u8> = first.native_bit_depths.clone();
        if candidate_depths.is_empty() {
            candidate_depths = vec![16, 24, 32];
        }
        let native_bit_depths: Vec<u8> = candidate_depths
            .into_iter()
            .filter(|&d| all.iter().all(|caps| caps.supports_bit_depth(d)))
            .collect();

        let max_sample_rate = if native_sample_rates.is_empty() && any_rate_constrained {
            Some(0)
        } else {
            all.iter()
                .filter_map(|c| {
                    c.max_sample_rate
                        .or_else(|| c.native_sample_rates.iter().copied().max())
                })
                .min()
        };

        let max_bit_depth = if native_bit_depths.is_empty() && any_depth_constrained {
            Some(0)
        } else {
            all.iter()
                .filter_map(|c| {
                    c.max_bit_depth
                        .or_else(|| c.native_bit_depths.iter().copied().max())
                })
                .min()
        };

        Self {
            supported_codecs,
            native_sample_rates,
            native_bit_depths,
            max_sample_rate,
            max_bit_depth,
            supports_gapless: all.iter().all(|c| c.supports_gapless),
            supports_seek: all.iter().all(|c| c.supports_seek),
            supports_hardware_volume: all.iter().all(|c| c.supports_hardware_volume),
            exclusive_hardware_path: all.iter().all(|c| c.exclusive_hardware_path),
            protocol_info: Vec::new(),
        }
    }
}

/// Discovered local DAC or LAN audio streamer (Volumio, Eversolo, WiiM, Linn, etc.).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredDevice {
    pub id: String,
    pub name: String,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub address: String,
    pub renderer_kind: RendererKind,
    pub status: DeviceStatus,
    pub capabilities: DeviceCapabilities,
    pub discovery_method: String,
    pub control_url: Option<String>,
    pub rendering_control_url: Option<String>,
    pub connection_manager_url: Option<String>,
    pub openhome_playlist_url: Option<String>,
    pub openhome_volume_url: Option<String>,
    pub openhome_time_url: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ZoneKind {
    LocalOutput,
    SingleRenderer,
    GroupedRenderers,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueOwnership {
    ServerOwned,
    RendererOwned,
    Hybrid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackStatus {
    Stopped,
    Playing,
    Paused,
    Buffering,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepeatMode {
    #[default]
    Off,
    Track,
    Queue,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueItem {
    pub id: String,
    pub track: Track,
    pub added_at: i64,
    /// True when this entry was automatically queued by Autoplay after the user's queue finished.
    #[serde(default)]
    pub auto_queued: bool,
    /// Concise explanation for why Autoplay picked this track (from acoustic or Discover signals).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_reason: Option<String>,
}

/// Canonical per-artist deduplication key used by Autoplay to avoid queuing two tracks
/// by the same artist within a single automatically generated queue session.
///
/// Prefers the normalized track `artist_name` (when non-empty and not a generic placeholder
/// such as "Unknown" or "Various Artists") so identical artists across local folders and
/// music-source plugins collapse to the same key, falling back to `artist_id` otherwise.
pub fn canonical_artist_key(track: &Track) -> Option<String> {
    if let Some(name) = track.artist_name.as_deref() {
        let norm = name.trim().to_lowercase();
        if !norm.is_empty()
            && norm != "unknown"
            && norm != "unknown artist"
            && norm != "various artists"
            && norm != "various"
        {
            return Some(format!("name:{norm}"));
        }
    }
    if let Some(aid) = track.artist_id.as_deref() {
        let norm = aid.trim().to_lowercase();
        if !norm.is_empty() {
            return Some(format!("id:{norm}"));
        }
    }
    None
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackState {
    pub status: PlaybackStatus,
    pub current_track: Option<Track>,
    pub current_queue_index: Option<usize>,
    pub position_ms: u64,
    pub duration_ms: u64,
    /// Hardware/renderer volume (0..=100). `None` means Fixed Volume / Bit-Perfect Pass-Through.
    pub hardware_volume: Option<u8>,
    pub muted: bool,
    pub repeat_mode: RepeatMode,
    pub shuffle: bool,
    /// When `true` and `repeat_mode == RepeatMode::Off`, automatically queues blended acoustic
    /// similarity and Discover picks once the user's queue finishes.
    #[serde(default)]
    pub autoplay: bool,
    pub signal_path: Option<SignalPath>,
    pub last_error: Option<String>,
}

impl Default for PlaybackState {
    fn default() -> Self {
        Self {
            status: PlaybackStatus::Stopped,
            current_track: None,
            current_queue_index: None,
            position_ms: 0,
            duration_ms: 0,
            hardware_volume: None,
            muted: false,
            repeat_mode: RepeatMode::Off,
            shuffle: false,
            autoplay: false,
            signal_path: None,
            last_error: None,
        }
    }
}

/// Live synchronization telemetry for a single member inside a hardware-synced zone group.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupMemberSyncInfo {
    pub zone_id: String,
    pub name: String,
    pub renderer_kind: RendererKind,
    /// User-calibrated per-member acoustic delay offset in milliseconds (`-5000..=5000`, RASP groups only).
    /// Positive values delay this member's output; negative values advance it relative to the group timeline.
    pub sync_offset_ms: i32,
    /// Live measured playback position drift relative to the group Clock Master (`member_ms - master_ms`).
    pub measured_drift_ms: i64,
    /// Last measured network clock exchange round-trip time in milliseconds (`0` for local/in-process DACs).
    pub measured_rtt_ms: u32,
    pub status: PlaybackStatus,
}

/// Hardware-synchronized multi-zone group metadata and live clock-alignment telemetry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZoneGroupInfo {
    /// Elected Clock Master (RASP) or native hardware Coordinator (Sonos) zone ID.
    pub leader_zone_id: String,
    pub members: Vec<GroupMemberSyncInfo>,
    /// Maximum absolute drift across all playing members (milliseconds).
    pub max_drift_ms: u64,
    /// True when all playing members are locked within the target synchronization tolerance.
    pub in_sync: bool,
    /// Scheduled start lead-time above the slowest hardware buffer delay (milliseconds).
    pub sync_lead_ms: u32,
    /// Unix epoch timestamp (ms) of the last synchronized start or re-alignment.
    pub last_sync_epoch_ms: Option<i64>,
}

/// Maximum allowed per-member manual synchronization offset (±5 seconds).
pub const MAX_SYNC_OFFSET_MS: i32 = 5_000;

/// Request payload to create a new synchronized multi-zone group.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateZoneGroupRequest {
    pub name: String,
    pub member_zone_ids: Vec<String>,
    /// Optional per-member millisecond delay offsets keyed by member `zone_id`.
    #[serde(default)]
    pub member_offsets_ms: std::collections::HashMap<String, i32>,
}

impl CreateZoneGroupRequest {
    pub fn validate(&mut self) -> crate::error::Result<()> {
        self.name = self.name.trim().to_string();
        if self.name.is_empty() {
            return Err(crate::error::ResonanceError::InvalidArgument(
                "zone group name cannot be empty".into(),
            ));
        }

        // Deduplicate while preserving order (first member is the default clock leader)
        let mut seen = std::collections::HashSet::new();
        self.member_zone_ids.retain(|id| {
            let trimmed = id.trim();
            !trimmed.is_empty() && seen.insert(trimmed.to_string())
        });

        if self.member_zone_ids.len() < 2 {
            return Err(crate::error::ResonanceError::InvalidArgument(
                "a synchronized zone group requires at least 2 distinct member zones".into(),
            ));
        }

        for offset in self.member_offsets_ms.values_mut() {
            *offset = (*offset).clamp(-MAX_SYNC_OFFSET_MS, MAX_SYNC_OFFSET_MS);
        }

        Ok(())
    }
}

/// Request payload to adjust a single member's millisecond sync offset inside a group.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetMemberSyncOffsetRequest {
    pub offset_ms: i32,
}

/// Request payload to update the member list (and optional offsets) of an existing zone group.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateZoneGroupRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub member_zone_ids: Option<Vec<String>>,
    #[serde(default)]
    pub member_offsets_ms: Option<std::collections::HashMap<String, i32>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Zone {
    pub id: String,
    pub name: String,
    pub kind: ZoneKind,
    pub device_id: String,
    pub renderer_kind: RendererKind,
    pub queue_ownership: QueueOwnership,
    pub bit_perfect_policy: BitPerfectPolicy,
    pub capabilities: DeviceCapabilities,
    pub state: PlaybackState,
    pub queue_len: usize,
    /// Populated when `kind == ZoneKind::GroupedRenderers`.
    #[serde(default)]
    pub group: Option<ZoneGroupInfo>,
    /// Populated on an individual member zone while it is part of an active group.
    #[serde(default)]
    pub member_of_group_id: Option<String>,
}

/// Elapsed playback threshold beyond which a single Previous press restarts the current track
/// from `0:00` instead of jumping straight to the preceding queue item.
pub const PREVIOUS_TRACK_RESTART_THRESHOLD_MS: u64 = 3_000;

/// Target action resolved for a Previous Track transport command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviousTrackAction {
    /// Queue is empty.
    None,
    /// Restart the current queue item from `0:00`.
    RestartCurrent(usize),
    /// Load and start the preceding queue item.
    GoToIndex(usize),
}

/// Resolve the next queue index for either an explicit manual Next skip or automatic EOF advance.
///
/// Explicit manual Next always advances forward (even under `RepeatMode::Track`) and wraps from
/// the final queue item back to index `0`. Automatic end-of-track honors `RepeatMode::Track`,
/// wraps on `RepeatMode::Queue`, and stops (`None`) at the end of the queue on `RepeatMode::Off`.
pub fn resolve_next_queue_index(
    cur: usize,
    queue_len: usize,
    repeat_mode: RepeatMode,
    manual_skip: bool,
) -> Option<usize> {
    if queue_len == 0 {
        return None;
    }
    if !manual_skip && repeat_mode == RepeatMode::Track {
        return Some(cur.min(queue_len - 1));
    }
    if cur + 1 < queue_len {
        Some(cur + 1)
    } else if manual_skip || repeat_mode == RepeatMode::Queue {
        Some(0)
    } else {
        None
    }
}

/// Resolve what Previous Track should do given the current queue position, playback status,
/// elapsed track position, and whether a restart just occurred (`force_previous`).
pub fn resolve_previous_track_action(
    cur: usize,
    queue_len: usize,
    repeat_mode: RepeatMode,
    position_ms: u64,
    status: PlaybackStatus,
    force_previous: bool,
) -> PreviousTrackAction {
    if queue_len == 0 {
        return PreviousTrackAction::None;
    }
    let cur = cur.min(queue_len - 1);
    if !force_previous
        && matches!(status, PlaybackStatus::Playing | PlaybackStatus::Paused)
        && position_ms > PREVIOUS_TRACK_RESTART_THRESHOLD_MS
    {
        return PreviousTrackAction::RestartCurrent(cur);
    }
    if cur > 0 {
        PreviousTrackAction::GoToIndex(cur - 1)
    } else if repeat_mode == RepeatMode::Queue && queue_len > 1 {
        PreviousTrackAction::GoToIndex(queue_len - 1)
    } else {
        PreviousTrackAction::RestartCurrent(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_device_capabilities_rejects_zero_rate_and_bit_depth() {
        let caps = DeviceCapabilities::default();
        assert!(!caps.supports_sample_rate(0));
        assert!(!caps.supports_bit_depth(0));

        let unconstrained = DeviceCapabilities {
            native_sample_rates: Vec::new(),
            native_bit_depths: Vec::new(),
            max_sample_rate: None,
            max_bit_depth: None,
            ..Default::default()
        };
        assert!(!unconstrained.supports_sample_rate(0));
        assert!(!unconstrained.supports_bit_depth(0));
    }

    #[test]
    fn test_device_capabilities_intersect_disjoint_rates_not_unconstrained() {
        let a = DeviceCapabilities {
            native_sample_rates: vec![44_100],
            native_bit_depths: vec![16],
            max_sample_rate: Some(44_100),
            max_bit_depth: Some(16),
            ..Default::default()
        };
        let b = DeviceCapabilities {
            native_sample_rates: vec![48_000],
            native_bit_depths: vec![24],
            max_sample_rate: Some(48_000),
            max_bit_depth: Some(24),
            ..Default::default()
        };
        let inter = DeviceCapabilities::intersect(&[a, b]);
        assert!(inter.native_sample_rates.is_empty());
        assert_eq!(inter.max_sample_rate, Some(0));
        assert!(!inter.supports_sample_rate(44_100));
        assert!(!inter.supports_sample_rate(48_000));
        // 16-bit is preserved by a 24-bit device (zero-padded integer container),
        // so bit-depth intersection keeps 16-bit.
        assert!(inter.supports_bit_depth(16));
        assert!(!inter.supports_bit_depth(24));
    }

    #[test]
    fn test_resolve_next_queue_index_manual_wraps_and_auto_honors_repeat() {
        // Manual Next advances past Repeat-Track and wraps to track 0 at the end of an album.
        assert_eq!(resolve_next_queue_index(0, 3, RepeatMode::Track, true), Some(1));
        assert_eq!(resolve_next_queue_index(2, 3, RepeatMode::Track, true), Some(0));
        assert_eq!(resolve_next_queue_index(2, 3, RepeatMode::Off, true), Some(0));
        assert_eq!(resolve_next_queue_index(2, 3, RepeatMode::Queue, true), Some(0));
        assert_eq!(resolve_next_queue_index(0, 1, RepeatMode::Off, true), Some(0));

        // Automatic EOF advance respects Repeat-Track, wraps on Repeat-Queue, and stops on Off.
        assert_eq!(resolve_next_queue_index(1, 3, RepeatMode::Track, false), Some(1));
        assert_eq!(resolve_next_queue_index(2, 3, RepeatMode::Off, false), None);
        assert_eq!(resolve_next_queue_index(2, 3, RepeatMode::Queue, false), Some(0));
        assert_eq!(resolve_next_queue_index(0, 0, RepeatMode::Off, true), None);
    }

    #[test]
    fn test_resolve_previous_track_action_restart_threshold_and_double_press() {
        assert_eq!(
            resolve_previous_track_action(2, 4, RepeatMode::Off, 12_000, PlaybackStatus::Playing, false),
            PreviousTrackAction::RestartCurrent(2)
        );
        assert_eq!(
            resolve_previous_track_action(2, 4, RepeatMode::Off, 12_000, PlaybackStatus::Paused, false),
            PreviousTrackAction::RestartCurrent(2)
        );
        // Second immediate press (or within 3s threshold) goes to the preceding track.
        assert_eq!(
            resolve_previous_track_action(2, 4, RepeatMode::Off, 12_000, PlaybackStatus::Playing, true),
            PreviousTrackAction::GoToIndex(1)
        );
        assert_eq!(
            resolve_previous_track_action(2, 4, RepeatMode::Off, 2_900, PlaybackStatus::Playing, false),
            PreviousTrackAction::GoToIndex(1)
        );
        assert_eq!(
            resolve_previous_track_action(2, 4, RepeatMode::Off, 3_000, PlaybackStatus::Playing, false),
            PreviousTrackAction::GoToIndex(1)
        );
        // Buffering or Stopped skips straight to the previous track.
        assert_eq!(
            resolve_previous_track_action(2, 4, RepeatMode::Off, 10_000, PlaybackStatus::Buffering, false),
            PreviousTrackAction::GoToIndex(1)
        );
        assert_eq!(
            resolve_previous_track_action(2, 4, RepeatMode::Off, 0, PlaybackStatus::Stopped, false),
            PreviousTrackAction::GoToIndex(1)
        );
        // Index 0 restarts on Repeat-Off and wraps to the last item on Repeat-Queue.
        assert_eq!(
            resolve_previous_track_action(0, 4, RepeatMode::Off, 500, PlaybackStatus::Playing, false),
            PreviousTrackAction::RestartCurrent(0)
        );
        assert_eq!(
            resolve_previous_track_action(0, 4, RepeatMode::Queue, 500, PlaybackStatus::Playing, false),
            PreviousTrackAction::GoToIndex(3)
        );
        assert_eq!(
            resolve_previous_track_action(0, 0, RepeatMode::Queue, 0, PlaybackStatus::Stopped, false),
            PreviousTrackAction::None
        );
    }

    #[test]
    fn test_canonical_artist_key_normalizes_name_and_falls_back_to_id() {
        let mut t = Track {
            id: "t1".into(),
            title: "Song".into(),
            album_id: None,
            album_title: None,
            artist_id: Some("art-local-1".into()),
            artist_name: Some("  Black Sites  ".into()),
            composer: None,
            track_number: None,
            disc_number: None,
            duration_ms: 180_000,
            year: None,
            genre: None,
            file_path: "/music/a.flac".into(),
            file_size_bytes: 1000,
            codec: AudioCodec::Flac,
            sample_rate: 44_100,
            bit_depth: 16,
            channels: 2,
            artwork_id: None,
            created_at: 0,
        };
        assert_eq!(canonical_artist_key(&t).as_deref(), Some("name:black sites"));

        // Identical artist name across a plugin source collapses to the same canonical key
        t.artist_id = Some("plugin:subsonic:999".into());
        t.artist_name = Some("BLACK SITES".into());
        assert_eq!(canonical_artist_key(&t).as_deref(), Some("name:black sites"));

        // Unicode case folding matches across accented artist names
        t.artist_name = Some("BJÖRK".into());
        assert_eq!(canonical_artist_key(&t).as_deref(), Some("name:björk"));
        t.artist_name = Some("  Björk ".into());
        assert_eq!(canonical_artist_key(&t).as_deref(), Some("name:björk"));

        // Generic placeholders fall back to artist_id
        t.artist_name = Some("Various Artists".into());
        assert_eq!(
            canonical_artist_key(&t).as_deref(),
            Some("id:plugin:subsonic:999")
        );
        t.artist_name = Some("Unknown Artist".into());
        assert_eq!(
            canonical_artist_key(&t).as_deref(),
            Some("id:plugin:subsonic:999")
        );
        t.artist_id = None;
        assert_eq!(canonical_artist_key(&t), None);
    }

    #[test]
    fn test_playback_state_autoplay_defaults_false_when_omitted() {
        let raw = serde_json::json!({
            "status": "stopped",
            "current_track": null,
            "current_queue_index": null,
            "position_ms": 0,
            "duration_ms": 0,
            "hardware_volume": null,
            "muted": false,
            "repeat_mode": "off",
            "shuffle": false,
            "signal_path": null,
            "last_error": null
        });
        let st: PlaybackState = serde_json::from_value(raw).unwrap();
        assert!(!st.autoplay);
    }
}
