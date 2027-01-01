use serde::{Deserialize, Serialize};

use crate::bit_perfect::SignalPath;
use crate::library::ScanReport;
use crate::playback::{DiscoveredDevice, PlaybackState, QueueItem, Zone};
use crate::playlists::Playlist;
use crate::plugins::{PluginInfo, PluginSourceSyncStatus};
use crate::storage::NetworkShare;

/// Real-time events broadcast from `resonance-server` to connected GUI/CLI clients over WebSocket.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerEvent {
    LibraryScanStarted {
        folders: Vec<String>,
    },
    LibraryScanProgress {
        scanned_files: usize,
        current_path: String,
    },
    LibraryScanCompleted {
        report: ScanReport,
    },
    DeviceDiscovered {
        device: DiscoveredDevice,
    },
    DeviceUpdated {
        device: DiscoveredDevice,
    },
    DeviceLost {
        device_id: String,
    },
    ZoneStateChanged {
        zone_id: String,
        state: PlaybackState,
    },
    ZoneQueueChanged {
        zone_id: String,
        items: Vec<QueueItem>,
        current_index: Option<usize>,
    },
    TrackPositionChanged {
        zone_id: String,
        position_ms: u64,
        duration_ms: u64,
    },
    SignalPathChanged {
        zone_id: String,
        signal_path: SignalPath,
    },
    BitPerfectBlocked {
        zone_id: String,
        track_id: String,
        reason: String,
    },
    NetworkShareMounted {
        share: NetworkShare,
    },
    NetworkShareUnmounted {
        share_id: String,
    },
    NetworkShareError {
        share_id: String,
        error: String,
    },
    ZoneGroupCreated {
        zone: Zone,
    },
    ZoneGroupUpdated {
        zone: Zone,
    },
    ZoneGroupDisbanded {
        group_id: String,
    },
    PluginInstalled {
        plugin: PluginInfo,
    },
    PluginUpdated {
        plugin: PluginInfo,
    },
    PluginUninstalled {
        plugin_id: String,
    },
    PluginFaulted {
        plugin_id: String,
        error: String,
        auto_disabled: bool,
    },
    PluginSourceSyncUpdated {
        status: PluginSourceSyncStatus,
    },
    BitPerfectModeChanged {
        strict_bit_perfect_mode: bool,
        disabled_plugin_ids: Vec<String>,
    },
    ZoneDspChanged {
        zone_id: String,
        bit_perfect_mode: bool,
        active_stage_names: Vec<String>,
    },
    PlaylistCreated {
        playlist: Playlist,
    },
    PlaylistUpdated {
        playlist: Playlist,
    },
    PlaylistDeleted {
        playlist_id: String,
    },
    /// Emitted when a slow WebSocket client fell behind the server's broadcast buffer and missed events.
    EventsLagged {
        skipped: u64,
    },
}

impl ServerEvent {
    /// Complete list of all WebSocket `"type"` discriminators emitted by `resonance-server`.
    pub const ALL_WIRE_TYPES: &'static [&'static str] = &[
        "library_scan_started",
        "library_scan_progress",
        "library_scan_completed",
        "device_discovered",
        "device_updated",
        "device_lost",
        "zone_state_changed",
        "zone_queue_changed",
        "track_position_changed",
        "signal_path_changed",
        "bit_perfect_blocked",
        "network_share_mounted",
        "network_share_unmounted",
        "network_share_error",
        "zone_group_created",
        "zone_group_updated",
        "zone_group_disbanded",
        "plugin_installed",
        "plugin_updated",
        "plugin_uninstalled",
        "plugin_faulted",
        "plugin_source_sync_updated",
        "bit_perfect_mode_changed",
        "zone_dsp_changed",
        "playlist_created",
        "playlist_updated",
        "playlist_deleted",
        "events_lagged",
    ];

    /// Exhaustive mapping from variant to its exact serialized `"type"` tag.
    /// Adding a new `ServerEvent` variant without updating this match is a compile error.
    pub fn wire_type(&self) -> &'static str {
        match self {
            Self::LibraryScanStarted { .. } => "library_scan_started",
            Self::LibraryScanProgress { .. } => "library_scan_progress",
            Self::LibraryScanCompleted { .. } => "library_scan_completed",
            Self::DeviceDiscovered { .. } => "device_discovered",
            Self::DeviceUpdated { .. } => "device_updated",
            Self::DeviceLost { .. } => "device_lost",
            Self::ZoneStateChanged { .. } => "zone_state_changed",
            Self::ZoneQueueChanged { .. } => "zone_queue_changed",
            Self::TrackPositionChanged { .. } => "track_position_changed",
            Self::SignalPathChanged { .. } => "signal_path_changed",
            Self::BitPerfectBlocked { .. } => "bit_perfect_blocked",
            Self::NetworkShareMounted { .. } => "network_share_mounted",
            Self::NetworkShareUnmounted { .. } => "network_share_unmounted",
            Self::NetworkShareError { .. } => "network_share_error",
            Self::ZoneGroupCreated { .. } => "zone_group_created",
            Self::ZoneGroupUpdated { .. } => "zone_group_updated",
            Self::ZoneGroupDisbanded { .. } => "zone_group_disbanded",
            Self::PluginInstalled { .. } => "plugin_installed",
            Self::PluginUpdated { .. } => "plugin_updated",
            Self::PluginUninstalled { .. } => "plugin_uninstalled",
            Self::PluginFaulted { .. } => "plugin_faulted",
            Self::PluginSourceSyncUpdated { .. } => "plugin_source_sync_updated",
            Self::BitPerfectModeChanged { .. } => "bit_perfect_mode_changed",
            Self::ZoneDspChanged { .. } => "zone_dsp_changed",
            Self::PlaylistCreated { .. } => "playlist_created",
            Self::PlaylistUpdated { .. } => "playlist_updated",
            Self::PlaylistDeleted { .. } => "playlist_deleted",
            Self::EventsLagged { .. } => "events_lagged",
        }
    }
}
