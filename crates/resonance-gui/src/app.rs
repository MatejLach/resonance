//! Main GPUI + GPUI Kit application shell for Resonance.
//!
//! Renders a dark audiophile interface with:
//! - Reorderable left sidebar navigation (Home, Now Playing, Artists, Albums, Tracks, Queue, Settings)
//! - Global FTS5 instant search + Focus filter chips (FLAC, ALAC, WAV, Hi-Res, Lossless)
//! - Albums grid & Album Detail view with cover art and format badges
//! - Artists list & Artist Detail view
//! - High-density Tracks table
//! - Live Zone Queue viewer
//! - Devices & Zones diagnostics (Local ALSA `hw:X,Y` DACs + UPnP/OpenHome streamers)
//! - Settings (Music folders, Rescan, Remote Core switcher, Bit-Perfect policy overview)
//! - Persistent bottom transport bar + expandable Signal Path Inspector

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::label::Label;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::{
    Disableable as _, Icon, IconName, Selectable as _, Sizable as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use crate::ui_prelude::*;
use resonance_client::{
    CollaborativeRoomSummary, ResonanceClient, RoomsCompanionClient, RoomsDaemonStatus,
};
use resonance_core::{
    Album, AlbumDetail, Artist, ArtistDetail, AudioAnalysisStatus, AudioCodec, AudioMeterSnapshot,
    BitPerfectVerdict, CreateNetworkShareRequest, CreateZoneGroupRequest, DiscoverConfig,
    DiscoverLens, DiscoverOverview, DiscoveredDevice, EnrichLibraryRequest, EnrichmentStatus,
    FocusFilter, LibraryScanStatus, LibraryStats, MetadataConfig, NetworkShare,
    NetworkShareProtocol, NfsSecurity,
    NowPlayingMetadata, PlaybackStatus, Playlist, PlaylistDetail, PluginCapability,
    PluginManagerStatus, PluginSourceSyncMode, PluginSourceSyncState, PluginUiCurveData, QueueItem,
    RemotePlaylistSummary, RendererKind, SearchResults, ServerEvent, ShareMountStatus,
    SignalStageStatus, Track, Zone, ZoneDspChainStatus, ZoneKind,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;

use crate::library_views::{LibrarySection, LibrarySortCache, LibraryViewPreferences};
use crate::local_output::{
    LocalClientPlayback, client_local_zone_id_to_bridge_zone_id, is_client_local_zone,
    is_embedded_bridge_zone,
};
use crate::playlists_ui::{PlaylistPickerTarget, RemotePlaylistSourceKind};
use crate::plugin_canvas::{ActiveCurveDrag, PluginUiTarget};
use crate::plugins_ui::{PluginSettingEditTarget, ZoneDspSettingEditTarget};
use crate::theme::{
    ColorToken, ResonanceGuiTheme, SavedThemeEntry, SidebarItem, UI_SCALE_MAX, UI_SCALE_MIN,
    UiScaleResolution, ZonePreferences, blend_hex, ensure_readable_foreground, load_sidebar_order,
    load_zone_preferences, move_sidebar_item, nudge_sidebar_item, save_sidebar_order,
    save_zone_preferences,
};
use crate::theme_studio::ThemeStudioTab;
use crate::visualizers::{SpinnerSpec, VuStyle, render_spinner};

/// Run a Tokio future on the shared runtime without blocking GPUI's background executor pool.
pub(crate) fn spawn_on_tokio<T, F>(
    rt: &Arc<Runtime>,
    fut: F,
) -> tokio::sync::oneshot::Receiver<T>
where
    T: Send + 'static,
    F: std::future::Future<Output = T> + Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    rt.spawn(async move {
        let _ = tx.send(fut.await);
    });
    rx
}

pub(crate) const MAX_GUI_UPLOAD_FILE_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const MAX_GUI_PLAYLIST_IMPORT_BYTES: usize = 16 * 1024 * 1024;

pub(crate) async fn read_local_file_bounded(
    path: &str,
    max_bytes: usize,
) -> resonance_core::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt as _;
    let meta = tokio::fs::metadata(path).await.map_err(|e| {
        resonance_core::ResonanceError::InvalidArgument(format!("could not read '{path}': {e}"))
    })?;
    if meta.len() > max_bytes as u64 {
        return Err(resonance_core::ResonanceError::InvalidArgument(format!(
            "'{path}' exceeds the {:.0} MiB safety limit",
            max_bytes as f64 / (1024.0 * 1024.0)
        )));
    }
    let file = tokio::fs::File::open(path).await.map_err(|e| {
        resonance_core::ResonanceError::InvalidArgument(format!("could not open '{path}': {e}"))
    })?;
    let mut buf = Vec::with_capacity((meta.len() as usize).min(256 * 1024));
    let mut limited = file.take(max_bytes as u64 + 1);
    limited.read_to_end(&mut buf).await.map_err(|e| {
        resonance_core::ResonanceError::InvalidArgument(format!("could not read '{path}': {e}"))
    })?;
    if buf.len() > max_bytes {
        return Err(resonance_core::ResonanceError::InvalidArgument(format!(
            "'{path}' exceeds the {:.0} MiB safety limit",
            max_bytes as f64 / (1024.0 * 1024.0)
        )));
    }
    Ok(buf)
}

pub(crate) async fn read_local_file_to_string_bounded(
    path: &str,
    max_bytes: usize,
) -> resonance_core::Result<String> {
    let bytes = read_local_file_bounded(path, max_bytes).await?;
    String::from_utf8(bytes).map_err(|_| {
        resonance_core::ResonanceError::InvalidArgument(format!(
            "'{path}' is not valid UTF-8 text"
        ))
    })
}

/// Payload & floating drag ghost used for native GPUI drag-and-drop sidebar reordering.
#[derive(Clone)]
struct DraggedSidebarItem {
    item: SidebarItem,
    from_index: usize,
    icon: IconName,
    bg: Rgba,
    border: Rgba,
    fg: Rgba,
    radius: Pixels,
    font_size: Rems,
}

impl Render for DraggedSidebarItem {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .px_3()
            .py_2()
            .gap_2()
            .items_center()
            .rounded(self.radius)
            .bg(self.bg)
            .border_1()
            .border_color(self.border)
            .text_color(self.fg)
            .shadow_md()
            .child(Icon::new(self.icon.clone()).small())
            .child(
                div()
                    .text_size(self.font_size)
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(self.item.label()),
            )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlaybackStatusKind {
    BitPerfect { unpacked: bool },
    Downsampling { with_dsp: bool },
    Enhanced { active_playback: bool },
    NonBitPerfect,
    Blocked,
    Idle,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ActiveSeekDrag {
    pub origin_x: f32,
    pub width: f32,
    pub duration_ms: u64,
    pub preview_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ZoneVolumeControlMode {
    Fixed,
    HardwareDevice,
    SoftwarePlugin,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ResponsiveGridLayout {
    pub cols: u16,
    pub art_side_px: f32,
}

pub(crate) fn compute_responsive_grid_layout(
    viewport_width_px: f32,
    rem_size_px: f32,
    min_card_rems: f32,
) -> ResponsiveGridLayout {
    let rem = if rem_size_px.is_finite() && rem_size_px > 4.0 {
        rem_size_px
    } else {
        16.0
    };
    const SIDEBAR_AND_PADDING_REMS: f32 = 18.5; // 15.5rem sidebar + 2 * 1.5rem page padding
    const GAP_REMS: f32 = 1.0; // gap_4()
    const CARD_INNER_PAD_REMS: f32 = 1.5; // 2 * p_3()

    let avail_rems = if viewport_width_px.is_finite() && viewport_width_px > 0.0 {
        (viewport_width_px / rem - SIDEBAR_AND_PADDING_REMS).max(min_card_rems)
    } else {
        min_card_rems * 4.0 + GAP_REMS * 3.0
    };
    let cols = (((avail_rems + GAP_REMS) / (min_card_rems + GAP_REMS)).floor() as i32)
        .clamp(1, 10) as u16;
    let card_w_rems = ((avail_rems - GAP_REMS * (cols.saturating_sub(1) as f32)) / (cols as f32))
        .max(min_card_rems * 0.75);
    let art_side_px = ((card_w_rems - CARD_INNER_PAD_REMS) * rem).max(96.0);
    ResponsiveGridLayout { cols, art_side_px }
}

pub(crate) fn compute_seek_target_ms(
    mouse_x: f32,
    origin_x: f32,
    width: f32,
    duration_ms: u64,
) -> Option<u64> {
    if duration_ms == 0 || !width.is_finite() || width <= 1.0 || !mouse_x.is_finite() {
        return None;
    }
    let frac = ((mouse_x - origin_x) / width).clamp(0.0, 1.0);
    Some(((frac as f64) * (duration_ms as f64)).round().clamp(0.0, duration_ms as f64) as u64)
}

/// Protocols that do not reliably report fixed vs. variable output default to Fixed Output
/// unless the user explicitly enables Device Volume for that zone.
pub(crate) fn zone_defaults_to_fixed_output(
    zone_id: &str,
    renderer_kind: RendererKind,
) -> bool {
    match renderer_kind {
        RendererKind::OpenHome | RendererKind::UpnpAv | RendererKind::SlimProto => true,
        RendererKind::Plugin => {
            let lower = zone_id.to_ascii_lowercase();
            let is_known_variable_plugin =
                lower.starts_with("plugin:org.resonance.renderer.sonos:")
                    || lower.starts_with("plugin:org.resonance.renderer.chromecast:")
                    || lower.starts_with("sonos:")
                    || lower.starts_with("chromecast:");
            !is_known_variable_plugin
        }
        _ => false,
    }
}

pub(crate) fn resolve_zone_volume_control_mode(
    supports_hardware_volume: bool,
    defaults_fixed: bool,
    fixed_output_locked: bool,
    hardware_volume_opted_in: bool,
    has_software_volume_plugin: bool,
) -> ZoneVolumeControlMode {
    if has_software_volume_plugin {
        return ZoneVolumeControlMode::SoftwarePlugin;
    }
    if !supports_hardware_volume {
        return ZoneVolumeControlMode::Fixed;
    }
    if defaults_fixed {
        if hardware_volume_opted_in {
            ZoneVolumeControlMode::HardwareDevice
        } else {
            ZoneVolumeControlMode::Fixed
        }
    } else if fixed_output_locked {
        ZoneVolumeControlMode::Fixed
    } else {
        ZoneVolumeControlMode::HardwareDevice
    }
}

pub(crate) fn resolve_preferred_zone_id(
    selected: Option<&str>,
    zones: &[Zone],
) -> Option<String> {
    if let Some(id) = selected
        && zones.iter().any(|z| z.id == id)
    {
        return Some(id.to_string());
    }
    zones
        .iter()
        .find(|z| z.state.status == PlaybackStatus::Playing)
        .or_else(|| {
            zones
                .iter()
                .find(|z| z.state.status == PlaybackStatus::Paused)
        })
        .or_else(|| zones.first())
        .map(|z| z.id.clone())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NavPage {
    NowPlaying,
    Home,
    Discover,
    Albums,
    AlbumDetail(String),
    Artists,
    ArtistDetail(String),
    Tracks,
    Playlists,
    PlaylistDetail(String),
    Queue,
    Settings,
    Search,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SettingsTab {
    Appearance,
    DevicesZones,
    LibraryStorage,
    Server,
    LyricsMetadata,
    Discovery,
    Plugins,
    About,
}

impl SettingsTab {
    pub const ALL: [Self; 8] = [
        Self::Appearance,
        Self::DevicesZones,
        Self::LibraryStorage,
        Self::Server,
        Self::LyricsMetadata,
        Self::Discovery,
        Self::Plugins,
        Self::About,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Appearance => "Appearance",
            Self::DevicesZones => "Devices & Zones",
            Self::LibraryStorage => "Library & Storage",
            Self::Server => "Server",
            Self::LyricsMetadata => "Lyrics & Metadata",
            Self::Discovery => "Discovery",
            Self::Plugins => "Plugins",
            Self::About => "About",
        }
    }

    pub fn icon(self) -> IconName {
        match self {
            Self::Appearance => IconName::Palette,
            Self::DevicesZones => IconName::Globe,
            Self::LibraryStorage => IconName::Folder,
            Self::Server => IconName::Inbox,
            Self::LyricsMetadata => IconName::BookOpen,
            Self::Discovery => IconName::Star,
            Self::Plugins => IconName::Settings,
            Self::About => IconName::Info,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NowPlayingTab {
    Cover,
    About,
    Lyrics,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusPreset {
    All,
    Lossless,
    HiRes,
    Flac,
    Alac,
    Wav,
}

fn default_plugin_manager_status() -> PluginManagerStatus {
    PluginManagerStatus {
        strict_bit_perfect_mode: true,
        signal_path_bit_perfect: true,
        active_bit_perfect_blocking_plugins: Vec::new(),
        plugins: Vec::new(),
    }
}

/// Snapshot refreshed asynchronously from the Resonance Core server + local client DACs.
#[derive(Debug, Clone)]
pub(crate) struct CoreSnapshot {
    pub(crate) connected: bool,
    pub(crate) stats: LibraryStats,
    pub(crate) albums: Vec<Album>,
    pub(crate) albums_total: u64,
    pub(crate) recently_played_albums: Vec<Album>,
    pub(crate) artists: Vec<Artist>,
    pub(crate) artists_total: u64,
    pub(crate) tracks: Vec<Track>,
    pub(crate) tracks_total: u64,
    pub(crate) playlists: Vec<Playlist>,
    pub(crate) playlists_total: u64,
    pub(crate) devices: Vec<DiscoveredDevice>,
    pub(crate) zones: Vec<Zone>,
    pub(crate) active_queue: Vec<QueueItem>,
    pub(crate) folders: Vec<String>,
    pub(crate) shares: Vec<NetworkShare>,
    pub(crate) scan_status: LibraryScanStatus,
    pub(crate) metadata_config: MetadataConfig,
    pub(crate) enrichment_status: EnrichmentStatus,
    pub(crate) discover_config: DiscoverConfig,
    pub(crate) audio_analysis_status: AudioAnalysisStatus,
    pub(crate) plugin_status: PluginManagerStatus,
    pub(crate) zone_dsp_status: Option<ZoneDspChainStatus>,
    pub(crate) rooms_status: Option<RoomsDaemonStatus>,
    pub(crate) collaborative_rooms: Vec<CollaborativeRoomSummary>,
}

impl Default for CoreSnapshot {
    fn default() -> Self {
        Self {
            connected: false,
            stats: LibraryStats::default(),
            albums: Vec::new(),
            albums_total: 0,
            recently_played_albums: Vec::new(),
            artists: Vec::new(),
            artists_total: 0,
            tracks: Vec::new(),
            tracks_total: 0,
            playlists: Vec::new(),
            playlists_total: 0,
            devices: Vec::new(),
            zones: Vec::new(),
            active_queue: Vec::new(),
            folders: Vec::new(),
            shares: Vec::new(),
            scan_status: LibraryScanStatus::default(),
            metadata_config: MetadataConfig::default(),
            enrichment_status: EnrichmentStatus::default(),
            discover_config: DiscoverConfig::default(),
            audio_analysis_status: AudioAnalysisStatus::default(),
            plugin_status: default_plugin_manager_status(),
            zone_dsp_status: None,
            rooms_status: None,
            collaborative_rooms: Vec::new(),
        }
    }
}

pub struct ResonanceApp {
    pub(crate) rt: Arc<Runtime>,
    pub(crate) client: ResonanceClient,
    pub(crate) rooms_client: RoomsCompanionClient,
    pub(crate) local_playback: LocalClientPlayback,
    has_embedded_server: bool,
    embedded_server_url: Option<String>,
    pub(crate) server_url: String,
    mode_label: String,
    server_connection_error: Option<String>,
    connecting_server: bool,

    pub(crate) page: NavPage,
    pub(crate) settings_tab: SettingsTab,
    sidebar_order: Vec<SidebarItem>,
    sidebar_reorder_mode: bool,
    pub(crate) view_prefs: LibraryViewPreferences,
    focus_preset: FocusPreset,
    selected_genre: Option<String>,
    genre_chips_page: usize,
    selected_zone_id: Option<String>,
    pub(crate) show_signal_path: bool,

    // In-library Discover state
    pub(crate) discover_lens: DiscoverLens,
    pub(crate) discover_seed: Option<u64>,
    pub(crate) discover_overview: Option<DiscoverOverview>,
    pub(crate) discover_loading: bool,
    pub(crate) analyzing_audio: bool,

    // Customizable GUI theme, Display Scale & Appearance state
    pub(crate) gui_theme: ResonanceGuiTheme,
    pub(crate) resolved_scale: UiScaleResolution,
    pub(crate) theme_studio_tab: ThemeStudioTab,
    pub(crate) selected_color_token: ColorToken,
    pub(crate) saved_themes: Vec<SavedThemeEntry>,

    // Rich Now Playing view, Dynamic Palette, Synced Lyrics & GPU VU Meters
    pub(crate) now_playing_tab: NowPlayingTab,
    pub(crate) now_playing_search_open: bool,
    pub(crate) vu_style: VuStyle,
    pub(crate) last_vu_style: VuStyle,
    pub(crate) now_playing_meta: Option<NowPlayingMetadata>,
    now_playing_loaded_track_id: Option<String>,
    pub(crate) now_playing_fetching: bool,
    pub(crate) selected_gallery_media_id: Option<String>,
    pub(crate) selected_lyrics_provider: Option<String>,
    pub(crate) live_meters: AudioMeterSnapshot,
    pub(crate) artwork_cache: HashMap<String, Arc<RenderImage>>,
    artwork_budget: ArtworkBudgetTracker,
    pub(crate) artwork_loading: HashSet<String>,
    artwork_fetch_sem: Arc<tokio::sync::Semaphore>,
    pub(crate) artist_photo_media_ids: HashMap<String, String>,
    artist_photo_requested: HashSet<String>,
    pub(crate) artist_fallback_art_ids: HashMap<String, String>,
    artist_fallback_requested: HashSet<String>,
    artist_photo_fetch_sem: Arc<tokio::sync::Semaphore>,
    refreshing_live_state: bool,
    pending_live_refresh: bool,
    ws_connected: Arc<AtomicBool>,
    ws_event_task: Option<Task<()>>,
    pub(crate) transport_epoch: u64,
    pub(crate) in_flight_transport_ops: usize,
    pub(crate) last_previous_restart_at: Option<Instant>,
    pub(crate) main_scroll_handle: ScrollHandle,
    pub(crate) lyrics_scroll_handle: ScrollHandle,
    pub(crate) lyrics_auto_scroll: crate::now_playing::LyricsAutoScrollState,
    pub(crate) section_pages: HashMap<LibrarySection, usize>,
    pub(crate) section_page_sizes: HashMap<LibrarySection, usize>,
    pub(crate) loading_more_sections: HashSet<LibrarySection>,
    pub(crate) search_artists_page: usize,
    pub(crate) search_albums_page: usize,
    pub(crate) search_tracks_page: usize,
    pub(crate) anim_secs: f32,
    pub(crate) last_zone_sync_at: Instant,
    pub(crate) synced_position_ms: u64,
    pub(crate) active_seek_drag: Option<ActiveSeekDrag>,
    pub(crate) fixed_output_zones: HashSet<String>,
    pub(crate) hardware_volume_zones: HashSet<String>,
    last_selected_zone_by_server: std::collections::BTreeMap<String, String>,
    last_remote_server_url: Option<String>,
    pub(crate) viewport_width_px: f32,
    pub(crate) rem_size_px: f32,

    // NAS share creation form toggles
    nas_protocol: NetworkShareProtocol,
    nas_authenticated: bool,
    nas_nfs_security: NfsSecurity,

    // Synchronized zone group builder selection
    group_selected_members: HashSet<String>,
    pub(crate) embedded_bridge_id: Option<String>,

    // Plugin inline string/secret/file editor state
    pub(crate) editing_plugin_setting: Option<PluginSettingEditTarget>,
    // Per-zone DSP chain builder selected zone & inline editor state
    pub(crate) selected_dsp_zone_id: Option<String>,
    pub(crate) editing_zone_dsp_setting: Option<ZoneDspSettingEditTarget>,
    // Declarative Plugin UI evaluated curves, active mouse drag & action input state
    pub(crate) plugin_ui_curves: HashMap<String, Vec<PluginUiCurveData>>,
    pub(crate) active_curve_drag: Option<ActiveCurveDrag>,
    pub(crate) selected_curve_handle: HashMap<String, String>,
    pub(crate) last_curve_eval_at: Option<Instant>,
    pub(crate) last_curve_wheel_at: Option<Instant>,
    pub(crate) active_plugin_ui_action_input: Option<(String, String)>,
    pub(crate) plugin_ui_action_feedback: HashMap<String, (bool, String)>,
    pub(crate) busy_plugin_tests: HashSet<String>,
    pub(crate) busy_plugin_discoveries: HashSet<String>,
    pub(crate) busy_plugin_sync_starts: HashMap<String, PluginSourceSyncMode>,
    pub(crate) busy_plugin_sync_stops: HashSet<String>,
    pub(crate) busy_plugin_ui_actions: HashMap<String, String>,
    pub(crate) active_source_sync_ids: HashSet<String>,

    pub(crate) snapshot: CoreSnapshot,
    pub(crate) snapshot_library_gen: u64,
    pub(crate) snapshot_queue_gen: u64,
    pub(crate) sort_cache: std::cell::RefCell<LibrarySortCache>,
    current_album: Option<AlbumDetail>,
    current_artist: Option<ArtistDetail>,
    pub(crate) current_playlist: Option<PlaylistDetail>,
    pub(crate) playlist_editing: bool,
    pub(crate) playlist_picker_target: Option<PlaylistPickerTarget>,
    pub(crate) remote_playlists_source: Option<RemotePlaylistSourceKind>,
    pub(crate) remote_playlists: Vec<RemotePlaylistSummary>,
    pub(crate) loading_remote_playlists: bool,
    search_results: Option<SearchResults>,
    search_seq: u64,
    pub(crate) view_epoch: u64,
    section_load_seq: HashMap<LibrarySection, u64>,
    album_detail_seq: u64,
    artist_detail_seq: u64,
    pub(crate) playlist_detail_seq: u64,
    pub(crate) discover_seq: u64,
    pub(crate) plugin_ui_eval_seq: HashMap<String, u64>,
    pub(crate) status_banner: Option<String>,
    status_banner_seen: Option<String>,
    status_banner_expires_at: Option<Instant>,
    pub(crate) error_banner: Option<String>,
    error_banner_seen: Option<String>,
    error_banner_expires_at: Option<Instant>,
    last_surfaced_zone_error: Option<(String, String)>,
    scanning: bool,
    nas_scanning: bool,
    stopping_scan: bool,
    nas_mount_busy_ids: HashSet<String>,
    enriching: bool,
    discovering: bool,
    confirming_factory_reset: bool,
    factory_resetting: bool,

    // Retained gpui-kit input & slider states
    pub(crate) search_input: Entity<InputState>,
    folder_input: Entity<InputState>,
    nas_name_input: Entity<InputState>,
    nas_host_input: Entity<InputState>,
    nas_path_input: Entity<InputState>,
    nas_user_input: Entity<InputState>,
    nas_pass_input: Entity<InputState>,
    nas_domain_input: Entity<InputState>,
    group_name_input: Entity<InputState>,
    manual_device_input: Entity<InputState>,
    remote_server_input: Entity<InputState>,
    pub(crate) plugin_package_path_input: Entity<InputState>,
    pub(crate) plugin_setting_value_input: Entity<InputState>,
    pub(crate) zone_dsp_value_input: Entity<InputState>,
    pub(crate) plugin_ui_action_input: Entity<InputState>,
    pub(crate) playlist_name_input: Entity<InputState>,
    pub(crate) playlist_desc_input: Entity<InputState>,
    pub(crate) playlist_m3u_path_input: Entity<InputState>,
    pub(crate) playlist_export_path_input: Entity<InputState>,
    pub(crate) playlist_edit_name_input: Entity<InputState>,
    pub(crate) playlist_edit_desc_input: Entity<InputState>,
    pub(crate) playlist_picker_name_input: Entity<InputState>,
    pub(crate) room_create_name_input: Entity<InputState>,
    pub(crate) room_join_invite_input: Entity<InputState>,
    pub(crate) theme_name_input: Entity<InputState>,
    pub(crate) theme_author_input: Entity<InputState>,
    pub(crate) theme_hex_input: Entity<InputState>,
    pub(crate) theme_ui_font_input: Entity<InputState>,
    pub(crate) theme_mono_font_input: Entity<InputState>,
    pub(crate) theme_lyrics_font_input: Entity<InputState>,
    pub(crate) theme_file_path_input: Entity<InputState>,
    pub(crate) volume_slider: Entity<SliderState>,
    pub(crate) volume_slider_dragging: Option<u8>,
    last_volume_drag_sent: Option<Instant>,
    last_synced_slider_volume: Option<(String, u8)>,
    _subscriptions: Vec<Subscription>,
}

impl ResonanceApp {
    pub fn new(
        server_url: String,
        mode_label: String,
        has_embedded_server: bool,
        gui_theme: ResonanceGuiTheme,
        rt: Arc<Runtime>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let client = ResonanceClient::new(&server_url);
        let local_playback = LocalClientPlayback::new();
        let initial_vu_style = gui_theme.visualizers.default_style;
        let saved_themes =
            ResonanceGuiTheme::list_library_themes(&ResonanceGuiTheme::themes_dir());

        let search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Search albums, artists, tracks, composers...")
        });
        let folder_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("/path/to/your/music")
        });
        let nas_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("e.g. Synology NAS"));
        let nas_host_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("192.168.1.20 or nas.local"));
        let nas_path_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("SMB: music/flac  |  NFS: /volume1/music")
        });
        let nas_user_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("NAS username"));
        let nas_pass_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("NAS password").masked(true));
        let nas_domain_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Workgroup / Domain (optional)")
        });
        let group_name_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Group name (e.g. Living Room + Studio)")
        });
        let manual_device_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("bridge://host:8766, mpd://host:6600, or UPnP/OpenHome XML URL")
        });
        let remote_server_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("http://192.168.1.10:8765")
                .default_value(server_url.clone())
        });
        let theme_name_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("My Custom Theme")
                .default_value(gui_theme.name.clone())
        });
        let theme_author_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Your Name")
                .default_value(gui_theme.author.clone())
        });
        let theme_hex_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("#6366F1")
                .default_value(ColorToken::AccentPrimary.get_hex(&gui_theme).to_string())
        });
        let theme_ui_font_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(".SystemUIFont, Inter, Noto Sans...")
                .default_value(gui_theme.typography.ui_font_family.clone())
        });
        let theme_mono_font_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("DejaVu Sans Mono, JetBrains Mono...")
                .default_value(gui_theme.typography.mono_font_family.clone())
        });
        let theme_lyrics_font_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Leave blank to match UI font")
                .default_value(gui_theme.typography.lyrics_font_family.clone())
        });
        let theme_file_path_input = cx.new(|cx| {
            let suggested = ResonanceGuiTheme::themes_dir()
                .join(gui_theme.suggested_export_filename())
                .to_string_lossy()
                .to_string();
            InputState::new(window, cx)
                .placeholder("/path/to/my-theme.resonance-theme.json")
                .default_value(suggested)
        });
        let plugin_package_path_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("/path/to/plugin.rplugin")
        });
        let plugin_setting_value_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Enter value...")
        });
        let zone_dsp_value_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Enter value...")
        });
        let plugin_ui_action_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Paste preset text (e.g. AutoEQ / REW)...")
        });
        let playlist_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Playlist name..."));
        let playlist_desc_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Optional description..."));
        let playlist_m3u_path_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("/path/to/playlist.m3u8"));
        let playlist_export_path_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("/path/to/export.m3u8"));
        let playlist_edit_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Playlist name..."));
        let playlist_edit_desc_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Optional description..."));
        let playlist_picker_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("New playlist name..."));
        let room_create_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("New collaborative room name..."));
        let room_join_invite_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Paste resonance-room://v1/... invite code"));
        let rooms_client = RoomsCompanionClient::with_auth_token(
            std::env::var("RESONANCE_ROOMS_URL")
                .unwrap_or_else(|_| "http://127.0.0.1:8767".to_string()),
            std::env::var("RESONANCE_ROOMS_AUTH_TOKEN").ok(),
        );
        let volume_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(80.0)
        });

        let search_sub = cx.subscribe_in(&search_input, window, |this, state, event, _, cx| {
            match event {
                InputEvent::Change | InputEvent::PressEnter { .. } => {
                    let q = state.read(cx).value().to_string();
                    if q.trim().is_empty() {
                        this.search_seq = this.search_seq.wrapping_add(1);
                        this.search_results = None;
                        if this.page == NavPage::Search {
                            this.page = NavPage::Albums;
                        }
                        cx.notify();
                    } else {
                        this.now_playing_search_open = false;
                        this.page = NavPage::Search;
                        this.run_search(q, cx);
                    }
                }
                InputEvent::Blur
                    if this.page == NavPage::NowPlaying
                        && this.now_playing_search_open
                        && state.read(cx).value().trim().is_empty() =>
                {
                    this.now_playing_search_open = false;
                    cx.notify();
                }
                _ => {}
            }
        });

        let vol_sub = cx.subscribe(&volume_slider, |this, _, event: &SliderEvent, cx| match event {
            SliderEvent::Change(val) => {
                let vol = val.start().round().clamp(0.0, 100.0) as u8;
                this.volume_slider_dragging = Some(vol);
                let should_send = this
                    .last_volume_drag_sent
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(75));
                if should_send {
                    this.last_volume_drag_sent = Some(Instant::now());
                    this.set_active_zone_volume(vol, cx);
                } else {
                    cx.notify();
                }
            }
            SliderEvent::Release(val) => {
                let vol = val.start().round().clamp(0.0, 100.0) as u8;
                this.volume_slider_dragging = None;
                this.last_volume_drag_sent = None;
                this.set_active_zone_volume(vol, cx);
            }
        });

        let remote_server_sub =
            cx.subscribe_in(&remote_server_input, window, |this, _state, event, _, cx| {
                match event {
                    InputEvent::Change => {
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => {
                        this.reconnect_server(cx);
                    }
                    _ => {}
                }
            });

        let plugin_setting_sub = cx.subscribe_in(
            &plugin_setting_value_input,
            window,
            |this, _state, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.commit_active_plugin_setting_edit(window, cx);
                }
            },
        );

        let zone_dsp_setting_sub = cx.subscribe_in(
            &zone_dsp_value_input,
            window,
            |this, _state, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.commit_active_zone_dsp_setting_edit(window, cx);
                }
            },
        );

        let resolved_scale = gui_theme.apply_to_gpui(Some(window), cx);

        let bounds_sub = cx.observe_window_bounds(window, |this, window, cx| {
            let next = this
                .gui_theme
                .resolve_scale(window.scale_factor(), cx.text_scale_factor());
            if (next.rem_scale - this.resolved_scale.rem_scale).abs() > 0.005
                || (next.effective_total_scale - this.resolved_scale.effective_total_scale).abs()
                    > 0.005
            {
                this.resolved_scale = this.gui_theme.apply_to_gpui(Some(window), cx);
                cx.notify();
            }
        });

        let normalized_initial_url = normalize_server_url(&server_url);
        let embedded_server_url = has_embedded_server.then(|| normalized_initial_url.clone());
        let zone_prefs = load_zone_preferences();
        let initial_selected_zone_id =
            zone_prefs.preferred_zone_for_server(&normalized_initial_url);
        let initial_viewport_w: f32 = window.viewport_size().width.into();
        let initial_rem_px: f32 = window.rem_size().into();

        let mut app = Self {
            rt,
            client,
            rooms_client,
            local_playback,
            has_embedded_server,
            embedded_server_url,
            server_url: normalized_initial_url,
            mode_label,
            server_connection_error: None,
            connecting_server: false,
            page: NavPage::Home,
            settings_tab: SettingsTab::Appearance,
            sidebar_order: load_sidebar_order(),
            sidebar_reorder_mode: false,
            view_prefs: LibraryViewPreferences::load(),
            focus_preset: FocusPreset::All,
            selected_genre: None,
            genre_chips_page: 0,
            selected_zone_id: initial_selected_zone_id,
            show_signal_path: false,
            discover_lens: DiscoverLens::HiddenGems,
            discover_seed: None,
            discover_overview: None,
            discover_loading: false,
            analyzing_audio: false,
            gui_theme,
            resolved_scale,
            theme_studio_tab: ThemeStudioTab::Colors,
            selected_color_token: ColorToken::AccentPrimary,
            saved_themes,
            now_playing_tab: NowPlayingTab::Cover,
            now_playing_search_open: false,
            vu_style: initial_vu_style,
            last_vu_style: if initial_vu_style == VuStyle::Off {
                VuStyle::AnalogNeedle
            } else {
                initial_vu_style
            },
            now_playing_meta: None,
            now_playing_loaded_track_id: None,
            now_playing_fetching: false,
            selected_gallery_media_id: None,
            selected_lyrics_provider: None,
            live_meters: AudioMeterSnapshot::default(),
            artwork_cache: HashMap::new(),
            artwork_budget: ArtworkBudgetTracker::default(),
            artwork_loading: HashSet::new(),
            artwork_fetch_sem: Arc::new(tokio::sync::Semaphore::new(6)),
            artist_photo_media_ids: HashMap::new(),
            artist_photo_requested: HashSet::new(),
            artist_fallback_art_ids: HashMap::new(),
            artist_fallback_requested: HashSet::new(),
            artist_photo_fetch_sem: Arc::new(tokio::sync::Semaphore::new(2)),
            refreshing_live_state: false,
            pending_live_refresh: false,
            ws_connected: Arc::new(AtomicBool::new(false)),
            ws_event_task: None,
            transport_epoch: 0,
            in_flight_transport_ops: 0,
            last_previous_restart_at: None,
            main_scroll_handle: ScrollHandle::new(),
            lyrics_scroll_handle: ScrollHandle::new(),
            lyrics_auto_scroll: crate::now_playing::LyricsAutoScrollState::default(),
            section_pages: HashMap::new(),
            section_page_sizes: HashMap::new(),
            loading_more_sections: HashSet::new(),
            search_artists_page: 0,
            search_albums_page: 0,
            search_tracks_page: 0,
            anim_secs: 0.0,
            last_zone_sync_at: Instant::now(),
            synced_position_ms: 0,
            active_seek_drag: None,
            fixed_output_zones: zone_prefs.fixed_output_zones,
            hardware_volume_zones: zone_prefs.hardware_volume_zones,
            last_selected_zone_by_server: zone_prefs.last_selected_zone_by_server,
            last_remote_server_url: zone_prefs.last_remote_server_url,
            viewport_width_px: initial_viewport_w,
            rem_size_px: initial_rem_px,
            nas_protocol: NetworkShareProtocol::Smb,
            nas_authenticated: false,
            nas_nfs_security: NfsSecurity::Krb5i,
            group_selected_members: HashSet::new(),
            embedded_bridge_id: None,
            editing_plugin_setting: None,
            selected_dsp_zone_id: None,
            editing_zone_dsp_setting: None,
            plugin_ui_curves: HashMap::new(),
            active_curve_drag: None,
            selected_curve_handle: HashMap::new(),
            last_curve_eval_at: None,
            last_curve_wheel_at: None,
            active_plugin_ui_action_input: None,
            plugin_ui_action_feedback: HashMap::new(),
            busy_plugin_tests: HashSet::new(),
            busy_plugin_discoveries: HashSet::new(),
            busy_plugin_sync_starts: HashMap::new(),
            busy_plugin_sync_stops: HashSet::new(),
            busy_plugin_ui_actions: HashMap::new(),
            active_source_sync_ids: HashSet::new(),
            snapshot: CoreSnapshot::default(),
            snapshot_library_gen: 0,
            snapshot_queue_gen: 0,
            sort_cache: std::cell::RefCell::new(LibrarySortCache::default()),
            current_album: None,
            current_artist: None,
            current_playlist: None,
            playlist_editing: false,
            playlist_picker_target: None,
            remote_playlists_source: None,
            remote_playlists: Vec::new(),
            loading_remote_playlists: false,
            search_results: None,
            search_seq: 0,
            view_epoch: 0,
            section_load_seq: HashMap::new(),
            album_detail_seq: 0,
            artist_detail_seq: 0,
            playlist_detail_seq: 0,
            discover_seq: 0,
            plugin_ui_eval_seq: HashMap::new(),
            status_banner: None,
            status_banner_seen: None,
            status_banner_expires_at: None,
            error_banner: None,
            error_banner_seen: None,
            error_banner_expires_at: None,
            last_surfaced_zone_error: None,
            scanning: false,
            nas_scanning: false,
            stopping_scan: false,
            nas_mount_busy_ids: HashSet::new(),
            enriching: false,
            discovering: false,
            confirming_factory_reset: false,
            factory_resetting: false,
            search_input,
            folder_input,
            nas_name_input,
            nas_host_input,
            nas_path_input,
            nas_user_input,
            nas_pass_input,
            nas_domain_input,
            group_name_input,
            manual_device_input,
            remote_server_input,
            plugin_package_path_input,
            plugin_setting_value_input,
            zone_dsp_value_input,
            plugin_ui_action_input,
            playlist_name_input,
            playlist_desc_input,
            playlist_m3u_path_input,
            playlist_export_path_input,
            playlist_edit_name_input,
            playlist_edit_desc_input,
            playlist_picker_name_input,
            room_create_name_input,
            room_join_invite_input,
            theme_name_input,
            theme_author_input,
            theme_hex_input,
            theme_ui_font_input,
            theme_mono_font_input,
            theme_lyrics_font_input,
            theme_file_path_input,
            volume_slider,
            volume_slider_dragging: None,
            last_volume_drag_sent: None,
            last_synced_slider_volume: None,
            _subscriptions: vec![
                search_sub,
                vol_sub,
                remote_server_sub,
                plugin_setting_sub,
                zone_dsp_setting_sub,
                bounds_sub,
            ],
        };

        app.refresh_all(cx);
        app.start_server_event_stream(cx);
        app.start_periodic_sync(cx);
        app.start_visual_tick(cx);
        app
    }

    pub(crate) fn set_ui_scale(
        &mut self,
        override_scale: Option<f32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.gui_theme.surfaces.ui_scale_override =
            override_scale.map(|v| (v * 20.0).round() / 20.0);
        self.apply_and_save_theme(Some(window), cx);
    }

    pub(crate) fn nudge_ui_scale(
        &mut self,
        delta: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.resolved_scale.effective_total_scale;
        let next = (current + delta).clamp(UI_SCALE_MIN, UI_SCALE_MAX);
        self.set_ui_scale(Some(next), window, cx);
    }

    /// True when the GUI should expose DACs attached to THIS machine directly via `LocalClientPlayback`
    /// (i.e. whenever connected to a remote server rather than an in-process embedded server on localhost).
    fn use_local_client_dacs(&self) -> bool {
        !self.has_embedded_server
            || !(self.server_url.contains("127.0.0.1") || self.server_url.contains("localhost"))
    }

    /// Compute the fallback HTTP live-sync polling interval in milliseconds.
    /// When the WebSocket push stream is healthy and nothing is playing or scanning,
    /// back off from 1 s to 5 s so idle clients avoid unnecessary HTTP chatter.
    pub(crate) fn periodic_sync_interval_ms(
        ws_connected: bool,
        is_playing: bool,
        has_local_dac_active: bool,
        background_job_active: bool,
    ) -> u64 {
        if is_playing || has_local_dac_active || background_job_active || !ws_connected {
            1_000
        } else {
            5_000
        }
    }

    /// Compute the visual tick sleep interval in milliseconds.
    /// Runs at ~16 Hz (60 ms) during active VU/spectrum/spinner animation, 4 Hz (250 ms) while
    /// transient banners are expiring, and 2 Hz (500 ms) when completely idle.
    pub(crate) fn visual_tick_interval_ms(
        needs_high_rate_anim: bool,
        has_active_banners: bool,
    ) -> u64 {
        if needs_high_rate_anim {
            60
        } else if has_active_banners {
            250
        } else {
            500
        }
    }

    /// Subscribe to `resonance-server`'s `/api/v1/events` WebSocket stream for instant push updates
    /// (zone playback changes, device discovery, library scan completion, playlist/plugin mutations).
    /// Replacing `self.ws_event_task` automatically drops the previous receiver and stops the old task.
    fn start_server_event_stream(&mut self, cx: &mut Context<Self>) {
        let (mut rx, connected) = {
            let _enter = self.rt.enter();
            self.client.spawn_event_listener_with_status()
        };
        self.ws_connected = connected;
        let epoch = self.view_epoch;
        let target_url = self.server_url.clone();

        let task = cx.spawn(async move |this, cx| {
            while let Some(first_ev) = rx.recv().await {
                let mut need_full_refresh = false;
                let mut need_live_refresh = false;
                let classify = |ev: &ServerEvent, full: &mut bool, live: &mut bool| match ev {
                    ServerEvent::LibraryScanCompleted { .. }
                    | ServerEvent::PlaylistCreated { .. }
                    | ServerEvent::PlaylistUpdated { .. }
                    | ServerEvent::PlaylistDeleted { .. }
                    | ServerEvent::PluginInstalled { .. }
                    | ServerEvent::PluginUpdated { .. }
                    | ServerEvent::PluginUninstalled { .. }
                    | ServerEvent::EventsLagged { .. } => {
                        *full = true;
                    }
                    ServerEvent::PluginSourceSyncUpdated { status }
                        if status.state == PluginSourceSyncState::Completed =>
                    {
                        *full = true;
                    }
                    ServerEvent::TrackPositionChanged { .. } => {
                        // Position updates are already smoothly interpolated locally during playback.
                    }
                    _ => {
                        *live = true;
                    }
                };

                classify(&first_ev, &mut need_full_refresh, &mut need_live_refresh);
                // Coalesce any burst of already-queued events into a single refresh.
                while let Ok(more_ev) = rx.try_recv() {
                    classify(&more_ev, &mut need_full_refresh, &mut need_live_refresh);
                }

                if !need_full_refresh && !need_live_refresh {
                    continue;
                }

                let keep_going = this
                    .update(cx, |app, cx| {
                        if app.server_url != target_url || app.view_epoch != epoch {
                            return false;
                        }
                        if need_full_refresh {
                            app.refresh_all(cx);
                        } else if need_live_refresh {
                            app.refresh_live_state(cx);
                        }
                        true
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        });
        self.ws_event_task = Some(task);
    }

    fn start_periodic_sync(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let mut next_interval_ms = 1_000u64;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(next_interval_ms))
                    .await;
                let next_ms = this
                    .update(cx, |app, cx| {
                        app.refresh_live_state(cx);
                        let ws_ok = app.ws_connected.load(Ordering::Acquire);
                        let is_playing = app
                            .snapshot
                            .zones
                            .iter()
                            .any(|z| z.state.status == PlaybackStatus::Playing);
                        let has_local_dac_active = app
                            .active_zone_id()
                            .is_some_and(|zid| is_client_local_zone(&zid));
                        let bg_active = app.scanning
                            || app.nas_scanning
                            || app.enriching
                            || app.discovering
                            || app.snapshot.scan_status.scanning
                            || app.snapshot.enrichment_status.in_progress
                            || app.snapshot.audio_analysis_status.in_progress
                            || app.snapshot.plugin_status.plugins.iter().any(|p| {
                                p.sync_status
                                    .as_ref()
                                    .is_some_and(|s| s.state.is_active())
                            });
                        Self::periodic_sync_interval_ms(
                            ws_ok,
                            is_playing,
                            has_local_dac_active,
                            bg_active,
                        )
                    })
                    .ok();
                let Some(ms) = next_ms else {
                    break;
                };
                next_interval_ms = ms;
            }
        })
        .detach();
    }

    /// Automatically expire transient status banners after 4 seconds and error banners after
    /// 8 seconds so notifications never linger permanently across the UI.
    fn tick_banners(&mut self, cx: &mut Context<Self>) {
        const STATUS_TTL: Duration = Duration::from_secs(4);
        const ERROR_TTL: Duration = Duration::from_secs(8);
        let now = Instant::now();
        let mut changed = false;

        match self.status_banner.as_ref() {
            Some(msg) => {
                if self.status_banner_seen.as_deref() != Some(msg.as_str()) {
                    self.status_banner_seen = Some(msg.clone());
                    self.status_banner_expires_at = Some(now + STATUS_TTL);
                } else if self
                    .status_banner_expires_at
                    .is_some_and(|expires| now >= expires)
                {
                    self.status_banner = None;
                    self.status_banner_seen = None;
                    self.status_banner_expires_at = None;
                    changed = true;
                }
            }
            None => {
                self.status_banner_seen = None;
                self.status_banner_expires_at = None;
            }
        }

        match self.error_banner.as_ref() {
            Some(err) => {
                if self.error_banner_seen.as_deref() != Some(err.as_str()) {
                    self.error_banner_seen = Some(err.clone());
                    self.error_banner_expires_at = Some(now + ERROR_TTL);
                } else if self
                    .error_banner_expires_at
                    .is_some_and(|expires| now >= expires)
                {
                    self.error_banner = None;
                    self.error_banner_seen = None;
                    self.error_banner_expires_at = None;
                    changed = true;
                }
            }
            None => {
                self.error_banner_seen = None;
                self.error_banner_expires_at = None;
            }
        }

        if changed {
            cx.notify();
        }
    }

    /// Adaptive visual refresh loop (~16 Hz when actively animating VU needles, spectrum bars,
    /// waveforms, or spinners; relaxes to 2 Hz when idle so background CPU/GPU stay near zero).
    fn start_visual_tick(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let mut next_sleep_ms: u64 = 60;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(next_sleep_ms))
                    .await;
                let step_secs = next_sleep_ms as f32 / 1000.0;

                let poll_info = this
                    .update(cx, |app, cx| {
                        app.tick_banners(cx);
                        let is_playing = app
                            .active_zone()
                            .is_some_and(|z| z.state.status == PlaybackStatus::Playing);
                        let on_stage = app.page == NavPage::NowPlaying;
                        let on_lyrics = on_stage && app.now_playing_tab == NowPlayingTab::Lyrics;
                        if on_lyrics {
                            app.step_lyrics_auto_scroll(cx);
                        }
                        let on_vu_studio = app.page == NavPage::Settings
                            && app.settings_tab == SettingsTab::Appearance
                            && app.theme_studio_tab == ThemeStudioTab::Visualizers;
                        let plugin_sync_busy = !app.busy_plugin_sync_starts.is_empty()
                            || !app.busy_plugin_sync_stops.is_empty()
                            || !app.busy_plugin_tests.is_empty()
                            || !app.busy_plugin_discoveries.is_empty()
                            || !app.busy_plugin_ui_actions.is_empty()
                            || app.snapshot.plugin_status.plugins.iter().any(|p| {
                                p.sync_status
                                    .as_ref()
                                    .is_some_and(|s| s.state.is_active())
                            });
                        let spinner_active = app.enriching
                            || app.snapshot.enrichment_status.in_progress
                            || app.now_playing_fetching
                            || app.scanning
                            || app.nas_scanning
                            || app.snapshot.scan_status.scanning
                            || plugin_sync_busy;
                        let needs_high_rate_anim = (is_playing && on_stage)
                            || (on_lyrics
                                && (app.lyrics_auto_scroll.needs_animation_tick()
                                    || app.active_seek_drag.is_some()))
                            || on_vu_studio
                            || spinner_active;
                        let has_active_banners =
                            app.status_banner.is_some() || app.error_banner.is_some();
                        if needs_high_rate_anim {
                            app.anim_secs = (app.anim_secs + step_secs).rem_euclid(86_400.0);
                            cx.notify();
                        }
                        let meter_target = if is_playing
                            && ((on_stage && app.now_playing_tab == NowPlayingTab::Cover)
                                || on_vu_studio)
                            && app.vu_style != VuStyle::Off
                        {
                            app.active_zone_id().map(|zid| {
                                (
                                    zid,
                                    app.client.clone(),
                                    app.local_playback.clone(),
                                    Arc::clone(&app.rt),
                                )
                            })
                        } else {
                            None
                        };
                        let computed_sleep = Self::visual_tick_interval_ms(
                            needs_high_rate_anim,
                            has_active_banners,
                        );
                        (meter_target, computed_sleep)
                    })
                    .ok();

                let Some((maybe_target, computed_sleep)) = poll_info else {
                    break;
                };
                next_sleep_ms = computed_sleep;

                // Fetch live PCM meters at ~16 Hz when actively viewing the Now Playing Stage or VU Studio.
                if let Some((zid, client, local, rt)) = maybe_target {
                    let Ok(meters) = spawn_on_tokio(&rt, async move {
                        if is_client_local_zone(&zid) {
                            local.get_zone_meters(&zid).await
                        } else {
                            client.get_zone_meters(&zid).await.unwrap_or_default()
                        }
                    })
                    .await
                    else {
                        break;
                    };
                    let _ = this.update(cx, |app, cx| {
                        app.live_meters = meters;
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    /// Smoothly interpolated playback position in milliseconds for responsive synced lyrics.
    pub(crate) fn current_display_position_ms(&self) -> u64 {
        if let Some(drag) = self.active_seek_drag {
            return drag.preview_ms;
        }
        let Some(zone) = self.active_zone() else {
            return 0;
        };
        let dur = zone.state.duration_ms;
        if zone.state.status == PlaybackStatus::Playing {
            let elapsed = self.last_zone_sync_at.elapsed().as_millis() as u64;
            let est = self.synced_position_ms.saturating_add(elapsed);
            if dur > 0 { est.min(dur) } else { est }
        } else {
            zone.state.position_ms
        }
    }

    pub(crate) fn clear_artwork_cache(&mut self, cx: &mut Context<Self>) {
        for (_, image) in self.artwork_cache.drain() {
            cx.drop_image(image, None);
        }
        self.artwork_budget.clear();
        self.artwork_loading.clear();
        self.artist_fallback_art_ids.clear();
        self.artist_fallback_requested.clear();
        self.clear_artist_photo_state();
    }

    pub(crate) fn touch_cached_artwork(&mut self, key: &str) {
        if self.artwork_cache.contains_key(key) {
            self.artwork_budget.touch(key);
        }
    }

    fn insert_cached_artwork(
        &mut self,
        key: String,
        image: Arc<RenderImage>,
        byte_size: usize,
        cx: &mut Context<Self>,
    ) {
        if let Some(prev) = self.artwork_cache.insert(key.clone(), image) {
            cx.drop_image(prev, None);
        }
        for evicted_key in self.artwork_budget.record_insert(key, byte_size) {
            if let Some(evicted) = self.artwork_cache.remove(&evicted_key) {
                cx.drop_image(evicted, None);
            }
        }
    }

    /// Preload (or refresh LRU recency for) artwork displayed on non-library pages
    /// (`Home`, `NowPlaying`, `Discover`, `Search`).
    pub(crate) fn preload_non_section_page_artwork(&mut self, cx: &mut Context<Self>) {
        let mut art_ids: Vec<String> = Vec::new();
        match self.page {
            NavPage::Home => {
                let album_art = self.cached_album_art_map();
                art_ids.extend(
                    self.snapshot
                        .recently_played_albums
                        .iter()
                        .take(16)
                        .filter_map(|a| a.artwork_id.as_deref().filter(|s| !s.is_empty()))
                        .map(str::to_string),
                );
                art_ids.extend(
                    self.snapshot
                        .albums
                        .iter()
                        .take(16)
                        .filter_map(|a| a.artwork_id.as_deref().filter(|s| !s.is_empty()))
                        .map(str::to_string),
                );
                if let Some(aid) = self
                    .active_zone()
                    .and_then(|z| z.state.current_track.as_ref())
                    .and_then(|t| crate::library_views::resolve_track_artwork_id(t, &album_art))
                {
                    art_ids.push(aid.to_string());
                }
            }
            NavPage::NowPlaying => {
                let album_art = self.cached_album_art_map();
                if let Some(aid) = self
                    .active_zone()
                    .and_then(|z| z.state.current_track.as_ref())
                    .and_then(|t| crate::library_views::resolve_track_artwork_id(t, &album_art))
                {
                    art_ids.push(aid.to_string());
                }
                art_ids.extend(
                    self.snapshot
                        .active_queue
                        .iter()
                        .take(16)
                        .filter_map(|q| {
                            crate::library_views::resolve_track_artwork_id(&q.track, &album_art)
                        })
                        .map(str::to_string),
                );
            }
            NavPage::Discover => {
                if let Some(ref overview) = self.discover_overview {
                    for p in &overview.mix.tracks {
                        if let Some(ref aid) = p.track.artwork_id {
                            art_ids.push(aid.clone());
                        }
                    }
                    for a in &overview.forgotten_albums {
                        if let Some(ref aid) = a.album.artwork_id {
                            art_ids.push(aid.clone());
                        }
                    }
                    for shelf in &overview.plugin_shelves {
                        for item in &shelf.items {
                            if let Some(ref aid) = item.matched_artwork_id {
                                art_ids.push(aid.clone());
                            }
                        }
                    }
                }
            }
            NavPage::Search => {
                if let Some(ref res) = self.search_results {
                    art_ids.extend(collect_search_artwork_ids(res, &self.snapshot.albums));
                }
            }
            _ => {}
        }

        let mut seen = HashSet::new();
        for aid in art_ids {
            if seen.insert(aid.clone()) {
                self.ensure_artwork_loaded(&aid, cx);
            }
        }
    }

    pub(crate) fn clear_artist_photo_state(&mut self) {
        self.artist_photo_media_ids.clear();
        self.artist_photo_requested.clear();
    }

    pub(crate) fn has_enabled_metadata_provider(&self) -> bool {
        self.snapshot.plugin_status.plugins.iter().any(|p| {
            p.enabled
                && p.capabilities
                    .contains(&resonance_core::PluginCapability::MetadataProvider)
        })
    }

    pub(crate) fn record_artist_fallback_artwork(&mut self, artist_id: &str, artwork_id: &str) {
        if artist_id.is_empty() || artwork_id.is_empty() {
            return;
        }
        const MAX_TRACKED_ARTIST_FALLBACKS: usize = 4096;
        if self.artist_fallback_art_ids.len() >= MAX_TRACKED_ARTIST_FALLBACKS
            && !self.artist_fallback_art_ids.contains_key(artist_id)
        {
            self.artist_fallback_art_ids.clear();
        }
        self.artist_fallback_art_ids
            .insert(artist_id.to_string(), artwork_id.to_string());
        if let Some(existing) = self
            .snapshot
            .artists
            .iter_mut()
            .find(|a| a.id == artist_id)
            && existing.artwork_id.as_deref().is_none_or(str::is_empty)
        {
            existing.artwork_id = Some(artwork_id.to_string());
        }
    }

    /// Resolve the best `artwork_cache` key for an artist avatar:
    /// prefers a loaded band photo from an enabled metadata provider plugin (e.g. Wikipedia),
    /// falling back smoothly to the artist's local album/track cover.
    pub(crate) fn resolved_artist_artwork_key(
        &self,
        artist: &Artist,
        fallback_album_art: Option<&str>,
    ) -> Option<String> {
        let photo_mid = self
            .artist_photo_media_ids
            .get(&artist.id)
            .map(String::as_str)
            .or(artist.photo_media_id.as_deref());
        let local_art = resolve_local_artist_artwork_id(
            artist.artwork_id.as_deref(),
            self.artist_fallback_art_ids
                .get(&artist.id)
                .map(String::as_str),
            fallback_album_art,
        );
        resolve_artist_display_artwork_key(
            self.has_enabled_metadata_provider(),
            photo_mid,
            local_art,
            |k| self.artwork_cache.contains_key(k),
        )
    }

    /// Preload an artist's local album cover fallback immediately and, when a metadata
    /// provider plugin is enabled, lazily resolve and load their band photo.
    pub(crate) fn ensure_artist_photo_loaded(
        &mut self,
        artist: &Artist,
        fallback_album_art: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let local_art = resolve_local_artist_artwork_id(
            artist.artwork_id.as_deref(),
            self.artist_fallback_art_ids
                .get(&artist.id)
                .map(String::as_str),
            fallback_album_art,
        )
        .map(str::to_string);

        if let Some(ref local_art) = local_art {
            self.ensure_artwork_loaded(local_art, cx);
        } else if artist.album_count > 0 || artist.track_count > 0 {
            const MAX_TRACKED_ARTIST_FALLBACK_REQS: usize = 4096;
            if self.artist_fallback_requested.len() >= MAX_TRACKED_ARTIST_FALLBACK_REQS {
                self.artist_fallback_requested.clear();
            }
            if self.artist_fallback_requested.insert(artist.id.clone()) {
                let artist_id = artist.id.clone();
                let client = self.client.clone();
                let rt = Arc::clone(&self.rt);
                let sem = Arc::clone(&self.artist_photo_fetch_sem);
                let checked_url = self.server_url.clone();

                cx.spawn(async move |this, cx| {
                    let detail = spawn_on_tokio(&rt, async move {
                        let _permit = sem.acquire_owned().await.ok()?;
                        client.get_artist(&artist_id).await.ok()
                    })
                    .await
                    .ok()
                    .flatten();

                    let _ = this.update(cx, |app, cx| {
                        if app.server_url != checked_url {
                            return;
                        }
                        if let Some(d) = detail {
                            let first_album_art = d
                                .albums
                                .iter()
                                .find_map(|al| al.artwork_id.as_deref().filter(|s| !s.is_empty()));
                            if let Some(art) = resolve_local_artist_artwork_id(
                                d.artist.artwork_id.as_deref(),
                                None,
                                first_album_art,
                            )
                            .map(str::to_string)
                            {
                                app.record_artist_fallback_artwork(&d.artist.id, &art);
                                app.ensure_artwork_loaded(&art, cx);
                                cx.notify();
                            }
                        }
                    });
                })
                .detach();
            }
        }

        if !self.has_enabled_metadata_provider() {
            return;
        }

        if let Some(mid) = self
            .artist_photo_media_ids
            .get(&artist.id)
            .cloned()
            .or_else(|| artist.photo_media_id.clone())
        {
            self.ensure_plugin_media_loaded(&mid, cx);
            return;
        }

        const MAX_TRACKED_ARTIST_PHOTOS: usize = 2048;
        if self.artist_photo_requested.len() >= MAX_TRACKED_ARTIST_PHOTOS {
            self.artist_photo_requested.clear();
        }
        if !self.artist_photo_requested.insert(artist.id.clone()) {
            return;
        }

        let artist_id = artist.id.clone();
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        let sem = Arc::clone(&self.artist_photo_fetch_sem);
        let checked_url = self.server_url.clone();

        cx.spawn(async move |this, cx| {
            let resp = spawn_on_tokio(&rt, async move {
                let _permit = sem.acquire_owned().await.ok()?;
                client.get_artist_photo(&artist_id).await.ok()
            })
            .await
            .ok()
            .flatten();

            let _ = this.update(cx, |app, cx| {
                if app.server_url != checked_url || !app.has_enabled_metadata_provider() {
                    return;
                }
                if let Some(r) = resp {
                    if let Some(mid) = r.photo_media_id {
                        if app.artist_photo_media_ids.len() >= MAX_TRACKED_ARTIST_PHOTOS {
                            app.artist_photo_media_ids.clear();
                        }
                        app.artist_photo_media_ids
                            .insert(r.artist_id.clone(), mid.clone());
                        app.ensure_plugin_media_loaded(&mid, cx);
                        cx.notify();
                    }
                    if let Some(art) = r.artwork_id.filter(|s| !s.is_empty()) {
                        app.record_artist_fallback_artwork(&r.artist_id, &art);
                        app.ensure_artwork_loaded(&art, cx);
                    }
                }
            });
        })
        .detach();
    }

    /// Asynchronously fetch, downscale, and GPU-cache an album cover image from the Resonance server.
    pub(crate) fn ensure_artwork_loaded(&mut self, artwork_id: &str, cx: &mut Context<Self>) {
        if artwork_id.is_empty() {
            return;
        }
        if self.artwork_cache.contains_key(artwork_id) {
            self.artwork_budget.touch(artwork_id);
            return;
        }
        if self.artwork_loading.contains(artwork_id) {
            return;
        }
        let id = artwork_id.to_string();
        let id_for_fetch = id.clone();
        let id_for_log = id.clone();
        let checked_url = self.server_url.clone();
        self.artwork_loading.insert(id.clone());
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        let sem = Arc::clone(&self.artwork_fetch_sem);
        let svg_renderer = cx.svg_renderer();

        cx.spawn(async move |this, cx| {
            let fetched = spawn_on_tokio(&rt, async move {
                let _permit = sem.acquire_owned().await.ok()?;
                client.fetch_artwork_bytes(&id_for_fetch).await.ok()
            })
            .await
            .ok()
            .flatten();

            let decoded = match fetched {
                Some((mime, bytes)) => cx
                    .background_executor()
                    .spawn(async move {
                        let out = decode_bounded_artwork_image(
                            &bytes,
                            &mime,
                            MAX_ARTWORK_TEXTURE_DIM,
                            svg_renderer,
                        );
                        if out.is_none() {
                            tracing::debug!(
                                artwork_id = %id_for_log,
                                mime = %mime,
                                bytes = bytes.len(),
                                "failed to decode artwork image"
                            );
                        }
                        out
                    })
                    .await,
                None => None,
            };

            let _ = this.update(cx, |app, cx| {
                app.artwork_loading.remove(&id);
                if app.server_url != checked_url {
                    if let Some((image, _)) = decoded {
                        cx.drop_image(image, None);
                    }
                    return;
                }
                if let Some((image, byte_size)) = decoded {
                    app.insert_cached_artwork(id, image, byte_size, cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn plugin_media_image(&self, media_id: &str) -> Option<Arc<RenderImage>> {
        self.artwork_cache
            .get(&format!("plugin-media:{media_id}"))
            .cloned()
    }

    /// Asynchronously fetch, downscale, and GPU-cache a sanitized gallery image from `/api/v1/plugin-media/{id}`.
    pub(crate) fn ensure_plugin_media_loaded(&mut self, media_id: &str, cx: &mut Context<Self>) {
        if media_id.is_empty() {
            return;
        }
        let cache_key = format!("plugin-media:{media_id}");
        if self.artwork_cache.contains_key(&cache_key) {
            self.artwork_budget.touch(&cache_key);
            return;
        }
        if self.artwork_loading.contains(&cache_key) {
            return;
        }
        let media_id_for_fetch = media_id.to_string();
        let checked_url = self.server_url.clone();
        self.artwork_loading.insert(cache_key.clone());
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        let sem = Arc::clone(&self.artwork_fetch_sem);
        let svg_renderer = cx.svg_renderer();

        cx.spawn(async move |this, cx| {
            let fetched = spawn_on_tokio(&rt, async move {
                let _permit = sem.acquire_owned().await.ok()?;
                client.fetch_plugin_media_bytes(&media_id_for_fetch).await.ok()
            })
            .await
            .ok()
            .flatten();

            let decoded = match fetched {
                Some((mime, bytes)) => cx
                    .background_executor()
                    .spawn(async move {
                        decode_bounded_artwork_image(
                            &bytes,
                            &mime,
                            MAX_ARTWORK_TEXTURE_DIM,
                            svg_renderer,
                        )
                    })
                    .await,
                None => None,
            };

            let _ = this.update(cx, |app, cx| {
                app.artwork_loading.remove(&cache_key);
                if app.server_url != checked_url {
                    if let Some((image, _)) = decoded {
                        cx.drop_image(image, None);
                    }
                    return;
                }
                if let Some((image, byte_size)) = decoded {
                    app.insert_cached_artwork(cache_key, image, byte_size, cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn scroll_main_to_top(&self) {
        self.main_scroll_handle.set_offset(point(px(0.), px(0.)));
    }

    pub(crate) fn invalidate_async_view_loads(&mut self) {
        self.view_epoch = self.view_epoch.wrapping_add(1);
        self.search_seq = self.search_seq.wrapping_add(1);
        self.album_detail_seq = self.album_detail_seq.wrapping_add(1);
        self.artist_detail_seq = self.artist_detail_seq.wrapping_add(1);
        self.playlist_detail_seq = self.playlist_detail_seq.wrapping_add(1);
        self.discover_seq = self.discover_seq.wrapping_add(1);
        self.section_load_seq.clear();
        self.plugin_ui_eval_seq.clear();
        self.loading_more_sections.clear();
    }

    pub(crate) fn ensure_section_loaded_through(
        &mut self,
        section: LibrarySection,
        needed_end: usize,
        cx: &mut Context<Self>,
    ) {
        if self.loading_more_sections.contains(&section) {
            return;
        }
        let (loaded, server_total) = match section {
            LibrarySection::Albums => (
                self.snapshot.albums.len(),
                self.snapshot.albums_total as usize,
            ),
            LibrarySection::Artists => (
                self.snapshot.artists.len(),
                self.snapshot.artists_total as usize,
            ),
            LibrarySection::Tracks => (
                self.snapshot.tracks.len(),
                (self.snapshot.tracks_total as usize)
                    .max(self.snapshot.stats.total_tracks.max(0) as usize),
            ),
            LibrarySection::Playlists => (
                self.snapshot.playlists.len(),
                self.snapshot.playlists_total as usize,
            ),
            LibrarySection::Queue => return,
        };
        if needed_end <= loaded || loaded >= server_total {
            return;
        }

        let offset = loaded as i64;
        let batch_limit = match section {
            LibrarySection::Tracks => (needed_end - loaded).clamp(500, 2000) as i64,
            _ => (needed_end - loaded).clamp(200, 1000) as i64,
        };
        let filter = if section == LibrarySection::Albums {
            Some(self.current_focus_filter())
        } else {
            None
        };
        let expected_filter = filter.clone();
        let seq = {
            let entry = self.section_load_seq.entry(section).or_insert(0);
            *entry = entry.wrapping_add(1);
            *entry
        };
        let epoch = self.view_epoch;
        let req_server_url = self.server_url.clone();

        self.loading_more_sections.insert(section);
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        cx.notify();

        cx.spawn(async move |this, cx| {
            enum FetchedPage {
                Albums(resonance_core::PaginatedResponse<Album>),
                Artists(resonance_core::PaginatedResponse<Artist>),
                Tracks(resonance_core::PaginatedResponse<Track>),
                Playlists(resonance_core::PaginatedResponse<Playlist>),
            }

            let fetched = spawn_on_tokio(&rt, async move {
                match section {
                    LibrarySection::Albums => client
                        .list_albums_page(filter.as_ref(), batch_limit, offset)
                        .await
                        .ok()
                        .map(FetchedPage::Albums),
                    LibrarySection::Artists => client
                        .list_artists_page(batch_limit, offset)
                        .await
                        .ok()
                        .map(FetchedPage::Artists),
                    LibrarySection::Tracks => client
                        .list_tracks_page(batch_limit, offset)
                        .await
                        .ok()
                        .map(FetchedPage::Tracks),
                    LibrarySection::Playlists => client
                        .list_playlists_page(batch_limit, offset)
                        .await
                        .ok()
                        .map(FetchedPage::Playlists),
                    LibrarySection::Queue => None,
                }
            })
            .await
            .ok()
            .flatten();

            let _ = this.update(cx, |app, cx| {
                if app.view_epoch != epoch
                    || app.server_url != req_server_url
                    || app.section_load_seq.get(&section).copied() != Some(seq)
                {
                    return;
                }
                app.loading_more_sections.remove(&section);
                if section == LibrarySection::Albums
                    && expected_filter.as_ref() != Some(&app.current_focus_filter())
                {
                    cx.notify();
                    return;
                }
                let mut added = 0usize;
                match fetched {
                    Some(FetchedPage::Albums(page)) => {
                        app.snapshot.albums_total = page.total;
                        let existing: HashSet<&str> =
                            app.snapshot.albums.iter().map(|a| a.id.as_str()).collect();
                        let mut to_add = Vec::new();
                        for a in page.items {
                            if !existing.contains(a.id.as_str()) {
                                to_add.push(a);
                            }
                        }
                        added = to_add.len();
                        app.snapshot.albums.extend(to_add);
                    }
                    Some(FetchedPage::Artists(page)) => {
                        app.snapshot.artists_total = page.total;
                        let existing: HashSet<&str> =
                            app.snapshot.artists.iter().map(|a| a.id.as_str()).collect();
                        let mut to_add = Vec::new();
                        for a in page.items {
                            if !existing.contains(a.id.as_str()) {
                                to_add.push(a);
                            }
                        }
                        added = to_add.len();
                        app.snapshot.artists.extend(to_add);
                    }
                    Some(FetchedPage::Tracks(page)) => {
                        app.snapshot.tracks_total = page.total;
                        let existing: HashSet<&str> =
                            app.snapshot.tracks.iter().map(|t| t.id.as_str()).collect();
                        let mut to_add = Vec::new();
                        for t in page.items {
                            if !existing.contains(t.id.as_str()) {
                                to_add.push(t);
                            }
                        }
                        added = to_add.len();
                        app.snapshot.tracks.extend(to_add);
                    }
                    Some(FetchedPage::Playlists(page)) => {
                        app.snapshot.playlists_total = page.total;
                        let existing: HashSet<&str> = app
                            .snapshot
                            .playlists
                            .iter()
                            .map(|p| p.id.as_str())
                            .collect();
                        let mut to_add = Vec::new();
                        for p in page.items {
                            if !existing.contains(p.id.as_str()) {
                                to_add.push(p);
                            }
                        }
                        added = to_add.len();
                        app.snapshot.playlists.extend(to_add);
                    }
                    None => {}
                }
                if added > 0 {
                    app.snapshot_library_gen = app.snapshot_library_gen.wrapping_add(1);
                    app.preload_section_artwork(section, cx);
                    let cur_loaded = match section {
                        LibrarySection::Albums => app.snapshot.albums.len(),
                        LibrarySection::Artists => app.snapshot.artists.len(),
                        LibrarySection::Tracks => app.snapshot.tracks.len(),
                        LibrarySection::Playlists => app.snapshot.playlists.len(),
                        LibrarySection::Queue => 0,
                    };
                    if needed_end > cur_loaded {
                        app.ensure_section_loaded_through(section, needed_end, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Ensure the active playing track's rich metadata (synced lyrics, album-art color palette,
    /// artist bio, album notes, credits & discography) and cover artwork are loaded.
    pub(crate) fn sync_now_playing_context(&mut self, cx: &mut Context<Self>) {
        let Some(track) = self
            .active_zone()
            .and_then(|z| z.state.current_track.clone())
        else {
            self.now_playing_meta = None;
            self.now_playing_loaded_track_id = None;
            self.now_playing_fetching = false;
            self.invalidate_lyrics_auto_scroll();
            return;
        };

        let album_art = self.cached_album_art_map();
        if let Some(art_id) =
            crate::library_views::resolve_track_artwork_id(&track, &album_art).map(str::to_string)
        {
            self.ensure_artwork_loaded(&art_id, cx);
        }

        if self.now_playing_loaded_track_id.as_deref() == Some(track.id.as_str()) {
            return;
        }

        let track_id = track.id.clone();
        let track_id_check = track_id.clone();
        self.now_playing_loaded_track_id = Some(track_id.clone());
        self.now_playing_fetching = true;
        self.selected_gallery_media_id = None;
        self.selected_lyrics_provider = None;
        self.invalidate_lyrics_auto_scroll();
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);

        cx.spawn(async move |this, cx| {
            let fetched = spawn_on_tokio(&rt, async move {
                client.get_now_playing_metadata(&track_id).await.ok()
            })
            .await
            .ok()
            .flatten();

            let _ = this.update(cx, |app, cx| {
                if app.now_playing_loaded_track_id.as_deref() != Some(track_id_check.as_str()) {
                    return;
                }
                app.now_playing_fetching = false;
                if let Some(meta) = fetched {
                    let other_art_ids: Vec<String> = meta
                        .other_albums_by_artist
                        .iter()
                        .take(6)
                        .filter_map(|a| a.artwork_id.clone())
                        .collect();
                    let gallery_ids: Vec<String> = meta
                        .artist_gallery
                        .iter()
                        .map(|g| g.media_id.clone())
                        .collect();
                    app.now_playing_meta = Some(meta);
                    for aid in other_art_ids {
                        app.ensure_artwork_loaded(&aid, cx);
                    }
                    for mid in gallery_ids {
                        app.ensure_plugin_media_loaded(&mid, cx);
                    }
                } else {
                    app.now_playing_loaded_track_id = None;
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Switch the active lyrics provider for the currently playing track via `GET /api/v1/tracks/{id}/lyrics?provider=...`.
    pub(crate) fn select_lyrics_provider(&mut self, provider_id: String, cx: &mut Context<Self>) {
        let Some(track) = self
            .active_zone()
            .and_then(|z| z.state.current_track.clone())
        else {
            return;
        };
        let track_id = track.id.clone();
        let track_id_check = track_id.clone();
        self.selected_lyrics_provider = Some(provider_id.clone());
        self.now_playing_fetching = true;
        self.invalidate_lyrics_auto_scroll();
        cx.notify();

        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        let provider_for_req = provider_id.clone();
        cx.spawn(async move |this, cx| {
            let fetched = spawn_on_tokio(&rt, async move {
                client
                    .get_track_lyrics(&track_id, Some(&provider_for_req), false)
                    .await
                    .ok()
            })
            .await
            .ok()
            .flatten();

            let _ = this.update(cx, |app, cx| {
                if app.now_playing_loaded_track_id.as_deref() != Some(track_id_check.as_str()) {
                    return;
                }
                app.now_playing_fetching = false;
                if let Some(resp) = fetched
                    && let Some(ref mut meta) = app.now_playing_meta
                {
                    meta.lyrics = resp.lyrics;
                    meta.lyrics_providers = resp.available_providers;
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Force a fresh server-side LRCLIB/metadata lookup for the currently playing track and reload Now Playing metadata.
    pub(crate) fn retry_active_track_lyrics(&mut self, cx: &mut Context<Self>) {
        let Some(track) = self
            .active_zone()
            .and_then(|z| z.state.current_track.clone())
        else {
            return;
        };
        let track_id = track.id.clone();
        let track_id_check = track_id.clone();
        self.now_playing_loaded_track_id = Some(track_id.clone());
        self.now_playing_fetching = true;
        self.invalidate_lyrics_auto_scroll();
        cx.notify();

        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let fetched = spawn_on_tokio(&rt, async move {
                let req = EnrichLibraryRequest {
                    force: true,
                    track_ids: vec![track_id.clone()],
                };
                let _ = client.enrich_library(&req).await;
                client.get_now_playing_metadata(&track_id).await.ok()
            })
            .await
            .ok()
            .flatten();

            let _ = this.update(cx, |app, cx| {
                if app.now_playing_loaded_track_id.as_deref() != Some(track_id_check.as_str()) {
                    return;
                }
                app.now_playing_fetching = false;
                if let Some(meta) = fetched {
                    let gallery_ids: Vec<String> = meta
                        .artist_gallery
                        .iter()
                        .map(|g| g.media_id.clone())
                        .collect();
                    app.now_playing_meta = Some(meta);
                    for mid in gallery_ids {
                        app.ensure_plugin_media_loaded(&mid, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Enable LRCLIB and/or MusicBrainz on the server, then immediately fetch metadata for the active track.
    pub(crate) fn enable_metadata_provider_and_refresh(
        &mut self,
        enable_lrclib: bool,
        enable_musicbrainz: bool,
        cx: &mut Context<Self>,
    ) {
        let prev_cfg = self.snapshot.metadata_config.clone();
        let mut next = prev_cfg.clone();
        if enable_lrclib {
            next.enable_lrclib_lyrics = true;
        }
        if enable_musicbrainz {
            next.enable_musicbrainz = true;
        }
        let active_track_id = self
            .active_zone()
            .and_then(|z| z.state.current_track.as_ref().map(|t| t.id.clone()));

        self.snapshot.metadata_config = next.clone();
        self.error_banner = None;
        if let Some(ref track_id) = active_track_id {
            self.now_playing_loaded_track_id = Some(track_id.clone());
            self.now_playing_fetching = true;
        }
        cx.notify();

        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        let track_id_check = active_track_id.clone();
        cx.spawn(async move |this, cx| {
            let result = spawn_on_tokio(&rt, async move {
                let saved = client
                    .update_metadata_config(&next)
                    .await
                    .map_err(|e| e.to_string())?;
                let fetched = if let Some(track_id) = active_track_id {
                    let req = EnrichLibraryRequest {
                        force: true,
                        track_ids: vec![track_id.clone()],
                    };
                    let _ = client.enrich_library(&req).await;
                    client.get_now_playing_metadata(&track_id).await.ok()
                } else {
                    None
                };
                Ok::<_, String>((saved, fetched))
            })
            .await;

            let _ = this.update(cx, |app, cx| {
                match result {
                    Ok(Ok((saved, fetched))) => {
                        app.snapshot.metadata_config = saved;
                        if track_id_check.is_none()
                            || app.now_playing_loaded_track_id == track_id_check
                        {
                            app.now_playing_fetching = false;
                            if let Some(meta) = fetched {
                                let gallery_ids: Vec<String> = meta
                                    .artist_gallery
                                    .iter()
                                    .map(|g| g.media_id.clone())
                                    .collect();
                                app.now_playing_meta = Some(meta);
                                for mid in gallery_ids {
                                    app.ensure_plugin_media_loaded(&mid, cx);
                                }
                            }
                        }
                        app.status_banner = Some(match (enable_lrclib, enable_musicbrainz) {
                            (true, true) => "Enabled LRCLIB lyrics and MusicBrainz metadata".into(),
                            (true, false) => "Enabled LRCLIB lyrics".into(),
                            (false, true) => "Enabled MusicBrainz metadata".into(),
                            (false, false) => "Saved metadata settings".into(),
                        });
                    }
                    Ok(Err(e)) => {
                        app.snapshot.metadata_config = prev_cfg;
                        app.now_playing_fetching = false;
                        app.error_banner = Some(e);
                    }
                    Err(_) => {
                        app.snapshot.metadata_config = prev_cfg;
                        app.now_playing_fetching = false;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn active_zone(&self) -> Option<&Zone> {
        let target_id =
            resolve_preferred_zone_id(self.selected_zone_id.as_deref(), &self.snapshot.zones)?;
        self.snapshot.zones.iter().find(|z| z.id == target_id)
    }

    fn preferred_zone_for_server(&self, normalized_server_url: &str) -> Option<String> {
        self.last_selected_zone_by_server
            .get(normalized_server_url)
            .cloned()
            .or_else(|| self.selected_zone_id.clone())
            .or_else(|| load_zone_preferences().preferred_zone_for_server(normalized_server_url))
    }

    pub(crate) fn zone_has_software_volume_plugin(&self, zone_id: &str) -> bool {
        if is_client_local_zone(zone_id) || self.snapshot.plugin_status.strict_bit_perfect_mode {
            return false;
        }
        if let Some(zs) = self
            .snapshot
            .zone_dsp_status
            .as_ref()
            .filter(|s| s.zone_id == zone_id)
        {
            if zs.bit_perfect_mode || zs.signal_path_bit_perfect {
                return false;
            }
            if !zs.instances.is_empty() {
                return zs
                    .instances
                    .iter()
                    .any(|inst| inst.enabled && inst.settings.contains_key("volume"));
            }
        }
        self.snapshot.plugin_status.plugins.iter().any(|p| {
            p.enabled
                && p.capabilities.contains(&PluginCapability::AudioDsp)
                && p.settings.contains_key("volume")
        })
    }

    pub(crate) fn zone_volume_control_mode(&self, zone: &Zone) -> ZoneVolumeControlMode {
        let defaults_fixed = zone_defaults_to_fixed_output(&zone.id, zone.renderer_kind);
        let locked = self.fixed_output_zones.contains(&zone.id);
        let opted_in = self.hardware_volume_zones.contains(&zone.id);
        let sw_vol = self.zone_has_software_volume_plugin(&zone.id);
        resolve_zone_volume_control_mode(
            zone.capabilities.supports_hardware_volume,
            defaults_fixed,
            locked,
            opted_in,
            sw_vol,
        )
    }

    pub(crate) fn persist_zone_preferences(&self) -> Result<(), String> {
        let prefs = ZonePreferences {
            fixed_output_zones: self.fixed_output_zones.clone(),
            hardware_volume_zones: self.hardware_volume_zones.clone(),
            last_selected_zone_id: self.selected_zone_id.clone(),
            last_selected_zone_by_server: self.last_selected_zone_by_server.clone(),
            last_remote_server_url: self.last_remote_server_url.clone(),
        };
        save_zone_preferences(&prefs)
    }

    pub(crate) fn select_active_zone(&mut self, zone_id: String, cx: &mut Context<Self>) {
        self.selected_zone_id = Some(zone_id.clone());
        self.active_seek_drag = None;
        self.last_previous_restart_at = None;
        if let Some(z) = self.snapshot.zones.iter().find(|z| z.id == zone_id) {
            self.synced_position_ms = z.state.position_ms;
            self.last_zone_sync_at = Instant::now();
        }
        if !self.server_url.is_empty() {
            self.last_selected_zone_by_server
                .insert(self.server_url.clone(), zone_id.clone());
        }
        self.selected_dsp_zone_id = Some(zone_id);
        if let Err(err) = self.persist_zone_preferences() {
            self.error_banner = Some(format!("Could not save active zone preference: {err}"));
        }
        self.refresh_live_state(cx);
        cx.notify();
    }

    pub(crate) fn reapply_client_local_dsp(
        &self,
        zone_id: Option<String>,
        debounce_ms: u64,
        cx: &mut Context<Self>,
    ) {
        if let Some(ref zid) = zone_id
            && !is_client_local_zone(zid)
        {
            return;
        }
        let client = self.client.clone();
        let local = self.local_playback.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let _ = spawn_on_tokio(&rt, async move {
                match zone_id {
                    Some(zid) => local.reapply_dsp_if_playing(&zid, &client, debounce_ms).await,
                    None => local.reapply_dsp_for_all_playing(&client, debounce_ms).await,
                }
            })
            .await;
            let _ = this.update(cx, |app, cx| app.refresh_live_state(cx));
        })
        .detach();
    }

    pub(crate) fn responsive_grid(&self, min_card_rems: f32) -> ResponsiveGridLayout {
        compute_responsive_grid_layout(self.viewport_width_px, self.rem_size_px, min_card_rems)
    }

    pub(crate) fn toggle_zone_fixed_output_lock(
        &mut self,
        zone_id: &str,
        zone_name: &str,
        cx: &mut Context<Self>,
    ) {
        let now_locked = if self.fixed_output_zones.contains(zone_id) {
            self.fixed_output_zones.remove(zone_id);
            false
        } else {
            self.fixed_output_zones.insert(zone_id.to_string());
            true
        };
        if let Err(err) = self.persist_zone_preferences() {
            self.error_banner = Some(format!("Could not save zone output preference: {err}"));
        } else if now_locked {
            self.status_banner = Some(format!("{zone_name} locked to Fixed Output"));
        } else {
            self.status_banner = Some(format!("{zone_name} Device Volume unlocked"));
        }
        cx.notify();
    }

    pub(crate) fn toggle_zone_device_volume(
        &mut self,
        zone_id: &str,
        zone_name: &str,
        cx: &mut Context<Self>,
    ) {
        let now_enabled = if self.hardware_volume_zones.contains(zone_id) {
            self.hardware_volume_zones.remove(zone_id);
            false
        } else {
            self.hardware_volume_zones.insert(zone_id.to_string());
            true
        };
        if let Err(err) = self.persist_zone_preferences() {
            self.error_banner = Some(format!("Could not save zone output preference: {err}"));
        } else if now_enabled {
            self.status_banner = Some(format!("{zone_name} Device Volume enabled"));
        } else {
            self.status_banner = Some(format!("{zone_name} set to Fixed Output"));
        }
        cx.notify();
    }

    pub(crate) fn active_playback_status(
        &self,
    ) -> (PlaybackStatusKind, Option<&resonance_core::SignalPath>) {
        resolve_active_playback_status(
            self.active_zone(),
            self.snapshot.zone_dsp_status.as_ref(),
            self.snapshot.plugin_status.signal_path_bit_perfect,
        )
    }

    pub(crate) fn active_zone_id(&self) -> Option<String> {
        self.active_zone().map(|z| z.id.clone())
    }

    fn current_focus_filter(&self) -> FocusFilter {
        let mut filter = match self.focus_preset {
            FocusPreset::All => FocusFilter::default(),
            FocusPreset::Lossless => FocusFilter {
                lossless_only: true,
                ..Default::default()
            },
            FocusPreset::HiRes => FocusFilter {
                lossless_only: true,
                min_bit_depth: Some(24),
                ..Default::default()
            },
            FocusPreset::Flac => FocusFilter {
                codec: Some(AudioCodec::Flac),
                ..Default::default()
            },
            FocusPreset::Alac => FocusFilter {
                codec: Some(AudioCodec::Alac),
                ..Default::default()
            },
            FocusPreset::Wav => FocusFilter {
                codec: Some(AudioCodec::Wav),
                ..Default::default()
            },
        };
        filter.genre = self.selected_genre.clone();
        filter
    }

    pub(crate) fn refresh_all(&mut self, cx: &mut Context<Self>) {
        let poll_epoch = self.transport_epoch;
        let client = self.client.clone();
        let checked_url = self.server_url.clone();
        let rooms_client = self.rooms_client.clone();
        let local = self.local_playback.clone();
        let include_local_dacs = self.use_local_client_dacs();
        let rt = Arc::clone(&self.rt);
        let filter = self.current_focus_filter();
        let selected_zone = self.selected_zone_id.clone();
        let selected_dsp_zone = self.selected_dsp_zone_id.clone();

        cx.spawn(async move |this, cx| {
            let url_for_err = checked_url.clone();
            let Ok((mut result, health_err)) = spawn_on_tokio(&rt, async move {
                if include_local_dacs {
                    local.refresh_local_dacs().await;
                }

                let health_err = client
                    .health()
                    .await
                    .err()
                    .map(|e| format_connection_error(&e.to_string(), &url_for_err));
                let connected = health_err.is_none();
                let mut devices = if include_local_dacs {
                    local.list_devices().await
                } else {
                    Vec::new()
                };
                let mut zones = if include_local_dacs {
                    local.list_zones().await
                } else {
                    Vec::new()
                };

                if !connected {
                    return (
                        CoreSnapshot {
                            connected: false,
                            devices,
                            zones,
                            ..Default::default()
                        },
                        health_err,
                    );
                }

                let (
                    (
                        stats,
                        albums_page,
                        recently_played_albums,
                        artists_page,
                        tracks_page,
                        playlists_page,
                    ),
                    (server_devices, server_zones, folders, shares, scan_status),
                    (
                        metadata_config,
                        enrichment_status,
                        discover_config,
                        audio_analysis_status,
                        plugin_status,
                        rooms_status,
                    ),
                ) = tokio::join!(
                    async {
                        tokio::join!(
                            async { client.library_stats().await.unwrap_or_default() },
                            async {
                                client
                                    .list_albums_page(Some(&filter), 500, 0)
                                    .await
                                    .unwrap_or_default()
                            },
                            async {
                                client
                                    .list_recently_played_albums(12)
                                    .await
                                    .unwrap_or_default()
                            },
                            async { client.list_artists_page(500, 0).await.unwrap_or_default() },
                            async { client.list_tracks_page(500, 0).await.unwrap_or_default() },
                            async { client.list_playlists_page(500, 0).await.unwrap_or_default() },
                        )
                    },
                    async {
                        tokio::join!(
                            async { client.list_devices().await.unwrap_or_default() },
                            async { client.list_zones().await.unwrap_or_default() },
                            async { client.list_folders().await.unwrap_or_default() },
                            async { client.list_shares().await.unwrap_or_default() },
                            async { client.get_scan_status().await.unwrap_or_default() },
                        )
                    },
                    async {
                        tokio::join!(
                            async { client.get_metadata_config().await.unwrap_or_default() },
                            async { client.get_enrichment_status().await.unwrap_or_default() },
                            async { client.get_discover_config().await.unwrap_or_default() },
                            async { client.get_audio_analysis_status().await.unwrap_or_default() },
                            async {
                                client
                                    .list_plugins()
                                    .await
                                    .unwrap_or_else(|_| default_plugin_manager_status())
                            },
                            async { rooms_client.status().await.ok() },
                        )
                    },
                );

                devices.extend(server_devices);
                zones.extend(server_zones);

                let zid = resolve_preferred_zone_id(selected_zone.as_deref(), &zones);
                let dsp_zid = selected_dsp_zone
                    .filter(|id| zones.iter().any(|z| &z.id == id))
                    .or_else(|| zid.clone())
                    .or_else(|| zones.first().map(|z| z.id.clone()));

                let (active_queue, zone_dsp_status, collaborative_rooms) = tokio::join!(
                    async {
                        match zid {
                            Some(ref id) if is_client_local_zone(id) => local.get_queue(id).await,
                            Some(ref id) => client.get_queue(id).await.unwrap_or_default(),
                            None => Vec::new(),
                        }
                    },
                    async {
                        match dsp_zid {
                            Some(ref id) => client.get_zone_dsp(id).await.ok(),
                            None => None,
                        }
                    },
                    async {
                        if rooms_status.is_some() {
                            rooms_client.list_rooms().await.unwrap_or_default()
                        } else {
                            Vec::new()
                        }
                    },
                );

                (
                    CoreSnapshot {
                        connected,
                        stats,
                        albums: albums_page.items,
                        albums_total: albums_page.total,
                        recently_played_albums,
                        artists: artists_page.items,
                        artists_total: artists_page.total,
                        tracks: tracks_page.items,
                        tracks_total: tracks_page.total,
                        playlists: playlists_page.items,
                        playlists_total: playlists_page.total,
                        devices,
                        zones,
                        active_queue,
                        folders,
                        shares,
                        scan_status,
                        metadata_config,
                        enrichment_status,
                        discover_config,
                        audio_analysis_status,
                        plugin_status,
                        zone_dsp_status,
                        rooms_status,
                        collaborative_rooms,
                    },
                    None,
                )
            })
            .await
            else {
                return;
            };

            let _ = this.update(cx, |app, cx| {
                if app.server_url != checked_url {
                    return;
                }
                let allow_zone_update = crate::transport::should_apply_live_zone_poll(
                    app.transport_epoch,
                    poll_epoch,
                    app.in_flight_transport_ops,
                );
                if !allow_zone_update && !app.snapshot.zones.is_empty() {
                    result.zones = std::mem::take(&mut app.snapshot.zones);
                    result.active_queue = std::mem::take(&mut app.snapshot.active_queue);
                }
                app.snapshot = result;
                app.snapshot_library_gen = app.snapshot_library_gen.wrapping_add(1);
                if allow_zone_update {
                    app.snapshot_queue_gen = app.snapshot_queue_gen.wrapping_add(1);
                }
                app.server_connection_error = health_err;
                if app.selected_dsp_zone_id.is_none() {
                    app.selected_dsp_zone_id = app
                        .snapshot
                        .zone_dsp_status
                        .as_ref()
                        .map(|s| s.zone_id.clone())
                        .or_else(|| app.active_zone_id())
                        .or_else(|| app.snapshot.zones.first().map(|z| z.id.clone()));
                }
                if allow_zone_update
                    && let Some(z) = app.active_zone()
                {
                    app.synced_position_ms = z.state.position_ms;
                    app.last_zone_sync_at = Instant::now();
                }
                if let Some(active_section) = match app.page {
                    NavPage::Artists => Some(LibrarySection::Artists),
                    NavPage::Albums => Some(LibrarySection::Albums),
                    NavPage::Tracks => Some(LibrarySection::Tracks),
                    NavPage::Playlists => Some(LibrarySection::Playlists),
                    _ => None,
                } {
                    let loaded_len = match active_section {
                        LibrarySection::Artists => app.snapshot.artists.len(),
                        LibrarySection::Albums => app.snapshot.albums.len(),
                        LibrarySection::Tracks => app.snapshot.tracks.len(),
                        LibrarySection::Playlists => app.snapshot.playlists.len(),
                        LibrarySection::Queue => 0,
                    };
                    let win = app.section_page_window(active_section, loaded_len);
                    if win.end > loaded_len {
                        app.ensure_section_loaded_through(active_section, win.end, cx);
                    }
                }
                let mut seen_art = HashSet::new();
                let mut art_ids: Vec<String> = Vec::new();
                let mut push_unique = |aid: &str| {
                    if !aid.is_empty() && seen_art.insert(aid.to_string()) {
                        art_ids.push(aid.to_string());
                    }
                };
                let album_art = app.cached_album_art_map();
                if let Some(aid) = app
                    .active_zone()
                    .and_then(|z| z.state.current_track.as_ref())
                    .and_then(|t| crate::library_views::resolve_track_artwork_id(t, &album_art))
                {
                    push_unique(aid);
                }
                for q in app.snapshot.active_queue.iter().take(12) {
                    if let Some(aid) =
                        crate::library_views::resolve_track_artwork_id(&q.track, &album_art)
                    {
                        push_unique(aid);
                    }
                }
                for aid in art_ids {
                    app.ensure_artwork_loaded(&aid, cx);
                }
                app.preload_active_page_artwork(cx);
                // Auto-evaluate declarative UI curves for installed plugins & active zone DSP instances
                let mut ui_targets: Vec<PluginUiTarget> = Vec::new();
                for p in &app.snapshot.plugin_status.plugins {
                    if p.ui.is_some() {
                        ui_targets.push(PluginUiTarget::GlobalPlugin {
                            plugin_id: p.id.clone(),
                        });
                    }
                }
                if let Some(ref zs) = app.snapshot.zone_dsp_status {
                    for inst in &zs.instances {
                        if inst.ui.is_some() {
                            ui_targets.push(PluginUiTarget::ZoneDspInstance {
                                zone_id: zs.zone_id.clone(),
                                instance_id: inst.instance_id.clone(),
                                plugin_id: inst.plugin_id.clone(),
                            });
                        }
                    }
                }
                for tgt in ui_targets {
                    app.evaluate_declarative_ui(tgt, None, cx);
                }
                app.sync_now_playing_context(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Immediately synchronize client-local DAC zones and queue from in-memory state (< 1 ms,
    /// zero network requests) so local Play/Pause/Stop/Next/Prev feedback never waits on remote HTTP polls.
    pub(crate) fn sync_local_zones_fast(&mut self, cx: &mut Context<Self>) {
        if !self.use_local_client_dacs() {
            return;
        }
        let local = self.local_playback.clone();
        let rt = Arc::clone(&self.rt);
        let active_zid = self.active_zone_id();
        let sync_epoch = self.transport_epoch;
        cx.spawn(async move |this, cx| {
            let Ok((local_zones, local_queue)) = spawn_on_tokio(&rt, async move {
                let zones = local.list_zones().await;
                let queue = match active_zid {
                    Some(ref id) if is_client_local_zone(id) => Some(local.get_queue(id).await),
                    _ => None,
                };
                (zones, queue)
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                if !crate::transport::should_apply_live_zone_poll(
                    app.transport_epoch,
                    sync_epoch,
                    app.in_flight_transport_ops,
                ) {
                    return;
                }
                let mut merged = local_zones;
                merged.extend(
                    app.snapshot
                        .zones
                        .iter()
                        .filter(|z| !is_client_local_zone(&z.id))
                        .cloned(),
                );
                let mut changed = false;
                if zones_snapshot_changed(&app.snapshot.zones, &merged) {
                    app.snapshot.zones = merged;
                    changed = true;
                }
                if let Some(queue) = local_queue {
                    let q_changed = app.snapshot.active_queue.len() != queue.len()
                        || app
                            .snapshot
                            .active_queue
                            .iter()
                            .zip(&queue)
                            .any(|(a, b)| a.id != b.id || a.track.id != b.track.id);
                    if q_changed {
                        app.snapshot.active_queue = queue;
                        app.snapshot_queue_gen = app.snapshot_queue_gen.wrapping_add(1);
                        changed = true;
                    }
                }
                if let Some(z) = app.active_zone() {
                    app.synced_position_ms = z.state.position_ms;
                    app.last_zone_sync_at = Instant::now();
                }
                app.sync_now_playing_context(cx);
                if changed {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn refresh_live_state(&mut self, cx: &mut Context<Self>) {
        if self.refreshing_live_state {
            self.pending_live_refresh = true;
            return;
        }
        self.refreshing_live_state = true;
        self.pending_live_refresh = false;
        let poll_epoch = self.transport_epoch;
        let client = self.client.clone();
        let checked_url = self.server_url.clone();
        let local = self.local_playback.clone();
        let include_local_dacs = self.use_local_client_dacs();
        let rt = Arc::clone(&self.rt);
        let zid = self.selected_zone_id.clone();
        let dsp_zid = self.selected_dsp_zone_id.clone();
        let poll_recent = self.page == NavPage::Home;
        let poll_scan = true;
        let poll_plugins = (self.page == NavPage::Settings
            && self.settings_tab == SettingsTab::Plugins)
            || !self.busy_plugin_sync_starts.is_empty()
            || !self.busy_plugin_sync_stops.is_empty()
            || !self.active_source_sync_ids.is_empty()
            || self.snapshot.plugin_status.plugins.iter().any(|p| {
                p.sync_status
                    .as_ref()
                    .is_some_and(|s| s.state.is_active())
            });

        cx.spawn(async move |this, cx| {
            let url_for_err = checked_url.clone();
            let Ok((
                connected,
                health_err,
                zones,
                devices,
                queue,
                enrichment_status,
                zone_dsp_status,
                plugin_status,
                recent_played,
                scan_status,
            )) = spawn_on_tokio(&rt, async move {
                let (local_res, health_err) = tokio::join!(
                    async {
                        if include_local_dacs {
                            local.poll_and_advance(&client).await;
                            let (lz, ld) = tokio::join!(local.list_zones(), local.list_devices());
                            (lz, ld)
                        } else {
                            (Vec::new(), Vec::new())
                        }
                    },
                    async {
                        client
                            .health()
                            .await
                            .err()
                            .map(|e| format_connection_error(&e.to_string(), &url_for_err))
                    },
                );
                let (mut zones, mut devices) = local_res;
                let ok = health_err.is_none();

                let (
                    server_zones,
                    server_devices,
                    enrich_status,
                    plugins,
                    recent_played,
                    scan_st,
                ) = if ok {
                    tokio::join!(
                        async { client.list_zones().await.unwrap_or_default() },
                        async { client.list_devices().await.unwrap_or_default() },
                        async { client.get_enrichment_status().await.unwrap_or_default() },
                        async {
                            if poll_plugins {
                                client.list_plugins().await.ok()
                            } else {
                                None
                            }
                        },
                        async {
                            if poll_recent {
                                client.list_recently_played_albums(12).await.ok()
                            } else {
                                None
                            }
                        },
                        async {
                            if poll_scan {
                                client.get_scan_status().await.ok()
                            } else {
                                None
                            }
                        },
                    )
                } else {
                    (
                        Vec::new(),
                        Vec::new(),
                        EnrichmentStatus::default(),
                        None,
                        None,
                        None,
                    )
                };
                zones.extend(server_zones);
                devices.extend(server_devices);

                let q_id = resolve_preferred_zone_id(zid.as_deref(), &zones);
                let resolved_dsp_zid = dsp_zid
                    .filter(|id| zones.iter().any(|z| &z.id == id))
                    .or_else(|| q_id.clone())
                    .or_else(|| zones.first().map(|z| z.id.clone()));

                let (queue, zone_dsp) = tokio::join!(
                    async {
                        match q_id {
                            Some(ref id) if is_client_local_zone(id) => local.get_queue(id).await,
                            Some(ref id) if ok => client.get_queue(id).await.unwrap_or_default(),
                            _ => Vec::new(),
                        }
                    },
                    async {
                        match resolved_dsp_zid {
                            Some(ref id) if ok => client.get_zone_dsp(id).await.ok(),
                            _ => None,
                        }
                    },
                );
                (
                    ok,
                    health_err,
                    zones,
                    devices,
                    queue,
                    enrich_status,
                    zone_dsp,
                    plugins,
                    recent_played,
                    scan_st,
                )
            })
            .await
            else {
                let _ = this.update(cx, |app, cx| {
                    app.refreshing_live_state = false;
                    if app.pending_live_refresh {
                        app.pending_live_refresh = false;
                        app.refresh_live_state(cx);
                    }
                });
                return;
            };

            let _ = this.update(cx, |app, cx| {
                app.refreshing_live_state = false;
                let rerun_pending = app.pending_live_refresh;
                app.pending_live_refresh = false;
                if app.server_url != checked_url {
                    return;
                }
                let stale_transport_poll = !crate::transport::should_apply_live_zone_poll(
                    app.transport_epoch,
                    poll_epoch,
                    app.in_flight_transport_ops,
                );
                let mut ui_changed = false;
                let was_connected = app.snapshot.connected;
                let was_scanning = app.snapshot.scan_status.scanning;

                if app.snapshot.connected != connected {
                    app.snapshot.connected = connected;
                    ui_changed = true;
                }
                if app.server_connection_error != health_err {
                    app.server_connection_error = health_err;
                    ui_changed = true;
                }

                if !stale_transport_poll && zones_snapshot_changed(&app.snapshot.zones, &zones) {
                    app.snapshot.zones = zones;
                    ui_changed = true;
                }
                if !stale_transport_poll && let Some(z) = app.active_zone().cloned() {
                    if z.state.status == PlaybackStatus::Error
                        && let Some(err) = z.state.last_error
                    {
                        let key = (z.id, err.clone());
                        if app.last_surfaced_zone_error.as_ref() != Some(&key) {
                            app.last_surfaced_zone_error = Some(key);
                            app.error_banner = Some(err);
                            ui_changed = true;
                        }
                    } else if app
                        .last_surfaced_zone_error
                        .as_ref()
                        .is_some_and(|(zid, _)| zid == &z.id)
                    {
                        app.last_surfaced_zone_error = None;
                    }
                }

                let devices_changed = app.snapshot.devices.len() != devices.len()
                    || app.snapshot.devices.iter().zip(&devices).any(|(a, b)| {
                        a.id != b.id || a.name != b.name || a.status != b.status
                    });
                if devices_changed {
                    app.snapshot.devices = devices;
                    ui_changed = true;
                }

                if let Some(st) = scan_status {
                    let local_mounting = (app.nas_scanning || !app.nas_mount_busy_ids.is_empty())
                        && app.snapshot.scan_status.phase == "mounting"
                        && !st.scanning;
                    if !local_mounting {
                        let scan_changed = app.snapshot.scan_status.scanning != st.scanning
                            || app.snapshot.scan_status.phase != st.phase
                            || app.snapshot.scan_status.scanned_files != st.scanned_files
                            || app.snapshot.scan_status.added_tracks != st.added_tracks
                            || app.snapshot.scan_status.updated_tracks != st.updated_tracks
                            || app.snapshot.scan_status.skipped_unchanged != st.skipped_unchanged
                            || app.snapshot.scan_status.error_count != st.error_count
                            || app.snapshot.scan_status.target_label != st.target_label
                            || app.snapshot.scan_status.current_path != st.current_path;
                        if scan_changed {
                            app.snapshot.scan_status = st;
                            ui_changed = true;
                        }
                    }
                }
                if !app.snapshot.scan_status.scanning && app.stopping_scan {
                    app.stopping_scan = false;
                    ui_changed = true;
                }
                let scan_finished = was_scanning && !app.snapshot.scan_status.scanning;

                if let Some(recent) = recent_played {
                    let recent_changed = app.snapshot.recently_played_albums.len() != recent.len()
                        || app
                            .snapshot
                            .recently_played_albums
                            .iter()
                            .zip(&recent)
                            .any(|(a, b)| a.id != b.id || a.artwork_id != b.artwork_id);
                    if recent_changed {
                        let art_ids: Vec<String> = recent
                            .iter()
                            .filter_map(|a| a.artwork_id.clone())
                            .collect();
                        app.snapshot.recently_played_albums = recent;
                        for aid in art_ids {
                            app.ensure_artwork_loaded(&aid, cx);
                        }
                        ui_changed = true;
                    }
                }

                if !stale_transport_poll {
                    let queue_changed = app.snapshot.active_queue.len() != queue.len()
                        || app
                            .snapshot
                            .active_queue
                            .iter()
                            .zip(&queue)
                            .any(|(a, b)| a.id != b.id || a.track.id != b.track.id);
                    if queue_changed {
                        app.snapshot.active_queue = queue;
                        app.snapshot_queue_gen = app.snapshot_queue_gen.wrapping_add(1);
                        ui_changed = true;
                    }
                }

                let enrich_changed = app.snapshot.enrichment_status.in_progress
                    != enrichment_status.in_progress
                    || app.snapshot.enrichment_status.completed_tracks
                        != enrichment_status.completed_tracks
                    || app.snapshot.enrichment_status.total_tracks
                        != enrichment_status.total_tracks
                    || app.snapshot.enrichment_status.current_track
                        != enrichment_status.current_track
                    || app.snapshot.enrichment_status.notice != enrichment_status.notice;
                if enrich_changed {
                    app.snapshot.enrichment_status = enrichment_status;
                    ui_changed = true;
                }

                if let Some(dsp) = zone_dsp_status
                    && zone_dsp_snapshot_changed(app.snapshot.zone_dsp_status.as_ref(), &dsp)
                {
                    app.snapshot.zone_dsp_status = Some(dsp);
                    ui_changed = true;
                }

                let mut sync_finished = false;
                if let Some(p_status) = plugin_status {
                    let mut now_active = HashSet::new();
                    for p in &p_status.plugins {
                        if let Some(ref st) = p.sync_status {
                            if st.state.is_active() {
                                now_active.insert(p.id.clone());
                                app.busy_plugin_sync_starts.remove(&p.id);
                                if st.state == PluginSourceSyncState::Stopping {
                                    app.busy_plugin_sync_stops.remove(&p.id);
                                }
                            } else if app.active_source_sync_ids.contains(&p.id)
                                || app.busy_plugin_sync_starts.contains_key(&p.id)
                                || app.busy_plugin_sync_stops.contains(&p.id)
                            {
                                app.busy_plugin_sync_starts.remove(&p.id);
                                app.busy_plugin_sync_stops.remove(&p.id);
                                sync_finished = true;
                                match st.state {
                                    PluginSourceSyncState::Completed => {
                                        app.status_banner = Some(
                                            crate::plugins_ui::format_sync_outcome_banner(st),
                                        );
                                    }
                                    PluginSourceSyncState::Cancelled => {
                                        app.status_banner = Some(
                                            crate::plugins_ui::format_sync_outcome_banner(st),
                                        );
                                    }
                                    PluginSourceSyncState::Failed => {
                                        app.error_banner = Some(format!(
                                            "{} sync failed: {}",
                                            st.plugin_name,
                                            st.last_error
                                                .as_deref()
                                                .unwrap_or("unknown error")
                                        ));
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    let plugins_changed = app.snapshot.plugin_status.strict_bit_perfect_mode
                        != p_status.strict_bit_perfect_mode
                        || app.snapshot.plugin_status.signal_path_bit_perfect
                            != p_status.signal_path_bit_perfect
                        || app.snapshot.plugin_status.plugins.len() != p_status.plugins.len()
                        || app
                            .snapshot
                            .plugin_status
                            .plugins
                            .iter()
                            .zip(&p_status.plugins)
                            .any(|(a, b)| {
                                a.id != b.id
                                    || a.enabled != b.enabled
                                    || a.status != b.status
                                    || a.sync_status.as_ref().map(|s| {
                                        (
                                            s.state,
                                            s.pages_fetched,
                                            s.tracks_scanned,
                                            s.new_tracks,
                                            s.updated_tracks,
                                        )
                                    }) != b.sync_status.as_ref().map(|s| {
                                        (
                                            s.state,
                                            s.pages_fetched,
                                            s.tracks_scanned,
                                            s.new_tracks,
                                            s.updated_tracks,
                                        )
                                    })
                            });
                    app.active_source_sync_ids = now_active;
                    if plugins_changed || sync_finished {
                        app.snapshot.plugin_status = p_status;
                        ui_changed = true;
                    }
                }
                if !stale_transport_poll
                    && let Some(z) = app.active_zone()
                {
                    if app.synced_position_ms != z.state.position_ms {
                        app.synced_position_ms = z.state.position_ms;
                        ui_changed = true;
                    }
                    app.last_zone_sync_at = Instant::now();
                }
                if (!was_connected && connected) || sync_finished || scan_finished {
                    app.refresh_all(cx);
                    ui_changed = true;
                }
                app.sync_now_playing_context(cx);
                if ui_changed {
                    cx.notify();
                }
                if app.in_flight_transport_ops == 0 && (rerun_pending || stale_transport_poll) {
                    app.refresh_live_state(cx);
                }
            });
        })
        .detach();
    }

    pub(crate) fn open_album(&mut self, album_id: String, cx: &mut Context<Self>) {
        self.album_detail_seq = self.album_detail_seq.wrapping_add(1);
        let seq = self.album_detail_seq;
        let epoch = self.view_epoch;
        let req_server_url = self.server_url.clone();
        self.page = NavPage::AlbumDetail(album_id.clone());
        self.scroll_main_to_top();
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let detail = spawn_on_tokio(&rt, async move { client.get_album(&album_id).await.ok() })
                .await
                .ok()
                .flatten();
            let _ = this.update(cx, |app, cx| {
                if app.album_detail_seq != seq
                    || app.view_epoch != epoch
                    || app.server_url != req_server_url
                {
                    return;
                }
                if let Some(ref d) = detail
                    && let Some(ref aid) = d.album.artwork_id
                {
                    app.ensure_artwork_loaded(aid, cx);
                }
                app.current_album = detail;
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn open_artist(&mut self, artist_id: String, cx: &mut Context<Self>) {
        self.artist_detail_seq = self.artist_detail_seq.wrapping_add(1);
        let seq = self.artist_detail_seq;
        let epoch = self.view_epoch;
        let req_server_url = self.server_url.clone();
        self.page = NavPage::ArtistDetail(artist_id.clone());
        self.scroll_main_to_top();
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let detail =
                spawn_on_tokio(&rt, async move { client.get_artist(&artist_id).await.ok() })
                    .await
                    .ok()
                    .flatten();
            let _ = this.update(cx, |app, cx| {
                if app.artist_detail_seq != seq
                    || app.view_epoch != epoch
                    || app.server_url != req_server_url
                {
                    return;
                }
                if let Some(ref d) = detail {
                    let fallback_art = d
                        .albums
                        .iter()
                        .find_map(|al| al.artwork_id.as_deref().filter(|s| !s.is_empty()));
                    if let Some(discovered) = resolve_local_artist_artwork_id(
                        d.artist.artwork_id.as_deref(),
                        None,
                        fallback_art,
                    )
                    .map(str::to_string)
                    {
                        app.record_artist_fallback_artwork(&d.artist.id, &discovered);
                    }
                    app.ensure_artist_photo_loaded(&d.artist, fallback_art, cx);
                    let art_ids: Vec<String> = d
                        .albums
                        .iter()
                        .filter_map(|al| al.artwork_id.as_deref().filter(|s| !s.is_empty()))
                        .map(str::to_string)
                        .collect();
                    for aid in art_ids {
                        app.ensure_artwork_loaded(&aid, cx);
                    }
                }
                app.current_artist = detail;
                cx.notify();
            });
        })
        .detach();
    }

    fn run_search(&mut self, query: String, cx: &mut Context<Self>) {
        self.search_seq = self.search_seq.wrapping_add(1);
        self.search_artists_page = 0;
        self.search_albums_page = 0;
        self.search_tracks_page = 0;
        self.scroll_main_to_top();
        let seq = self.search_seq;
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let res = spawn_on_tokio(&rt, async move { client.search(&query).await.ok() })
                .await
                .ok()
                .flatten();
            let _ = this.update(cx, |app, cx| {
                if app.search_seq != seq {
                    return;
                }
                if let Some(ref r) = res {
                    let art_ids = collect_search_artwork_ids(r, &app.snapshot.albums);
                    for aid in art_ids {
                        app.ensure_artwork_loaded(&aid, cx);
                    }
                    for artist in &r.artists {
                        if let Some(ref mid) = artist.photo_media_id {
                            app.ensure_plugin_media_loaded(mid, cx);
                        }
                    }
                }
                app.search_results = res;
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn play_track_now(&mut self, track_id: String, cx: &mut Context<Self>) {
        let Some(zone_id) = self.active_zone_id() else {
            self.error_banner =
                Some("No playback zone available. Connect a USB DAC or discover a UPnP/OpenHome streamer in Devices.".into());
            cx.notify();
            return;
        };
        let is_local = is_client_local_zone(&zone_id);
        let client = self.client.clone();
        let local = self.local_playback.clone();
        let rt = Arc::clone(&self.rt);
        let op_epoch = self.begin_transport_op();
        self.last_previous_restart_at = None;
        self.active_seek_drag = None;
        self.synced_position_ms = 0;
        self.last_zone_sync_at = Instant::now();
        self.error_banner = None;
        if let Some(z) = self.snapshot.zones.iter_mut().find(|z| z.id == zone_id) {
            z.state.status = PlaybackStatus::Buffering;
            z.state.position_ms = 0;
        }
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = spawn_on_tokio(&rt, async move {
                if is_local {
                    let track = client.get_track(&track_id).await?;
                    local.play_tracks(&zone_id, vec![track], 0, &client).await
                } else {
                    client.play_tracks(&zone_id, vec![track_id], 0).await
                }
            })
            .await;
            let _ = this.update(cx, |app, cx| {
                if let Ok(res) = res {
                    match res {
                        Ok(path) if app.transport_epoch == op_epoch => {
                            app.status_banner = Some(path.summary());
                            app.error_banner = None;
                        }
                        Ok(_) => {}
                        Err(e) if !is_superseded_track_load(&e) => {
                            app.error_banner = Some(e.to_string());
                        }
                        Err(_) => {}
                    }
                }
                app.finish_transport_op(is_local, cx);
            });
        })
        .detach();
    }

    pub(crate) fn play_tracks_now(
        &mut self,
        tracks: Vec<Track>,
        start_index: usize,
        cx: &mut Context<Self>,
    ) {
        if tracks.is_empty() {
            return;
        }
        let Some(zone_id) = self.active_zone_id() else {
            self.error_banner =
                Some("No playback zone available. Connect a USB DAC or discover a UPnP/OpenHome streamer in Devices.".into());
            cx.notify();
            return;
        };
        let is_local = is_client_local_zone(&zone_id);
        let start = start_index.min(tracks.len() - 1);
        let client = self.client.clone();
        let local = self.local_playback.clone();
        let rt = Arc::clone(&self.rt);
        let op_epoch = self.begin_transport_op();
        self.last_previous_restart_at = None;
        self.active_seek_drag = None;
        self.synced_position_ms = 0;
        self.last_zone_sync_at = Instant::now();
        self.error_banner = None;
        if let Some(z) = self.snapshot.zones.iter_mut().find(|z| z.id == zone_id) {
            let preview = tracks[start].clone();
            z.state.status = PlaybackStatus::Buffering;
            z.state.current_queue_index = Some(start);
            z.state.duration_ms = preview.duration_ms;
            z.state.current_track = Some(preview);
            z.state.position_ms = 0;
            z.queue_len = tracks.len();
        }
        self.sync_now_playing_context(cx);
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = spawn_on_tokio(&rt, async move {
                if is_local {
                    local.play_tracks(&zone_id, tracks, start, &client).await
                } else {
                    let ids: Vec<String> = tracks.into_iter().map(|t| t.id).collect();
                    client.play_tracks(&zone_id, ids, start).await
                }
            })
            .await;
            let _ = this.update(cx, |app, cx| {
                if let Ok(res) = res {
                    match res {
                        Ok(path) if app.transport_epoch == op_epoch => {
                            app.status_banner = Some(path.summary());
                            app.error_banner = None;
                        }
                        Ok(_) => {}
                        Err(e) if !is_superseded_track_load(&e) => {
                            app.error_banner = Some(e.to_string());
                        }
                        Err(_) => {}
                    }
                }
                app.finish_transport_op(is_local, cx);
            });
        })
        .detach();
    }

    pub(crate) fn play_album_now(
        &mut self,
        album_id: String,
        start_index: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(zone_id) = self.active_zone_id() else {
            self.error_banner =
                Some("No playback zone selected. Open Devices & Zones to select a DAC or streamer.".into());
            cx.notify();
            return;
        };
        let is_local = is_client_local_zone(&zone_id);
        let client = self.client.clone();
        let local = self.local_playback.clone();
        let rt = Arc::clone(&self.rt);
        let op_epoch = self.begin_transport_op();
        self.last_previous_restart_at = None;
        self.active_seek_drag = None;
        self.synced_position_ms = 0;
        self.last_zone_sync_at = Instant::now();
        self.error_banner = None;
        if let Some(z) = self.snapshot.zones.iter_mut().find(|z| z.id == zone_id) {
            z.state.status = PlaybackStatus::Buffering;
            z.state.position_ms = 0;
        }
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = spawn_on_tokio(&rt, async move {
                if is_local {
                    let detail = client.get_album(&album_id).await?;
                    local
                        .play_tracks(&zone_id, detail.tracks, start_index, &client)
                        .await
                } else {
                    client.play_album(&zone_id, &album_id, start_index).await
                }
            })
            .await;
            let _ = this.update(cx, |app, cx| {
                if let Ok(res) = res {
                    match res {
                        Ok(path) if app.transport_epoch == op_epoch => {
                            app.status_banner = Some(path.summary());
                            app.error_banner = None;
                        }
                        Ok(_) => {}
                        Err(e) if !is_superseded_track_load(&e) => {
                            app.error_banner = Some(e.to_string());
                        }
                        Err(_) => {}
                    }
                }
                app.finish_transport_op(is_local, cx);
            });
        })
        .detach();
    }

    pub(crate) fn enqueue_track(&mut self, track_id: String, play_next: bool, cx: &mut Context<Self>) {
        let Some(zone_id) = self.active_zone_id() else {
            self.error_banner = Some("No playback zone selected.".into());
            cx.notify();
            return;
        };
        let is_local = is_client_local_zone(&zone_id);
        let client = self.client.clone();
        let local = self.local_playback.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = spawn_on_tokio(&rt, async move {
                if is_local {
                    let track = client.get_track(&track_id).await?;
                    local.enqueue_tracks(&zone_id, vec![track], play_next).await
                } else {
                    client
                        .enqueue_tracks(&zone_id, vec![track_id], play_next)
                        .await
                        .map(|_| ())
                }
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                match res {
                    Ok(()) => {
                        app.status_banner = Some(if play_next {
                            "Queued to Play Next".into()
                        } else {
                            "Added to Zone Queue".into()
                        });
                    }
                    Err(e) => app.error_banner = Some(e.to_string()),
                }
                if is_local {
                    app.sync_local_zones_fast(cx);
                }
                app.refresh_live_state(cx);
            });
        })
        .detach();
    }

    pub(crate) fn set_active_zone_volume(&mut self, volume: u8, cx: &mut Context<Self>) {
        let Some(zone_id) = self.active_zone_id() else {
            return;
        };
        if is_client_local_zone(&zone_id) {
            self.error_banner = Some(
                "Fixed output on this DAC — adjust volume on your DAC or amplifier.".into(),
            );
            cx.notify();
            return;
        }
        let clamped = volume.min(100);
        let should_unmute = clamped > 0 && self.active_zone().is_some_and(|z| z.state.muted);
        if let Some(z) = self.snapshot.zones.iter_mut().find(|z| z.id == zone_id) {
            z.state.hardware_volume = Some(clamped);
            if should_unmute {
                z.state.muted = false;
            }
        }
        cx.notify();

        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = spawn_on_tokio(&rt, async move {
                client.set_volume(&zone_id, clamped).await?;
                if should_unmute {
                    let _ = client.set_mute(&zone_id, false).await;
                }
                Ok::<(), resonance_core::ResonanceError>(())
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                if let Err(e) = res {
                    app.error_banner = Some(e.to_string());
                }
                app.refresh_live_state(cx);
            });
        })
        .detach();
    }

    pub(crate) fn toggle_active_zone_mute(&mut self, cx: &mut Context<Self>) {
        let Some(zone_id) = self.active_zone_id() else {
            return;
        };
        if is_client_local_zone(&zone_id) {
            self.error_banner = Some(
                "Fixed output on this DAC — adjust volume on your DAC or amplifier.".into(),
            );
            cx.notify();
            return;
        }
        let next_muted = !self.active_zone().is_some_and(|z| z.state.muted);
        if let Some(z) = self.snapshot.zones.iter_mut().find(|z| z.id == zone_id) {
            z.state.muted = next_muted;
        }
        cx.notify();

        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = spawn_on_tokio(&rt, async move {
                client.set_mute(&zone_id, next_muted).await
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                if let Err(e) = res {
                    app.error_banner = Some(e.to_string());
                }
                app.refresh_live_state(cx);
            });
        })
        .detach();
    }

    pub(crate) fn nudge_active_zone_volume(&mut self, delta: i16, cx: &mut Context<Self>) {
        let current = self
            .volume_slider_dragging
            .or_else(|| self.active_zone().and_then(|z| z.state.hardware_volume))
            .unwrap_or(50) as i16;
        let next = (current + delta).clamp(0, 100) as u8;
        self.set_active_zone_volume(next, cx);
    }

    pub(crate) fn set_visualizer_style(&mut self, style: VuStyle, cx: &mut Context<Self>) {
        if style != VuStyle::Off {
            self.last_vu_style = style;
        }
        self.vu_style = style;
        cx.notify();
    }

    pub(crate) fn toggle_visualizer(&mut self, cx: &mut Context<Self>) {
        if self.vu_style == VuStyle::Off {
            let restored = if self.last_vu_style == VuStyle::Off {
                VuStyle::AnalogNeedle
            } else {
                self.last_vu_style
            };
            self.vu_style = restored;
        } else {
            self.last_vu_style = self.vu_style;
            self.vu_style = VuStyle::Off;
        }
        cx.notify();
    }

    fn is_any_scan_active(&self) -> bool {
        self.scanning
            || self.nas_scanning
            || !self.nas_mount_busy_ids.is_empty()
            || self.snapshot.scan_status.scanning
    }

    fn trigger_scan(&mut self, cx: &mut Context<Self>) {
        self.trigger_scan_with_mode(false, cx);
    }

    fn trigger_full_scan(&mut self, cx: &mut Context<Self>) {
        self.trigger_scan_with_mode(true, cx);
    }

    fn trigger_scan_with_mode(&mut self, full: bool, cx: &mut Context<Self>) {
        if self.is_any_scan_active() {
            return;
        }
        self.scanning = true;
        self.stopping_scan = false;
        self.status_banner = Some(if full {
            "Running full scan across music library folders...".into()
        } else {
            "Scanning music library folders...".into()
        });
        cx.notify();
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = spawn_on_tokio(&rt, async move {
                if full {
                    client.trigger_full_scan_wait().await
                } else {
                    client.trigger_scan_wait().await
                }
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                app.scanning = false;
                app.stopping_scan = false;
                match res {
                    Ok(report) => {
                        app.status_banner = Some(format!(
                            "Scan complete: {} files (+{} added, ~{} updated, -{} removed) in {} ms",
                            report.scanned_files,
                            report.added_tracks,
                            report.updated_tracks,
                            report.removed_tracks,
                            report.duration_ms
                        ));
                        app.error_banner = None;
                    }
                    Err(e) => app.error_banner = Some(e.to_string()),
                }
                app.refresh_all(cx);
            });
        })
        .detach();
    }

    fn stop_library_scan(&mut self, cx: &mut Context<Self>) {
        if self.stopping_scan || self.snapshot.scan_status.phase == "mounting" {
            return;
        }
        self.stopping_scan = true;
        self.snapshot.scan_status.phase = "stopping".into();
        self.status_banner = Some("Stopping library scan...".into());
        cx.notify();
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = spawn_on_tokio(&rt, async move { client.stop_scan().await }).await else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                match res {
                    Ok(status) => {
                        app.snapshot.scan_status = status;
                        if !app.snapshot.scan_status.scanning {
                            app.stopping_scan = false;
                            app.status_banner = Some("Library scan stopped.".into());
                        }
                        app.error_banner = None;
                    }
                    Err(e) => {
                        app.stopping_scan = false;
                        app.error_banner = Some(e.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn scan_nas_share(
        &mut self,
        share_id: String,
        share_label: String,
        full: bool,
        cx: &mut Context<Self>,
    ) {
        if self.is_any_scan_active() {
            return;
        }
        self.nas_scanning = true;
        self.stopping_scan = false;
        self.error_banner = None;
        self.status_banner = Some(if full {
            format!("Starting full scan of {share_label}...")
        } else {
            format!("Scanning {share_label}...")
        });
        self.snapshot.scan_status = LibraryScanStatus {
            scanning: true,
            phase: "scanning".into(),
            target_label: Some(share_label.clone()),
            ..LibraryScanStatus::default()
        };
        cx.notify();
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) =
                spawn_on_tokio(&rt, async move { client.scan_share(&share_id, full).await }).await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                app.nas_scanning = false;
                app.stopping_scan = false;
                app.snapshot.scan_status.scanning = false;
                match res {
                    Ok(report) => {
                        app.status_banner = Some(format!(
                            "{share_label}: {} files scanned (+{} added, ~{} updated) in {} ms",
                            report.scanned_files,
                            report.added_tracks,
                            report.updated_tracks,
                            report.duration_ms
                        ));
                        app.error_banner = None;
                    }
                    Err(e) => app.error_banner = Some(e.to_string()),
                }
                app.refresh_all(cx);
            });
        })
        .detach();
    }

    fn add_music_folder(&mut self, cx: &mut Context<Self>) {
        if self.is_any_scan_active() {
            return;
        }
        let path = self.folder_input.read(cx).value().trim().to_string();
        if path.is_empty() {
            return;
        }
        self.scanning = true;
        self.stopping_scan = false;
        self.status_banner = Some(format!("Adding and scanning {path}..."));
        cx.notify();
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) =
                spawn_on_tokio(&rt, async move { client.add_folder_wait(&path).await }).await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                app.scanning = false;
                app.stopping_scan = false;
                match res {
                    Ok(r) => {
                        app.status_banner = Some(format!(
                            "Folder added — indexed {} files (+{} new tracks)",
                            r.scanned_files, r.added_tracks
                        ));
                        app.error_banner = None;
                    }
                    Err(e) => app.error_banner = Some(e.to_string()),
                }
                app.refresh_all(cx);
            });
        })
        .detach();
    }

    fn trigger_device_discovery(&mut self, cx: &mut Context<Self>) {
        self.discovering = true;
        self.status_banner =
            Some("Scanning local client DACs & LAN UPnP/OpenHome streamers...".into());
        cx.notify();
        let client = self.client.clone();
        let local = self.local_playback.clone();
        let include_local_dacs = self.use_local_client_dacs();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = spawn_on_tokio(&rt, async move {
                let mut total = 0usize;
                if include_local_dacs {
                    local.refresh_local_dacs().await;
                    total += local.list_devices().await.len();
                }
                match client.discover_devices().await {
                    Ok(devs) => Ok(total + devs.len()),
                    Err(_) if total > 0 => Ok(total),
                    Err(e) => Err(e),
                }
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                app.discovering = false;
                match res {
                    Ok(count) => {
                        app.status_banner =
                            Some(format!("Discovery found {count} audio device(s)"));
                        app.error_banner = None;
                    }
                    Err(e) => app.error_banner = Some(e.to_string()),
                }
                app.refresh_all(cx);
            });
        })
        .detach();
    }

    fn add_manual_device(&mut self, cx: &mut Context<Self>) {
        let url = self.manual_device_input.read(cx).value().trim().to_string();
        if url.is_empty() {
            return;
        }
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) =
                spawn_on_tokio(&rt, async move { client.add_manual_device(&url).await }).await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                match res {
                    Ok(dev) => {
                        app.status_banner = Some(format!(
                            "Connected {} [{}]",
                            dev.name,
                            dev.renderer_kind.display_name()
                        ));
                        app.error_banner = None;
                    }
                    Err(e) => app.error_banner = Some(e.to_string()),
                }
                app.refresh_all(cx);
            });
        })
        .detach();
    }

    fn is_embedded_server_target(&self) -> bool {
        self.has_embedded_server
            && self
                .embedded_server_url
                .as_deref()
                .is_some_and(|e| normalize_server_url(&self.server_url) == e)
    }

    fn connect_to_server_url(&mut self, raw_url: String, cx: &mut Context<Self>) {
        let normalized = normalize_server_url(&raw_url);
        if normalized.is_empty() {
            return;
        }
        self.invalidate_async_view_loads();
        self.clear_artwork_cache(cx);
        self.current_album = None;
        self.current_artist = None;
        self.current_playlist = None;
        self.discover_overview = None;
        self.discover_loading = false;
        self.search_results = None;
        self.plugin_ui_curves.clear();
        self.selected_curve_handle.clear();
        self.plugin_ui_action_feedback.clear();
        self.active_curve_drag = None;
        self.active_plugin_ui_action_input = None;
        self.refreshing_live_state = false;
        self.ws_event_task = None;
        self.ws_connected = Arc::new(AtomicBool::new(false));
        self.server_url = normalized.clone();
        self.client = ResonanceClient::new(&normalized);
        self.mode_label = if self.is_embedded_server_target() {
            "Embedded Server mode".into()
        } else {
            "Remote Server".into()
        };
        self.selected_zone_id = self.preferred_zone_for_server(&normalized);
        self.selected_dsp_zone_id = None;
        self.embedded_bridge_id = None;
        self.connecting_server = true;
        self.server_connection_error = None;
        let epoch = self.view_epoch;
        cx.notify();

        let client = self.client.clone();
        let local = self.local_playback.clone();
        let rt = Arc::clone(&self.rt);
        let target_url = normalized.clone();

        cx.spawn(async move |this, cx| {
            let url_for_err = target_url.clone();
            let Ok(res) = spawn_on_tokio(&rt, async move {
                local.shutdown_all().await;
                client
                    .health()
                    .await
                    .map(|_| ())
                    .map_err(|e| format_connection_error(&e.to_string(), &url_for_err))
            })
            .await
            else {
                return;
            };

            let _ = this.update(cx, |app, cx| {
                if app.server_url != target_url || app.view_epoch != epoch {
                    return;
                }
                app.connecting_server = false;
                match res {
                    Ok(()) => {
                        app.snapshot.connected = true;
                        app.server_connection_error = None;
                        if !app.is_embedded_server_target() {
                            app.last_remote_server_url = Some(app.server_url.clone());
                            let _ = app.persist_zone_preferences();
                        }
                        app.status_banner = Some(if app.is_embedded_server_target() {
                            "Connected to Embedded Server mode".into()
                        } else {
                            format!("Connected to {}", extract_server_host(&app.server_url))
                        });
                        app.start_server_event_stream(cx);
                        app.refresh_all(cx);
                    }
                    Err(reason) => {
                        app.snapshot.connected = false;
                        app.server_connection_error = Some(reason);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn reconnect_server(&mut self, cx: &mut Context<Self>) {
        let raw = self.remote_server_input.read(cx).value().trim().to_string();
        if raw.is_empty() {
            return;
        }
        self.connect_to_server_url(raw, cx);
    }

    fn retry_current_server_connection(&mut self, cx: &mut Context<Self>) {
        let current = self.server_url.clone();
        self.connect_to_server_url(current, cx);
    }

    fn add_nas_share(&mut self, cx: &mut Context<Self>) {
        let name = self.nas_name_input.read(cx).value().trim().to_string();
        let host = self.nas_host_input.read(cx).value().trim().to_string();
        let share_path = self.nas_path_input.read(cx).value().trim().to_string();
        let username = self.nas_user_input.read(cx).value().trim().to_string();
        let password = self.nas_pass_input.read(cx).value().to_string();
        let domain = self.nas_domain_input.read(cx).value().trim().to_string();

        let req = CreateNetworkShareRequest {
            name: if name.is_empty() {
                format!("{} ({})", host, self.nas_protocol)
            } else {
                name
            },
            protocol: self.nas_protocol,
            host,
            share_path,
            mount_point: None,
            authenticated: self.nas_authenticated,
            username: if self.nas_authenticated && !username.is_empty() {
                Some(username)
            } else {
                None
            },
            password: if self.nas_authenticated && !password.is_empty() {
                Some(password)
            } else {
                None
            },
            domain: if self.nas_authenticated && !domain.is_empty() {
                Some(domain)
            } else {
                None
            },
            read_only: true,
            protocol_version: None,
            nfs_security: if self.nas_protocol == NetworkShareProtocol::Nfs {
                Some(if self.nas_authenticated {
                    self.nas_nfs_security
                } else {
                    NfsSecurity::Sys
                })
            } else {
                None
            },
            extra_options: None,
            auto_mount: true,
            mount_now: true,
        };

        if self.is_any_scan_active() {
            return;
        }
        self.nas_scanning = true;
        self.stopping_scan = false;
        self.error_banner = None;
        self.status_banner = Some(format!("Connecting {} share on {}...", req.protocol, req.host));
        self.snapshot.scan_status = LibraryScanStatus {
            scanning: true,
            phase: "mounting".into(),
            target_label: Some(format!("{} ({})", req.name, req.host)),
            ..LibraryScanStatus::default()
        };
        cx.notify();

        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) =
                spawn_on_tokio(&rt, async move { client.add_share(&req).await }).await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                app.nas_scanning = false;
                app.stopping_scan = false;
                app.snapshot.scan_status.scanning = false;
                match res {
                    Ok(resp) => {
                        let scan_msg = resp
                            .scan_report
                            .map(|r| format!(" — indexed {} files (+{} added)", r.scanned_files, r.added_tracks))
                            .unwrap_or_default();
                        app.status_banner = Some(format!(
                            "Connected {} ({}){}",
                            resp.share.name,
                            resp.share.remote_source(),
                            scan_msg
                        ));
                        app.error_banner = None;
                    }
                    Err(e) => app.error_banner = Some(e.to_string()),
                }
                app.refresh_all(cx);
            });
        })
        .detach();
    }

    fn create_zone_group(&mut self, cx: &mut Context<Self>) {
        let mut member_ids: Vec<String> = self.group_selected_members.iter().cloned().collect();
        member_ids.sort();
        if member_ids.len() < 2 {
            self.error_banner = Some("Select at least 2 zones to create a synchronized group.".into());
            cx.notify();
            return;
        }
        let mut expected_family: Option<GuiSyncFamily> = None;
        for zid in &member_ids {
            if let Some(z) = self.snapshot.zones.iter().find(|z| &z.id == zid) {
                let Some(fam) = zone_sync_family(z) else {
                    self.error_banner = Some(format!(
                        "'{}' does not support hardware-synchronized multi-room grouping.",
                        z.name
                    ));
                    cx.notify();
                    return;
                };
                if let Some(prev) = expected_family
                    && prev != fam
                {
                    self.error_banner = Some(
                        "Cannot mix RASP zones and Sonos speakers in the same group; select zones sharing one sync protocol.".into(),
                    );
                    cx.notify();
                    return;
                }
                expected_family = Some(fam);
            }
        }
        let name = self.group_name_input.read(cx).value().trim().to_string();
        let group_name = if name.is_empty() {
            format!("Synced Group ({} zones)", member_ids.len())
        } else {
            name
        };

        let client = self.client.clone();
        let local = self.local_playback.clone();
        let server_url = self.server_url.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = spawn_on_tokio(&rt, async move {
                let local_members: Vec<String> = member_ids
                    .iter()
                    .filter(|id| is_client_local_zone(id))
                    .cloned()
                    .collect();

                let mut registered_bridge_id: Option<String> = None;
                let resolved_members = if local_members.is_empty() {
                    member_ids
                } else {
                    let (bridge_id, mapped) = local
                        .ensure_embedded_bridge_registered(&client, &server_url, &local_members)
                        .await?;
                    registered_bridge_id = Some(bridge_id);
                    member_ids
                        .into_iter()
                        .map(|id| mapped.get(&id).cloned().unwrap_or(id))
                        .collect()
                };

                let req = CreateZoneGroupRequest {
                    name: group_name,
                    member_zone_ids: resolved_members,
                    member_offsets_ms: Default::default(),
                };
                let group_zone = client.create_zone_group(&req).await?;
                Ok::<(Zone, Option<String>), resonance_core::ResonanceError>((
                    group_zone,
                    registered_bridge_id,
                ))
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                match res {
                    Ok((group_zone, registered_bridge_id)) => {
                        if let Some(bid) = registered_bridge_id {
                            app.embedded_bridge_id = Some(bid);
                        }
                        app.group_selected_members.clear();
                        app.selected_zone_id = Some(group_zone.id.clone());
                        if !app.server_url.is_empty() {
                            app.last_selected_zone_by_server
                                .insert(app.server_url.clone(), group_zone.id.clone());
                        }
                        app.selected_dsp_zone_id = Some(group_zone.id.clone());
                        let _ = app.persist_zone_preferences();
                        app.status_banner = Some(format!("Created group '{}'", group_zone.name));
                        app.error_banner = None;
                    }
                    Err(e) => app.error_banner = Some(e.to_string()),
                }
                app.refresh_all(cx);
            });
        })
        .detach();
    }

    fn save_metadata_config(&mut self, next: MetadataConfig, cx: &mut Context<Self>) {
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        self.error_banner = None;
        cx.spawn(async move |this, cx| {
            let Ok(res) =
                spawn_on_tokio(&rt, async move { client.update_metadata_config(&next).await }).await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                match res {
                    Ok(saved) => {
                        app.snapshot.metadata_config = saved.clone();
                        app.status_banner = Some(if saved.write_enriched_metadata_to_files {
                            "Saved metadata settings (writing tags to files enabled)".into()
                        } else {
                            "Saved metadata settings (database only)".into()
                        });
                    }
                    Err(e) => app.error_banner = Some(e.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn trigger_enrich_library(&mut self, force: bool, cx: &mut Context<Self>) {
        if self.enriching {
            return;
        }
        self.enriching = true;
        self.error_banner = None;
        self.status_banner = Some("Fetching lyrics and metadata...".into());
        cx.notify();

        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        let req = EnrichLibraryRequest {
            force,
            track_ids: Vec::new(),
        };
        cx.spawn(async move |this, cx| {
            let Ok(res) =
                spawn_on_tokio(&rt, async move { client.enrich_library(&req).await }).await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                app.enriching = false;
                match res {
                    Ok(rep) => {
                        let summary = format!(
                            "Updated metadata: {} checked, {} lyrics, {} MusicBrainz, {} cached, {} written",
                            rep.tracks_processed,
                            rep.lyrics_fetched,
                            rep.musicbrainz_matched,
                            rep.cache_hits,
                            rep.files_written_on_disk
                        );
                        app.status_banner = Some(match rep.friendly_notice {
                            Some(notice) => format!("{summary} — {notice}"),
                            None => summary,
                        });
                        app.now_playing_loaded_track_id = None;
                        app.refresh_all(cx);
                    }
                    Err(_) => {
                        app.error_banner =
                            Some("Could not reach the server to fetch metadata.".into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    // -------------------------------------------------------------------------
    // Sidebar Order Management
    // -------------------------------------------------------------------------

    fn reorder_sidebar_item(
        &mut self,
        dragged: SidebarItem,
        target: SidebarItem,
        cx: &mut Context<Self>,
    ) {
        if move_sidebar_item(&mut self.sidebar_order, dragged, target) {
            if let Err(err) = save_sidebar_order(&self.sidebar_order) {
                self.error_banner = Some(format!("Could not save sidebar order: {err}"));
            }
            cx.notify();
        }
    }

    fn nudge_sidebar_item_by(
        &mut self,
        item: SidebarItem,
        delta: isize,
        cx: &mut Context<Self>,
    ) {
        if nudge_sidebar_item(&mut self.sidebar_order, item, delta) {
            if let Err(err) = save_sidebar_order(&self.sidebar_order) {
                self.error_banner = Some(format!("Could not save sidebar order: {err}"));
            }
            cx.notify();
        }
    }

    fn reset_sidebar_order(&mut self, cx: &mut Context<Self>) {
        self.sidebar_order = SidebarItem::DEFAULT_ORDER.to_vec();
        if let Err(err) = save_sidebar_order(&self.sidebar_order) {
            self.error_banner = Some(format!("Could not save sidebar order: {err}"));
        } else {
            self.status_banner = Some("Sidebar order reset to default".into());
        }
        cx.notify();
    }

    fn perform_gui_factory_reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.factory_resetting {
            return;
        }
        self.factory_resetting = true;
        self.error_banner = None;
        self.status_banner = None;

        // Clear local Resonance GUI configuration files (never touches external files)
        let local_err = resonance_core::perform_local_client_reset(&ResonanceGuiTheme::config_dir())
            .err()
            .map(|e| e.to_string());

        // Restore live appearance, sidebar, and in-memory view state to defaults
        self.gui_theme = ResonanceGuiTheme::default();
        self.vu_style = self.gui_theme.visualizers.default_style;
        self.last_vu_style = if self.vu_style == VuStyle::Off {
            VuStyle::AnalogNeedle
        } else {
            self.vu_style
        };
        self.resolved_scale = self.gui_theme.apply_to_gpui(Some(window), cx);
        self.sync_theme_inputs(window, cx);
        self.reload_saved_themes();

        self.sidebar_order = SidebarItem::DEFAULT_ORDER.to_vec();
        self.sidebar_reorder_mode = false;
        self.view_prefs = LibraryViewPreferences::default();
        self.focus_preset = FocusPreset::All;
        self.selected_genre = None;
        self.genre_chips_page = 0;
        self.show_signal_path = false;
        self.selected_zone_id = None;
        self.selected_dsp_zone_id = None;
        self.embedded_bridge_id = None;
        self.active_seek_drag = None;
        self.fixed_output_zones.clear();
        self.hardware_volume_zones.clear();
        self.last_selected_zone_by_server.clear();
        self.last_remote_server_url = None;
        self.discover_lens = DiscoverLens::HiddenGems;
        self.discover_seed = None;
        self.discover_overview = None;
        self.now_playing_tab = NowPlayingTab::Cover;
        self.now_playing_search_open = false;
        self.now_playing_meta = None;
        self.now_playing_loaded_track_id = None;
        self.invalidate_async_view_loads();
        self.clear_artwork_cache(cx);
        self.refreshing_live_state = false;
        self.section_pages.clear();
        self.section_page_sizes.clear();
        self.search_artists_page = 0;
        self.search_albums_page = 0;
        self.search_tracks_page = 0;
        self.scroll_main_to_top();
        self.current_album = None;
        self.current_artist = None;
        self.current_playlist = None;
        self.playlist_editing = false;
        self.playlist_picker_target = None;
        self.remote_playlists_source = None;
        self.remote_playlists.clear();
        self.search_results = None;
        self.group_selected_members.clear();
        self.editing_plugin_setting = None;
        self.editing_zone_dsp_setting = None;
        self.plugin_ui_curves.clear();
        self.active_curve_drag = None;
        self.selected_curve_handle.clear();
        self.active_plugin_ui_action_input = None;
        self.plugin_ui_action_feedback.clear();
        self.busy_plugin_tests.clear();
        self.busy_plugin_discoveries.clear();
        self.busy_plugin_sync_starts.clear();
        self.busy_plugin_sync_stops.clear();
        self.busy_plugin_ui_actions.clear();
        self.active_source_sync_ids.clear();
        self.settings_tab = SettingsTab::Appearance;
        self.page = NavPage::Home;
        cx.notify();

        let client = self.client.clone();
        let local = self.local_playback.clone();
        let rt = self.rt.clone();
        cx.spawn(async move |this, cx| {
            let Ok(server_res) = spawn_on_tokio(&rt, async move {
                local.shutdown_all().await;
                client.factory_reset().await
            })
            .await
            else {
                return;
            };

            let _ = this.update(cx, |app, cx| {
                app.factory_resetting = false;
                app.confirming_factory_reset = false;
                app.snapshot = CoreSnapshot::default();
                app.snapshot_library_gen = app.snapshot_library_gen.wrapping_add(1);
                app.snapshot_queue_gen = app.snapshot_queue_gen.wrapping_add(1);
                match (server_res, local_err) {
                    (Ok(_), None) => {
                        app.status_banner =
                            Some("Resonance has been reset to factory settings.".into());
                    }
                    (Ok(_), Some(lerr)) => {
                        app.status_banner = Some("Server reset complete.".into());
                        app.error_banner =
                            Some(format!("Could not clear some local preferences: {lerr}"));
                    }
                    (Err(serr), _) => {
                        app.error_banner = Some(format!(
                            "Local settings were reset, but the server reset failed: {serr}"
                        ));
                    }
                }
                app.refresh_all(cx);
                cx.notify();
            });
        })
        .detach();
    }

    // -------------------------------------------------------------------------
    // Rendering Helpers
    // -------------------------------------------------------------------------

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.active_palette();
        let theme = &self.gui_theme;
        let accent = blend_hex(
            theme.accent_primary_hex(),
            palette.accent_hex,
            theme.surfaces.now_playing_album_tint_strength * 0.45,
        );
        let active_zone_name = self
            .active_zone()
            .map(|z| z.name.clone())
            .unwrap_or_else(|| "No DAC / Streamer".into());
        let active_zone_proto = self
            .active_zone()
            .map(|z| {
                if z.kind == ZoneKind::GroupedRenderers
                    && let Some(ref g) = z.group
                {
                    format!(
                        "SYNCED GROUP • {} zones • {} ms drift",
                        g.members.len(),
                        g.max_drift_ms
                    )
                } else {
                    z.renderer_kind.display_name().to_string()
                }
            })
            .unwrap_or_else(|| "Connect device".into());

        let reorder_mode = self.sidebar_reorder_mode;
        let is_custom_order = self.sidebar_order.as_slice() != SidebarItem::DEFAULT_ORDER;
        let total_items = self.sidebar_order.len();
        let drag_bg = theme.card_elevated_bg();
        let drag_fg = theme.text_primary();
        let item_radius = theme.radius();
        let item_font_size = theme.font_base();

        let nav_rows: Vec<_> = self
            .sidebar_order
            .iter()
            .copied()
            .enumerate()
            .map(|(idx, item)| {
                let (icon, target, active) = match item {
                    SidebarItem::Home => (
                        IconName::LayoutDashboard,
                        NavPage::Home,
                        self.page == NavPage::Home,
                    ),
                    SidebarItem::NowPlaying => (
                        IconName::Star,
                        NavPage::NowPlaying,
                        self.page == NavPage::NowPlaying,
                    ),
                    SidebarItem::Artists => (
                        IconName::User,
                        NavPage::Artists,
                        matches!(self.page, NavPage::Artists | NavPage::ArtistDetail(_)),
                    ),
                    SidebarItem::Albums => (
                        IconName::Folder,
                        NavPage::Albums,
                        matches!(self.page, NavPage::Albums | NavPage::AlbumDetail(_)),
                    ),
                    SidebarItem::Tracks => (
                        IconName::Menu,
                        NavPage::Tracks,
                        self.page == NavPage::Tracks,
                    ),
                    SidebarItem::Playlists => (
                        IconName::BookOpen,
                        NavPage::Playlists,
                        matches!(self.page, NavPage::Playlists | NavPage::PlaylistDetail(_)),
                    ),
                    SidebarItem::Queue => (
                        IconName::Inbox,
                        NavPage::Queue,
                        self.page == NavPage::Queue,
                    ),
                    SidebarItem::Settings => (
                        IconName::Settings,
                        NavPage::Settings,
                        self.page == NavPage::Settings,
                    ),
                };

                let drag_payload = DraggedSidebarItem {
                    item,
                    from_index: idx,
                    icon: icon.clone(),
                    bg: drag_bg,
                    border: rgb(accent),
                    fg: drag_fg,
                    radius: item_radius,
                    font_size: item_font_size,
                };

                h_flex()
                    .id(item.id())
                    .w_full()
                    .items_center()
                    .gap_1()
                    .rounded(item_radius)
                    .border_l_2()
                    .border_color(if active {
                        rgb(accent)
                    } else {
                        rgb(0x000000).opacity(0.0)
                    })
                    .bg(if active {
                        rgb(accent).opacity(0.16)
                    } else {
                        rgb(0x000000).opacity(0.0)
                    })
                    .on_drag(drag_payload, |dragged, _, _, cx| cx.new(|_| dragged.clone()))
                    .drag_over::<DraggedSidebarItem>(move |style, dragged, _, _| {
                        if dragged.item == item {
                            style.opacity(0.45)
                        } else if dragged.from_index > idx {
                            style
                                .bg(rgb(accent).opacity(0.22))
                                .border_t_2()
                                .border_color(rgb(accent))
                        } else {
                            style
                                .bg(rgb(accent).opacity(0.22))
                                .border_b_2()
                                .border_color(rgb(accent))
                        }
                    })
                    .on_drop(cx.listener(
                        move |this, dragged: &DraggedSidebarItem, _, cx| {
                            this.reorder_sidebar_item(dragged.item, item, cx);
                        },
                    ))
                    .child(
                        h_flex()
                            .id(SharedString::from(format!("{}-click", item.id())))
                            .flex_1()
                            .min_w_0()
                            .px_3()
                            .py_2()
                            .gap_2p5()
                            .items_center()
                            .justify_start()
                            .cursor_pointer()
                            .text_color(if active {
                                theme.text_primary()
                            } else {
                                theme.text_secondary()
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.page = target.clone();
                                this.scroll_main_to_top();
                                this.preload_active_page_artwork(cx);
                                cx.notify();
                            }))
                            .when(reorder_mode, |el| {
                                el.child(
                                    div()
                                        .text_size(theme.font_small())
                                        .text_color(theme.text_muted())
                                        .child("⋮⋮"),
                                )
                            })
                            .child(Icon::new(icon).small())
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(item_font_size)
                                    .font_weight(if active {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .child(item.label()),
                            ),
                    )
                    .when(reorder_mode, |el| {
                        el.child(
                            h_flex()
                                .pr_1()
                                .gap_0p5()
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "{}-up",
                                        item.id()
                                    )))
                                    .xsmall()
                                    .ghost()
                                    .label("↑")
                                    .disabled(idx == 0)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.nudge_sidebar_item_by(item, -1, cx);
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "{}-down",
                                        item.id()
                                    )))
                                    .xsmall()
                                    .ghost()
                                    .label("↓")
                                    .disabled(idx + 1 >= total_items)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.nudge_sidebar_item_by(item, 1, cx);
                                    })),
                                ),
                        )
                    })
            })
            .collect();

        v_flex()
            .w(rems(15.5))
            .flex_shrink_0()
            .h_full()
            .bg(theme.sidebar_bg())
            .border_r_1()
            .border_color(theme.border())
            .p_4()
            .justify_between()
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_5()
                    .child(
                        v_flex()
                            .gap_1p5()
                            .child({
                                let is_light =
                                    theme.base_mode == crate::theme::ThemeBaseMode::Light;
                                div()
                                    .id("sidebar-brand-home")
                                    .w_full()
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.page = NavPage::Home;
                                        this.preload_active_page_artwork(cx);
                                        cx.notify();
                                    }))
                                    .child(
                                        img(crate::branding::wordmark_image(is_light))
                                            .w(rems(12.2))
                                            .h(rems(3.85))
                                            .object_fit(ObjectFit::Contain),
                                    )
                            })
                            .child({
                                let host = extract_server_host(&self.server_url);
                                let success_hex = theme.success_hex();
                                let danger_hex = theme.danger_hex();

                                if !self.snapshot.connected {
                                    let (prefix, host_display) =
                                        if self.connecting_server && self.server_connection_error.is_none() {
                                            ("Connecting to", format!("{host}..."))
                                        } else {
                                            ("Failed to connect to", host)
                                        };
                                    h_flex()
                                        .w_full()
                                        .min_w_0()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .size(rems(0.5))
                                                .rounded_full()
                                                .flex_shrink_0()
                                                .bg(rgb(danger_hex)),
                                        )
                                        .child(
                                            h_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .flex_wrap()
                                                .items_center()
                                                .gap_x_1()
                                                .font_family(theme.mono_font())
                                                .text_size(theme.font_mono())
                                                .text_color(rgb(danger_hex))
                                                .font_weight(FontWeight::MEDIUM)
                                                .child(div().whitespace_nowrap().child(prefix))
                                                .child(unbroken_host_span(host_display)),
                                        )
                                        .child(
                                            Button::new("sidebar-reconnect-server")
                                                .xsmall()
                                                .ghost()
                                                .icon(IconName::RotateCw)
                                                .loading(self.connecting_server)
                                                .tooltip("Retry connection")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.retry_current_server_connection(cx);
                                                })),
                                        )
                                        .into_any_element()
                                } else {
                                    let (verdict_label, sub_color) =
                                        match self.active_playback_status().0 {
                                            PlaybackStatusKind::BitPerfect { .. } => {
                                                (Some("BIT-PERFECT"), rgb(accent))
                                            }
                                            PlaybackStatusKind::Downsampling { with_dsp: true } => {
                                                (Some("ENHANCED · DOWNSAMPLED"), rgb(0xF59E0B))
                                            }
                                            PlaybackStatusKind::Downsampling {
                                                with_dsp: false,
                                            } => (Some("DOWNSAMPLED"), rgb(0xF59E0B)),
                                            PlaybackStatusKind::Enhanced { .. } => {
                                                (Some("ENHANCED"), rgb(0xF59E0B))
                                            }
                                            PlaybackStatusKind::NonBitPerfect => {
                                                (Some("NON-BIT-PERFECT"), theme.text_muted())
                                            }
                                            PlaybackStatusKind::Blocked => {
                                                (Some("BLOCKED"), rgb(danger_hex))
                                            }
                                            PlaybackStatusKind::Idle => (None, theme.text_muted()),
                                        };
                                    let target_row: AnyElement =
                                        if self.is_embedded_server_target() {
                                            div()
                                                .w_full()
                                                .min_w_0()
                                                .whitespace_nowrap()
                                                .overflow_hidden()
                                                .text_ellipsis()
                                                .child("Embedded Server mode")
                                                .into_any_element()
                                        } else {
                                            h_flex()
                                                .w_full()
                                                .min_w_0()
                                                .flex_wrap()
                                                .items_center()
                                                .gap_x_1()
                                                .child(
                                                    div()
                                                        .whitespace_nowrap()
                                                        .child("Connected to"),
                                                )
                                                .child(unbroken_host_span(host))
                                                .into_any_element()
                                        };
                                    h_flex()
                                        .w_full()
                                        .min_w_0()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .size(rems(0.5))
                                                .rounded_full()
                                                .flex_shrink_0()
                                                .bg(rgb(success_hex)),
                                        )
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .font_family(theme.mono_font())
                                                .text_size(theme.font_mono())
                                                .text_color(sub_color)
                                                .font_weight(FontWeight::MEDIUM)
                                                .child(target_row)
                                                .when_some(verdict_label, |col, label| {
                                                    col.child(
                                                        div()
                                                            .w_full()
                                                            .min_w_0()
                                                            .whitespace_nowrap()
                                                            .overflow_hidden()
                                                            .text_ellipsis()
                                                            .child(label),
                                                    )
                                                }),
                                        )
                                        .into_any_element()
                                }
                            }),
                    )
                    .child(
                        v_flex()
                            .w_full()
                            .gap_1()
                            .children(nav_rows)
                            .child(
                                h_flex()
                                    .w_full()
                                    .pt_2()
                                    .px_1()
                                    .items_center()
                                    .justify_between()
                                    .gap_1()
                                    .child(
                                        Button::new("sidebar-toggle-reorder")
                                            .xsmall()
                                            .ghost()
                                            .selected(reorder_mode)
                                            .label(if reorder_mode { "Done" } else { "Reorder" })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.sidebar_reorder_mode =
                                                    !this.sidebar_reorder_mode;
                                                cx.notify();
                                            })),
                                    )
                                    .when(reorder_mode || is_custom_order, |el| {
                                        el.child(
                                            Button::new("sidebar-reset-order")
                                                .xsmall()
                                                .ghost()
                                                .label("Reset")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.reset_sidebar_order(cx);
                                                })),
                                        )
                                    }),
                            )
                            .when(reorder_mode, |el| {
                                el.child(
                                    div()
                                        .px_2()
                                        .text_size(theme.font_small())
                                        .text_color(theme.text_muted())
                                        .child("Drag items or click ↑ ↓"),
                                )
                            }),
                    ),
            )
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .child(
                        div()
                            .id("sidebar-active-zone")
                            .w_full()
                            .min_w_0()
                            .p_3()
                            .rounded(theme.radius())
                            .bg(theme.card_elevated_bg())
                            .border_1()
                            .border_color(rgb(accent).opacity(0.32))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.page = NavPage::Settings;
                                this.settings_tab = SettingsTab::DevicesZones;
                                cx.notify();
                            }))
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_size(theme.font_small())
                                            .text_color(theme.text_muted())
                                            .child(theme.format_section_label("Active Output Zone")),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme.font_base())
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text_primary())
                                            .child(active_zone_name),
                                    )
                                    .child(
                                        div()
                                            .font_family(theme.mono_font())
                                            .text_size(theme.font_mono())
                                            .text_color(rgb(theme.accent_secondary_hex()))
                                            .child(active_zone_proto),
                                    ),
                            ),
                    )
                    .child({
                        let about_active = self.page == NavPage::Settings
                            && self.settings_tab == SettingsTab::About;
                        h_flex()
                            .id("sidebar-about-link")
                            .w_full()
                            .min_w_0()
                            .px_2()
                            .py_1()
                            .rounded(theme.radius())
                            .items_center()
                            .justify_between()
                            .cursor_pointer()
                            .bg(if about_active {
                                rgb(accent).opacity(0.14)
                            } else {
                                rgb(0x000000).opacity(0.0)
                            })
                            .hover(|s| s.bg(theme.card_elevated_bg()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.page = NavPage::Settings;
                                this.settings_tab = SettingsTab::About;
                                cx.notify();
                            }))
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        Icon::new(IconName::Info).xsmall().text_color(
                                            if about_active {
                                                rgb(accent)
                                            } else {
                                                theme.text_muted()
                                            },
                                        ),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme.font_small())
                                            .text_color(if about_active {
                                                theme.text_primary()
                                            } else {
                                                theme.text_muted()
                                            })
                                            .child("About Resonance"),
                                    ),
                            )
                            .child(
                                div()
                                    .font_family(theme.mono_font())
                                    .text_size(theme.font_mono())
                                    .text_color(theme.text_muted())
                                    .child(concat!("v", env!("CARGO_PKG_VERSION"))),
                            )
                    }),
            )
    }

    fn render_top_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.gui_theme;
        let focus_chip = |id: &'static str, label: &'static str, preset: FocusPreset| {
            Button::new(id)
                .small()
                .ghost()
                .selected(self.focus_preset == preset)
                .label(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.focus_preset = preset;
                    this.reset_section_page(LibrarySection::Albums);
                    this.refresh_all(cx);
                }))
        };

        h_flex()
            .w_full()
            .min_w_0()
            .flex_wrap()
            .px_5()
            .py_3()
            .bg(theme.top_bar_bg())
            .border_b_1()
            .border_color(theme.border())
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                h_flex()
                    .items_center()
                    .flex_wrap()
                    .gap_3()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex_1()
                            .min_w(rems(12.0))
                            .max_w(rems(22.0))
                            .child(Input::new(&self.search_input)),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .flex_wrap()
                            .gap_1()
                            .child(
                                div()
                                    .text_size(theme.font_small())
                                    .text_color(theme.text_muted())
                                    .mr_1()
                                    .child(theme.format_section_label("Focus:")),
                            )
                            .child(focus_chip("f-all", "All", FocusPreset::All))
                            .child(focus_chip("f-lossless", "Lossless", FocusPreset::Lossless))
                            .child(focus_chip("f-hires", "Hi-Res 24-bit+", FocusPreset::HiRes))
                            .child(focus_chip("f-flac", "FLAC", FocusPreset::Flac))
                            .child(focus_chip("f-alac", "ALAC", FocusPreset::Alac))
                            .child(focus_chip("f-wav", "WAV", FocusPreset::Wav)),
                    ),
            )
            .child(
                h_flex()
                    .items_center()
                    .flex_shrink_0()
                    .gap_2()
                    // Quick global Display Scale control (− Auto (150%) +)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_0p5()
                            .px_1p5()
                            .py_0p5()
                            .rounded(theme.radius())
                            .bg(theme.card_elevated_bg())
                            .border_1()
                            .border_color(theme.border())
                            .child(
                                Button::new("btn-scale-dec-top")
                                    .small()
                                    .ghost()
                                    .label("−")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.nudge_ui_scale(-0.10, window, cx);
                                    })),
                            )
                            .child(
                                Button::new("btn-scale-reset-top")
                                    .small()
                                    .ghost()
                                    .label(self.resolved_scale.display_label())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.set_ui_scale(None, window, cx);
                                    })),
                            )
                            .child(
                                Button::new("btn-scale-inc-top")
                                    .small()
                                    .ghost()
                                    .label("+")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.nudge_ui_scale(0.10, window, cx);
                                    })),
                            ),
                    )
                    .child(
                        Button::new("btn-discover-top")
                            .small()
                            .outline()
                            .icon(IconName::Star)
                            .selected(self.page == NavPage::Discover)
                            .loading(self.discover_loading)
                            .label("Discover")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_discover(None, false, cx);
                            })),
                    )
                    .child({
                        let scan_busy = self.is_any_scan_active();
                        let is_stopping = self.stopping_scan
                            || self.snapshot.scan_status.phase == "stopping";
                        let can_stop =
                            scan_busy && self.snapshot.scan_status.phase != "mounting";
                        let scan_label = if scan_busy {
                            if is_stopping {
                                "Stopping…".to_string()
                            } else if self.snapshot.scan_status.phase == "mounting" {
                                "Mounting…".to_string()
                            } else if self.snapshot.scan_status.scanned_files > 0 {
                                format!("Scanning ({})…", self.snapshot.scan_status.scanned_files)
                            } else {
                                "Scanning…".to_string()
                            }
                        } else {
                            "Rescan".to_string()
                        };
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                Button::new("btn-rescan-top")
                                    .small()
                                    .outline()
                                    .icon(IconName::Search)
                                    .loading(scan_busy)
                                    .label(scan_label)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.trigger_scan(cx);
                                    })),
                            )
                            .when(can_stop, |row| {
                                row.child(
                                    Button::new("btn-stop-scan-top")
                                        .small()
                                        .danger()
                                        .ghost()
                                        .loading(is_stopping)
                                        .disabled(is_stopping)
                                        .label(if is_stopping { "Stopping…" } else { "Stop" })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.stop_library_scan(cx);
                                        })),
                                )
                            })
                    }),
            )
    }

    fn render_banners(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let theme = &self.gui_theme;
        if let Some(ref err) = self.error_banner {
            let danger = theme.danger_hex();
            let clean_msg = format_user_error_message(err);
            return Some(
                h_flex()
                    .mx_6()
                    .mt_3()
                    .px_3p5()
                    .py_2p5()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .rounded(theme.radius())
                    .bg(theme.card_elevated_bg())
                    .border_1()
                    .border_color(rgb(danger).opacity(0.65))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_2p5()
                            .child(
                                div()
                                    .size(rems(1.25))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(rgb(danger).opacity(0.18))
                                    .border_1()
                                    .border_color(rgb(danger).opacity(0.55))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(danger))
                                    .child("!"),
                            )
                            .child(
                                render_text_preserving_hosts(&clean_msg)
                                    .flex_1()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text_primary()),
                            ),
                    )
                    .child(
                        Button::new("dismiss-error-banner")
                            .xsmall()
                            .ghost()
                            .label("✕")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.error_banner = None;
                                this.error_banner_seen = None;
                                this.error_banner_expires_at = None;
                                cx.notify();
                            })),
                    ),
            );
        }
        if let Some(ref msg) = self.status_banner {
            let accent = theme.accent_primary_hex();
            return Some(
                h_flex()
                    .mx_6()
                    .mt_3()
                    .px_3p5()
                    .py_2()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .rounded(theme.radius())
                    .bg(theme.card_elevated_bg())
                    .border_1()
                    .border_color(rgb(accent).opacity(0.65))
                    .child(
                        render_text_preserving_hosts(msg)
                            .flex_1()
                            .text_sm()
                            .text_color(theme.text_primary()),
                    )
                    .child(
                        Button::new("dismiss-status-banner")
                            .xsmall()
                            .ghost()
                            .label("✕")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.status_banner = None;
                                this.status_banner_seen = None;
                                this.status_banner_expires_at = None;
                                cx.notify();
                            })),
                    ),
            );
        }
        None
    }

    fn render_home(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let stats = &self.snapshot.stats;

        let stat_card = |label: &'static str, value: String, accent: u32| {
            div()
                .flex_1()
                .min_w(rems(8.5))
                .p_4()
                .rounded_lg()
                .bg(self.gui_theme.card_bg())
                .border_1()
                .border_color(self.gui_theme.border())
                .child(
                    v_flex()
                        .gap_1()
                        .child(div().text_xs().text_color(self.gui_theme.text_muted()).child(label))
                        .child(
                            div()
                                .text_2xl()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(accent))
                                .child(value),
                        ),
                )
        };

        let home_grid_limit = ((self.responsive_grid(11.5).cols as usize) * 2).clamp(6, 12);
        let recently_played: Vec<Album> = self
            .snapshot
            .recently_played_albums
            .iter()
            .take(home_grid_limit)
            .cloned()
            .collect();
        let recent_albums: Vec<Album> = self
            .snapshot
            .albums
            .iter()
            .take(home_grid_limit)
            .cloned()
            .collect();

        v_flex()
            .w_full()
            .min_w_0()
            .p_6()
            .gap_6()
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .gap_3p5()
                    .child(
                        img(crate::branding::app_icon_image())
                            .size(rems(3.25))
                            .flex_shrink_0()
                            .object_fit(ObjectFit::Contain),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .text_size(self.gui_theme.font_heading())
                                    .font_weight(self.gui_theme.typography.heading_font_weight.to_gpui())
                                    .text_color(self.gui_theme.text_primary())
                                    .child("Welcome to Resonance"),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(self.gui_theme.text_muted())
                                    .child("Audiophile music player, streamer-aware music server & library manager."),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .flex_wrap()
                    .gap_4()
                    .child(stat_card("ALBUMS", stats.total_albums.to_string(), 0xf8fafc))
                    .child(stat_card("ARTISTS", stats.total_artists.to_string(), 0xf8fafc))
                    .child(stat_card("LOSSLESS TRACKS", stats.lossless_tracks.to_string(), 0xa855f7))
                    .child(stat_card("HI-RES (>16/48)", stats.hi_res_tracks.to_string(), 0xf59e0b))
                    .child(stat_card("OUTPUT ZONES", self.snapshot.zones.len().to_string(), 0x10b981)),
            )
            .when(
                !recently_played.is_empty() || !self.snapshot.albums.is_empty(),
                |col| {
                    col.child(
                        v_flex()
                            .w_full()
                            .min_w_0()
                            .gap_3()
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_lg()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(self.gui_theme.text_primary())
                                            .child("Recently Played"),
                                    ),
                            )
                            .child(if recently_played.is_empty() {
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .p_5()
                                    .rounded_lg()
                                    .bg(self.gui_theme.card_bg())
                                    .border_1()
                                    .border_color(self.gui_theme.border())
                                    .text_sm()
                                    .text_color(self.gui_theme.text_muted())
                                    .child("No recently played albums yet — play any album or track to see it here.")
                                    .into_any_element()
                            } else {
                                self.render_album_cards_with_prefix(
                                    &recently_played,
                                    "home-played",
                                    cx,
                                )
                                .into_any_element()
                            }),
                    )
                },
            )
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_3()
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(self.gui_theme.text_primary())
                                    .child("Recently Added Albums"),
                            )
                            .child(
                                Button::new("home-all-albums")
                                    .small()
                                    .ghost()
                                    .label("View All Albums ->")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.page = NavPage::Albums;
                                        this.preload_active_page_artwork(cx);
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(self.render_album_cards_with_prefix(&recent_albums, "home-added", cx)),
            )
    }

    pub(crate) fn render_album_cards(&self, albums: &[Album], cx: &mut Context<Self>) -> impl IntoElement {
        self.render_album_cards_with_prefix(albums, "al", cx)
    }

    pub(crate) fn render_album_cards_with_prefix(
        &self,
        albums: &[Album],
        id_prefix: &str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        if albums.is_empty() {
            return div()
                .w_full()
                .min_w_0()
                .p_8()
                .rounded_lg()
                .bg(self.gui_theme.card_bg())
                .border_1()
                .border_color(self.gui_theme.border())
                .child(
                    v_flex()
                        .gap_3()
                        .items_center()
                        .child(
                            div()
                                .text_base()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(self.gui_theme.text_primary())
                                .child("No albums indexed yet"),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(self.gui_theme.text_muted())
                                .child("Add a music folder in Settings to build your library."),
                        )
                        .child(
                            Button::new(SharedString::from(format!("{id_prefix}-empty-go-settings")))
                                .primary()
                                .label("Configure Music Folders")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.page = NavPage::Settings;
                                    this.settings_tab = SettingsTab::LibraryStorage;
                                    cx.notify();
                                })),
                        ),
                );
        }

        let accent = self.gui_theme.accent_primary_hex();
        let card_hover_bg = self.gui_theme.card_elevated_bg();
        let grid = self.responsive_grid(11.5);
        div()
            .w_full()
            .min_w_0()
            .grid()
            .grid_cols(grid.cols)
            .gap_4()
            .children(albums.iter().map(|album| {
            let album_id = album.id.clone();
            let play_id = album.id.clone();
            let badge = album.format_badge();
            let is_hires = album.max_bit_depth.unwrap_or(16) > 16
                || album.max_sample_rate.unwrap_or(44_100) > 48_000;
            let badge_label = if badge.is_empty() {
                "LOSSLESS".to_string()
            } else {
                badge
            };

            div()
                .w_full()
                .min_w_0()
                .p_3()
                .rounded_lg()
                .bg(self.gui_theme.card_bg())
                .border_1()
                .border_color(self.gui_theme.border())
                .hover(move |s| {
                    s.border_color(rgb(accent).opacity(0.65))
                        .bg(card_hover_bg)
                })
                .child(
                    v_flex()
                        .gap_2()
                        .child(
                            v_flex()
                                .id(SharedString::from(format!("open-{id_prefix}-card-{}", album.id)))
                                .gap_2()
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_album(album_id.clone(), cx);
                                }))
                                .child(
                                    div()
                                        .relative()
                                        .w_full()
                                        .h(px(grid.art_side_px))
                                        .rounded_md()
                                        .overflow_hidden()
                                        .child(self.render_cover_art_box(
                                            album.artwork_id.as_deref(),
                                            &album.title,
                                            accent,
                                            false,
                                        ))
                                        .child(
                                            div()
                                                .absolute()
                                                .bottom(px(6.0))
                                                .right(px(6.0))
                                                .px_2()
                                                .py_0p5()
                                                .rounded_sm()
                                                .bg(if is_hires {
                                                    rgb(0x451a03).opacity(0.92)
                                                } else {
                                                    rgb(0x0f1018).opacity(0.84)
                                                })
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(if is_hires {
                                                    rgb(0xfbbf24)
                                                } else {
                                                    rgb(0xd8b4fe)
                                                })
                                                .child(badge_label),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(self.gui_theme.text_primary())
                                        .child(truncate(&album.title, 22)),
                                )
                                .child({
                                    let artist = album
                                        .album_artist_name
                                        .as_deref()
                                        .unwrap_or("Unknown Artist");
                                    let subtitle = match crate::library_views::format_release_year(
                                        album.release_date.as_deref(),
                                    ) {
                                        Some(y) => format!("{} · {y}", truncate(artist, 18)),
                                        None => truncate(artist, 24),
                                    };
                                    div()
                                        .text_xs()
                                        .text_color(self.gui_theme.text_muted())
                                        .child(subtitle)
                                }),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .mt_1()
                                .child(
                                    Button::new(SharedString::from(format!("play-{id_prefix}-{}", album.id)))
                                        .xsmall()
                                        .primary()
                                        .label("Play")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.play_album_now(play_id.clone(), 0, cx);
                                        })),
                                ),
                        ),
                )
        }))
    }

    fn render_genre_filter_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let genres = self.cached_genres();
        if genres.is_empty() && self.selected_genre.is_none() {
            return None;
        }
        let theme = &self.gui_theme;
        const GENRES_PER_PAGE: usize = 16;
        let win = crate::library_views::compute_page_window(
            self.genre_chips_page,
            GENRES_PER_PAGE,
            genres.len(),
        );
        let visible_genres = &genres[win.start..win.end];
        let active_genre = self.selected_genre.clone();

        Some(
            h_flex()
                .w_full()
                .min_w_0()
                .flex_wrap()
                .items_center()
                .gap_1p5()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.text_muted())
                        .mr_1()
                        .child(if genres.len() > GENRES_PER_PAGE {
                            format!("Genres ({}/{}):", win.page_index + 1, win.total_pages)
                        } else {
                            "Genres:".to_string()
                        }),
                )
                .child(
                    Button::new("genre-chip-all")
                        .xsmall()
                        .ghost()
                        .selected(active_genre.is_none())
                        .label("All")
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.selected_genre.is_some() {
                                this.selected_genre = None;
                                this.reset_section_page(LibrarySection::Albums);
                                this.refresh_all(cx);
                            }
                        })),
                )
                .when_some(active_genre.clone(), |row, sel| {
                    let in_visible = visible_genres
                        .iter()
                        .any(|(g, _)| g.eq_ignore_ascii_case(&sel));
                    row.when(!in_visible, |r| {
                        r.child(
                            Button::new("genre-chip-active-pinned")
                                .xsmall()
                                .ghost()
                                .selected(true)
                                .label(format!("{sel} ×"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.selected_genre = None;
                                    this.reset_section_page(LibrarySection::Albums);
                                    this.refresh_all(cx);
                                })),
                        )
                    })
                })
                .children(visible_genres.iter().enumerate().map(|(i, (genre, count))| {
                    let is_selected = active_genre
                        .as_deref()
                        .is_some_and(|g| g.eq_ignore_ascii_case(genre));
                    let g_clone = genre.clone();
                    Button::new(SharedString::from(format!("genre-chip-{i}-{genre}")))
                        .xsmall()
                        .ghost()
                        .selected(is_selected)
                        .label(format!("{genre} ({count})"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let same = this
                                .selected_genre
                                .as_deref()
                                .is_some_and(|cur| cur.eq_ignore_ascii_case(&g_clone));
                            this.selected_genre = if same { None } else { Some(g_clone.clone()) };
                            this.reset_section_page(LibrarySection::Albums);
                            this.refresh_all(cx);
                        }))
                }))
                .when(win.total_pages > 1, |row| {
                    let cur = win.page_index;
                    let last = win.total_pages.saturating_sub(1);
                    row.child(
                        Button::new("genre-chips-prev")
                            .xsmall()
                            .outline()
                            .disabled(cur == 0)
                            .label("‹")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.genre_chips_page = cur.saturating_sub(1);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("genre-chips-next")
                            .xsmall()
                            .outline()
                            .disabled(cur >= last)
                            .label("›")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.genre_chips_page = (cur + 1).min(last);
                                cx.notify();
                            })),
                    )
                })
                .into_any_element(),
        )
    }

    fn render_albums_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let total_albums = (self.snapshot.albums_total as usize).max(self.snapshot.albums.len());
        v_flex()
            .w_full()
            .min_w_0()
            .p_6()
            .gap_4()
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_size(self.gui_theme.font_heading())
                            .font_weight(self.gui_theme.typography.heading_font_weight.to_gpui())
                            .text_color(self.gui_theme.text_primary())
                            .child(format!("Albums ({total_albums})")),
                    ),
            )
            .when_some(self.render_playlist_picker_banner(cx), |col, picker| {
                col.child(picker)
            })
            .child(self.render_view_and_sort_bar(
                LibrarySection::Albums,
                &self.view_prefs.albums,
                |this, field, cx| {
                    this.view_prefs.albums.select_sort(field);
                    this.reset_section_page(LibrarySection::Albums);
                    this.persist_view_prefs();
                    this.preload_section_artwork(LibrarySection::Albums, cx);
                    cx.notify();
                },
                |this, cx| {
                    this.view_prefs.albums.flip_or_reshuffle();
                    this.reset_section_page(LibrarySection::Albums);
                    this.persist_view_prefs();
                    this.preload_section_artwork(LibrarySection::Albums, cx);
                    cx.notify();
                },
                cx,
            ))
            .when_some(self.render_genre_filter_bar(cx), |col, bar| col.child(bar))
            .child(self.render_albums_collection(cx))
    }

    fn render_album_detail(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(ref detail) = self.current_album else {
            return v_flex()
                .w_full()
                .min_w_0()
                .p_6()
                .child(Label::new("Loading album details..."));
        };
        let album = &detail.album;
        let album_id = album.id.clone();
        let accent = self.gui_theme.accent_primary_hex();

        v_flex()
            .w_full()
            .min_w_0()
            .p_6()
            .gap_5()
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_4()
                            .items_center()
                            .child(
                                div()
                                    .size(rems(7.75))
                                    .flex_shrink_0()
                                    .rounded_xl()
                                    .overflow_hidden()
                                    .border_1()
                                    .border_color(rgb(0x2e3244))
                                    .child(self.render_cover_art_box(
                                        album.artwork_id.as_deref(),
                                        &album.title,
                                        accent,
                                        false,
                                    )),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1()
                                    .child(
                                        h_flex().child(
                                            Button::new("back-to-albums")
                                                .xsmall()
                                                .ghost()
                                                .label("<- Back to Albums")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.page = NavPage::Albums;
                                                    this.preload_active_page_artwork(cx);
                                                    cx.notify();
                                                })),
                                        ),
                                    )
                                    .child(
                                        div()
                                            .text_size(self.gui_theme.font_heading())
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(self.gui_theme.text_primary())
                                            .child(album.title.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(self.gui_theme.text_muted())
                                            .child(format!(
                                                "{} • {} • {} tracks",
                                                album
                                                    .album_artist_name
                                                    .as_deref()
                                                    .unwrap_or("Unknown Artist"),
                                                album.format_badge(),
                                                detail.tracks.len()
                                            )),
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("detail-play-album")
                                    .primary()
                                    .label("Play Album")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.play_album_now(album_id.clone(), 0, cx);
                                    })),
                            )
                            .child({
                                let al_id = album.id.clone();
                                let al_title = album.title.clone();
                                Button::new("detail-add-album-playlist")
                                    .outline()
                                    .label("+ Playlist")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.playlist_picker_target =
                                            Some(PlaylistPickerTarget::Album {
                                                album_id: al_id.clone(),
                                                label: format!("Album: {al_title}"),
                                            });
                                        cx.notify();
                                    }))
                            }),
                    ),
            )
            .when_some(self.render_playlist_picker_banner(cx), |col, picker| {
                col.child(picker)
            })
            .child(self.render_track_rows(&detail.tracks, Some(album.id.clone()), cx))
    }

    fn render_artists_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let total_artists =
            (self.snapshot.artists_total as usize).max(self.snapshot.artists.len());
        v_flex()
            .w_full()
            .min_w_0()
            .p_6()
            .gap_4()
            .child(
                div()
                    .text_size(self.gui_theme.font_heading())
                    .font_weight(self.gui_theme.typography.heading_font_weight.to_gpui())
                    .text_color(self.gui_theme.text_primary())
                    .child(format!("Artists ({total_artists})")),
            )
            .child(self.render_view_and_sort_bar(
                LibrarySection::Artists,
                &self.view_prefs.artists,
                |this, field, cx| {
                    this.view_prefs.artists.select_sort(field);
                    this.reset_section_page(LibrarySection::Artists);
                    this.persist_view_prefs();
                    this.preload_section_artwork(LibrarySection::Artists, cx);
                    cx.notify();
                },
                |this, cx| {
                    this.view_prefs.artists.flip_or_reshuffle();
                    this.reset_section_page(LibrarySection::Artists);
                    this.persist_view_prefs();
                    this.preload_section_artwork(LibrarySection::Artists, cx);
                    cx.notify();
                },
                cx,
            ))
            .child(self.render_artists_collection(cx))
    }

    fn render_artist_detail(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(ref detail) = self.current_artist else {
            return v_flex().w_full().min_w_0().p_6().child(Label::new("Loading artist..."));
        };
        v_flex()
            .w_full()
            .min_w_0()
            .p_6()
            .gap_4()
            .child(
                h_flex().child(
                    Button::new("back-artists")
                        .xsmall()
                        .ghost()
                        .label("<- Back to Artists")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.page = NavPage::Artists;
                            this.scroll_main_to_top();
                            this.preload_active_page_artwork(cx);
                            cx.notify();
                        })),
                ),
            )
            .child({
                let accent = self.gui_theme.accent_primary_hex();
                let fallback_art = detail
                    .albums
                    .iter()
                    .find_map(|al| al.artwork_id.as_deref().filter(|s| !s.is_empty()));
                let art_key = self.resolved_artist_artwork_key(&detail.artist, fallback_art);
                h_flex()
                    .items_center()
                    .gap_4()
                    .child(
                        div()
                            .size(rems(4.5))
                            .flex_shrink_0()
                            .rounded_full()
                            .overflow_hidden()
                            .border_1()
                            .border_color(self.gui_theme.border())
                            .child(self.render_cover_art_box(
                                art_key.as_deref(),
                                &detail.artist.name,
                                accent,
                                true,
                            )),
                    )
                    .child(
                        v_flex()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_size(self.gui_theme.font_heading())
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(self.gui_theme.text_primary())
                                    .child(detail.artist.name.clone()),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(self.gui_theme.text_muted())
                                    .child(format!(
                                        "{} {} · {} {}",
                                        detail.artist.album_count,
                                        if detail.artist.album_count == 1 {
                                            "album"
                                        } else {
                                            "albums"
                                        },
                                        detail.artist.track_count,
                                        if detail.artist.track_count == 1 {
                                            "track"
                                        } else {
                                            "tracks"
                                        },
                                    )),
                            ),
                    )
            })
            .child(self.render_album_cards(&detail.albums, cx))
    }

    fn render_tracks_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let total_tracks = (self.snapshot.tracks_total as usize)
            .max(self.snapshot.stats.total_tracks.max(0) as usize)
            .max(self.snapshot.tracks.len());
        v_flex()
            .w_full()
            .min_w_0()
            .p_6()
            .gap_4()
            .child(
                div()
                    .text_size(self.gui_theme.font_heading())
                    .font_weight(self.gui_theme.typography.heading_font_weight.to_gpui())
                    .text_color(self.gui_theme.text_primary())
                    .child(format!("Tracks ({total_tracks})")),
            )
            .when_some(self.render_playlist_picker_banner(cx), |col, picker| {
                col.child(picker)
            })
            .child(self.render_view_and_sort_bar(
                LibrarySection::Tracks,
                &self.view_prefs.tracks,
                |this, field, cx| {
                    this.view_prefs.tracks.select_sort(field);
                    this.reset_section_page(LibrarySection::Tracks);
                    this.persist_view_prefs();
                    this.preload_section_artwork(LibrarySection::Tracks, cx);
                    cx.notify();
                },
                |this, cx| {
                    this.view_prefs.tracks.flip_or_reshuffle();
                    this.reset_section_page(LibrarySection::Tracks);
                    this.persist_view_prefs();
                    this.preload_section_artwork(LibrarySection::Tracks, cx);
                    cx.notify();
                },
                cx,
            ))
            .child(self.render_tracks_collection(cx))
    }

    pub(crate) fn render_track_rows(
        &self,
        tracks: &[Track],
        album_context: Option<String>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let accent = self.gui_theme.accent_primary_hex();
        let album_art = self.cached_album_art_map();
        let list_context: Option<Arc<[Track]>> = if album_context.is_none() && tracks.len() > 1 {
            Some(Arc::from(tracks))
        } else {
            None
        };
        v_flex().w_full().min_w_0().gap_1().children(tracks.iter().enumerate().map(|(idx, track)| {
            let tid_play = track.id.clone();
            let tid_next = track.id.clone();
            let tid_add = track.id.clone();
            let tid_pl = track.id.clone();
            let title_pl = track.title.clone();
            let al_ctx = album_context.clone();
            let list_ctx = list_context.clone();
            let num = track
                .track_number
                .map(|n| format!("{n:02}"))
                .unwrap_or_else(|| format!("{:02}", idx + 1));
            let year_suffix = track.year.map(|y| format!(" · {y}")).unwrap_or_default();

            h_flex()
                .w_full()
                .min_w_0()
                .px_3()
                .py_2()
                .rounded_md()
                .bg(self.gui_theme.card_bg())
                .border_1()
                .border_color(self.gui_theme.border())
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    h_flex()
                        .items_center()
                        .gap_3()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .w(rems(1.75))
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(self.gui_theme.text_muted())
                                .child(num),
                        )
                        .when(album_context.is_none(), |row| {
                            let effective_art = track
                                .artwork_id
                                .as_deref()
                                .filter(|s| !s.is_empty())
                                .or_else(|| {
                                    let al_id = track.album_id.as_deref()?;
                                    self.search_results
                                        .as_ref()
                                        .and_then(|r| r.albums.iter().find(|a| a.id == al_id))
                                        .and_then(|a| {
                                            a.artwork_id.as_deref().filter(|s| !s.is_empty())
                                        })
                                        .or_else(|| album_art.get(al_id).map(String::as_str))
                                });
                            row.child(
                                div()
                                    .size(rems(2.25))
                                    .flex_shrink_0()
                                    .rounded_sm()
                                    .overflow_hidden()
                                    .child(self.render_cover_art_box(
                                        effective_art,
                                        crate::library_views::track_palette_seed(track),
                                        accent,
                                        false,
                                    )),
                            )
                        })
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(self.gui_theme.text_primary())
                                        .child(track.title.clone()),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(self.gui_theme.text_muted())
                                        .child(format!(
                                            "{} — {}{}",
                                            track.artist_name.as_deref().unwrap_or("Unknown Artist"),
                                            track.album_title.as_deref().unwrap_or("Unknown Album"),
                                            year_suffix
                                        )),
                                ),
                        ),
                )
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .px_2()
                                .py_0p5()
                                .rounded_sm()
                                .bg(rgb(0x23193b))
                                .text_xs()
                                .text_color(rgb(0xd8b4fe))
                                .child(track.format_badge()),
                        )
                        .child(
                            div()
                                .w(rems(3.0))
                                .text_xs()
                                .text_color(self.gui_theme.text_muted())
                                .child(track.format_duration()),
                        )
                        .child(
                            Button::new(SharedString::from(format!("tr-play-{}-{}", track.id, idx)))
                                .xsmall()
                                .primary()
                                .label("Play")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(ref al_id) = al_ctx {
                                        this.play_album_now(al_id.clone(), idx, cx);
                                    } else if let Some(ref track_list) = list_ctx {
                                        this.play_tracks_now(track_list.to_vec(), idx, cx);
                                    } else {
                                        this.play_track_now(tid_play.clone(), cx);
                                    }
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("tr-next-{}-{}", track.id, idx)))
                                .xsmall()
                                .ghost()
                                .label("Next")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.enqueue_track(tid_next.clone(), true, cx);
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("tr-add-{}-{}", track.id, idx)))
                                .xsmall()
                                .ghost()
                                .label("+Queue")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.enqueue_track(tid_add.clone(), false, cx);
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("tr-pl-{}-{}", track.id, idx)))
                                .xsmall()
                                .ghost()
                                .label("+Playlist")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.playlist_picker_target =
                                        Some(PlaylistPickerTarget::Track {
                                            track_id: tid_pl.clone(),
                                            label: title_pl.clone(),
                                        });
                                    cx.notify();
                                })),
                        ),
                )
        }))
    }

    fn render_queue_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active_zone = self.active_zone();
        let current_idx = active_zone.and_then(|z| z.state.current_queue_index);
        let autoplay_enabled = active_zone.is_some_and(|z| z.state.autoplay);
        let repeat_overrides_autoplay = active_zone
            .is_some_and(|z| z.state.repeat_mode != resonance_core::RepeatMode::Off);
        let accent = self.gui_theme.accent_primary_hex();
        let queue_zone_id = self.active_zone_id();
        let queue_track_ids: Vec<String> = self
            .snapshot
            .active_queue
            .iter()
            .map(|q| q.track.id.clone())
            .collect();
        let queue_len = queue_track_ids.len();

        v_flex()
            .w_full()
            .min_w_0()
            .p_6()
            .gap_4()
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .justify_between()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .text_size(self.gui_theme.font_heading())
                            .font_weight(self.gui_theme.typography.heading_font_weight.to_gpui())
                            .text_color(self.gui_theme.text_primary())
                            .child(format!("Zone Queue ({} items)", self.snapshot.active_queue.len())),
                    )
                    .child(
                        h_flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .when(queue_zone_id.is_some(), |row| {
                                let btn = Button::new("btn-toggle-autoplay")
                                    .small()
                                    .label(if autoplay_enabled {
                                        "∞ Autoplay: On"
                                    } else {
                                        "∞ Autoplay: Off"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_autoplay(cx);
                                    }));
                                row.child(if autoplay_enabled {
                                    btn.primary()
                                } else {
                                    btn.outline()
                                })
                            })
                            .when(queue_len > 0, |row| {
                                let zid = queue_zone_id.clone().unwrap_or_default();
                                let tids = queue_track_ids.clone();
                                row.child(
                                    Button::new("btn-save-queue-playlist")
                                        .small()
                                        .outline()
                                        .label("Save as Playlist")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.playlist_picker_target =
                                                Some(PlaylistPickerTarget::ZoneQueue {
                                                    zone_id: zid.clone(),
                                                    track_ids: tids.clone(),
                                                    label: format!("Current Queue ({queue_len} tracks)"),
                                                });
                                            cx.notify();
                                        })),
                                )
                            })
                            .child(
                                Button::new("btn-clear-queue")
                                    .small()
                                    .danger()
                                    .outline()
                                    .label("Clear Queue")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.transport_action("clear_queue", cx);
                                    })),
                            ),
                    ),
            )
            .when(autoplay_enabled, |col| {
                let msg = if repeat_overrides_autoplay {
                    "Autoplay is ON, but Repeat is active on this zone. Turn Repeat off to let Autoplay continue after your queue finishes."
                } else {
                    "Autoplay is ON — when your queue finishes, Resonance will keep playing a random blend of acoustically similar tracks and Discover picks (unique artists until you clear or replace the queue)."
                };
                col.child(
                    div()
                        .w_full()
                        .px_3p5()
                        .py_2()
                        .rounded(self.gui_theme.radius())
                        .bg(rgb(accent).opacity(0.10))
                        .border_1()
                        .border_color(rgb(accent).opacity(0.32))
                        .text_xs()
                        .text_color(self.gui_theme.text_secondary())
                        .child(msg),
                )
            })
            .when_some(self.render_playlist_picker_banner(cx), |col, picker| {
                col.child(picker)
            })
            .child(self.render_view_and_sort_bar(
                LibrarySection::Queue,
                &self.view_prefs.queue,
                |this, field, cx| {
                    this.view_prefs.queue.select_sort(field);
                    this.reset_section_page(LibrarySection::Queue);
                    this.persist_view_prefs();
                    this.preload_section_artwork(LibrarySection::Queue, cx);
                    cx.notify();
                },
                |this, cx| {
                    this.view_prefs.queue.flip_or_reshuffle();
                    this.reset_section_page(LibrarySection::Queue);
                    this.persist_view_prefs();
                    this.preload_section_artwork(LibrarySection::Queue, cx);
                    cx.notify();
                },
                cx,
            ))
            .child(self.render_queue_collection(current_idx, cx))
    }

    fn render_settings_devices_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.gui_theme;
        let accent = theme.accent_primary_hex();
        let bp_bg = theme.hex(&theme.colors.badge_bit_perfect_bg, 0x064E3B);
        let bp_fg = ensure_readable_foreground(
            bp_bg,
            theme.hex(&theme.colors.badge_bit_perfect_text, 0x6EE7B7),
        );
        let warn_bg = theme.hex(&theme.colors.badge_hires_bg, 0x78350F);
        let warn_fg = ensure_readable_foreground(
            warn_bg,
            theme.hex(&theme.colors.badge_hires_text, 0xFDE68A),
        );

        let active_id = self.active_zone_id();
        let active_groups: Vec<&Zone> = order_zones_active_first(
            self.snapshot
                .zones
                .iter()
                .filter(|z| z.kind == ZoneKind::GroupedRenderers)
                .collect(),
            active_id.as_deref(),
        );
        let groupable_zones: Vec<&Zone> = filter_groupable_zones(
            &self.snapshot.zones,
            active_id.as_deref(),
            self.embedded_bridge_id.as_deref(),
        );
        let visible_devices: Vec<&DiscoveredDevice> = filter_visible_devices(
            &self.snapshot.devices,
            active_id.as_deref(),
            self.embedded_bridge_id.as_deref(),
        );

        v_flex()
            .w_full()
            .min_w_0()
            .gap_5()
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .flex_wrap()
                    .justify_between()
                    .items_center()
                    .gap_4()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w(rems(16.0))
                            .gap_1()
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text_primary())
                                    .child("Devices & Zones"),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.text_muted())
                                    .child("Local DACs, network streamers, and multi-room groups."),
                            ),
                    )
                    .child(
                        Button::new("dev-discover-btn")
                            .primary()
                            .icon(IconName::Globe)
                            .loading(self.discovering)
                            .label("Discover LAN Devices")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.trigger_device_discovery(cx);
                            })),
                    ),
            )
            // Zone Groups Card
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .p_5()
                    .rounded(theme.radius_lg())
                    .bg(theme.card_bg())
                    .border_1()
                    .border_color(rgb(accent).opacity(0.45))
                    .child(
                        v_flex()
                            .w_full()
                            .min_w_0()
                            .gap_3()
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text_primary())
                                    .child("Zone Groups"),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.text_muted())
                                    .child("Hardware-synchronized multi-room playback. Group 2+ RASP zones (Local DACs, resonance-bridge, Volumio plugin) or 2+ Sonos speakers — all zones in a group must share the same sync protocol."),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .flex_wrap()
                                    .gap_3()
                                    .items_center()
                                    .child(div().flex_1().min_w(rems(13.0)).child(Input::new(&self.group_name_input)))
                                    .child(
                                        Button::new("btn-create-zone-group")
                                            .primary()
                                            .disabled(self.group_selected_members.len() < 2)
                                            .label(format!(
                                                "Create Group ({})",
                                                self.group_selected_members.len()
                                            ))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.create_zone_group(cx);
                                            })),
                                    ),
                            )
                            .child({
                                let selected_family = groupable_zones
                                    .iter()
                                    .find(|z| self.group_selected_members.contains(&z.id))
                                    .and_then(|z| zone_sync_family(z));
                                let has_other_family = selected_family.is_some_and(|sf| {
                                    groupable_zones
                                        .iter()
                                        .any(|z| zone_sync_family(z).is_some_and(|f| f != sf))
                                });
                                let rasp_count = groupable_zones
                                    .iter()
                                    .filter(|z| zone_sync_family(z) == Some(GuiSyncFamily::Rasp))
                                    .count();
                                let sonos_count = groupable_zones
                                    .iter()
                                    .filter(|z| zone_sync_family(z) == Some(GuiSyncFamily::Sonos))
                                    .count();
                                let can_form_any_group = rasp_count >= 2 || sonos_count >= 2;

                                v_flex()
                                    .w_full()
                                    .min_w_0()
                                    .gap_2()
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .min_w_0()
                                            .gap_2()
                                            .flex_wrap()
                                            .children(groupable_zones.iter().map(|z| {
                                                let zid = z.id.clone();
                                                let is_sel = self.group_selected_members.contains(&zid);
                                                let z_fam = zone_sync_family(z);
                                                let incompatible =
                                                    selected_family.is_some() && z_fam != selected_family;
                                                let kind_label = match z_fam {
                                                    Some(GuiSyncFamily::Rasp) => {
                                                        format!("{} • RASP", z.renderer_kind.display_name())
                                                    }
                                                    Some(GuiSyncFamily::Sonos) => "Sonos Native".to_string(),
                                                    None => z.renderer_kind.display_name().to_string(),
                                                };
                                                Button::new(SharedString::from(format!("grp-pick-{}", z.id)))
                                                    .small()
                                                    .ghost()
                                                    .selected(is_sel)
                                                    .disabled(incompatible)
                                                    .label(format!(
                                                        "{} {} [{}]",
                                                        if is_sel { "✓" } else { "+" },
                                                        z.name,
                                                        kind_label
                                                    ))
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        if incompatible {
                                                            return;
                                                        }
                                                        if !this.group_selected_members.remove(&zid) {
                                                            this.group_selected_members.insert(zid.clone());
                                                        }
                                                        cx.notify();
                                                    }))
                                            })),
                                    )
                                    .when(has_other_family, |el| {
                                        let note = match selected_family {
                                            Some(GuiSyncFamily::Rasp) => {
                                                "Grouping RASP zones — Sonos speakers cannot be mixed into a RASP group."
                                            }
                                            Some(GuiSyncFamily::Sonos) => {
                                                "Grouping Sonos speakers — RASP endpoints cannot be mixed into a Sonos group."
                                            }
                                            None => "",
                                        };
                                        el.child(
                                            div()
                                                .px_3()
                                                .py_1p5()
                                                .rounded(theme.radius_sm())
                                                .bg(theme.card_elevated_bg())
                                                .text_xs()
                                                .text_color(theme.text_muted())
                                                .child(note),
                                        )
                                    })
                                    .when(!can_form_any_group && active_groups.is_empty(), |el| {
                                        el.child(
                                            div()
                                                .px_3()
                                                .py_1p5()
                                                .rounded(theme.radius_sm())
                                                .bg(theme.card_elevated_bg())
                                                .text_xs()
                                                .text_color(theme.text_muted())
                                                .child("Need at least 2 ungrouped zones sharing a hardware sync protocol (RASP or Sonos). Install resonance-bridge (or the Volumio plugin) on Linux/Volumio streamers for RASP sync. OpenHome, UPnP/DLNA, MPD, AirPlay, and Cast play solo only (Google Home Speaker Groups appear directly as a single Cast zone)."),
                                        )
                                    })
                            })
                            .child(v_flex().gap_3().children(active_groups.iter().map(|gz| {
                                let is_active = active_id.as_deref() == Some(gz.id.as_str());
                                let gid_sel = gz.id.clone();
                                let gid_resync = gz.id.clone();
                                let gid_ungroup = gz.id.clone();
                                let ginfo = gz.group.as_ref();
                                let drift_ms = ginfo.map(|g| g.max_drift_ms).unwrap_or(0);
                                let in_sync = ginfo.map(|g| g.in_sync).unwrap_or(true);
                                let members = ginfo.map(|g| g.members.clone()).unwrap_or_default();
                                let leader_id = ginfo.map(|g| g.leader_zone_id.clone()).unwrap_or_default();
                                let group_fam = group_sync_family(gz, &self.snapshot.zones);
                                let is_rasp_group = group_fam == Some(GuiSyncFamily::Rasp);
                                let badge_text = match group_fam {
                                    Some(GuiSyncFamily::Rasp) => format!(
                                        "RASP Sync • {} zones • Drift: {} ms",
                                        members.len(),
                                        drift_ms
                                    ),
                                    Some(GuiSyncFamily::Sonos) => format!(
                                        "Sonos Native Sync • {} speakers • Hardware-locked",
                                        members.len()
                                    ),
                                    None => format!("Synced • {} zones", members.len()),
                                };

                                div()
                                    .p_4()
                                    .rounded(theme.radius())
                                    .bg(if is_active {
                                        rgb(accent).opacity(0.14)
                                    } else {
                                        theme.card_elevated_bg()
                                    })
                                    .border_1()
                                    .border_color(if is_active {
                                        rgb(accent)
                                    } else {
                                        theme.border()
                                    })
                                    .child(
                                        v_flex()
                                            .gap_2()
                                            .child(
                                                h_flex()
                                                    .w_full()
                                                    .min_w_0()
                                                    .flex_wrap()
                                                    .justify_between()
                                                    .items_center()
                                                    .gap_2()
                                                    .child(
                                                        h_flex()
                                                            .flex_wrap()
                                                            .gap_2()
                                                            .items_center()
                                                            .child(
                                                                div()
                                                                    .text_base()
                                                                    .font_weight(FontWeight::BOLD)
                                                                    .text_color(theme.text_primary())
                                                                    .child(gz.name.clone()),
                                                            )
                                                            .child(
                                                                div()
                                                                    .px_2()
                                                                    .py_0p5()
                                                                    .rounded_sm()
                                                                    .bg(rgb(if in_sync { bp_bg } else { warn_bg }))
                                                                    .text_xs()
                                                                    .text_color(rgb(if in_sync { bp_fg } else { warn_fg }))
                                                                    .child(badge_text),
                                                            ),
                                                    )
                                                    .child(
                                                        h_flex()
                                                            .flex_wrap()
                                                            .gap_2()
                                                            .child(
                                                                Button::new(SharedString::from(format!("grp-sel-{}", gz.id)))
                                                                    .small()
                                                                    .primary()
                                                                    .label(if is_active { "Active Target" } else { "Select Group" })
                                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                                        this.select_active_zone(gid_sel.clone(), cx);
                                                                    })),
                                                            )
                                                            .child(
                                                                Button::new(SharedString::from(format!("grp-resync-{}", gz.id)))
                                                                    .small()
                                                                    .ghost()
                                                                    .label(if is_rasp_group { "Re-Sync" } else { "Re-Bond" })
                                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                                        let client = this.client.clone();
                                                                        let rt = Arc::clone(&this.rt);
                                                                        let id = gid_resync.clone();
                                                                        cx.spawn(async move |this, cx| {
                                                                            let Ok(res) = spawn_on_tokio(&rt, async move {
                                                                                client.resync_zone_group(&id).await
                                                                            })
                                                                            .await
                                                                            else {
                                                                                return;
                                                                            };
                                                                            let _ = this.update(cx, |app, cx| {
                                                                                match res {
                                                                                    Ok(z) => app.status_banner = Some(format!("Re-synchronized '{}'", z.name)),
                                                                                    Err(e) => app.error_banner = Some(e.to_string()),
                                                                                }
                                                                                app.refresh_all(cx);
                                                                            });
                                                                        })
                                                                        .detach();
                                                                    })),
                                                            )
                                                            .child(
                                                                Button::new(SharedString::from(format!("grp-ungroup-{}", gz.id)))
                                                                    .small()
                                                                    .danger()
                                                                    .ghost()
                                                                    .label("Ungroup")
                                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                                        let client = this.client.clone();
                                                                        let rt = Arc::clone(&this.rt);
                                                                        let id = gid_ungroup.clone();
                                                                        let id_req = id.clone();
                                                                        cx.spawn(async move |this, cx| {
                                                                            let Ok(res) = spawn_on_tokio(&rt, async move {
                                                                                client.disband_zone_group(&id_req).await
                                                                            })
                                                                            .await
                                                                            else {
                                                                                return;
                                                                            };
                                                                            let _ = this.update(cx, |app, cx| {
                                                                                if let Err(e) = res {
                                                                                    app.error_banner = Some(e.to_string());
                                                                                } else if app.selected_zone_id.as_deref() == Some(id.as_str()) {
                                                                                    app.selected_zone_id = None;
                                                                                    let _ = app.persist_zone_preferences();
                                                                                }
                                                                                app.refresh_all(cx);
                                                                            });
                                                                        })
                                                                        .detach();
                                                                    })),
                                                            ),
                                                    ),
                                            )
                                            .child(v_flex().gap_1().children(members.into_iter().map(|m| {
                                                let role = if is_rasp_group {
                                                    if m.zone_id == leader_id { "Clock Master" } else { "Synced" }
                                                } else if m.zone_id == leader_id {
                                                    "Coordinator"
                                                } else {
                                                    "Hardware-bonded"
                                                };
                                                let gid_base = gz.id.clone();
                                                let mid_base = m.zone_id.clone();
                                                let cur_off = m.sync_offset_ms;

                                                let nudge_btn = |tag: &'static str, label: &'static str, new_off: i32| {
                                                    let g = gid_base.clone();
                                                    let mid = mid_base.clone();
                                                    Button::new(SharedString::from(format!("off-{}-{}-{}", g, mid, tag)))
                                                        .small()
                                                        .ghost()
                                                        .label(label)
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            let client = this.client.clone();
                                                            let rt = Arc::clone(&this.rt);
                                                            let g2 = g.clone();
                                                            let m2 = mid.clone();
                                                            cx.spawn(async move |this, cx| {
                                                                let Ok(res) = spawn_on_tokio(&rt, async move {
                                                                    client.set_group_member_sync_offset(&g2, &m2, new_off).await
                                                                })
                                                                .await
                                                                else {
                                                                    return;
                                                                };
                                                                let _ = this.update(cx, |app, cx| {
                                                                    if let Err(e) = res {
                                                                        app.error_banner = Some(e.to_string());
                                                                    }
                                                                    app.refresh_all(cx);
                                                                });
                                                            })
                                                            .detach();
                                                        }))
                                                };

                                                let member_label = if is_rasp_group {
                                                    format!(
                                                        "• {} [{}] — offset {:+} ms • drift {:+} ms • RTT {} ms",
                                                        m.name, role, m.sync_offset_ms, m.measured_drift_ms, m.measured_rtt_ms
                                                    )
                                                } else {
                                                    format!("• {} [{}]", m.name, role)
                                                };

                                                h_flex()
                                                    .w_full()
                                                    .min_w_0()
                                                    .flex_wrap()
                                                    .justify_between()
                                                    .items_center()
                                                    .gap_2()
                                                    .px_3()
                                                    .py_1p5()
                                                    .rounded_sm()
                                                    .bg(theme.card_bg())
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w(rems(14.0))
                                                            .text_sm()
                                                            .text_color(theme.text_secondary())
                                                            .child(member_label),
                                                    )
                                                    .when(is_rasp_group, |el| {
                                                        el.child(
                                                            h_flex()
                                                                .flex_shrink_0()
                                                                .flex_wrap()
                                                                .gap_1()
                                                                .child(nudge_btn("m50", "-50ms", cur_off - 50))
                                                                .child(nudge_btn("m10", "-10ms", cur_off - 10))
                                                                .child(nudge_btn("m1", "-1ms", cur_off - 1))
                                                                .child(nudge_btn("zero", "0", 0))
                                                                .child(nudge_btn("p1", "+1ms", cur_off + 1))
                                                                .child(nudge_btn("p10", "+10ms", cur_off + 10))
                                                                .child(nudge_btn("p50", "+50ms", cur_off + 50)),
                                                        )
                                                    })
                                            }))),
                                    )
                            }))),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .p_4()
                    .rounded(theme.radius_lg())
                    .bg(theme.card_bg())
                    .border_1()
                    .border_color(theme.border())
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .flex_wrap()
                            .gap_3()
                            .items_center()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.text_muted())
                                    .child("Add Device by Address (Bridge, MPD, UPnP, or OpenHome):"),
                            )
                            .child(div().flex_1().min_w(rems(13.0)).child(Input::new(&self.manual_device_input)))
                            .child(
                                Button::new("btn-add-manual-dev")
                                    .small()
                                    .primary()
                                    .label("Add Streamer")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.add_manual_device(cx);
                                    })),
                            ),
                    ),
            )
            .child(v_flex().w_full().min_w_0().gap_3().children(visible_devices.into_iter().map(|dev| {
                let is_active = active_id.as_deref() == Some(dev.id.as_str());
                let defaults_fixed = zone_defaults_to_fixed_output(&dev.id, dev.renderer_kind);
                let is_fixed_locked = self.fixed_output_zones.contains(&dev.id);
                let is_hw_opted_in = self.hardware_volume_zones.contains(&dev.id);
                let select_id = dev.id.clone();
                let lock_id = dev.id.clone();
                let lock_name = dev.name.clone();
                let vol_status_label = if !dev.capabilities.supports_hardware_volume {
                    "Fixed Output"
                } else if defaults_fixed {
                    if is_hw_opted_in {
                        "Device Volume"
                    } else {
                        "Fixed Output"
                    }
                } else if is_fixed_locked {
                    "Fixed Output (Locked)"
                } else {
                    "Device Volume"
                };
                let codecs: Vec<&str> = dev
                    .capabilities
                    .supported_codecs
                    .iter()
                    .map(|c| c.display_name())
                    .collect();
                let rates: String = if dev.capabilities.native_sample_rates.is_empty() {
                    format!(
                        "Up to {} kHz",
                        dev.capabilities.max_sample_rate.unwrap_or(192_000) / 1000
                    )
                } else {
                    dev.capabilities
                        .native_sample_rates
                        .iter()
                        .map(|r| format!("{:.1}k", *r as f64 / 1000.0))
                        .collect::<Vec<_>>()
                        .join(", ")
                };

                div()
                    .w_full()
                    .min_w_0()
                    .p_4()
                    .rounded(theme.radius_lg())
                    .bg(if is_active {
                        rgb(accent).opacity(0.14)
                    } else {
                        theme.card_bg()
                    })
                    .border_1()
                    .border_color(if is_active {
                        rgb(accent)
                    } else {
                        theme.border()
                    })
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .flex_wrap()
                            .justify_between()
                            .items_center()
                            .gap_4()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w(rems(16.0))
                                    .gap_1()
                                    .child(
                                        h_flex()
                                            .flex_wrap()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_base()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(theme.text_primary())
                                                    .child(dev.name.clone()),
                                            )
                                            .child(
                                                div()
                                                    .px_2()
                                                    .py_0p5()
                                                    .rounded_sm()
                                                    .bg(rgb(bp_bg))
                                                    .text_xs()
                                                    .text_color(rgb(bp_fg))
                                                    .child(dev.renderer_kind.display_name()),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .min_w_0()
                                            .flex_wrap()
                                            .items_center()
                                            .gap_x_1p5()
                                            .text_sm()
                                            .text_color(theme.text_muted())
                                            .child(unbroken_host_span(dev.address.clone()))
                                            .child(div().child("·"))
                                            .child(
                                                div()
                                                    .whitespace_nowrap()
                                                    .child(dev.discovery_method.clone()),
                                            )
                                            .child(div().child("·"))
                                            .child(div().whitespace_nowrap().child(vol_status_label)),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(theme.text_secondary())
                                            .child(format!(
                                                "Codecs: {} · Rates: {}",
                                                codecs.join(", "),
                                                rates
                                            )),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .children(dev.capabilities.supports_hardware_volume.then(|| {
                                        if defaults_fixed {
                                            Button::new(SharedString::from(format!(
                                                "opt-hw-vol-{}",
                                                dev.id
                                            )))
                                            .small()
                                            .ghost()
                                            .selected(is_hw_opted_in)
                                            .label("Device Volume")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.toggle_zone_device_volume(
                                                    &lock_id,
                                                    &lock_name,
                                                    cx,
                                                );
                                            }))
                                        } else {
                                            Button::new(SharedString::from(format!(
                                                "lock-fixed-{}",
                                                dev.id
                                            )))
                                            .small()
                                            .ghost()
                                            .selected(is_fixed_locked)
                                            .label(if is_fixed_locked {
                                                "Fixed Output"
                                            } else {
                                                "Lock Fixed"
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.toggle_zone_fixed_output_lock(
                                                    &lock_id,
                                                    &lock_name,
                                                    cx,
                                                );
                                            }))
                                        }
                                    }))
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "sel-zone-{}",
                                            dev.id
                                        )))
                                        .small()
                                        .primary()
                                        .selected(is_active)
                                        .label(if is_active {
                                            "Active Zone"
                                        } else {
                                            "Select Zone"
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.select_active_zone(select_id.clone(), cx);
                                        })),
                                    ),
                            ),
                    )
            })))
            .into_any_element()
    }

    fn render_settings_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.gui_theme;
        let accent = theme.accent_primary_hex();

        let tab_body: AnyElement = match self.settings_tab {
            SettingsTab::Appearance => self.render_appearance_tab(cx),
            SettingsTab::DevicesZones => self.render_settings_devices_tab(cx),
            SettingsTab::LibraryStorage => self.render_settings_library_tab(cx),
            SettingsTab::Server => self.render_settings_server_tab(cx),
            SettingsTab::LyricsMetadata => self.render_settings_metadata_tab(cx),
            SettingsTab::Discovery => self.render_settings_discovery_tab(cx),
            SettingsTab::Plugins => self.render_settings_plugins_tab(cx),
            SettingsTab::About => self.render_settings_about_tab(cx),
        };

        v_flex()
            .w_full()
            .min_w_0()
            .p_6()
            .gap_5()
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_3()
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .flex_wrap()
                            .justify_between()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .text_size(theme.font_heading())
                                    .font_weight(theme.typography.heading_font_weight.to_gpui())
                                    .text_color(theme.text_primary())
                                    .child("Settings"),
                            )
                            .child(
                                Button::new("btn-open-factory-reset")
                                    .small()
                                    .danger()
                                    .outline()
                                    .icon(IconName::RotateCw)
                                    .disabled(self.factory_resetting)
                                    .label("Reset to Factory Settings")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirming_factory_reset = true;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_1p5()
                            .p_1p5()
                            .rounded(theme.radius_lg())
                            .bg(theme.card_bg())
                            .border_1()
                            .border_color(theme.border())
                            .children(SettingsTab::ALL.into_iter().map(|tab| {
                                let active = self.settings_tab == tab;
                                h_flex()
                                    .id(SharedString::from(format!("settings-tab-{tab:?}")))
                                    .gap_2()
                                    .px_3()
                                    .py_1p5()
                                    .rounded(theme.radius())
                                    .items_center()
                                    .cursor_pointer()
                                    .bg(if active {
                                        rgb(accent).opacity(0.20)
                                    } else {
                                        rgb(0x000000).opacity(0.0)
                                    })
                                    .border_1()
                                    .border_color(if active {
                                        rgb(accent).opacity(0.55)
                                    } else {
                                        rgb(0x000000).opacity(0.0)
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.settings_tab = tab;
                                        cx.notify();
                                    }))
                                    .child(
                                        Icon::new(tab.icon()).small().text_color(if active {
                                            rgb(accent)
                                        } else {
                                            theme.text_muted()
                                        }),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme.font_small())
                                            .font_weight(if active {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::MEDIUM
                                            })
                                            .text_color(if active {
                                                theme.text_primary()
                                            } else {
                                                theme.text_secondary()
                                            })
                                            .child(tab.label()),
                                    )
                            })),
                    ),
            )
            .child(tab_body)
    }

    fn render_settings_about_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.gui_theme;
        let accent = theme.accent_primary_hex();
        let is_light = theme.base_mode == crate::theme::ThemeBaseMode::Light;
        let mode_label = if self.is_embedded_server_target() {
            "Embedded Server mode"
        } else {
            "Remote Client"
        };

        let link_row = |id_prefix: &'static str,
                        icon: IconName,
                        label: &'static str,
                        url: &'static str,
                        copied_msg: &'static str,
                        cx: &mut Context<Self>| {
            h_flex()
                .w_full()
                .min_w_0()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_3()
                .py_3()
                .border_t_1()
                .border_color(theme.border())
                .child(
                    h_flex()
                        .items_center()
                        .gap_3()
                        .min_w_0()
                        .child(
                            Icon::new(icon)
                                .small()
                                .text_color(rgb(accent)),
                        )
                        .child(
                            v_flex()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    div()
                                        .text_size(theme.font_small())
                                        .text_color(theme.text_muted())
                                        .child(label),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("{id_prefix}-url")))
                                        .font_family(theme.mono_font())
                                        .text_size(theme.font_mono())
                                        .text_color(rgb(accent))
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.open_url(url);
                                        }))
                                        .child(url),
                                ),
                        ),
                )
                .child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .flex_shrink_0()
                        .child(
                            Button::new(SharedString::from(format!("{id_prefix}-open")))
                                .small()
                                .outline()
                                .icon(IconName::ExternalLink)
                                .label("Open")
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.open_url(url);
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("{id_prefix}-copy")))
                                .small()
                                .ghost()
                                .icon(IconName::Copy)
                                .label("Copy")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        url.to_string(),
                                    ));
                                    this.status_banner = Some(copied_msg.to_string());
                                    cx.notify();
                                })),
                        ),
                )
        };

        v_flex()
            .w_full()
            .max_w(rems(52.0))
            .min_w_0()
            .gap_4()
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .p_6()
                    .gap_4()
                    .rounded(theme.radius_lg())
                    .bg(theme.card_bg())
                    .border_1()
                    .border_color(theme.border())
                    .child(
                        h_flex()
                            .w_full()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .child(
                                img(crate::branding::wordmark_image(is_light))
                                    .w(rems(13.5))
                                    .h(rems(4.25))
                                    .object_fit(ObjectFit::Contain),
                            )
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .px_2p5()
                                            .py_1()
                                            .rounded(theme.radius())
                                            .bg(rgb(accent).opacity(0.16))
                                            .border_1()
                                            .border_color(rgb(accent).opacity(0.45))
                                            .font_family(theme.mono_font())
                                            .text_size(theme.font_mono())
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(accent))
                                            .child(concat!("v", env!("CARGO_PKG_VERSION"))),
                                    )
                                    .child(
                                        div()
                                            .px_2p5()
                                            .py_1()
                                            .rounded(theme.radius())
                                            .bg(theme.card_elevated_bg())
                                            .border_1()
                                            .border_color(theme.border())
                                            .text_size(theme.font_small())
                                            .text_color(theme.text_secondary())
                                            .child(mode_label),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .text_size(theme.font_base())
                            .text_color(theme.text_secondary())
                            .child(
                                "Resonance is an audiophile (bit-perfect by default) music player, streamer-aware music server & library manager.",
                            ),
                    ),
            )
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .px_6()
                    .py_4()
                    .rounded(theme.radius_lg())
                    .bg(theme.card_bg())
                    .border_1()
                    .border_color(theme.border())
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .items_center()
                            .gap_3()
                            .py_3()
                            .child(
                                Icon::new(IconName::User)
                                    .small()
                                    .text_color(rgb(accent)),
                            )
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_size(theme.font_small())
                                            .text_color(theme.text_muted())
                                            .child("Developed by"),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme.font_base())
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text_primary())
                                            .child(resonance_core::APP_DEVELOPERS),
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .items_center()
                            .gap_3()
                            .py_3()
                            .border_t_1()
                            .border_color(theme.border())
                            .child(
                                Icon::new(IconName::BookOpen)
                                    .small()
                                    .text_color(rgb(accent)),
                            )
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_size(theme.font_small())
                                            .text_color(theme.text_muted())
                                            .child("License"),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme.font_base())
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.text_primary())
                                            .child(resonance_core::APP_LICENSE),
                                    ),
                            ),
                    )
                    .child(link_row(
                        "about-homepage",
                        IconName::Globe,
                        "Homepage",
                        resonance_core::APP_HOMEPAGE_URL,
                        "Copied homepage URL to clipboard.",
                        cx,
                    ))
                    .child(link_row(
                        "about-source",
                        IconName::Github,
                        "Source Code",
                        resonance_core::APP_REPOSITORY_URL,
                        "Copied source code URL to clipboard.",
                        cx,
                    )),
            )
            .into_any_element()
    }

    fn render_scan_progress_panel(
        &self,
        nas_connecting: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.gui_theme;
        let accent = theme.accent_primary_hex();
        let st = &self.snapshot.scan_status;
        let heading = format_scan_progress_heading(st, nas_connecting);
        let detail = format_scan_progress_summary(st);
        let is_stopping = self.stopping_scan || st.phase == "stopping";
        let can_stop = st.phase != "mounting";
        let stop_btn_id = if nas_connecting {
            "btn-stop-nas-scan"
        } else {
            "btn-stop-lib-scan"
        };
        let current_item = st
            .current_path
            .as_deref()
            .map(format_scan_current_path)
            .filter(|s| !s.is_empty());
        let bar_phase = ((self.anim_secs * 0.55) % 1.0 + 1.0) % 1.0;
        let bar_left_pct = bar_phase * 72.0;

        v_flex()
            .w_full()
            .min_w_0()
            .gap_1p5()
            .px_3()
            .py_2()
            .rounded(theme.radius())
            .bg(rgb(accent).opacity(0.10))
            .border_1()
            .border_color(rgb(accent).opacity(0.38))
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .flex_wrap()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(render_spinner(SpinnerSpec {
                                phase_secs: self.anim_secs,
                                color_hex: accent,
                                size_px: 14.0,
                            }))
                            .child(
                                div()
                                    .text_size(theme.font_small())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text_primary())
                                    .child(heading),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.text_secondary())
                                    .child(detail),
                            )
                            .when(can_stop, |row| {
                                row.child(
                                    Button::new(stop_btn_id)
                                        .small()
                                        .danger()
                                        .ghost()
                                        .loading(is_stopping)
                                        .disabled(is_stopping)
                                        .label(if is_stopping { "Stopping…" } else { "Stop" })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.stop_library_scan(cx);
                                        })),
                                )
                            }),
                    ),
            )
            .when_some(current_item, |inner, item| {
                inner.child(
                    div()
                        .text_xs()
                        .text_color(theme.text_muted())
                        .child(item),
                )
            })
            .child(
                div()
                    .w_full()
                    .h(px(4.0))
                    .rounded(px(2.0))
                    .bg(rgb(accent).opacity(0.18))
                    .relative()
                    .overflow_hidden()
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left(relative(bar_left_pct / 100.0))
                            .w(relative(0.28))
                            .rounded(px(2.0))
                            .bg(rgb(accent)),
                    ),
            )
            .into_any_element()
    }

    fn render_settings_library_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let any_scan_busy = self.is_any_scan_active();
        let nas_panel_active = self.nas_scanning
            || !self.nas_mount_busy_ids.is_empty()
            || (self.snapshot.scan_status.scanning
                && (self.snapshot.scan_status.phase == "mounting"
                    || self.snapshot.scan_status.target_label.is_some()));
        let local_panel_active =
            self.scanning || (self.snapshot.scan_status.scanning && !nas_panel_active);

        v_flex()
            .w_full()
            .min_w_0()
            .gap_5()
            // Music Folders
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .p_5()
                    .rounded_lg()
                    .bg(self.gui_theme.card_bg())
                    .border_1()
                    .border_color(self.gui_theme.border())
                    .child(
                        v_flex()
                            .w_full()
                            .min_w_0()
                            .gap_3()
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(self.gui_theme.text_primary())
                                    .child("Local Music Library Folders"),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .flex_wrap()
                                    .gap_3()
                                    .child(div().flex_1().min_w(rems(14.0)).child(Input::new(&self.folder_input)))
                                    .child(
                                        Button::new("btn-add-folder")
                                            .primary()
                                            .loading(self.scanning)
                                            .disabled(any_scan_busy)
                                            .label(if self.scanning { "Scanning…" } else { "Add & Scan Folder" })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.add_music_folder(cx);
                                            })),
                                    )
                                    .when(!self.snapshot.folders.is_empty(), |row| {
                                        row.child(
                                            Button::new("btn-full-scan-library")
                                                .outline()
                                                .disabled(any_scan_busy)
                                                .label("Full Scan")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.trigger_full_scan(cx);
                                                })),
                                        )
                                    }),
                            )
                            .when(local_panel_active, |col| {
                                col.child(self.render_scan_progress_panel(false, cx))
                            })
                            .child(if self.snapshot.folders.is_empty() {
                                div()
                                    .text_sm()
                                    .text_color(self.gui_theme.text_muted())
                                    .child("No local music folders configured yet.")
                                    .into_any_element()
                            } else {
                                v_flex().w_full().min_w_0().gap_1().children(self.snapshot.folders.iter().map(|f| {
                                    let remove_path = f.clone();
                                    h_flex()
                                        .w_full()
                                        .min_w_0()
                                        .px_3()
                                        .py_2()
                                        .gap_3()
                                        .rounded_md()
                                        .bg(self.gui_theme.card_elevated_bg())
                                        .justify_between()
                                        .items_center()
                                        .child(div().flex_1().min_w_0().text_sm().text_color(self.gui_theme.text_primary()).child(f.clone()))
                                        .child(
                                            Button::new(SharedString::from(format!("rm-folder-{f}")))
                                                .small()
                                                .danger()
                                                .ghost()
                                                .label("Remove")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    let client = this.client.clone();
                                                    let rt = Arc::clone(&this.rt);
                                                    let p = remove_path.clone();
                                                    cx.spawn(async move |this, cx| {
                                                        let _ = spawn_on_tokio(&rt, async move {
                                                            client.remove_folder(&p).await
                                                        })
                                                        .await;
                                                        let _ = this.update(cx, |app, cx| app.refresh_all(cx));
                                                    })
                                                    .detach();
                                                })),
                                        )
                                })).into_any_element()
                            }),
                    ),
            )
            // Network Attached Storage (NAS: SMB / NFS)
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .p_5()
                    .rounded_lg()
                    .bg(self.gui_theme.card_bg())
                    .border_1()
                    .border_color(self.gui_theme.border())
                    .child(
                        v_flex()
                            .w_full()
                            .min_w_0()
                            .gap_3()
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(self.gui_theme.text_primary())
                                    .child("Network Attached Storage (NAS — SMB / NFS)"),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(self.gui_theme.text_muted())
                                    .child("Mount remote SMB/CIFS or NFS shares directly into your music library (supports guest and authenticated shares)."),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .flex_wrap()
                                    .gap_4()
                                    .items_center()
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .items_center()
                                            .child(div().text_sm().text_color(self.gui_theme.text_muted()).mr_1().child("Protocol:"))
                                            .child(
                                                Button::new("nas-proto-smb")
                                                    .small()
                                                    .ghost()
                                                    .selected(self.nas_protocol == NetworkShareProtocol::Smb)
                                                    .label("SMB / CIFS")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.nas_protocol = NetworkShareProtocol::Smb;
                                                        cx.notify();
                                                    })),
                                            )
                                            .child(
                                                Button::new("nas-proto-nfs")
                                                    .small()
                                                    .ghost()
                                                    .selected(self.nas_protocol == NetworkShareProtocol::Nfs)
                                                    .label("NFS")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.nas_protocol = NetworkShareProtocol::Nfs;
                                                        cx.notify();
                                                    })),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .items_center()
                                            .child(div().text_sm().text_color(self.gui_theme.text_muted()).mr_1().child("Access:"))
                                            .child(
                                                Button::new("nas-auth-guest")
                                                    .small()
                                                    .ghost()
                                                    .selected(!self.nas_authenticated)
                                                    .label("Guest / Unauthenticated")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.nas_authenticated = false;
                                                        cx.notify();
                                                    })),
                                            )
                                            .child(
                                                Button::new("nas-auth-cred")
                                                    .small()
                                                    .ghost()
                                                    .selected(self.nas_authenticated)
                                                    .label("Authenticated")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.nas_authenticated = true;
                                                        cx.notify();
                                                    })),
                                            ),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .flex_wrap()
                                    .gap_3()
                                    .child(div().flex_1().min_w(rems(11.0)).child(Input::new(&self.nas_name_input)))
                                    .child(div().flex_1().min_w(rems(11.0)).child(Input::new(&self.nas_host_input)))
                                    .child(div().flex_1().min_w(rems(11.0)).child(Input::new(&self.nas_path_input))),
                            )
                            .children((self.nas_authenticated && self.nas_protocol == NetworkShareProtocol::Smb).then(|| {
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .flex_wrap()
                                    .gap_3()
                                    .child(div().flex_1().min_w(rems(11.0)).child(Input::new(&self.nas_user_input)))
                                    .child(div().flex_1().min_w(rems(11.0)).child(Input::new(&self.nas_pass_input)))
                                    .child(div().flex_1().min_w(rems(11.0)).child(Input::new(&self.nas_domain_input)))
                            }))
                            .children((self.nas_authenticated && self.nas_protocol == NetworkShareProtocol::Nfs).then(|| {
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .flex_wrap()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(self.gui_theme.text_muted())
                                            .child("NFS Kerberos Security Flavor:"),
                                    )
                                    .child(
                                        Button::new("nfs-sec-krb5")
                                            .small()
                                            .ghost()
                                            .selected(self.nas_nfs_security == NfsSecurity::Krb5)
                                            .label("krb5")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.nas_nfs_security = NfsSecurity::Krb5;
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("nfs-sec-krb5i")
                                            .small()
                                            .ghost()
                                            .selected(self.nas_nfs_security == NfsSecurity::Krb5i)
                                            .label("krb5i (Integrity)")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.nas_nfs_security = NfsSecurity::Krb5i;
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("nfs-sec-krb5p")
                                            .small()
                                            .ghost()
                                            .selected(self.nas_nfs_security == NfsSecurity::Krb5p)
                                            .label("krb5p (Privacy)")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.nas_nfs_security = NfsSecurity::Krb5p;
                                                cx.notify();
                                            })),
                                    )
                            }))
                            .child(
                                h_flex().w_full().min_w_0().justify_end().child(
                                    Button::new("btn-add-nas-share")
                                        .primary()
                                        .loading(self.nas_scanning)
                                        .disabled(any_scan_busy)
                                        .label(if self.nas_scanning {
                                            if self.snapshot.scan_status.phase == "mounting" {
                                                "Mounting Share…"
                                            } else {
                                                "Scanning Share…"
                                            }
                                        } else {
                                            "Connect & Scan NAS Share"
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.add_nas_share(cx);
                                        })),
                                ),
                            )
                            .when(nas_panel_active, |col| {
                                col.child(self.render_scan_progress_panel(true, cx))
                            })
                            .child(v_flex().w_full().min_w_0().gap_2().children(self.snapshot.shares.iter().map(|s| {
                                let sid_mount = s.id.clone();
                                let sid_mount_name = format!("{} ({})", s.name, s.remote_source());
                                let sid_scan = s.id.clone();
                                let sid_scan_name = sid_mount_name.clone();
                                let sid_full_scan = s.id.clone();
                                let sid_full_scan_name = sid_mount_name.clone();
                                let sid_unmount = s.id.clone();
                                let sid_rm = s.id.clone();
                                let is_mounted = matches!(s.status, ShareMountStatus::Mounted);
                                let is_mount_busy = self.nas_mount_busy_ids.contains(&s.id);
                                let status_text = match &s.status {
                                    ShareMountStatus::Mounted => "MOUNTED".to_string(),
                                    ShareMountStatus::Unmounted => "UNMOUNTED".to_string(),
                                    ShareMountStatus::Error { message } => {
                                        format!("ERROR: {}", format_user_error_message(message))
                                    }
                                };
                                let auth_label = if s.authenticated {
                                    match (&s.username, &s.nfs_security) {
                                        (Some(u), _) => format!("Auth ({u})"),
                                        (_, Some(sec)) => format!("Kerberos ({})", sec.as_mount_opt()),
                                        _ => "Authenticated".into(),
                                    }
                                } else {
                                    "Guest".into()
                                };

                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .flex_wrap()
                                    .px_3()
                                    .py_2()
                                    .rounded_md()
                                    .bg(self.gui_theme.card_elevated_bg())
                                    .border_1()
                                    .border_color(if is_mounted { rgb(0x065f46) } else { rgb(0x262938) })
                                    .justify_between()
                                    .items_center()
                                    .gap_3()
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w(rems(14.0))
                                            .gap_0p5()
                                            .child(
                                                h_flex()
                                                    .flex_wrap()
                                                    .gap_2()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .text_sm()
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(self.gui_theme.text_primary())
                                                            .child(s.name.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .px_1p5()
                                                            .py_0p5()
                                                            .rounded_sm()
                                                            .bg(rgb(0x23193b))
                                                            .text_sm()
                                                            .text_color(rgb(0xd8b4fe))
                                                            .child(format!("{} • {}", s.protocol, auth_label)),
                                                    )
                                                    .child(
                                                        div()
                                                            .px_1p5()
                                                            .py_0p5()
                                                            .rounded_sm()
                                                            .bg(if is_mounted { rgb(0x064e3b) } else { rgb(0x3f1d1d) })
                                                            .text_sm()
                                                            .text_color(if is_mounted { rgb(0x6ee7b7) } else { rgb(0xfca5a5) })
                                                            .child(status_text),
                                                    ),
                                            )
                                            .child(
                                                h_flex()
                                                    .w_full()
                                                    .min_w_0()
                                                    .flex_wrap()
                                                    .items_center()
                                                    .gap_x_1p5()
                                                    .text_sm()
                                                    .text_color(self.gui_theme.text_muted())
                                                    .child(unbroken_host_span(s.remote_source()))
                                                    .child(div().child("->"))
                                                    .child(
                                                        div()
                                                            .min_w_0()
                                                            .child(s.mount_point.clone()),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .flex_shrink_0()
                                            .flex_wrap()
                                            .gap_2()
                                            .when(is_mounted, |row| {
                                                row.child(
                                                    Button::new(SharedString::from(format!("scan-nas-{}", s.id)))
                                                        .small()
                                                        .outline()
                                                        .disabled(any_scan_busy)
                                                        .label("Scan")
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            this.scan_nas_share(
                                                                sid_scan.clone(),
                                                                sid_scan_name.clone(),
                                                                false,
                                                                cx,
                                                            );
                                                        })),
                                                )
                                                .child(
                                                    Button::new(SharedString::from(format!("full-scan-nas-{}", s.id)))
                                                        .small()
                                                        .ghost()
                                                        .disabled(any_scan_busy)
                                                        .label("Full Scan")
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            this.scan_nas_share(
                                                                sid_full_scan.clone(),
                                                                sid_full_scan_name.clone(),
                                                                true,
                                                                cx,
                                                            );
                                                        })),
                                                )
                                            })
                                            .child(if is_mounted {
                                                Button::new(SharedString::from(format!("unmount-nas-{}", s.id)))
                                                    .small()
                                                    .ghost()
                                                    .label("Unmount")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        let client = this.client.clone();
                                                        let rt = Arc::clone(&this.rt);
                                                        let id = sid_unmount.clone();
                                                        cx.spawn(async move |this, cx| {
                                                            let Ok(res) = spawn_on_tokio(&rt, async move {
                                                                client.unmount_share(&id).await
                                                            })
                                                            .await
                                                            else {
                                                                return;
                                                            };
                                                            let _ = this.update(cx, |app, cx| {
                                                                if let Err(e) = res {
                                                                    app.error_banner = Some(e.to_string());
                                                                }
                                                                app.refresh_all(cx);
                                                            });
                                                        })
                                                        .detach();
                                                    }))
                                            } else {
                                                Button::new(SharedString::from(format!("mount-nas-{}", s.id)))
                                                    .small()
                                                    .primary()
                                                    .loading(is_mount_busy)
                                                    .label(if is_mount_busy { "Mounting…" } else { "Mount" })
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        if this.nas_mount_busy_ids.contains(&sid_mount) {
                                                            return;
                                                        }
                                                        this.nas_mount_busy_ids.insert(sid_mount.clone());
                                                        this.error_banner = None;
                                                        this.snapshot.scan_status = LibraryScanStatus {
                                                            scanning: true,
                                                            phase: "mounting".into(),
                                                            target_label: Some(sid_mount_name.clone()),
                                                            ..LibraryScanStatus::default()
                                                        };
                                                        cx.notify();
                                                        let client = this.client.clone();
                                                        let rt = Arc::clone(&this.rt);
                                                        let id = sid_mount.clone();
                                                        let id_done = sid_mount.clone();
                                                        cx.spawn(async move |this, cx| {
                                                            let Ok(res) = spawn_on_tokio(&rt, async move {
                                                                client.mount_share(&id).await
                                                            })
                                                            .await
                                                            else {
                                                                return;
                                                            };
                                                            let _ = this.update(cx, |app, cx| {
                                                                app.nas_mount_busy_ids.remove(&id_done);
                                                                app.snapshot.scan_status.scanning = false;
                                                                match res {
                                                                    Ok(resp) => {
                                                                        let scan_msg = resp
                                                                            .scan_report
                                                                            .map(|r| format!(" — indexed {} files (+{} added)", r.scanned_files, r.added_tracks))
                                                                            .unwrap_or_default();
                                                                        app.status_banner = Some(format!(
                                                                            "Mounted {}{}",
                                                                            resp.share.name,
                                                                            scan_msg
                                                                        ));
                                                                        app.error_banner = None;
                                                                    }
                                                                    Err(e) => app.error_banner = Some(e.to_string()),
                                                                }
                                                                app.refresh_all(cx);
                                                            });
                                                        })
                                                        .detach();
                                                    }))
                                            })
                                            .child(
                                                Button::new(SharedString::from(format!("rm-nas-{}", s.id)))
                                                    .small()
                                                    .danger()
                                                    .ghost()
                                                    .label("Remove")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        let client = this.client.clone();
                                                        let rt = Arc::clone(&this.rt);
                                                        let id = sid_rm.clone();
                                                        cx.spawn(async move |this, cx| {
                                                            let Ok(res) = spawn_on_tokio(&rt, async move {
                                                                client.remove_share(&id).await
                                                            })
                                                            .await
                                                            else {
                                                                return;
                                                            };
                                                            let _ = this.update(cx, |app, cx| {
                                                                if let Err(e) = res {
                                                                    app.error_banner = Some(e.to_string());
                                                                }
                                                                app.refresh_all(cx);
                                                            });
                                                        })
                                                        .detach();
                                                    })),
                                            ),
                                    )
                            }))),
                    ),
            )
            .into_any_element()
    }

    fn render_settings_server_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.gui_theme;
        let success_hex = theme.success_hex();
        let danger_hex = theme.danger_hex();
        let draft_url = self.remote_server_input.read(cx).value().to_string();
        let host = extract_server_host(&self.server_url);
        let btn_state = resolve_server_connect_button_state(
            &draft_url,
            &self.server_url,
            self.snapshot.connected,
            self.server_connection_error.is_some(),
        );

        let status_row = if self.snapshot.connected {
            let url_paren = format!("({})", self.server_url);
            let target_el: AnyElement = if self.is_embedded_server_target() {
                h_flex()
                    .min_w_0()
                    .flex_wrap()
                    .items_center()
                    .gap_x_1()
                    .text_color(theme.text_secondary())
                    .child(div().whitespace_nowrap().child("Embedded Server mode"))
                    .child(unbroken_host_span(url_paren))
                    .into_any_element()
            } else {
                h_flex()
                    .min_w_0()
                    .flex_wrap()
                    .items_center()
                    .gap_x_1()
                    .text_color(theme.text_secondary())
                    .child(unbroken_host_span(host))
                    .child(unbroken_host_span(url_paren))
                    .into_any_element()
            };
            v_flex()
                .w_full()
                .min_w_0()
                .gap_1()
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .flex_wrap()
                        .items_center()
                        .gap_1p5()
                        .text_sm()
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(success_hex))
                                .child("Connected"),
                        )
                        .child(div().text_color(theme.text_muted()).child("·"))
                        .child(target_el),
                )
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_xs()
                        .text_color(theme.text_muted())
                        .child(
                            "Enter the address of a Resonance server on your network, or use this computer.",
                        ),
                )
        } else {
            let url_paren = format!("({})", self.server_url);
            v_flex()
                .w_full()
                .min_w_0()
                .gap_1()
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .flex_wrap()
                        .items_center()
                        .gap_1p5()
                        .text_sm()
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(danger_hex))
                                .child("Disconnected"),
                        )
                        .child(div().text_color(theme.text_muted()).child("·"))
                        .child(
                            h_flex()
                                .min_w_0()
                                .flex_wrap()
                                .items_center()
                                .gap_x_1()
                                .text_color(theme.text_secondary())
                                .child(div().whitespace_nowrap().child("Could not reach"))
                                .child(unbroken_host_span(host))
                                .child(unbroken_host_span(url_paren)),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_xs()
                        .text_color(theme.text_muted())
                        .child(
                            "Enter the address of a Resonance server on your network, or retry.",
                        ),
                )
        };

        let connect_button = match btn_state {
            ServerConnectButtonState::DisabledEmpty => Button::new("btn-connect-core")
                .outline()
                .disabled(true)
                .label("Connect")
                .into_any_element(),
            ServerConnectButtonState::ConnectedGreen => Button::new("btn-connect-core")
                .success()
                .label("Connected")
                .into_any_element(),
            ServerConnectButtonState::ConnectPrimary => Button::new("btn-connect-core")
                .primary()
                .loading(self.connecting_server)
                .label("Connect")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.reconnect_server(cx);
                }))
                .into_any_element(),
            ServerConnectButtonState::ConnectRetryRed => Button::new("btn-connect-core")
                .danger()
                .loading(self.connecting_server)
                .label("Connect")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.reconnect_server(cx);
                }))
                .into_any_element(),
        };

        let failure_reason = (!self.snapshot.connected)
            .then(|| self.server_connection_error.clone())
            .flatten();

        v_flex()
            .w_full()
            .min_w_0()
            .gap_5()
            // Server Connection
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .p_5()
                    .rounded_lg()
                    .bg(theme.card_bg())
                    .border_1()
                    .border_color(theme.border())
                    .child(
                        v_flex()
                            .w_full()
                            .min_w_0()
                            .gap_3()
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text_primary())
                                    .child("Server Connection"),
                            )
                            .child(status_row)
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_3()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(rems(14.0))
                                            .child(Input::new(&self.remote_server_input)),
                                    )
                                    .child(connect_button),
                            )
                            .when_some(failure_reason, |col, reason| {
                                col.child(
                                    render_text_preserving_hosts(&format!(
                                        "Connection failed: {reason}"
                                    ))
                                    .w_full()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(danger_hex)),
                                )
                            }),
                    ),
            )
            .into_any_element()
    }

    fn render_settings_metadata_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .w_full()
            .min_w_0()
            .gap_5()
            // Open Metadata & Lyrics Enrichment (LRCLIB + MusicBrainz)
            .child({
                let mc = self.snapshot.metadata_config.clone();
                let mc_import = mc.clone();
                let mc_lrclib = mc.clone();
                let mc_mb = mc.clone();
                let mc_disk = mc.clone();

                div()
                    .w_full()
                    .min_w_0()
                    .p_5()
                    .rounded_lg()
                    .bg(self.gui_theme.card_bg())
                    .border_1()
                    .border_color(if mc.write_enriched_metadata_to_files {
                        rgb(0xd97706)
                    } else {
                        rgb(0x262938)
                    })
                    .child(
                        v_flex()
                            .w_full()
                            .min_w_0()
                            .gap_3()
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .flex_wrap()
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_base()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(self.gui_theme.text_primary())
                                            .child("Lyrics & Metadata Enrichment (LRCLIB + MusicBrainz)"),
                                    )
                                    .child(
                                        div()
                                            .px_2p5()
                                            .py_0p5()
                                            .rounded_full()
                                            .bg(if mc.write_enriched_metadata_to_files {
                                                rgb(0x78350f)
                                            } else {
                                                rgb(0x064e3b)
                                            })
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(if mc.write_enriched_metadata_to_files {
                                                rgb(0xfde68a)
                                            } else {
                                                rgb(0x6ee7b7)
                                            })
                                            .child(if mc.write_enriched_metadata_to_files {
                                                "Tag Writing: On"
                                            } else {
                                                "Files: Read-Only"
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(self.gui_theme.text_muted())
                                    .child(
                                        "Optional online lookups for lyrics (LRCLIB) and artist/album details (MusicBrainz). Both are off by default; fetched data is stored in Resonance's database without modifying your files.",
                                    ),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .flex_wrap()
                                    .gap_2()
                                    .child(
                                        Button::new("btn-meta-on-import")
                                            .small()
                                            .outline()
                                            .selected(mc.enrich_on_import)
                                            .label(if mc.enrich_on_import {
                                                "Fetch on Import: ON"
                                            } else {
                                                "Fetch on Import: OFF"
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let mut next = mc_import.clone();
                                                next.enrich_on_import = !next.enrich_on_import;
                                                this.save_metadata_config(next, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("btn-meta-lrclib")
                                            .small()
                                            .outline()
                                            .selected(mc.enable_lrclib_lyrics)
                                            .label(if mc.enable_lrclib_lyrics {
                                                "LRCLIB Lyrics: ON"
                                            } else {
                                                "LRCLIB Lyrics: OFF"
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let mut next = mc_lrclib.clone();
                                                next.enable_lrclib_lyrics = !next.enable_lrclib_lyrics;
                                                this.save_metadata_config(next, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("btn-meta-musicbrainz")
                                            .small()
                                            .outline()
                                            .selected(mc.enable_musicbrainz)
                                            .label(if mc.enable_musicbrainz {
                                                "MusicBrainz: ON"
                                            } else {
                                                "MusicBrainz: OFF"
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let mut next = mc_mb.clone();
                                                next.enable_musicbrainz = !next.enable_musicbrainz;
                                                this.save_metadata_config(next, cx);
                                            })),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .flex_wrap()
                                    .p_3()
                                    .rounded(self.gui_theme.radius())
                                    .bg(self.gui_theme.card_elevated_bg())
                                    .border_1()
                                    .border_color(if mc.write_enriched_metadata_to_files {
                                        rgb(self.gui_theme.warning_hex()).opacity(0.65)
                                    } else {
                                        self.gui_theme.border()
                                    })
                                    .justify_between()
                                    .items_center()
                                    .gap_4()
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w(rems(14.0))
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(self.gui_theme.text_primary())
                                                    .child("Write Fetched Tags to Audio Files"),
                                            )
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .text_color(self.gui_theme.text_muted())
                                                    .child(
                                                        "Off by default. Writes missing tags and lyrics into local files without overwriting existing tags or touching audio data.",
                                                    ),
                                            ),
                                    )
                                    .child(
                                        Button::new("btn-meta-write-disk")
                                            .small()
                                            .outline()
                                            .selected(mc.write_enriched_metadata_to_files)
                                            .label(if mc.write_enriched_metadata_to_files {
                                                "Write to Disk: ON"
                                            } else {
                                                "Write to Disk: OFF"
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let mut next = mc_disk.clone();
                                                next.write_enriched_metadata_to_files =
                                                    !next.write_enriched_metadata_to_files;
                                                this.save_metadata_config(next, cx);
                                            })),
                                    ),
                            )
                            // Live spin wheel + progress while enrichment runs
                            .children({
                                let es = &self.snapshot.enrichment_status;
                                let active = self.enriching || es.in_progress;
                                active.then(|| {
                                    let frac = if es.total_tracks > 0 {
                                        (es.completed_tracks as f32 / es.total_tracks as f32)
                                            .clamp(0.05, 1.0)
                                    } else {
                                        0.25
                                    };
                                    let label = if es.total_tracks > 0 {
                                        format!(
                                            "Enriching ({}/{}) — {}",
                                            es.completed_tracks,
                                            es.total_tracks,
                                            es.current_track
                                                .as_deref()
                                                .unwrap_or("checking library cache & online sources...")
                                        )
                                    } else {
                                        "Enriching library (checking library cache & online sources)..."
                                            .to_string()
                                    };
                                    let accent = self.gui_theme.accent_primary_hex();
                                    v_flex()
                                        .w_full()
                                        .min_w_0()
                                        .gap_1p5()
                                        .p_3()
                                        .rounded(self.gui_theme.radius())
                                        .bg(self.gui_theme.card_elevated_bg())
                                        .border_1()
                                        .border_color(rgb(accent).opacity(0.45))
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .min_w_0()
                                                .gap_2()
                                                .items_center()
                                                .child(render_spinner(SpinnerSpec {
                                                    phase_secs: self.anim_secs,
                                                    color_hex: accent,
                                                    size_px: 18.0,
                                                }))
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .text_sm()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(self.gui_theme.text_primary())
                                                        .child(label),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .h(px(4.0))
                                                .rounded_full()
                                                .bg(self.gui_theme.border())
                                                .overflow_hidden()
                                                .child(
                                                    div()
                                                        .h_full()
                                                        .w(relative(frac))
                                                        .rounded_full()
                                                        .bg(rgb(accent)),
                                                ),
                                        )
                                })
                            })
                            // Calm, friendly provider rate-limit / notice pill (never raw HTTP errors)
                            .children({
                                let es = &self.snapshot.enrichment_status;
                                let notice_text = es.notice.clone().filter(|s| !s.trim().is_empty());
                                let is_rate_limited = es.musicbrainz_rate_limited_secs.is_some()
                                    || es.lrclib_rate_limited_secs.is_some();
                                let warn_hex = self.gui_theme.warning_hex();
                                let info_hex = self.gui_theme.accent_secondary_hex();
                                (!self.enriching && !es.in_progress)
                                    .then_some(notice_text)
                                    .flatten()
                                    .map(|text| {
                                        h_flex()
                                            .w_full()
                                            .min_w_0()
                                            .gap_2()
                                            .items_center()
                                            .p_2p5()
                                            .rounded(self.gui_theme.radius())
                                            .bg(self.gui_theme.card_elevated_bg())
                                            .border_1()
                                            .border_color(if is_rate_limited {
                                                rgb(warn_hex).opacity(0.60)
                                            } else {
                                                rgb(info_hex).opacity(0.45)
                                            })
                                            .child(
                                                div()
                                                    .size(px(8.0))
                                                    .rounded_full()
                                                    .flex_shrink_0()
                                                    .bg(if is_rate_limited {
                                                        rgb(warn_hex)
                                                    } else {
                                                        rgb(info_hex)
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .text_sm()
                                                    .text_color(self.gui_theme.text_primary())
                                                    .child(text),
                                            )
                                    })
                            })
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .flex_wrap()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        Button::new("btn-meta-enrich-now")
                                            .small()
                                            .primary()
                                            .label(if self.enriching || self.snapshot.enrichment_status.in_progress {
                                                "Enriching Library..."
                                            } else {
                                                "Enrich Unenriched Tracks Now"
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.trigger_enrich_library(false, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("btn-meta-enrich-force")
                                            .small()
                                            .ghost()
                                            .label(if mc.write_enriched_metadata_to_files {
                                                "Apply Cached / Retry Missing"
                                            } else {
                                                "Retry Missing Tracks"
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.trigger_enrich_library(true, cx);
                                            })),
                                    ),
                            ),
                    )
            })
            .into_any_element()
    }

    fn render_search_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.gui_theme;
        let accent = theme.accent_primary_hex();
        let hover_bg = theme.card_elevated_bg();
        let Some(ref res) = self.search_results else {
            return v_flex()
                .w_full()
                .min_w_0()
                .p_6()
                .child(Label::new("Type to search your library..."));
        };

        let mut artist_art: HashMap<&str, &str> = HashMap::new();
        for al in res.albums.iter().chain(self.snapshot.albums.iter()) {
            if let (Some(ar_id), Some(art_id)) =
                (al.album_artist_id.as_deref(), al.artwork_id.as_deref())
            {
                artist_art.entry(ar_id).or_insert(art_id);
            }
        }
        for tr in &res.tracks {
            if let (Some(ar_id), Some(art_id)) =
                (tr.artist_id.as_deref(), tr.artwork_id.as_deref())
            {
                artist_art.entry(ar_id).or_insert(art_id);
            }
        }

        let summary = format_search_summary(res);
        let all_empty =
            res.artists.is_empty() && res.albums.is_empty() && res.tracks.is_empty();

        v_flex()
            .w_full()
            .min_w_0()
            .p_6()
            .gap_5()
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .child(
                        div()
                            .text_size(theme.font_heading())
                            .font_weight(theme.typography.heading_font_weight.to_gpui())
                            .text_color(theme.text_primary())
                            .child(format!("Search Results for \"{}\"", res.query)),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.text_muted())
                            .child(summary),
                    ),
            )
            .when_some(self.render_playlist_picker_banner(cx), |col, picker| {
                col.child(picker)
            })
            .when(all_empty, |col| {
                col.child(
                    div()
                        .w_full()
                        .p_6()
                        .rounded(theme.radius_lg())
                        .bg(theme.card_bg())
                        .border_1()
                        .border_color(theme.border())
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.text_muted())
                                .child(format!(
                                    "No matching artists, albums, or tracks for \"{}\".",
                                    res.query
                                )),
                        ),
                )
            })
            .when(!res.artists.is_empty(), |col| {
                let win = crate::library_views::compute_page_window(
                    self.search_artists_page,
                    12,
                    res.artists.len(),
                );
                let visible_artists = &res.artists[win.start..win.end];
                let pager = self.render_inline_pager(
                    "search-artists-pg",
                    win,
                    |this, p, cx| {
                        this.search_artists_page = p;
                        cx.notify();
                    },
                    cx,
                );
                col.child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .child(
                            div()
                                .text_base()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(accent))
                                .child(format!("Artists ({})", res.artists.len())),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .min_w_0()
                                .flex_wrap()
                                .gap_3()
                                .children(visible_artists.iter().map(|artist| {
                                    let aid = artist.id.clone();
                                    let art_key = self.resolved_artist_artwork_key(
                                        artist,
                                        artist_art.get(artist.id.as_str()).copied(),
                                    );
                                    let alb_word = if artist.album_count == 1 {
                                        "album"
                                    } else {
                                        "albums"
                                    };
                                    let tr_word = if artist.track_count == 1 {
                                        "track"
                                    } else {
                                        "tracks"
                                    };
                                    h_flex()
                                        .id(SharedString::from(format!(
                                            "search-artist-{}",
                                            artist.id
                                        )))
                                        .min_w(rems(15.0))
                                        .max_w(rems(22.0))
                                        .px_3()
                                        .py_2p5()
                                        .gap_3()
                                        .items_center()
                                        .rounded(theme.radius())
                                        .bg(theme.card_bg())
                                        .border_1()
                                        .border_color(theme.border())
                                        .cursor_pointer()
                                        .hover(move |s| s.bg(hover_bg))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.open_artist(aid.clone(), cx);
                                        }))
                                        .child(
                                            div()
                                                .size(rems(3.0))
                                                .flex_shrink_0()
                                                .rounded_full()
                                                .overflow_hidden()
                                                .child(self.render_cover_art_box(
                                                    art_key.as_deref(),
                                                    &artist.name,
                                                    accent,
                                                    true,
                                                )),
                                        )
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .gap_0p5()
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(theme.text_primary())
                                                        .child(artist.name.clone()),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.text_muted())
                                                        .child(format!(
                                                            "{} {} · {} {}",
                                                            artist.album_count,
                                                            alb_word,
                                                            artist.track_count,
                                                            tr_word
                                                        )),
                                                ),
                                        )
                                })),
                        )
                        .when_some(pager, |c, p| c.child(p)),
                )
            })
            .when(!res.albums.is_empty(), |col| {
                let win = crate::library_views::compute_page_window(
                    self.search_albums_page,
                    12,
                    res.albums.len(),
                );
                let visible_albums = &res.albums[win.start..win.end];
                let pager = self.render_inline_pager(
                    "search-albums-pg",
                    win,
                    |this, p, cx| {
                        this.search_albums_page = p;
                        cx.notify();
                    },
                    cx,
                );
                col.child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .child(
                            div()
                                .text_base()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(accent))
                                .child(format!("Albums ({})", res.albums.len())),
                        )
                        .child(self.render_album_cards_with_prefix(visible_albums, "search-alb", cx))
                        .when_some(pager, |c, p| c.child(p)),
                )
            })
            .when(!res.tracks.is_empty(), |col| {
                let win = crate::library_views::compute_page_window(
                    self.search_tracks_page,
                    25,
                    res.tracks.len(),
                );
                let visible_tracks = &res.tracks[win.start..win.end];
                let pager = self.render_inline_pager(
                    "search-tracks-pg",
                    win,
                    |this, p, cx| {
                        this.search_tracks_page = p;
                        cx.notify();
                    },
                    cx,
                );
                col.child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .child(
                            div()
                                .text_base()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(accent))
                                .child(format!("Tracks ({})", res.tracks.len())),
                        )
                        .child(self.render_track_rows(visible_tracks, None, cx))
                        .when_some(pager, |c, p| c.child(p)),
                )
            })
    }

    fn render_signal_path_panel(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if !self.show_signal_path {
            return None;
        }
        let zone = self.active_zone()?;
        let zone_id = zone.id.clone();
        let (status_kind, path) = self.active_playback_status();
        let theme = &self.gui_theme;
        let accent = theme.accent_primary_hex();
        let success = theme.success_hex();
        let danger = theme.danger_hex();
        let amber = 0xF59E0Bu32;

        let zone_dsp_for_active = self
            .snapshot
            .zone_dsp_status
            .as_ref()
            .filter(|s| s.zone_id == zone_id);

        let is_enhanced = matches!(
            status_kind,
            PlaybackStatusKind::Enhanced { .. } | PlaybackStatusKind::Downsampling { .. }
        );

        let telemetry = match status_kind {
            PlaybackStatusKind::Enhanced { active_playback: true }
            | PlaybackStatusKind::Downsampling { with_dsp: true } => path
                .and_then(|p| p.dsp_telemetry.as_ref())
                .or_else(|| zone_dsp_for_active.and_then(|zs| zs.telemetry.as_ref())),
            _ => None,
        };

        let (verdict_text, verdict_color) = match (status_kind, path) {
            (PlaybackStatusKind::BitPerfect { unpacked: false }, _) => {
                ("★ BIT-PERFECT".to_string(), rgb(success))
            }
            (PlaybackStatusKind::BitPerfect { unpacked: true }, _) => {
                ("★ BIT-PERFECT (PCM UNPACK)".to_string(), rgb(success))
            }
            (PlaybackStatusKind::Downsampling { with_dsp }, Some(p)) => {
                let src = p.source_format.display_badge();
                let dst = p.output_format.display_badge();
                let label = if with_dsp {
                    format!("◆ ENHANCED · DOWNSAMPLED ({src} → {dst})")
                } else {
                    format!("◆ DOWNSAMPLED ({src} → {dst})")
                };
                (label, rgb(amber))
            }
            (PlaybackStatusKind::Downsampling { .. }, None) => {
                ("◆ DOWNSAMPLED".to_string(), rgb(amber))
            }
            (PlaybackStatusKind::Enhanced { active_playback: true }, Some(p)) => {
                let names = match &p.verdict {
                    BitPerfectVerdict::EnhancedByPlugins { plugin_names }
                        if !plugin_names.is_empty() =>
                    {
                        format!("◆ ENHANCED ({})", plugin_names.join(", "))
                    }
                    _ => "◆ ENHANCED".to_string(),
                };
                (names, rgb(amber))
            }
            (PlaybackStatusKind::Blocked, _) => {
                ("✕ INCOMPATIBLE FORMAT".to_string(), rgb(danger))
            }
            (PlaybackStatusKind::NonBitPerfect, Some(p)) => {
                let label = match &p.verdict {
                    BitPerfectVerdict::NonBitPerfect { reason } if !reason.is_empty() => {
                        format!("○ NON-BIT-PERFECT ({reason})")
                    }
                    _ => "○ NON-BIT-PERFECT".to_string(),
                };
                (label, theme.text_muted())
            }
            (PlaybackStatusKind::NonBitPerfect, None) => {
                ("○ NON-BIT-PERFECT".to_string(), theme.text_muted())
            }
            (PlaybackStatusKind::Enhanced { .. }, _) => {
                let active_names = zone_dsp_for_active
                    .map(|zs| {
                        if !zs.instances.is_empty() {
                            zs.instances
                                .iter()
                                .filter(|i| i.enabled)
                                .map(|i| i.label.clone())
                                .collect::<Vec<_>>()
                        } else {
                            self.snapshot
                                .plugin_status
                                .active_bit_perfect_blocking_plugins
                                .clone()
                        }
                    })
                    .unwrap_or_else(|| {
                        self.snapshot
                            .plugin_status
                            .active_bit_perfect_blocking_plugins
                            .clone()
                    });
                let label = if active_names.is_empty() {
                    "◆ ENHANCED".to_string()
                } else {
                    format!("◆ ENHANCED ({})", active_names.join(", "))
                };
                (label, rgb(amber))
            }
            (PlaybackStatusKind::Idle, _) => ("IDLE".to_string(), theme.text_muted()),
        };

        let zone_id_for_btn = zone_id.clone();

        Some(
            div()
                .mx_6()
                .mb_2()
                .p_4()
                .rounded(theme.radius_lg())
                .bg(theme.card_elevated_bg())
                .border_1()
                .border_color(if is_enhanced {
                    rgb(amber).opacity(0.75)
                } else {
                    rgb(accent).opacity(0.65)
                })
                .child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .gap_3()
                        .child(
                            h_flex()
                                .w_full()
                                .min_w_0()
                                .flex_wrap()
                                .justify_between()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(theme.text_primary())
                                        .child(format!("SIGNAL PATH — {}", zone.name)),
                                )
                                .child(
                                    h_flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(verdict_color)
                                                .child(verdict_text),
                                        )
                                        .when(is_enhanced, |row| {
                                            let zid = zone_id_for_btn.clone();
                                            row.child(
                                                Button::new("signal-path-restore-zone-bp")
                                                    .small()
                                                    .outline()
                                                    .label("Bit-Perfect (This Zone)")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.set_zone_dsp_bit_perfect(
                                                            zid.clone(),
                                                            true,
                                                            cx,
                                                        );
                                                    })),
                                            )
                                        })
                                        .when(is_enhanced, |row| {
                                            row.child(
                                                Button::new("signal-path-restore-bp")
                                                    .small()
                                                    .primary()
                                                    .label("Bit-Perfect Everywhere")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.set_bit_perfect_mode(true, cx);
                                                    })),
                                            )
                                        }),
                                ),
                        )
                        .children(path.map(|p| {
                            v_flex().w_full().min_w_0().gap_2().children(p.stages.iter().map(|st| {
                                let dot_color = match st.status {
                                    SignalStageStatus::BitPerfect => rgb(accent),
                                    SignalStageStatus::HardwareExclusive => rgb(success),
                                    SignalStageStatus::Enhanced => rgb(amber),
                                    SignalStageStatus::NonBitPerfect => self.gui_theme.text_muted(),
                                    SignalStageStatus::Blocked => rgb(danger),
                                };
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .gap_3()
                                    .items_center()
                                    .child(div().size(px(8.0)).flex_shrink_0().rounded_full().bg(dot_color))
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(self.gui_theme.text_primary())
                                                    .child(st.name.clone()),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(self.gui_theme.text_muted())
                                                    .child(st.detail.clone()),
                                            ),
                                    )
                            }))
                        }))
                        .when_some(telemetry.cloned(), |col, tel| {
                            let speed_color = if tel.processing_speed_x >= 2.0 {
                                success
                            } else if tel.processing_speed_x >= 1.0 {
                                amber
                            } else {
                                danger
                            };
                            let peak_color = if tel.peak_dbfs >= -0.05 {
                                danger
                            } else if tel.peak_dbfs >= -1.0 {
                                amber
                            } else {
                                success
                            };
                            let clipped = tel.clipped_samples > 0;
                            col.child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .pt_2()
                                    .border_t_1()
                                    .border_color(theme.border())
                                    .child(
                                        div()
                                            .px_2p5()
                                            .py_1()
                                            .rounded(theme.radius())
                                            .bg(rgb(speed_color).opacity(0.14))
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(speed_color))
                                            .child(format!(
                                                "Processing speed: {:.1}x",
                                                tel.processing_speed_x
                                            )),
                                    )
                                    .child(
                                        div()
                                            .px_2p5()
                                            .py_1()
                                            .rounded(theme.radius())
                                            .bg(rgb(peak_color).opacity(0.12))
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(peak_color))
                                            .child(format!("Peak: {:.1} dBFS", tel.peak_dbfs)),
                                    )
                                    .child(if clipped {
                                        div()
                                            .px_2p5()
                                            .py_1()
                                            .rounded(theme.radius())
                                            .bg(rgb(danger).opacity(0.20))
                                            .text_xs()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(rgb(danger))
                                            .child(format!(
                                                "⚠ Clipping detected ({} samples) — lower headroom preamp",
                                                tel.clipped_samples
                                            ))
                                    } else {
                                        div()
                                            .px_2p5()
                                            .py_1()
                                            .rounded(theme.radius())
                                            .bg(rgb(success).opacity(0.12))
                                            .text_xs()
                                            .text_color(rgb(success))
                                            .child("✓ No clipping")
                                    }),
                            )
                        }),
                ),
        )
    }

    fn render_transport_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.active_palette();
        let zone = self.active_zone();
        let track = zone.and_then(|z| z.state.current_track.as_ref());
        let pos_ms = self.current_display_position_ms();
        let dur_ms = zone
            .map(|z| z.state.duration_ms)
            .filter(|&d| d > 0)
            .or_else(|| track.map(|t| t.duration_ms))
            .unwrap_or(0);
        let album_art = self.cached_album_art_map();
        let cached_art = track
            .and_then(|t| crate::library_views::resolve_track_artwork_id(t, &album_art))
            .and_then(|id| self.artwork_cache.get(id))
            .cloned();
        let vol_mode = zone
            .map(|z| self.zone_volume_control_mode(z))
            .unwrap_or(ZoneVolumeControlMode::Fixed);
        let display_vol_opt = self
            .volume_slider_dragging
            .or_else(|| zone.and_then(|z| z.state.hardware_volume));
        let display_vol = display_vol_opt.unwrap_or(50);
        let is_muted = zone.is_some_and(|z| z.state.muted);
        let (pb_status, pb_sp) = self.active_playback_status();
        let track_format = track.map(|t| t.format_badge());
        let is_lossless_track = track.is_some_and(|t| t.codec.is_lossless());
        let zone_name_short = zone
            .map(|z| truncate(&z.name, 22))
            .unwrap_or_else(|| "No Zone".into());

        let (sp_title, sp_detail, sp_color, sp_bg_tint) = match pb_status {
            PlaybackStatusKind::BitPerfect { unpacked: false } => {
                let detail = match &track_format {
                    Some(fmt) if is_lossless_track => format!("{fmt} · Lossless"),
                    Some(fmt) => fmt.clone(),
                    None => "Direct Hardware".into(),
                };
                ("★ BIT-PERFECT", detail, 0x10B981u32, 0x064E3Bu32)
            }
            PlaybackStatusKind::BitPerfect { unpacked: true } => {
                let detail = match &track_format {
                    Some(fmt) => format!("{fmt} → PCM · Lossless"),
                    None => "Unpacked PCM · Lossless".into(),
                };
                ("★ BIT-PERFECT", detail, 0x10B981u32, 0x064E3Bu32)
            }
            PlaybackStatusKind::Downsampling { with_dsp: true } => {
                let detail = track_format
                    .clone()
                    .map(|f| format!("{f} · DSP + Resampled"))
                    .unwrap_or_else(|| "DSP + Downsampled".into());
                ("◆ ENHANCED · DOWNSAMPLED", detail, 0xF59E0Bu32, 0x78350Fu32)
            }
            PlaybackStatusKind::Downsampling { with_dsp: false } => {
                let dst_fmt = pb_sp.map(|s| s.output_format.display_badge());
                let detail = match (&track_format, dst_fmt) {
                    (Some(f), Some(dst)) => format!("{f} → {dst}"),
                    (None, Some(dst)) => format!("→ {dst}"),
                    (Some(f), None) => format!("{f} · Downsampled"),
                    (None, None) => "Downsampled".into(),
                };
                ("◆ DOWNSAMPLED", detail, 0xF59E0Bu32, 0x78350Fu32)
            }
            PlaybackStatusKind::Enhanced { .. } => {
                let stages = pb_sp
                    .map(|s| {
                        s.stages
                            .iter()
                            .filter(|st| st.status == SignalStageStatus::Enhanced)
                            .count()
                    })
                    .unwrap_or(0);
                let detail = match (&track_format, stages) {
                    (Some(f), n) if n > 0 => format!("{f} · {n} DSP"),
                    (Some(f), _) => format!("{f} · DSP"),
                    (None, _) => "DSP Active".into(),
                };
                ("◆ ENHANCED", detail, 0xF59E0Bu32, 0x78350Fu32)
            }
            PlaybackStatusKind::NonBitPerfect => {
                let reason = pb_sp.and_then(|s| match &s.verdict {
                    BitPerfectVerdict::NonBitPerfect { reason } if !reason.is_empty() => {
                        Some(reason.as_str())
                    }
                    _ => None,
                });
                let detail = match (&track_format, reason) {
                    (Some(f), Some(r)) => format!("{f} · {r}"),
                    (Some(f), None) => f.clone(),
                    (None, Some(r)) => r.to_string(),
                    (None, None) => "Standard path".into(),
                };
                (
                    "○ NON-BIT-PERFECT",
                    detail,
                    self.gui_theme.hex(&self.gui_theme.colors.text_muted, 0x94A3B8),
                    self.gui_theme
                        .hex(&self.gui_theme.colors.card_elevated_background, 0x1E293B),
                )
            }
            PlaybackStatusKind::Blocked => (
                "✕ BLOCKED",
                track_format.unwrap_or_else(|| "Incompatible format".into()),
                0xEF4444u32,
                0x7F1D1Du32,
            ),
            PlaybackStatusKind::Idle => (
                "SIGNAL PATH",
                format!("Idle · {zone_name_short}"),
                self.gui_theme.hex(&self.gui_theme.colors.text_muted, 0x94A3B8),
                self.gui_theme
                    .hex(&self.gui_theme.colors.card_elevated_background, 0x1E293B),
            ),
        };
        let sp_is_active = !matches!(pb_status, PlaybackStatusKind::Idle);

        let theme = &self.gui_theme;
        let is_light = theme.base_mode == crate::theme::ThemeBaseMode::Light;
        let has_track = track.is_some();
        let tint = if has_track {
            theme.surfaces.now_playing_album_tint_strength.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let tp_bg_hex = theme.transport_bg_hex();
        let card_bg_hex = theme.hex(&theme.colors.card_background, 0x181B24);
        let elevated_hex = theme.hex(&theme.colors.card_elevated_background, 0x1E293B);

        // Keep transport bar controls firmly driven by the user's active theme colors.
        // When a track is playing, blend only a gentle album-art wash into the left bar surface.
        let tp_accent = theme.accent_primary_hex();
        let tp_secondary = theme.accent_secondary_hex();
        let tp_left_hex = if has_track {
            let wash_target = if is_light {
                blend_hex(tp_bg_hex, palette.dominant_hex, 0.14)
            } else {
                palette.background_top_hex
            };
            blend_hex(tp_bg_hex, wash_target, tint * 0.35)
        } else {
            blend_hex(tp_bg_hex, tp_accent, if is_light { 0.08 } else { 0.11 })
        };
        let tp_right_hex = blend_hex(tp_bg_hex, tp_secondary, if is_light { 0.04 } else { 0.06 });
        let tp_alpha = theme.surfaces.transport_bar_opacity.clamp(0.15, 1.0);
        let bp_bg = theme.hex(&theme.colors.badge_bit_perfect_bg, 0x064E3B);
        let bp_fg = theme.hex(&theme.colors.badge_bit_perfect_text, 0x6EE7B7);

        let art_tile_top = if has_track {
            palette.dominant_hex
        } else {
            blend_hex(card_bg_hex, tp_accent, 0.22)
        };
        let art_tile_bot = if has_track {
            palette.surface_hex
        } else {
            elevated_hex
        };

        v_flex()
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .bg(linear_gradient(
                90.0,
                linear_color_stop(rgb(tp_left_hex).opacity(tp_alpha), 0.0),
                linear_color_stop(rgb(tp_right_hex).opacity(tp_alpha), 1.0),
            ))
            // Shared click-and-drag seek bar along top edge of transport
            .child(self.render_shared_seek_bar(
                crate::transport::SeekBarStyle::TransportBarEdge,
                pos_ms,
                dur_ms,
                tp_accent,
                tp_secondary,
                cx,
            ))
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .min_h(rems(5.65))
                    .py_2p5()
                    .px_5()
                    .border_t_1()
                    .border_color(rgb(tp_accent).opacity((theme.surfaces.border_opacity * 0.55).max(0.20)))
                    .items_center()
                    .justify_between()
                    .gap_3()
                    // Left: Clickable Album Art Thumbnail + Now Playing Metadata -> opens Now Playing
                    .child(
                        h_flex()
                            .id("tp-open-stage")
                            .flex_1()
                            .min_w_0()
                            .max_w(rems(22.0))
                            .gap_3()
                            .items_center()
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.page = NavPage::NowPlaying;
                                this.preload_active_page_artwork(cx);
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .size(rems(3.25))
                                    .rounded(theme.radius())
                                    .overflow_hidden()
                                    .flex_shrink_0()
                                    .bg(linear_gradient(
                                        135.0,
                                        linear_color_stop(rgb(art_tile_top), 0.0),
                                        linear_color_stop(rgb(art_tile_bot), 1.0),
                                    ))
                                    .border_1()
                                    .border_color(rgb(tp_accent).opacity(0.55))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(if let Some(image) = cached_art {
                                        img(image)
                                            .size_full()
                                            .object_fit(ObjectFit::Cover)
                                            .into_any_element()
                                    } else {
                                        img(crate::branding::icon_image(is_light))
                                            .size(rems(2.35))
                                            .object_fit(ObjectFit::Contain)
                                            .into_any_element()
                                    }),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_size(theme.font_base())
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text_primary())
                                            .child(
                                                track
                                                    .map(|t| truncate(&t.title, 28))
                                                    .unwrap_or_else(|| "Nothing Playing".into()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme.font_small())
                                            .text_color(theme.text_secondary())
                                            .child(
                                                track
                                                    .map(|t| {
                                                        format!(
                                                            "{} • {}",
                                                            t.artist_name
                                                                .as_deref()
                                                                .unwrap_or("Unknown"),
                                                            t.format_badge()
                                                        )
                                                    })
                                                    .unwrap_or_else(|| "Open Now Playing".into()),
                                            ),
                                    ),
                            ),
                    )
                    // Center: Shared Circular Transport Deck + Progress Readout
                    .child(
                        v_flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap_1p5()
                            .child(self.render_transport_deck(
                                crate::transport::TransportDeckStyle::CompactBar,
                                tp_accent,
                                cx,
                            ))
                            .child(
                                div()
                                    .font_family(theme.mono_font())
                                    .text_size(theme.font_mono())
                                    .text_color(theme.text_muted())
                                    .child(format!("{} / {}", fmt_ms(pos_ms), fmt_ms(dur_ms))),
                            ),
                    )
                    // Right: Rich Interactive Signal Path Indicator + Volume / Fixed Output
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap_2p5()
                            .child(
                                h_flex()
                                    .id("btn-signal-path")
                                    .cursor_pointer()
                                    .items_center()
                                    .gap_2()
                                    .px_3()
                                    .py_1p5()
                                    .rounded(theme.radius())
                                    .bg(if self.show_signal_path || sp_is_active {
                                        rgb(sp_bg_tint).opacity(if sp_is_active { 0.42 } else { 0.55 })
                                    } else {
                                        theme.card_elevated_bg()
                                    })
                                    .border_1()
                                    .border_color(if self.show_signal_path || sp_is_active {
                                        rgb(sp_color).opacity(0.65)
                                    } else {
                                        theme.border()
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show_signal_path = !this.show_signal_path;
                                        cx.notify();
                                    }))
                                    .child(
                                        div()
                                            .size(rems(0.55))
                                            .rounded_full()
                                            .flex_shrink_0()
                                            .bg(rgb(sp_color)),
                                    )
                                    .child(
                                        v_flex()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .font_family(theme.mono_font())
                                                    .text_size(theme.font_mono())
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(if sp_is_active {
                                                        rgb(sp_color)
                                                    } else {
                                                        theme.text_primary()
                                                    })
                                                    .whitespace_nowrap()
                                                    .child(sp_title),
                                            )
                                            .child(
                                                div()
                                                    .font_family(theme.mono_font())
                                                    .text_size(theme.font_mono())
                                                    .text_color(theme.text_secondary())
                                                    .whitespace_nowrap()
                                                    .child(sp_detail),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme.font_small())
                                            .text_color(theme.text_muted())
                                            .child(if self.show_signal_path { "▾" } else { "▴" }),
                                    ),
                            )
                            .child(if vol_mode != ZoneVolumeControlMode::Fixed {
                                let speaker_color = if is_muted {
                                    0xF59E0Bu32
                                } else {
                                    theme.hex(&theme.colors.text_primary, 0xE2E8F0)
                                };
                                let vol_label = if is_muted {
                                    "MUTE".to_string()
                                } else if let Some(v) = display_vol_opt {
                                    format!("{v}%")
                                } else {
                                    "--".to_string()
                                };
                                let mode_tag = match vol_mode {
                                    ZoneVolumeControlMode::HardwareDevice => "HW",
                                    ZoneVolumeControlMode::SoftwarePlugin => "SW",
                                    ZoneVolumeControlMode::Fixed => "",
                                };
                                h_flex()
                                    .flex_shrink_0()
                                    .items_center()
                                    .gap_2()
                                    .px_2p5()
                                    .py_1p5()
                                    .rounded(theme.radius())
                                    .bg(theme.card_elevated_bg())
                                    .border_1()
                                    .border_color(if is_muted {
                                        rgb(0xF59E0Bu32).opacity(0.6)
                                    } else {
                                        theme.border()
                                    })
                                    .child(
                                        div()
                                            .id("tp-vol-mute")
                                            .cursor_pointer()
                                            .p_0p5()
                                            .rounded(theme.radius_sm())
                                            .hover(|s| s.bg(rgb(0xFFFFFF).opacity(0.08)))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.toggle_active_zone_mute(cx);
                                            }))
                                            .child(crate::now_playing::render_volume_speaker_icon(
                                                speaker_color,
                                                is_muted,
                                                display_vol,
                                            )),
                                    )
                                    .child(
                                        div()
                                            .w(rems(5.5))
                                            .flex_shrink_0()
                                            .child(Slider::new(&self.volume_slider).w_full()),
                                    )
                                    .child(
                                        div()
                                            .w(rems(2.6))
                                            .flex_shrink_0()
                                            .text_right()
                                            .whitespace_nowrap()
                                            .font_family(theme.mono_font())
                                            .text_size(theme.font_mono())
                                            .text_color(if is_muted {
                                                rgb(0xF59E0Bu32)
                                            } else {
                                                theme.text_secondary()
                                            })
                                            .child(vol_label),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .font_family(theme.mono_font())
                                            .text_size(px(10.0))
                                            .text_color(if vol_mode == ZoneVolumeControlMode::SoftwarePlugin {
                                                rgb(theme.warning_hex())
                                            } else {
                                                theme.text_muted()
                                            })
                                            .child(mode_tag),
                                    )
                                    .into_any_element()
                            } else {
                                div()
                                    .px_2()
                                    .py_1()
                                    .rounded(theme.radius_sm())
                                    .bg(rgb(bp_bg))
                                    .font_family(theme.mono_font())
                                    .text_size(theme.font_mono())
                                    .text_color(rgb(bp_fg))
                                    .child("FIXED")
                                    .into_any_element()
                            }),
                    ),
            )
    }

    fn render_factory_reset_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.confirming_factory_reset {
            return None;
        }
        let theme = &self.gui_theme;
        let danger = theme.danger_hex();
        let success = theme.success_hex();
        let modal_bg =
            rgb(theme.hex(&theme.colors.card_elevated_background, 0x1C1F2B)).opacity(0.98);
        let target_note = if self.has_embedded_server
            && self.embedded_server_url.as_deref() == Some(self.server_url.as_str())
        {
            "This resets this app and its embedded server.".to_string()
        } else {
            format!(
                "This resets local app settings and the connected server ({}).",
                extract_server_host(&self.server_url)
            )
        };

        Some(
            div()
                .id("factory-reset-modal-backdrop")
                .absolute()
                .inset_0()
                .bg(rgb(0x000000).opacity(0.62))
                .flex()
                .items_center()
                .justify_center()
                .p_6()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        if !this.factory_resetting {
                            this.confirming_factory_reset = false;
                            cx.notify();
                        }
                    }),
                )
                .child(
                    v_flex()
                        .id("factory-reset-modal-card")
                        .w_full()
                        .max_w(rems(34.0))
                        .p_6()
                        .gap_4()
                        .rounded(theme.radius_lg())
                        .bg(modal_bg)
                        .border_1()
                        .border_color(rgb(danger).opacity(0.65))
                        .shadow_lg()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            h_flex()
                                .w_full()
                                .justify_between()
                                .items_center()
                                .gap_3()
                                .child(
                                    div()
                                        .text_lg()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(theme.text_primary())
                                        .child("Reset to Factory Settings?"),
                                )
                                .child(
                                    div()
                                        .px_2()
                                        .py_0p5()
                                        .rounded_sm()
                                        .bg(rgb(danger).opacity(0.18))
                                        .border_1()
                                        .border_color(rgb(danger).opacity(0.5))
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(danger))
                                        .child("Destructive"),
                                ),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.text_secondary())
                                .child(
                                    "This permanently erases all Resonance configuration, appearance and saved themes, sidebar layout, library index, playlists, listening history, NAS share settings, saved devices and zones, cached artwork, and all installed plugins.",
                                ),
                        )
                        .child(
                            render_text_preserving_hosts(&target_note)
                                .w_full()
                                .text_xs()
                                .text_color(theme.text_muted()),
                        )
                        .child(
                            div()
                                .w_full()
                                .p_3()
                                .rounded(theme.radius())
                                .bg(rgb(success).opacity(0.10))
                                .border_1()
                                .border_color(rgb(success).opacity(0.35))
                                .text_sm()
                                .text_color(theme.text_primary())
                                .child(
                                    "Your music files and folders on disk or on NAS devices will not be modified or deleted.",
                                ),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .justify_end()
                                .items_center()
                                .gap_2()
                                .child(
                                    Button::new("btn-cancel-factory-reset")
                                        .small()
                                        .outline()
                                        .disabled(self.factory_resetting)
                                        .label("Cancel")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.confirming_factory_reset = false;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("btn-confirm-factory-reset")
                                        .small()
                                        .danger()
                                        .loading(self.factory_resetting)
                                        .disabled(self.factory_resetting)
                                        .label(if self.factory_resetting {
                                            "Resetting..."
                                        } else {
                                            "Reset Everything"
                                        })
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.perform_gui_factory_reset(window, cx);
                                        })),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }
}

impl Render for ResonanceApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.viewport_width_px = window.viewport_size().width.into();
        self.rem_size_px = window.rem_size().into();
        if self.volume_slider_dragging.is_none()
            && let Some(z) = self.active_zone()
            && self.zone_volume_control_mode(z) != ZoneVolumeControlMode::Fixed
            && let Some(vol) = z.state.hardware_volume
        {
            let key = (z.id.clone(), vol);
            if self.last_synced_slider_volume.as_ref() != Some(&key) {
                self.last_synced_slider_volume = Some(key);
                let slider = self.volume_slider.clone();
                window.defer(cx, move |window, cx| {
                    slider.update(cx, |s, cx| {
                        s.set_value(vol as f32, window, cx);
                    });
                });
            }
        }
        let on_stage = self.page == NavPage::NowPlaying;
        self.prepare_lyrics_auto_scroll_for_render(window, cx);
        let viewport_h: f32 = window.viewport_size().height.into();
        let main_content = match &self.page {
            NavPage::NowPlaying => self.render_now_playing_page(viewport_h, cx),
            NavPage::Home => self.render_home(cx).into_any_element(),
            NavPage::Discover => self.render_discover_page(cx),
            NavPage::Albums => self.render_albums_page(cx).into_any_element(),
            NavPage::AlbumDetail(_) => self.render_album_detail(cx).into_any_element(),
            NavPage::Artists => self.render_artists_page(cx).into_any_element(),
            NavPage::ArtistDetail(_) => self.render_artist_detail(cx).into_any_element(),
            NavPage::Tracks => self.render_tracks_page(cx).into_any_element(),
            NavPage::Playlists => self.render_playlists_page(cx),
            NavPage::PlaylistDetail(_) => self.render_playlist_detail_page(cx),
            NavPage::Queue => self.render_queue_page(cx).into_any_element(),
            NavPage::Settings => self.render_settings_page(cx).into_any_element(),
            NavPage::Search => self.render_search_page(cx).into_any_element(),
        };

        let is_translucent = self.gui_theme.is_translucent();
        let window_bg = self.gui_theme.window_bg();
        let main_bg = self.gui_theme.main_bg();
        let text_primary = self.gui_theme.text_primary();
        let ui_font = self.gui_theme.ui_font();
        let base_font_size = self.gui_theme.font_base();
        let ui_weight = self.gui_theme.typography.ui_font_weight.to_gpui();

        v_flex()
            .relative()
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .font_family(ui_font)
            .text_size(base_font_size)
            .font_weight(ui_weight)
            .when(!is_translucent, |el| el.bg(window_bg))
            .text_color(text_primary)
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                let Some(drag) = this.active_seek_drag else {
                    return;
                };
                if ev.pressed_button != Some(MouseButton::Left) {
                    this.active_seek_drag = None;
                    this.seek_active_zone(drag.preview_ms, cx);
                    return;
                }
                if let Some(target_ms) = compute_seek_target_ms(
                    ev.position.x.into(),
                    drag.origin_x,
                    drag.width,
                    drag.duration_ms,
                ) {
                    if let Some(active) = this.active_seek_drag.as_mut() {
                        active.preview_ms = target_ms;
                    }
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, _, cx| {
                    if let Some(drag) = this.active_seek_drag.take() {
                        let target_ms = compute_seek_target_ms(
                            ev.position.x.into(),
                            drag.origin_x,
                            drag.width,
                            drag.duration_ms,
                        )
                        .unwrap_or(drag.preview_ms);
                        this.seek_active_zone(target_ms, cx);
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if let Some(drag) = this.active_seek_drag.take() {
                        this.seek_active_zone(drag.preview_ms, cx);
                    }
                }),
            )
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key == "escape" {
                    if this.confirming_factory_reset && !this.factory_resetting {
                        this.confirming_factory_reset = false;
                        cx.notify();
                        return;
                    }
                    if this.editing_plugin_setting.is_some() {
                        this.cancel_active_plugin_setting_edit(window, cx);
                        return;
                    }
                    if this.editing_zone_dsp_setting.is_some() {
                        this.cancel_active_zone_dsp_setting_edit(window, cx);
                        return;
                    }
                }
                let mods = ev.keystroke.modifiers;
                if !mods.control && !mods.platform && !mods.alt {
                    match ev.keystroke.key.as_str() {
                        "left" if this.step_active_cover_stage(-1, cx) => return,
                        "right" if this.step_active_cover_stage(1, cx) => return,
                        _ => {}
                    }
                }
                if mods.control || mods.platform {
                    match ev.keystroke.key.as_str() {
                        "=" | "+" => this.nudge_ui_scale(0.10, window, cx),
                        "-" | "_" => this.nudge_ui_scale(-0.10, window, cx),
                        "0" => this.set_ui_scale(None, window, cx),
                        _ => {}
                    }
                }
            }))
            .child(
                h_flex()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .child(self.render_sidebar(cx))
                    .child(
                        v_flex()
                            .flex_1()
                            .h_full()
                            .min_h_0()
                            .min_w_0()
                            .overflow_hidden()
                            .bg(main_bg)
                            .when(!on_stage, |el| el.child(self.render_top_bar(cx)))
                            .children(self.render_banners(cx))
                            .child(if on_stage {
                                div()
                                    .w_full()
                                    .flex_1()
                                    .min_h_0()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .child(main_content)
                                    .into_any_element()
                            } else {
                                div()
                                    .relative()
                                    .w_full()
                                    .flex_1()
                                    .min_h_0()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .id("main-scroll-area")
                                            .size_full()
                                            .flex()
                                            .flex_col()
                                            .overflow_y_scroll()
                                            .track_scroll(&self.main_scroll_handle)
                                            .child(
                                                div()
                                                    .w_full()
                                                    .flex_none()
                                                    .h_auto()
                                                    .min_h_full()
                                                    .child(main_content),
                                            ),
                                    )
                                    .vertical_scrollbar(&self.main_scroll_handle)
                                    .into_any_element()
                            })
                            .children(self.render_signal_path_panel(cx)),
                    ),
            )
            .when(!on_stage, |el| el.child(self.render_transport_bar(cx)))
            .children(self.render_factory_reset_dialog(cx))
    }
}

pub(crate) fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let clipped: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{clipped}…")
    }
}

pub(crate) fn fmt_ms(ms: u64) -> String {
    let secs = ms / 1000;
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// Sniff actual image format from file magic bytes before falling back to Content-Type,
/// so PNG/WebP/GIF/BMP files saved with a `.jpg` extension still decode cleanly in GPUI.
pub(crate) fn detect_gpui_image_format(bytes: &[u8], fallback_mime: &str) -> ImageFormat {
    if bytes.len() >= 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return ImageFormat::Png;
    }
    if bytes.len() >= 3 && bytes[..3] == [0xFF, 0xD8, 0xFF] {
        return ImageFormat::Jpeg;
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return ImageFormat::Webp;
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return ImageFormat::Gif;
    }
    if bytes.len() >= 2 && &bytes[..2] == b"BM" {
        return ImageFormat::Bmp;
    }
    ImageFormat::from_mime_type(fallback_mime).unwrap_or(ImageFormat::Jpeg)
}

pub(crate) const MAX_ARTWORK_TEXTURE_DIM: u32 = 512;
pub(crate) const MAX_ARTWORK_CACHE_ENTRIES: usize = 384;
pub(crate) const MAX_ARTWORK_CACHE_BYTES: usize = 256 * 1024 * 1024;

/// Bounded LRU memory-and-count tracker for decoded GPU artwork textures.
#[derive(Debug, Clone)]
pub(crate) struct ArtworkBudgetTracker {
    sizes: HashMap<String, usize>,
    order: std::collections::VecDeque<String>,
    total_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl Default for ArtworkBudgetTracker {
    fn default() -> Self {
        Self::new(MAX_ARTWORK_CACHE_ENTRIES, MAX_ARTWORK_CACHE_BYTES)
    }
}

impl ArtworkBudgetTracker {
    pub(crate) fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            sizes: HashMap::new(),
            order: std::collections::VecDeque::new(),
            total_bytes: 0,
            max_entries: max_entries.max(1),
            max_bytes: max_bytes.max(1),
        }
    }

    pub(crate) fn clear(&mut self) {
        self.sizes.clear();
        self.order.clear();
        self.total_bytes = 0;
    }

    pub(crate) fn touch(&mut self, key: &str) {
        if self.sizes.contains_key(key)
            && let Some(pos) = self.order.iter().position(|k| k == key)
            && let Some(item) = self.order.remove(pos)
        {
            self.order.push_back(item);
        }
    }

    pub(crate) fn record_insert(&mut self, key: String, byte_size: usize) -> Vec<String> {
        if let Some(prev_bytes) = self.sizes.insert(key.clone(), byte_size) {
            self.total_bytes = self.total_bytes.saturating_sub(prev_bytes);
            if let Some(pos) = self.order.iter().position(|k| k == &key) {
                self.order.remove(pos);
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(byte_size);
        self.order.push_back(key);

        let mut evicted = Vec::new();
        while self.sizes.len() > self.max_entries
            || (self.sizes.len() > 1 && self.total_bytes > self.max_bytes)
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(evicted_bytes) = self.sizes.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(evicted_bytes);
            }
            evicted.push(oldest);
        }
        evicted
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, key: &str) -> bool {
        self.sizes.contains_key(key)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.sizes.len()
    }

    #[cfg(test)]
    pub(crate) fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

fn decode_dynamic_image_with_limits(
    bytes: &[u8],
    img_fmt: Option<image::ImageFormat>,
    limits: image::Limits,
) -> Option<image::DynamicImage> {
    let mut reader = match img_fmt {
        Some(fmt) => image::ImageReader::with_format(std::io::Cursor::new(bytes), fmt),
        None => image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .ok()?,
    };
    reader.limits(limits);
    let mut decoder = reader.into_decoder().ok()?;
    let orientation = image::ImageDecoder::orientation(&mut decoder)
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut decoded = image::DynamicImage::from_decoder(decoder).ok()?;
    decoded.apply_orientation(orientation);
    Some(decoded)
}

/// Decode a raster cover/gallery image with strict dimension and allocation limits, apply EXIF
/// orientation, downscale oversized textures to `max_dim`, and convert RGBA -> BGRA for GPUI.
pub(crate) fn decode_and_scale_raster_bgra(
    bytes: &[u8],
    fallback_mime: &str,
    max_dim: u32,
) -> Option<(image::RgbaImage, usize)> {
    const MAX_ENCODED_IMAGE_BYTES: usize = 32 * 1024 * 1024;
    const MAX_DECODE_DIMENSION: u32 = 16_384;
    const MAX_DECODE_ALLOC_BYTES: u64 = 256 * 1024 * 1024;

    if bytes.is_empty() || bytes.len() > MAX_ENCODED_IMAGE_BYTES || max_dim == 0 {
        return None;
    }
    let img_fmt = match detect_gpui_image_format(bytes, fallback_mime) {
        ImageFormat::Png => Some(image::ImageFormat::Png),
        ImageFormat::Jpeg => Some(image::ImageFormat::Jpeg),
        ImageFormat::Webp => Some(image::ImageFormat::WebP),
        ImageFormat::Gif => Some(image::ImageFormat::Gif),
        ImageFormat::Bmp => Some(image::ImageFormat::Bmp),
        ImageFormat::Tiff => Some(image::ImageFormat::Tiff),
        ImageFormat::Ico => Some(image::ImageFormat::Ico),
        ImageFormat::Pnm => Some(image::ImageFormat::Pnm),
        ImageFormat::Svg => return None,
    };

    let make_limits = || {
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(MAX_DECODE_DIMENSION);
        limits.max_image_height = Some(MAX_DECODE_DIMENSION);
        limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
        limits
    };

    let mut decoded = decode_dynamic_image_with_limits(bytes, img_fmt, make_limits())
        .or_else(|| decode_dynamic_image_with_limits(bytes, None, make_limits()))?;

    let (w, h) = (decoded.width(), decoded.height());
    if w == 0 || h == 0 {
        return None;
    }
    if w > max_dim || h > max_dim {
        decoded = decoded.resize(max_dim, max_dim, image::imageops::FilterType::Triangle);
    }

    let mut bgra = decoded.into_rgba8();
    if bgra.width() == 0 || bgra.height() == 0 {
        return None;
    }
    for pixel in bgra.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    let byte_size = bgra.as_raw().len();
    Some((bgra, byte_size))
}

fn decode_bounded_artwork_image(
    bytes: &[u8],
    fallback_mime: &str,
    max_dim: u32,
    svg_renderer: SvgRenderer,
) -> Option<(Arc<RenderImage>, usize)> {
    let fmt = detect_gpui_image_format(bytes, fallback_mime);
    if fmt == ImageFormat::Svg {
        const MAX_SVG_BYTES: usize = 2 * 1024 * 1024;
        if bytes.is_empty() || bytes.len() > MAX_SVG_BYTES {
            return None;
        }
        let img = Image::from_bytes(ImageFormat::Svg, bytes.to_vec())
            .to_image_data(svg_renderer)
            .ok()?;
        let sz = img.size(0);
        let byte_size = (sz.width.0.max(0) as usize)
            .saturating_mul(sz.height.0.max(0) as usize)
            .saturating_mul(4);
        return Some((img, byte_size));
    }

    let (bgra, byte_size) = decode_and_scale_raster_bgra(bytes, fallback_mime, max_dim)?;
    let frame = image::Frame::new(bgra);
    Some((Arc::new(RenderImage::new(vec![frame])), byte_size))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServerConnectButtonState {
    DisabledEmpty,
    ConnectedGreen,
    ConnectPrimary,
    ConnectRetryRed,
}

pub(crate) fn normalize_server_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    }
}

pub(crate) fn extract_server_host(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return "server".to_string();
    }
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    let authority = without_scheme.split('/').next().unwrap_or(without_scheme);
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(rest) = host_port.strip_prefix('[')
        && let Some((v6, _)) = rest.split_once(']')
    {
        return v6.to_string();
    }
    host_port
        .split_once(':')
        .map(|(h, _)| h)
        .unwrap_or(host_port)
        .to_string()
}

/// Render a hostname, IP address, or endpoint URL as a single unbroken inline span.
fn unbroken_host_span(text: impl Into<SharedString>) -> Div {
    div()
        .max_w_full()
        .min_w_0()
        .whitespace_nowrap()
        .overflow_hidden()
        .text_ellipsis()
        .child(text.into())
}

/// Detect whitespace-delimited tokens that look like a hostname, IPv4/IPv6 address,
/// `host:port`, share path, or URL so prose banners never wrap inside them.
pub(crate) fn is_unbreakable_network_token(token: &str) -> bool {
    let trimmed = token
        .trim_matches(|c: char| matches!(c, '(' | ')' | '"' | '\'' | ',' | ';' | '!' | '?'))
        .trim_end_matches('.');
    if trimmed.is_empty() {
        return false;
    }

    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("smb://")
        || lower.starts_with("nfs://")
        || lower.starts_with("mpd://")
        || lower.starts_with("resonance-room://")
        || trimmed.starts_with("//")
    {
        return true;
    }

    // IPv6 literals (`::1`, `[::1]:8765`, `fe80::1`) or `host:port`
    if trimmed.contains(':') {
        let is_ipv6_like = trimmed.matches(':').count() >= 2
            && trimmed
                .chars()
                .all(|c| c.is_ascii_hexdigit() || matches!(c, ':' | '.' | '[' | ']'));
        if is_ipv6_like {
            return true;
        }
        if let Some((left, right)) = trimmed.rsplit_once(':')
            && !left.is_empty()
            && !right.is_empty()
            && right.chars().all(|c| c.is_ascii_digit())
            && left
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '[' | ']'))
        {
            return true;
        }
    }

    // Dotted IPv4 (`192.168.1.50`), FQDN (`nas.local`), or hyphenated hostname (`mtl-devserve`)
    let bytes = trimmed.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if (b == b'.' || b == b'-')
            && i > 0
            && i + 1 < bytes.len()
            && bytes[i - 1].is_ascii_alphanumeric()
            && bytes[i + 1].is_ascii_alphanumeric()
        {
            return true;
        }
    }

    false
}

/// Render a short message while keeping hostnames, IPs, and URLs intact on a single line.
fn render_text_preserving_hosts(text: &str) -> Div {
    let has_network_token = text.split_whitespace().any(is_unbreakable_network_token);
    if !has_network_token {
        return div().min_w_0().child(text.to_string());
    }

    let mut row = h_flex().min_w_0().flex_wrap().items_center().gap_x_1();
    for tok in text.split_whitespace() {
        if is_unbreakable_network_token(tok) {
            row = row.child(unbroken_host_span(tok.to_string()));
        } else {
            row = row.child(div().whitespace_nowrap().child(tok.to_string()));
        }
    }
    row
}

pub(crate) fn format_connection_error(raw: &str, url: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    let host = extract_server_host(url);
    if lower.contains("connection refused") {
        format!("Connection refused by {host} (is resonance-server running?)")
    } else if lower.contains("timed out") || lower.contains("timeout") {
        format!("Connection to {host} timed out")
    } else if lower.contains("dns")
        || lower.contains("lookup address")
        || lower.contains("no such host")
        || lower.contains("name or service not known")
    {
        format!("Could not resolve host '{host}'")
    } else if lower.contains("invalid url")
        || lower.contains("builder error")
        || lower.contains("relative url")
    {
        format!("Invalid server address '{url}'")
    } else if lower.contains("network is unreachable") || lower.contains("no route to host") {
        format!("Host '{host}' is unreachable on the network")
    } else {
        raw.trim()
            .trim_start_matches("network error:")
            .trim()
            .to_string()
    }
}

pub(crate) fn resolve_server_connect_button_state(
    draft_raw: &str,
    active_url: &str,
    connected: bool,
    has_error: bool,
) -> ServerConnectButtonState {
    if draft_raw.trim().is_empty() {
        return ServerConnectButtonState::DisabledEmpty;
    }
    let same_target = normalize_server_url(draft_raw) == normalize_server_url(active_url);
    if same_target {
        if connected {
            ServerConnectButtonState::ConnectedGreen
        } else if has_error {
            ServerConnectButtonState::ConnectRetryRed
        } else {
            ServerConnectButtonState::ConnectPrimary
        }
    } else {
        ServerConnectButtonState::ConnectPrimary
    }
}

pub(crate) fn format_scan_progress_heading(
    status: &LibraryScanStatus,
    nas_connecting: bool,
) -> String {
    let target = status
        .target_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match status.phase.as_str() {
        "mounting" => match target {
            Some(label) => format!("Mounting {label}…"),
            None => "Mounting NAS share…".to_string(),
        },
        "stopping" => match target {
            Some(label) => format!("Stopping scan of {label}…"),
            None => "Stopping scan…".to_string(),
        },
        "pruning" => "Finalizing library index…".to_string(),
        "scanning" => match target {
            Some(label) => format!("Scanning {label}…"),
            None => "Scanning library…".to_string(),
        },
        _ if nas_connecting => match target {
            Some(label) => format!("Connecting {label}…"),
            None => "Connecting NAS share…".to_string(),
        },
        _ => "Scanning library…".to_string(),
    }
}

pub(crate) fn format_scan_progress_summary(status: &LibraryScanStatus) -> String {
    if status.phase == "mounting" {
        return "Waiting for share mount…".to_string();
    }
    if status.scanned_files == 0 {
        return match status.phase.as_str() {
            "pruning" => "Cleaning up removed tracks…".to_string(),
            "stopping" => "Stopping scan…".to_string(),
            _ => "Discovering audio files…".to_string(),
        };
    }
    let mut parts = vec![format!("{} files scanned", status.scanned_files)];
    if status.added_tracks > 0 {
        parts.push(format!("+{} added", status.added_tracks));
    }
    if status.updated_tracks > 0 {
        parts.push(format!("{} updated", status.updated_tracks));
    }
    if status.skipped_unchanged > 0 {
        parts.push(format!("{} unchanged", status.skipped_unchanged));
    }
    if status.error_count > 0 {
        parts.push(format!("{} errors", status.error_count));
    }
    parts.join(" · ")
}

pub(crate) fn format_scan_current_path(raw: &str) -> String {
    let normalized = raw.trim().replace('\\', "/");
    if normalized.is_empty() {
        return String::new();
    }
    let parts: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
    let tail = if parts.len() > 3 {
        parts[parts.len() - 3..].join(" / ")
    } else {
        parts.join(" / ")
    };
    const MAX_CHARS: usize = 96;
    if tail.chars().count() > MAX_CHARS {
        let trimmed: String = tail
            .chars()
            .rev()
            .take(MAX_CHARS - 1)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        format!("…{trimmed}")
    } else {
        tail
    }
}

pub(crate) fn resolve_local_artist_artwork_id<'a>(
    artist_artwork_id: Option<&'a str>,
    cached_fallback_art: Option<&'a str>,
    album_meta_art: Option<&'a str>,
) -> Option<&'a str> {
    artist_artwork_id
        .filter(|s| !s.is_empty())
        .or_else(|| cached_fallback_art.filter(|s| !s.is_empty()))
        .or_else(|| album_meta_art.filter(|s| !s.is_empty()))
}

pub(crate) fn resolve_artist_display_artwork_key(
    online_provider_enabled: bool,
    plugin_photo_media_id: Option<&str>,
    local_artwork_id: Option<&str>,
    is_cached: impl Fn(&str) -> bool,
) -> Option<String> {
    if online_provider_enabled
        && let Some(mid) = plugin_photo_media_id.filter(|s| !s.is_empty())
    {
        let key = format!("plugin-media:{mid}");
        if is_cached(&key) {
            return Some(key);
        }
    }
    local_artwork_id
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub(crate) fn collect_search_artwork_ids(
    res: &SearchResults,
    fallback_albums: &[Album],
) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut push_unique = |aid: &str| {
        if !aid.is_empty() && seen.insert(aid.to_string()) {
            out.push(aid.to_string());
        }
    };

    let mut album_art_by_id: HashMap<&str, &str> = HashMap::new();
    let mut artist_art_by_id: HashMap<&str, &str> = HashMap::new();
    for al in res.albums.iter().chain(fallback_albums.iter()) {
        if let Some(art_id) = al.artwork_id.as_deref().filter(|s| !s.is_empty()) {
            album_art_by_id.entry(al.id.as_str()).or_insert(art_id);
            if let Some(ar_id) = al.album_artist_id.as_deref() {
                artist_art_by_id.entry(ar_id).or_insert(art_id);
            }
        }
    }

    for artist in &res.artists {
        if let Some(art_id) = artist.artwork_id.as_deref().filter(|s| !s.is_empty()) {
            push_unique(art_id);
        } else if let Some(art_id) = artist_art_by_id.get(artist.id.as_str()) {
            push_unique(art_id);
        }
    }
    for al in &res.albums {
        if let Some(art_id) = al.artwork_id.as_deref().filter(|s| !s.is_empty()) {
            push_unique(art_id);
        }
    }
    for tr in &res.tracks {
        if let Some(art_id) = tr.artwork_id.as_deref().filter(|s| !s.is_empty()) {
            push_unique(art_id);
        } else if let Some(al_id) = tr.album_id.as_deref()
            && let Some(art_id) = album_art_by_id.get(al_id)
        {
            push_unique(art_id);
        }
    }
    out
}

pub(crate) fn format_search_summary(res: &SearchResults) -> String {
    let mut parts = Vec::new();
    if !res.artists.is_empty() {
        let n = res.artists.len();
        parts.push(format!("{n} {}", if n == 1 { "artist" } else { "artists" }));
    }
    if !res.albums.is_empty() {
        let n = res.albums.len();
        parts.push(format!("{n} {}", if n == 1 { "album" } else { "albums" }));
    }
    if !res.tracks.is_empty() {
        let n = res.tracks.len();
        parts.push(format!("{n} {}", if n == 1 { "track" } else { "tracks" }));
    }
    if parts.is_empty() {
        "No matches found".to_string()
    } else {
        parts.join(" · ")
    }
}

/// Format backend/network/protocol errors into a concise, human-readable message for the GUI banner.
pub(crate) fn format_user_error_message(raw: &str) -> String {
    resonance_core::sanitize_user_error(raw)
}

pub(crate) fn order_zones_active_first<'a>(
    mut zones: Vec<&'a Zone>,
    active_zone_id: Option<&str>,
) -> Vec<&'a Zone> {
    if let Some(active_id) = active_zone_id
        && let Some(pos) = zones.iter().position(|z| z.id == active_id)
        && pos > 0
    {
        let active = zones.remove(pos);
        zones.insert(0, active);
    }
    zones
}

pub(crate) fn order_devices_active_first<'a>(
    mut devices: Vec<&'a DiscoveredDevice>,
    active_zone_id: Option<&str>,
) -> Vec<&'a DiscoveredDevice> {
    if let Some(active_id) = active_zone_id
        && let Some(pos) = devices.iter().position(|d| d.id == active_id)
        && pos > 0
    {
        let active = devices.remove(pos);
        devices.insert(0, active);
    }
    devices
}

pub(crate) fn filter_dsp_zones<'a>(
    zones: &'a [Zone],
    active_zone_id: Option<&str>,
    embedded_bridge_id: Option<&str>,
) -> Vec<&'a Zone> {
    let filtered: Vec<&'a Zone> = zones
        .iter()
        .filter(|z| {
            !is_embedded_bridge_zone(&z.id, embedded_bridge_id)
                || active_zone_id == Some(z.id.as_str())
        })
        .collect();
    order_zones_active_first(filtered, active_zone_id)
}

pub(crate) fn filter_groupable_zones<'a>(
    zones: &'a [Zone],
    active_zone_id: Option<&str>,
    embedded_bridge_id: Option<&str>,
) -> Vec<&'a Zone> {
    let grouped_embedded_bridge_ids: HashSet<&str> = zones
        .iter()
        .filter(|z| {
            is_embedded_bridge_zone(&z.id, embedded_bridge_id) && z.member_of_group_id.is_some()
        })
        .map(|z| z.id.as_str())
        .collect();

    let filtered: Vec<&'a Zone> = zones
        .iter()
        .filter(|z| {
            if z.kind == ZoneKind::GroupedRenderers || z.member_of_group_id.is_some() {
                return false;
            }
            if zone_sync_family(z).is_none() {
                return false;
            }
            if is_embedded_bridge_zone(&z.id, embedded_bridge_id) {
                return false;
            }
            if let Some(bid) = embedded_bridge_id
                && let Some(bridged_id) = client_local_zone_id_to_bridge_zone_id(&z.id, bid)
                && grouped_embedded_bridge_ids.contains(bridged_id.as_str())
            {
                return false;
            }
            true
        })
        .collect();
    order_zones_active_first(filtered, active_zone_id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GuiSyncFamily {
    Rasp,
    Sonos,
}

pub(crate) fn zone_supports_rasp(z: &Zone) -> bool {
    is_client_local_zone(&z.id)
        || matches!(
            z.renderer_kind,
            RendererKind::LocalAlsa
                | RendererKind::LocalCoreAudio
                | RendererKind::LocalWasapi
                | RendererKind::ResonanceBridge
        )
}

pub(crate) fn zone_sync_family(z: &Zone) -> Option<GuiSyncFamily> {
    if zone_supports_rasp(z) {
        return Some(GuiSyncFamily::Rasp);
    }
    if z.renderer_kind == RendererKind::Plugin
        && (z.capabilities
            .protocol_info
            .iter()
            .any(|p| p == "sonos-native-group" || p == "native-group-sync")
            || z.id.starts_with("plugin:org.resonance.renderer.sonos:"))
    {
        return Some(GuiSyncFamily::Sonos);
    }
    None
}

pub(crate) fn group_sync_family(group_zone: &Zone, all_zones: &[Zone]) -> Option<GuiSyncFamily> {
    let ginfo = group_zone.group.as_ref()?;
    if ginfo.members.len() < 2 {
        return None;
    }
    let mut first: Option<GuiSyncFamily> = None;
    for m in &ginfo.members {
        let fam = if let Some(member_zone) = all_zones.iter().find(|z| z.id == m.zone_id) {
            zone_sync_family(member_zone)?
        } else if matches!(
            m.renderer_kind,
            RendererKind::LocalAlsa
                | RendererKind::LocalCoreAudio
                | RendererKind::LocalWasapi
                | RendererKind::ResonanceBridge
        ) {
            GuiSyncFamily::Rasp
        } else if m.renderer_kind == RendererKind::Plugin
            && m.zone_id.starts_with("plugin:org.resonance.renderer.sonos:")
        {
            GuiSyncFamily::Sonos
        } else {
            return None;
        };
        match first {
            Some(f) if f != fam => return None,
            None => first = Some(fam),
            _ => {}
        }
    }
    first
}

pub(crate) fn filter_visible_devices<'a>(
    devices: &'a [DiscoveredDevice],
    active_zone_id: Option<&str>,
    embedded_bridge_id: Option<&str>,
) -> Vec<&'a DiscoveredDevice> {
    let filtered: Vec<&'a DiscoveredDevice> = devices
        .iter()
        .filter(|d| {
            !is_embedded_bridge_zone(&d.id, embedded_bridge_id)
                || active_zone_id == Some(d.id.as_str())
        })
        .collect();
    order_devices_active_first(filtered, active_zone_id)
}

fn resolve_active_playback_status<'a>(
    zone: Option<&'a Zone>,
    zone_dsp_status: Option<&ZoneDspChainStatus>,
    global_signal_path_bit_perfect: bool,
) -> (PlaybackStatusKind, Option<&'a resonance_core::SignalPath>) {
    let has_zone_dsp = match zone.and_then(|z| zone_dsp_status.filter(|s| s.zone_id == z.id)) {
        Some(zs) => !zs.signal_path_bit_perfect,
        None => !global_signal_path_bit_perfect,
    };

    if let Some(z) = zone
        && z.state.status != PlaybackStatus::Stopped
        && let Some(path) = z.state.signal_path.as_ref()
    {
        let kind = match &path.verdict {
            BitPerfectVerdict::VerifiedBitPerfect => {
                PlaybackStatusKind::BitPerfect { unpacked: false }
            }
            BitPerfectVerdict::VerifiedBitPerfectUnpacked => {
                PlaybackStatusKind::BitPerfect { unpacked: true }
            }
            BitPerfectVerdict::BlockedIncompatible { .. } => PlaybackStatusKind::Blocked,
            BitPerfectVerdict::NonBitPerfect { .. } => PlaybackStatusKind::NonBitPerfect,
            BitPerfectVerdict::EnhancedByPlugins { .. } => {
                if path.is_downsampling() {
                    PlaybackStatusKind::Downsampling {
                        with_dsp: path.has_dsp_stage(),
                    }
                } else {
                    PlaybackStatusKind::Enhanced {
                        active_playback: true,
                    }
                }
            }
        };
        return (kind, Some(path));
    }

    if has_zone_dsp {
        (
            PlaybackStatusKind::Enhanced {
                active_playback: false,
            },
            None,
        )
    } else {
        (PlaybackStatusKind::Idle, None)
    }
}

pub(crate) fn is_superseded_track_load(err: &resonance_core::ResonanceError) -> bool {
    matches!(
        err,
        resonance_core::ResonanceError::InvalidArgument(msg)
            if msg.contains("track load superseded")
    )
}

fn zones_snapshot_changed(prev: &[Zone], next: &[Zone]) -> bool {
    prev.len() != next.len()
        || prev.iter().zip(next).any(|(a, b)| {
            a.id != b.id
                || a.name != b.name
                || a.queue_len != b.queue_len
                || a.member_of_group_id != b.member_of_group_id
                || a.group.as_ref().map(|g| {
                    (g.leader_zone_id.as_str(), g.members.len(), g.max_drift_ms, g.in_sync)
                }) != b.group.as_ref().map(|g| {
                    (g.leader_zone_id.as_str(), g.members.len(), g.max_drift_ms, g.in_sync)
                })
                || a.state.status != b.state.status
                || a.state.position_ms != b.state.position_ms
                || a.state.duration_ms != b.state.duration_ms
                || a.state.hardware_volume != b.state.hardware_volume
                || a.state.muted != b.state.muted
                || a.state.repeat_mode != b.state.repeat_mode
                || a.state.shuffle != b.state.shuffle
                || a.state.autoplay != b.state.autoplay
                || a.state.current_queue_index != b.state.current_queue_index
                || a.state.current_track.as_ref().map(|t| &t.id)
                    != b.state.current_track.as_ref().map(|t| &t.id)
                || a.state.signal_path != b.state.signal_path
                || a.state.last_error != b.state.last_error
                || a.capabilities.supports_hardware_volume
                    != b.capabilities.supports_hardware_volume
        })
}

fn zone_dsp_snapshot_changed(
    prev: Option<&ZoneDspChainStatus>,
    next: &ZoneDspChainStatus,
) -> bool {
    match prev {
        Some(p) => {
            p.zone_id != next.zone_id
                || p.bit_perfect_mode != next.bit_perfect_mode
                || p.signal_path_bit_perfect != next.signal_path_bit_perfect
                || p.telemetry != next.telemetry
                || p.instances.len() != next.instances.len()
                || p.instances.iter().zip(&next.instances).any(|(a, b)| {
                    a.instance_id != b.instance_id
                        || a.enabled != b.enabled
                        || a.label != b.label
                        || a.position != b.position
                })
        }
        None => true,
    }
}

#[cfg(test)]
mod server_connection_tests {
    use super::*;

    #[test]
    fn test_extract_server_host_handles_hostnames_ips_and_ipv6() {
        assert_eq!(extract_server_host("http://music-nas.local:8765"), "music-nas.local");
        assert_eq!(extract_server_host("https://192.168.1.50:8765/api"), "192.168.1.50");
        assert_eq!(extract_server_host("192.168.1.25:8765"), "192.168.1.25");
        assert_eq!(extract_server_host("http://[::1]:8765"), "::1");
        assert_eq!(extract_server_host("studio.lan"), "studio.lan");
    }

    #[test]
    fn test_is_unbreakable_network_token_detects_hosts_ips_and_urls() {
        assert!(is_unbreakable_network_token("mtl-devserve"));
        assert!(is_unbreakable_network_token("(mtl-devserve)."));
        assert!(is_unbreakable_network_token("192.168.1.50"));
        assert!(is_unbreakable_network_token("192.168.1.50:8765"));
        assert!(is_unbreakable_network_token("http://192.168.1.10:8765"));
        assert!(is_unbreakable_network_token("music-nas.local"));
        assert!(is_unbreakable_network_token("::1"));
        assert!(is_unbreakable_network_token("[::1]:8765"));
        assert!(is_unbreakable_network_token("//nas-box/music"));

        assert!(!is_unbreakable_network_token("Connected"));
        assert!(!is_unbreakable_network_token("to"));
        assert!(!is_unbreakable_network_token("server."));
        assert!(!is_unbreakable_network_token("—"));
        assert!(!is_unbreakable_network_token("-"));
    }

    #[test]
    fn test_normalize_server_url() {
        assert_eq!(normalize_server_url("  "), "");
        assert_eq!(
            normalize_server_url("192.168.1.50:8765/"),
            "http://192.168.1.50:8765"
        );
        assert_eq!(
            normalize_server_url("https://nas.local:8765///"),
            "https://nas.local:8765"
        );
    }

    #[test]
    fn test_resolve_server_connect_button_states() {
        // Empty address -> grayed-out Connect
        assert_eq!(
            resolve_server_connect_button_state("   ", "http://127.0.0.1:8765", true, false),
            ServerConnectButtonState::DisabledEmpty
        );
        // Connected to active server -> green Connected
        assert_eq!(
            resolve_server_connect_button_state(
                "http://127.0.0.1:8765",
                "http://127.0.0.1:8765",
                true,
                false
            ),
            ServerConnectButtonState::ConnectedGreen
        );
        assert_eq!(
            resolve_server_connect_button_state(
                "http://192.168.1.50:8765/",
                "http://192.168.1.50:8765",
                true,
                false
            ),
            ServerConnectButtonState::ConnectedGreen
        );
        // Entering a different address -> primary Connect
        assert_eq!(
            resolve_server_connect_button_state(
                "http://192.168.1.99:8765",
                "http://127.0.0.1:8765",
                true,
                false
            ),
            ServerConnectButtonState::ConnectPrimary
        );
        // Failing connection on current address -> red Connect (retry)
        assert_eq!(
            resolve_server_connect_button_state(
                "http://192.168.1.99:8765",
                "http://192.168.1.99:8765",
                false,
                true
            ),
            ServerConnectButtonState::ConnectRetryRed
        );
    }

    #[test]
    fn test_format_connection_error_produces_clear_reasons() {
        let refused = format_connection_error(
            "network error: error sending request for url: tcp connect error: Connection refused",
            "http://192.168.1.50:8765",
        );
        assert!(refused.contains("Connection refused by 192.168.1.50"));

        let dns = format_connection_error(
            "dns error: failed to lookup address information: Name or service not known",
            "http://missing.local:8765",
        );
        assert!(dns.contains("Could not resolve host 'missing.local'"));
    }

    #[test]
    fn test_format_user_error_message_sanitizes_soap_xml_and_json_envelopes() {
        let raw_volumio = r#"network error: HTTP 500 Internal Server Error: {"error":"protocol error (UPnP/SOAP): DeleteAll returned HTTP 500 Internal Server Error: <?xml version=\"1.0\"?>\n<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><s:Fault><detail><UPnPError><errorCode>501</errorCode><errorDescription>Action Failed</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>"}"#;
        let clean = format_user_error_message(raw_volumio);
        assert!(!clean.contains("<?xml"));
        assert!(!clean.contains("<s:Envelope"));
        assert!(!clean.contains("{\"error\""));
        assert!(!clean.contains("HTTP 500"));
        assert!(clean.contains("playback device"));

        let bp = format_user_error_message(
            r#"{"error":"Bit-Perfect Mode blocked playback: DAC supports up to 192 kHz"}"#,
        );
        assert_eq!(bp, "Bit-Perfect Mode blocked playback: DAC supports up to 192 kHz");

        let huge = format!("network error: {}", "x".repeat(400));
        assert!(format_user_error_message(&huge).chars().count() <= 220);
    }

    #[test]
    fn test_compute_seek_target_ms_clamps_and_validates_inputs() {
        // Invalid duration or width -> None
        assert_eq!(compute_seek_target_ms(100.0, 0.0, 400.0, 0), None);
        assert_eq!(compute_seek_target_ms(100.0, 0.0, 0.5, 240_000), None);
        assert_eq!(compute_seek_target_ms(f32::NAN, 0.0, 400.0, 240_000), None);

        // Exact fractional positions along a 400px bar starting at x = 50
        assert_eq!(compute_seek_target_ms(50.0, 50.0, 400.0, 200_000), Some(0));
        assert_eq!(
            compute_seek_target_ms(150.0, 50.0, 400.0, 200_000),
            Some(50_000)
        );
        assert_eq!(
            compute_seek_target_ms(250.0, 50.0, 400.0, 200_000),
            Some(100_000)
        );
        assert_eq!(
            compute_seek_target_ms(450.0, 50.0, 400.0, 200_000),
            Some(200_000)
        );

        // Dragging past left or right edges clamps cleanly to [0, duration_ms]
        assert_eq!(compute_seek_target_ms(-120.0, 50.0, 400.0, 200_000), Some(0));
        assert_eq!(
            compute_seek_target_ms(999.0, 50.0, 400.0, 200_000),
            Some(200_000)
        );
    }

    #[test]
    fn test_resolve_zone_volume_control_mode_and_fixed_output_lock() {
        // Protocols without reliable fixed-output reporting default to Fixed
        assert!(zone_defaults_to_fixed_output("openhome:rivo", RendererKind::OpenHome));
        assert!(zone_defaults_to_fixed_output("upnp:bridge", RendererKind::UpnpAv));
        assert!(zone_defaults_to_fixed_output("slimproto:00:11", RendererKind::SlimProto));
        assert!(zone_defaults_to_fixed_output("airplay:192.168.1.20:5000", RendererKind::Plugin));
        // Protocols with reliable probes (MPD, Sonos, Cast) do not default to Fixed
        assert!(!zone_defaults_to_fixed_output("mpd:192.168.1.30:6600", RendererKind::Mpd));
        assert!(!zone_defaults_to_fixed_output("sonos:rincon-1", RendererKind::Plugin));
        assert!(!zone_defaults_to_fixed_output("chromecast:living-room", RendererKind::Plugin));

        // Pure fixed-output DAC/streamer without software volume always resolves to Fixed
        assert_eq!(
            resolve_zone_volume_control_mode(false, false, false, false, false),
            ZoneVolumeControlMode::Fixed
        );
        // OpenHome/UPnP/SlimProto/AirPlay (defaults_fixed=true) resolves to Fixed by default
        assert_eq!(
            resolve_zone_volume_control_mode(true, true, false, false, false),
            ZoneVolumeControlMode::Fixed
        );
        // Opting in to Device Volume on a Fixed-by-default zone enables HardwareDevice
        assert_eq!(
            resolve_zone_volume_control_mode(true, true, false, true, false),
            ZoneVolumeControlMode::HardwareDevice
        );
        // Reliable-probe device (MPD/Sonos/Cast) reporting hardware volume -> HardwareDevice
        assert_eq!(
            resolve_zone_volume_control_mode(true, false, false, false, false),
            ZoneVolumeControlMode::HardwareDevice
        );
        // Reliable-probe device manually locked to Fixed Output -> Fixed
        assert_eq!(
            resolve_zone_volume_control_mode(true, false, true, false, false),
            ZoneVolumeControlMode::Fixed
        );
        // Software Volume DSP plugin always takes priority regardless of Fixed default or lock
        assert_eq!(
            resolve_zone_volume_control_mode(false, false, false, false, true),
            ZoneVolumeControlMode::SoftwarePlugin
        );
        assert_eq!(
            resolve_zone_volume_control_mode(true, true, false, false, true),
            ZoneVolumeControlMode::SoftwarePlugin
        );
        assert_eq!(
            resolve_zone_volume_control_mode(true, false, true, false, true),
            ZoneVolumeControlMode::SoftwarePlugin
        );
    }

    #[test]
    fn test_fixed_output_zones_persistence_and_factory_reset_cleanup() {
        let tmp = std::env::temp_dir().join(format!(
            "resonance-zone-prefs-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let prefs_path = tmp.join("zone_prefs.json");

        let mut locked = HashSet::new();
        locked.insert("sonos:living-room".to_string());
        let mut opted_in = HashSet::new();
        opted_in.insert("openhome:studio-preamp".to_string());
        let mut by_server = std::collections::BTreeMap::new();
        by_server.insert(
            "http://mtl-devserve.lan:8765".to_string(),
            "openhome:office-rivo".to_string(),
        );
        let prefs = ZonePreferences {
            fixed_output_zones: locked.clone(),
            hardware_volume_zones: opted_in.clone(),
            last_selected_zone_id: Some("openhome:studio-preamp".to_string()),
            last_selected_zone_by_server: by_server.clone(),
            last_remote_server_url: Some("http://mtl-devserve.lan:8765".to_string()),
        };
        crate::theme::save_zone_preferences_to(&prefs_path, &prefs).unwrap();

        let loaded = crate::theme::load_zone_preferences_from(&prefs_path);
        assert_eq!(loaded.fixed_output_zones, locked);
        assert_eq!(loaded.hardware_volume_zones, opted_in);
        assert_eq!(
            loaded.last_selected_zone_id.as_deref(),
            Some("openhome:studio-preamp")
        );
        assert_eq!(loaded.last_selected_zone_by_server, by_server);
        assert_eq!(
            loaded.last_remote_server_url.as_deref(),
            Some("http://mtl-devserve.lan:8765")
        );
        assert_eq!(
            loaded
                .preferred_zone_for_server("http://mtl-devserve.lan:8765")
                .as_deref(),
            Some("openhome:office-rivo")
        );
        assert_eq!(
            loaded
                .preferred_zone_for_server("http://other-server:8765")
                .as_deref(),
            Some("openhome:studio-preamp")
        );

        // Local client factory reset removes zone_prefs.json cleanly
        let report = resonance_core::perform_local_client_reset(&tmp).unwrap();
        assert!(report.removed_paths.iter().any(|p| p.ends_with("zone_prefs.json")));
        assert!(!prefs_path.exists());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_resolve_preferred_zone_id_uses_remembered_then_playing_then_first() {
        let mk_zone = |id: &str, status: PlaybackStatus| Zone {
            id: id.to_string(),
            name: id.to_string(),
            kind: ZoneKind::SingleRenderer,
            renderer_kind: RendererKind::OpenHome,
            device_id: id.to_string(),
            queue_ownership: resonance_core::QueueOwnership::ServerOwned,
            bit_perfect_policy: resonance_core::BitPerfectPolicy::default(),
            capabilities: resonance_core::DeviceCapabilities::default(),
            state: resonance_core::PlaybackState {
                status,
                ..Default::default()
            },
            queue_len: 0,
            group: None,
            member_of_group_id: None,
        };

        let zones = vec![
            mk_zone("z-first-idle", PlaybackStatus::Stopped),
            mk_zone("z-playing", PlaybackStatus::Playing),
            mk_zone("z-remembered", PlaybackStatus::Paused),
        ];

        assert_eq!(
            resolve_preferred_zone_id(Some("z-remembered"), &zones).as_deref(),
            Some("z-remembered")
        );
        assert_eq!(
            resolve_preferred_zone_id(Some("z-missing-from-other-server"), &zones).as_deref(),
            Some("z-playing")
        );
        assert_eq!(
            resolve_preferred_zone_id(None, &zones).as_deref(),
            Some("z-playing")
        );
        let all_idle = vec![
            mk_zone("z-first-idle", PlaybackStatus::Stopped),
            mk_zone("z-second-idle", PlaybackStatus::Stopped),
        ];
        assert_eq!(
            resolve_preferred_zone_id(None, &all_idle).as_deref(),
            Some("z-first-idle")
        );
    }

    #[test]
    fn test_responsive_grid_layout_fills_width_across_scales() {
        // Narrow viewport -> 1-2 columns with sensible minimum square artwork
        let narrow = compute_responsive_grid_layout(640.0, 16.0, 11.5);
        assert!(narrow.cols >= 1 && narrow.cols <= 2);
        assert!(narrow.art_side_px >= 96.0);

        let scaled = compute_responsive_grid_layout(2400.0, 26.4, 11.5);
        assert_eq!(scaled.cols, 5);
        assert!(scaled.art_side_px > 260.0);

        let wide = compute_responsive_grid_layout(1920.0, 16.0, 11.5);
        assert!(wide.cols >= 7 && wide.cols <= 10);
        assert!(wide.cols > scaled.cols);

        let fallback = compute_responsive_grid_layout(0.0, 0.0, 11.5);
        assert_eq!(fallback.cols, 4);
        assert!(fallback.art_side_px >= 96.0);
    }

    #[test]
    fn test_format_scan_progress_helpers() {
        let mounting = LibraryScanStatus {
            scanning: true,
            phase: "mounting".into(),
            target_label: Some("mtl-devserve FLACs (mtl-devserve:/FLACMusic)".into()),
            ..LibraryScanStatus::default()
        };
        assert_eq!(
            format_scan_progress_heading(&mounting, true),
            "Mounting mtl-devserve FLACs (mtl-devserve:/FLACMusic)…"
        );
        assert_eq!(
            format_scan_progress_summary(&mounting),
            "Waiting for share mount…"
        );

        let scanning = LibraryScanStatus {
            scanning: true,
            phase: "scanning".into(),
            target_label: Some("mtl-devserve FLACs".into()),
            scanned_files: 250,
            added_tracks: 210,
            updated_tracks: 5,
            skipped_unchanged: 35,
            error_count: 1,
            current_path: Some(
                "/home/user/.local/share/resonance/mounts/uuid/Miles Davis/Kind of Blue/01 - So What.flac".into(),
            ),
            last_report: None,
        };
        assert_eq!(
            format_scan_progress_heading(&scanning, true),
            "Scanning mtl-devserve FLACs…"
        );
        assert_eq!(
            format_scan_progress_summary(&scanning),
            "250 files scanned · +210 added · 5 updated · 35 unchanged · 1 errors"
        );
        assert_eq!(
            format_scan_current_path(scanning.current_path.as_deref().unwrap()),
            "Miles Davis / Kind of Blue / 01 - So What.flac"
        );

        let pruning = LibraryScanStatus {
            scanning: true,
            phase: "pruning".into(),
            scanned_files: 0,
            ..LibraryScanStatus::default()
        };
        assert_eq!(
            format_scan_progress_heading(&pruning, false),
            "Finalizing library index…"
        );
        assert_eq!(
            format_scan_progress_summary(&pruning),
            "Cleaning up removed tracks…"
        );

        let stopping = LibraryScanStatus {
            scanning: true,
            phase: "stopping".into(),
            target_label: Some("mtl-devserve FLACs".into()),
            scanned_files: 0,
            ..LibraryScanStatus::default()
        };
        assert_eq!(
            format_scan_progress_heading(&stopping, true),
            "Stopping scan of mtl-devserve FLACs…"
        );
        assert_eq!(format_scan_progress_summary(&stopping), "Stopping scan…");
    }

    #[test]
    fn test_resolve_artist_display_artwork_key_prefers_enabled_plugin_photo_with_album_fallback() {
        // When an online metadata provider is enabled and the band photo is cached, prefer it.
        assert_eq!(
            resolve_artist_display_artwork_key(
                true,
                Some("wiki-photo-1"),
                Some("album-cover-1"),
                |k| k == "plugin-media:wiki-photo-1",
            ),
            Some("plugin-media:wiki-photo-1".into())
        );

        // While the plugin photo is still downloading, keep showing the local album cover (no blank flash).
        assert_eq!(
            resolve_artist_display_artwork_key(
                true,
                Some("wiki-photo-1"),
                Some("album-cover-1"),
                |_| false,
            ),
            Some("album-cover-1".into())
        );

        // When no online metadata provider is enabled, ignore plugin photos and use the album cover.
        assert_eq!(
            resolve_artist_display_artwork_key(
                false,
                Some("wiki-photo-1"),
                Some("album-cover-1"),
                |_| true,
            ),
            Some("album-cover-1".into())
        );

        // When no photo or album cover exists, return None.
        assert_eq!(
            resolve_artist_display_artwork_key(true, None, None, |_| true),
            None
        );
    }

    #[test]
    fn test_collect_search_artwork_ids_and_summary_formatting() {
        let artist = Artist {
            id: "ar-1".into(),
            name: "Avenged Sevenfold".into(),
            sort_name: None,
            musicbrainz_id: None,
            artwork_id: None,
            photo_media_id: None,
            album_count: 2,
            track_count: 20,
            created_at: 0,
        };
        let alb1 = Album {
            id: "al-1".into(),
            title: "Nightmare".into(),
            album_artist_id: Some("ar-1".into()),
            album_artist_name: Some("Avenged Sevenfold".into()),
            release_date: Some("2010".into()),
            genre: None,
            label: None,
            catalog_number: None,
            artwork_id: Some("art-nightmare".into()),
            track_count: 10,
            total_duration_ms: 0,
            primary_codec: Some(AudioCodec::Flac),
            max_sample_rate: Some(44_100),
            max_bit_depth: Some(16),
            created_at: 0,
        };
        let alb_fallback = Album {
            id: "al-2".into(),
            title: "City Of Evil".into(),
            album_artist_id: Some("ar-1".into()),
            album_artist_name: Some("Avenged Sevenfold".into()),
            release_date: Some("2005".into()),
            genre: None,
            label: None,
            catalog_number: None,
            artwork_id: Some("art-city".into()),
            track_count: 10,
            total_duration_ms: 0,
            primary_codec: Some(AudioCodec::Flac),
            max_sample_rate: Some(44_100),
            max_bit_depth: Some(16),
            created_at: 0,
        };
        let tr1 = Track {
            id: "tr-1".into(),
            album_id: Some("al-1".into()),
            album_title: Some("Nightmare".into()),
            artist_id: Some("ar-1".into()),
            artist_name: Some("Avenged Sevenfold".into()),
            title: "Buried Alive".into(),
            track_number: Some(4),
            disc_number: Some(1),
            duration_ms: 404_000,
            composer: None,
            genre: None,
            year: Some(2010),
            codec: AudioCodec::Flac,
            sample_rate: 44_100,
            bit_depth: 16,
            channels: 2,
            file_path: "/nas/nightmare/04.flac".into(),
            file_size_bytes: 100,
            artwork_id: Some("art-nightmare".into()),
            created_at: 0,
        };
        // Track whose direct artwork_id is None falls back to fallback_albums
        let mut tr2 = tr1.clone();
        tr2.id = "tr-2".into();
        tr2.album_id = Some("al-2".into());
        tr2.artwork_id = None;

        let res = SearchResults {
            query: "avenged".into(),
            artists: vec![artist],
            albums: vec![alb1],
            tracks: vec![tr1, tr2],
        };
        assert_eq!(
            collect_search_artwork_ids(&res, &[alb_fallback]),
            vec!["art-nightmare".to_string(), "art-city".to_string()]
        );
        assert_eq!(
            format_search_summary(&res),
            "1 artist · 1 album · 2 tracks"
        );
        assert_eq!(
            format_search_summary(&SearchResults::default()),
            "No matches found"
        );
    }

    #[test]
    fn test_detect_gpui_image_format_sniffs_magic_bytes_over_wrong_mime() {
        let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00];
        let jpg = [0xFF, 0xD8, 0xFF, 0xE0];
        let webp = b"RIFF\x24\x00\x00\x00WEBPVP8 ";
        let gif = b"GIF89a\x01\x00";
        let bmp = b"BM\x00\x00";

        assert_eq!(detect_gpui_image_format(&png, "image/jpeg"), ImageFormat::Png);
        assert_eq!(detect_gpui_image_format(&jpg, "image/png"), ImageFormat::Jpeg);
        assert_eq!(
            detect_gpui_image_format(webp, "image/jpeg"),
            ImageFormat::Webp
        );
        assert_eq!(detect_gpui_image_format(gif, "image/jpeg"), ImageFormat::Gif);
        assert_eq!(detect_gpui_image_format(bmp, "image/jpeg"), ImageFormat::Bmp);
    }

    #[test]
    fn test_resolve_active_playback_status_gating_and_verdicts() {
        use resonance_core::{
            AudioFormatSpec, BitPerfectPolicy, DeviceCapabilities, PlaybackState, QueueOwnership,
            SignalPath,
        };
        let fmt = AudioFormatSpec {
            codec: AudioCodec::Flac,
            sample_rate: 96_000,
            bit_depth: 24,
            channels: 2,
        };
        let bp_path = SignalPath {
            verdict: BitPerfectVerdict::VerifiedBitPerfect,
            source_format: fmt.clone(),
            output_format: fmt.clone(),
            exclusive_mode: true,
            software_volume_bypassed: true,
            hardware_clock_rate_hz: 96_000,
            stages: vec![],
            dsp_telemetry: None,
        };

        let make_zone = |id: &str, status: PlaybackStatus, sp: Option<SignalPath>| Zone {
            id: id.into(),
            name: "Test Zone".into(),
            kind: ZoneKind::LocalOutput,
            device_id: id.into(),
            renderer_kind: RendererKind::LocalAlsa,
            queue_ownership: QueueOwnership::ServerOwned,
            bit_perfect_policy: BitPerfectPolicy::default(),
            capabilities: DeviceCapabilities::default(),
            state: PlaybackState {
                status,
                signal_path: sp,
                ..PlaybackState::default()
            },
            queue_len: 0,
            group: None,
            member_of_group_id: None,
        };

        // Stopped zone must never report BitPerfect even if a stale signal_path is present
        let stopped_bp = make_zone("alsa:hw:0,0", PlaybackStatus::Stopped, Some(bp_path.clone()));
        assert_eq!(
            resolve_active_playback_status(Some(&stopped_bp), None, true),
            (PlaybackStatusKind::Idle, None)
        );

        // Playing NonBitPerfect path maps to PlaybackStatusKind::NonBitPerfect
        let mut nbp_path = bp_path.clone();
        nbp_path.verdict = BitPerfectVerdict::NonBitPerfect {
            reason: "Digital volume attenuation active".into(),
        };
        let playing_nbp = make_zone("mpd:1", PlaybackStatus::Playing, Some(nbp_path));
        let (kind, sp) = resolve_active_playback_status(Some(&playing_nbp), None, true);
        assert_eq!(kind, PlaybackStatusKind::NonBitPerfect);
        assert!(sp.is_some());

        // Client-local DAC zone reflects per-zone DSP status when idle (and respects Bit-Perfect override)
        let client_local_idle = make_zone("client-local:alsa:hw:2,0", PlaybackStatus::Stopped, None);
        let client_dsp_active = ZoneDspChainStatus {
            zone_id: "client-local:alsa:hw:2,0".into(),
            bit_perfect_mode: false,
            signal_path_bit_perfect: false,
            instances: Vec::new(),
            telemetry: None,
        };
        assert_eq!(
            resolve_active_playback_status(Some(&client_local_idle), Some(&client_dsp_active), true),
            (
                PlaybackStatusKind::Enhanced {
                    active_playback: false
                },
                None
            )
        );
        let client_dsp_bp = ZoneDspChainStatus {
            zone_id: "client-local:alsa:hw:2,0".into(),
            bit_perfect_mode: true,
            signal_path_bit_perfect: true,
            instances: Vec::new(),
            telemetry: None,
        };
        assert_eq!(
            resolve_active_playback_status(Some(&client_local_idle), Some(&client_dsp_bp), false),
            (PlaybackStatusKind::Idle, None)
        );

        // Server-owned zone reflects global DSP when idle
        let server_idle = make_zone("alsa:hw:0,0", PlaybackStatus::Stopped, None);
        assert_eq!(
            resolve_active_playback_status(Some(&server_idle), None, false),
            (
                PlaybackStatusKind::Enhanced {
                    active_playback: false
                },
                None
            )
        );
    }

    #[test]
    fn client_local_dacs_appear_in_dsp_and_zone_groups_with_active_zone_first() {
        let mk_zone = |id: &str, name: &str, kind: ZoneKind, member_of: Option<&str>| Zone {
            id: id.into(),
            name: name.into(),
            kind,
            device_id: id.into(),
            renderer_kind: RendererKind::LocalAlsa,
            queue_ownership: resonance_core::QueueOwnership::ServerOwned,
            bit_perfect_policy: resonance_core::BitPerfectPolicy::default(),
            capabilities: resonance_core::DeviceCapabilities::default(),
            state: resonance_core::PlaybackState::default(),
            queue_len: 0,
            group: None,
            member_of_group_id: member_of.map(str::to_string),
        };
        let mk_dev = |id: &str, name: &str| DiscoveredDevice {
            id: id.into(),
            name: name.into(),
            manufacturer: None,
            model: None,
            address: "hw:2,0".into(),
            renderer_kind: RendererKind::LocalAlsa,
            status: resonance_core::DeviceStatus::Online,
            capabilities: resonance_core::DeviceCapabilities::default(),
            discovery_method: "local-client-alsa".into(),
            control_url: None,
            rendering_control_url: None,
            connection_manager_url: None,
            openhome_playlist_url: None,
            openhome_volume_url: None,
            openhome_time_url: None,
            last_error: None,
        };

        let zones = vec![
            mk_zone("client-local:alsa:hw:0,0", "[This Machine] ALC245", ZoneKind::LocalOutput, None),
            mk_zone("client-local:alsa:hw:2,0", "[This Machine] LAIV Harmony DAC", ZoneKind::LocalOutput, None),
            mk_zone("upnp:living-room", "Living Room Rivo Plus", ZoneKind::SingleRenderer, None),
            mk_zone("bridge:rb-client-abc:alsa-hw-2,0", "laptop — LAIV Harmony DAC", ZoneKind::SingleRenderer, None),
            mk_zone("group:1", "Whole House", ZoneKind::GroupedRenderers, None),
        ];

        // Active client-local USB DAC is included and pinned first in Per-Zone DSP and Zone Groups,
        // while the standalone duplicate from the embedded bridge is hidden.
        let dsp = filter_dsp_zones(
            &zones,
            Some("client-local:alsa:hw:2,0"),
            Some("rb-client-abc"),
        );
        let dsp_ids: Vec<&str> = dsp.iter().map(|z| z.id.as_str()).collect();
        assert_eq!(
            dsp_ids,
            vec![
                "client-local:alsa:hw:2,0",
                "client-local:alsa:hw:0,0",
                "upnp:living-room",
                "group:1",
            ]
        );

        let groupable = filter_groupable_zones(
            &zones,
            Some("client-local:alsa:hw:2,0"),
            Some("rb-client-abc"),
        );
        let groupable_ids: Vec<&str> = groupable.iter().map(|z| z.id.as_str()).collect();
        assert_eq!(
            groupable_ids,
            vec![
                "client-local:alsa:hw:2,0",
                "client-local:alsa:hw:0,0",
                "upnp:living-room",
            ]
        );

        // Once the embedded-bridge twin joins a server group, the physical client-local DAC
        // is hidden from groupable_zones so it cannot be added to a second group simultaneously.
        let mut grouped_zones = zones.clone();
        grouped_zones[3].member_of_group_id = Some("group:1".into());
        let groupable_after = filter_groupable_zones(
            &grouped_zones,
            Some("upnp:living-room"),
            Some("rb-client-abc"),
        );
        let groupable_after_ids: Vec<&str> = groupable_after.iter().map(|z| z.id.as_str()).collect();
        assert_eq!(
            groupable_after_ids,
            vec!["upnp:living-room", "client-local:alsa:hw:0,0"]
        );

        // Devices & Zones cards also place the active zone first and hide duplicate bridge entries.
        let devices = vec![
            mk_dev("client-local:alsa:hw:0,0", "[This Machine] ALC245"),
            mk_dev("client-local:alsa:hw:2,0", "[This Machine] LAIV Harmony DAC"),
            mk_dev("upnp:living-room", "Living Room Rivo Plus"),
            mk_dev("bridge:rb-client-abc:alsa-hw-2,0", "laptop — LAIV Harmony DAC"),
        ];
        let visible = filter_visible_devices(
            &devices,
            Some("client-local:alsa:hw:2,0"),
            Some("rb-client-abc"),
        );
        let visible_ids: Vec<&str> = visible.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(
            visible_ids,
            vec![
                "client-local:alsa:hw:2,0",
                "client-local:alsa:hw:0,0",
                "upnp:living-room",
            ]
        );
    }

    #[test]
    fn settings_tab_about_is_registered_with_expected_metadata() {
        assert!(SettingsTab::ALL.contains(&SettingsTab::About));
        assert_eq!(SettingsTab::About.label(), "About");
        assert!(matches!(SettingsTab::About.icon(), IconName::Info));
        assert_eq!(resonance_core::APP_DEVELOPERS, "Matej Ľach & contributors");
        assert!(resonance_core::APP_LICENSE.contains("AGPL 3+"));
        assert_eq!(
            resonance_core::APP_HOMEPAGE_URL,
            "https://resonance-player.org"
        );
        assert_eq!(
            resonance_core::APP_REPOSITORY_URL,
            "https://github.com/MatejLach/resonance"
        );
    }

    #[test]
    fn decode_and_scale_raster_bgra_downscales_oversized_images_and_rejects_corrupt_bytes() {
        // Encode a 2048x1024 PNG (larger than MAX_ARTWORK_TEXTURE_DIM = 512)
        let src = image::RgbaImage::from_pixel(2048, 1024, image::Rgba([0x11, 0x22, 0x33, 0xFF]));
        let mut png_bytes = Vec::new();
        image::DynamicImage::ImageRgba8(src)
            .write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .expect("encode test png");

        let (scaled, byte_size) =
            decode_and_scale_raster_bgra(&png_bytes, "image/png", MAX_ARTWORK_TEXTURE_DIM)
                .expect("decode oversized png");
        assert_eq!(scaled.dimensions(), (512, 256));
        assert_eq!(byte_size, 512 * 256 * 4);
        // RGBA (0x11, 0x22, 0x33, 0xFF) swapped to BGRA for GPUI
        let px0 = scaled.get_pixel(0, 0).0;
        assert_eq!(px0, [0x33, 0x22, 0x11, 0xFF]);

        // Mislabeled MIME types must still decode via magic-byte sniffing / guessed format
        let (mislabeled, _) = decode_and_scale_raster_bgra(
            &png_bytes,
            "application/octet-stream",
            MAX_ARTWORK_TEXTURE_DIM,
        )
        .expect("decode png with wrong mime");
        assert_eq!(mislabeled.dimensions(), (512, 256));

        // High-resolution JPEG (3000x3000, typical Bandcamp/FLAC cover scan) must decode cleanly
        // under the transient decode limit and scale down to 512x512 (~1 MiB).
        let hires = image::RgbImage::from_pixel(3000, 3000, image::Rgb([0x40, 0x80, 0xC0]));
        let mut jpg_bytes = Vec::new();
        image::DynamicImage::ImageRgb8(hires)
            .write_to(&mut std::io::Cursor::new(&mut jpg_bytes), image::ImageFormat::Jpeg)
            .expect("encode 3000x3000 jpeg");
        let (scaled_jpg, jpg_mem) =
            decode_and_scale_raster_bgra(&jpg_bytes, "image/jpeg", MAX_ARTWORK_TEXTURE_DIM)
                .expect("decode 3000x3000 jpeg cover");
        assert_eq!(scaled_jpg.dimensions(), (512, 512));
        assert_eq!(jpg_mem, 512 * 512 * 4);

        // Fuzz malformed, truncated, and pseudo-random payloads across all sniffed headers
        let headers: [&[u8]; 6] = [
            b"",
            b"\x89PNG\r\n\x1a\n",
            b"\xFF\xD8\xFF\xE0",
            b"RIFF\x24\x00\x00\x00WEBPVP8 ",
            b"GIF89a",
            b"BM",
        ];
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        for iter in 0..300_usize {
            let hdr = headers[iter % headers.len()];
            let extra_len = (iter * 13) % 128;
            let mut buf = Vec::with_capacity(hdr.len() + extra_len);
            buf.extend_from_slice(hdr);
            for _ in 0..extra_len {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                buf.push((state >> 56) as u8);
            }
            let _ = decode_and_scale_raster_bgra(&buf, "image/jpeg", MAX_ARTWORK_TEXTURE_DIM);
        }
    }

    #[test]
    fn artwork_budget_retains_home_and_refresh_burst_and_honors_lru_touch() {
        let cover_bytes = (MAX_ARTWORK_TEXTURE_DIM as usize) * (MAX_ARTWORK_TEXTURE_DIM as usize) * 4;
        let mut budget = ArtworkBudgetTracker::default();

        // Regression test: a full refresh_all burst (~150 unique 512x512 covers across
        // Recently Played, Recently Added Albums, Tracks, Playlists, and Queue) must NOT
        // evict the Home page's Recently Played or Recently Added covers.
        for i in 0..150_usize {
            let evicted = budget.record_insert(format!("art-{i}"), cover_bytes);
            assert!(
                evicted.is_empty(),
                "unexpected eviction at cover #{i}: {evicted:?} (total_bytes={})",
                budget.total_bytes()
            );
        }
        assert_eq!(budget.len(), 150);
        for i in 0..12_usize {
            assert!(
                budget.contains(&format!("art-{i}")),
                "Home album cover art-{i} was unexpectedly evicted during refresh burst"
            );
        }

        // Touching Home covers promotes them to MRU so browsing hundreds of other albums
        // evicts stale off-page entries first while keeping touched covers warm.
        for i in 0..6_usize {
            budget.touch(&format!("art-{i}"));
        }
        for i in 150..320_usize {
            let _ = budget.record_insert(format!("art-{i}"), cover_bytes);
        }
        assert!(budget.len() <= MAX_ARTWORK_CACHE_ENTRIES);
        assert!(budget.total_bytes() <= MAX_ARTWORK_CACHE_BYTES);
        for i in 0..6_usize {
            assert!(
                budget.contains(&format!("art-{i}")),
                "MRU-touched Home cover art-{i} should not be evicted ahead of older entries"
            );
        }
        assert!(
            !budget.contains("art-6"),
            "untouched older entry art-6 should be evicted once budget fills"
        );
    }

    #[test]
    fn fuzz_text_sanitizers_and_seek_math_never_panic() {
        let long_emoji = "🔥".repeat(400);
        let nasty_inputs = [
            "",
            "{",
            "{\"error\": \"🎵 Přehrávání selhalo — 🎸\"}",
            "<?xml version=\"1.0\"?><UPnPError><errorCode>501</errorCode><errorDescription>Action Failed",
            "<!DOCTYPE html><html><body>502</body></html>",
            long_emoji.as_str(),
            "a/b/c/d/🎶/žluťoučký/kůň/úpěl/ďábelské/ódy.flac",
        ];
        for s in nasty_inputs {
            let _ = format_user_error_message(s);
            let _ = format_scan_current_path(s);
            for max_c in [0, 1, 2, 8, 96, 256] {
                let _ = truncate(s, max_c);
            }
        }
        for &mx in &[f32::NAN, f32::INFINITY, -100.0, 0.0, 50.0, 1e6] {
            for &w in &[f32::NAN, -5.0, 0.0, 0.5, 1.0, 10.0, 500.0] {
                for &dur in &[0_u64, 1, 180_000, u64::MAX] {
                    let _ = compute_seek_target_ms(mx, 10.0, w, dur);
                }
            }
        }
    }

    #[test]
    fn artist_artwork_resolution_falls_back_through_cached_and_album_meta_ignoring_empty_strings() {
        // Server-supplied artist artwork_id wins when non-empty.
        assert_eq!(
            resolve_local_artist_artwork_id(Some("art-server"), Some("art-cached"), Some("art-meta")),
            Some("art-server")
        );

        // Empty string from server or album meta must not block fallback to discovered album art.
        assert_eq!(
            resolve_local_artist_artwork_id(Some(""), Some("art-discovered"), Some("art-meta")),
            Some("art-discovered")
        );
        assert_eq!(
            resolve_local_artist_artwork_id(None, Some(""), Some("art-meta")),
            Some("art-meta")
        );
        assert_eq!(
            resolve_local_artist_artwork_id(Some(""), Some(""), Some("")),
            None
        );

        // Display key prefers loaded plugin band photo when provider is enabled, else local fallback.
        let local = resolve_local_artist_artwork_id(None, Some("art-10years"), None);
        assert_eq!(
            resolve_artist_display_artwork_key(true, Some("wiki-1"), local, |_| false),
            Some("art-10years".to_string())
        );
        assert_eq!(
            resolve_artist_display_artwork_key(true, Some("wiki-1"), local, |k| k == "plugin-media:wiki-1"),
            Some("plugin-media:wiki-1".to_string())
        );

        // build_artist_meta_map ignores empty album artwork_id and picks the next album's cover.
        let albums = vec![
            Album {
                id: "al-1".into(),
                title: "Empty".into(),
                album_artist_id: Some("ar-10y".into()),
                album_artist_name: Some("10 Years".into()),
                release_date: Some("2012".into()),
                genre: None,
                label: None,
                catalog_number: None,
                artwork_id: Some(String::new()),
                track_count: 10,
                total_duration_ms: 2_000_000,
                primary_codec: None,
                max_sample_rate: None,
                max_bit_depth: None,
                created_at: 1,
            },
            Album {
                id: "al-2".into(),
                title: "(how to live) AS GHOSTS".into(),
                album_artist_id: Some("ar-10y".into()),
                album_artist_name: Some("10 Years".into()),
                release_date: Some("2017".into()),
                genre: None,
                label: None,
                catalog_number: None,
                artwork_id: Some("art-ghosts".into()),
                track_count: 11,
                total_duration_ms: 2_200_000,
                primary_codec: None,
                max_sample_rate: None,
                max_bit_depth: None,
                created_at: 2,
            },
        ];
        let meta = crate::library_views::build_artist_meta_map(&albums);
        assert_eq!(
            meta.get("ar-10y").and_then(|m| m.artwork_id.as_deref()),
            Some("art-ghosts")
        );

        // collect_search_artwork_ids falls back to album art when artist.artwork_id is "".
        let search = SearchResults {
            query: "10 Years".into(),
            artists: vec![Artist {
                id: "ar-10y".into(),
                name: "10 Years".into(),
                sort_name: None,
                musicbrainz_id: None,
                artwork_id: Some(String::new()),
                photo_media_id: None,
                album_count: 2,
                track_count: 21,
                created_at: 1,
            }],
            albums: Vec::new(),
            tracks: Vec::new(),
        };
        assert_eq!(
            collect_search_artwork_ids(&search, &albums),
            vec!["art-ghosts".to_string()]
        );
    }

    #[test]
    fn artwork_budget_retains_full_artists_page_without_evicting_early_artists() {
        let cover_bytes = (MAX_ARTWORK_TEXTURE_DIM as usize) * (MAX_ARTWORK_TEXTURE_DIM as usize) * 4;
        let mut budget = ArtworkBudgetTracker::default();

        // Warm up active track + 12 queue covers first (matching refresh_all), then load an
        // entire max-size Artists List page (200 artists) or Grid page (96 artists).
        for i in 0..13_usize {
            assert!(budget.record_insert(format!("queue-{i}"), cover_bytes).is_empty());
        }
        for i in 0..200_usize {
            let evicted = budget.record_insert(format!("artist-cover-{i}"), cover_bytes);
            assert!(
                evicted.is_empty(),
                "artist cover #{i} triggered unexpected eviction: {evicted:?}"
            );
        }
        for i in 0..200_usize {
            assert!(
                budget.contains(&format!("artist-cover-{i}")),
                "visible artist cover artist-cover-{i} must remain cached on the active page"
            );
        }
    }

    #[test]
    fn zones_and_dsp_snapshot_diff_detects_signal_path_and_bit_perfect_flips() {
        use resonance_core::{
            AudioFormatSpec, BitPerfectPolicy, DeviceCapabilities, DspTelemetry, PlaybackState,
            QueueOwnership, SignalPath,
        };

        let fmt = AudioFormatSpec {
            codec: AudioCodec::Flac,
            sample_rate: 44_100,
            bit_depth: 16,
            channels: 2,
        };
        let enhanced_sp = SignalPath {
            verdict: BitPerfectVerdict::EnhancedByPlugins {
                plugin_names: vec!["10-Band Parametric Equalizer".into()],
            },
            source_format: fmt.clone(),
            output_format: fmt.clone(),
            exclusive_mode: true,
            software_volume_bypassed: true,
            hardware_clock_rate_hz: 44_100,
            stages: Vec::new(),
            dsp_telemetry: Some(DspTelemetry {
                processing_speed_x: 120.0,
                peak_dbfs: 5.1,
                clipped_samples: 145_257,
            }),
        };
        let bp_sp = SignalPath {
            verdict: BitPerfectVerdict::VerifiedBitPerfect,
            source_format: fmt.clone(),
            output_format: fmt,
            exclusive_mode: true,
            software_volume_bypassed: true,
            hardware_clock_rate_hz: 44_100,
            stages: Vec::new(),
            dsp_telemetry: None,
        };

        let mut z1 = Zone {
            id: "client-local:alsa:hw:2,0".into(),
            name: "[This Machine] LAIV Harmony DAC".into(),
            kind: ZoneKind::SingleRenderer,
            device_id: "client-local:alsa:hw:2,0".into(),
            renderer_kind: RendererKind::LocalAlsa,
            queue_ownership: QueueOwnership::ServerOwned,
            capabilities: DeviceCapabilities::default(),
            bit_perfect_policy: BitPerfectPolicy::default(),
            state: PlaybackState {
                status: PlaybackStatus::Playing,
                signal_path: Some(enhanced_sp),
                ..Default::default()
            },
            queue_len: 3,
            group: None,
            member_of_group_id: None,
        };
        let mut z2 = z1.clone();
        assert!(!zones_snapshot_changed(&[z1.clone()], &[z2.clone()]));

        // Signal path changing from Enhanced to VerifiedBitPerfect at the same position_ms must refresh.
        z2.state.signal_path = Some(bp_sp);
        assert!(zones_snapshot_changed(&[z1.clone()], &[z2.clone()]));

        // When stopped with Bit-Perfect active, Signal Path resolves to Idle rather than Enhanced.
        z1.state.status = PlaybackStatus::Stopped;
        let dsp_bp = ZoneDspChainStatus {
            zone_id: z1.id.clone(),
            bit_perfect_mode: true,
            signal_path_bit_perfect: true,
            instances: Vec::new(),
            telemetry: Some(DspTelemetry {
                processing_speed_x: 120.0,
                peak_dbfs: 5.1,
                clipped_samples: 145_257,
            }),
        };
        let (kind, path) = resolve_active_playback_status(Some(&z1), Some(&dsp_bp), true);
        assert_eq!(kind, PlaybackStatusKind::Idle);
        assert!(path.is_none());

        // Zone DSP diff must detect signal_path_bit_perfect and telemetry flips.
        let mut dsp_next = dsp_bp.clone();
        assert!(!zone_dsp_snapshot_changed(Some(&dsp_bp), &dsp_next));
        dsp_next.signal_path_bit_perfect = false;
        assert!(zone_dsp_snapshot_changed(Some(&dsp_bp), &dsp_next));
        dsp_next.signal_path_bit_perfect = true;
        dsp_next.telemetry = None;
        assert!(zone_dsp_snapshot_changed(Some(&dsp_bp), &dsp_next));
    }

    #[test]
    fn gui_canvas_bounds_guard_error_sanitizer_and_fixed_output_prefix_matching() {
        use crate::visualizers::finite_canvas_bounds;
        use gpui::{Bounds, Pixels, Point, Size};

        let mk_bounds = |x: f32, y: f32, w: f32, h: f32| Bounds {
            origin: Point {
                x: Pixels::from(x),
                y: Pixels::from(y),
            },
            size: Size {
                width: Pixels::from(w),
                height: Pixels::from(h),
            },
        };
        assert!(finite_canvas_bounds(mk_bounds(0.0, 0.0, f32::NAN, 16.0), 1.0, 1.0).is_none());
        assert!(finite_canvas_bounds(mk_bounds(f32::INFINITY, 0.0, 16.0, 16.0), 1.0, 1.0).is_none());
        assert!(finite_canvas_bounds(mk_bounds(0.0, 0.0, 0.0, 16.0), 1.0, 1.0).is_none());
        assert!(finite_canvas_bounds(mk_bounds(0.0, 0.0, -4.0, 16.0), 1.0, 1.0).is_none());
        assert_eq!(
            finite_canvas_bounds(mk_bounds(1.0, 2.0, 18.0, 18.0), 1.0, 1.0),
            Some((1.0, 2.0, 18.0, 18.0))
        );

        // Plugin action feedback errors must strip HTML/JSON envelopes cleanly.
        assert_eq!(
            format_user_error_message(r#"HTTP 401: {"detail":"Invalid credentials"}"#),
            "Invalid credentials"
        );
        assert_eq!(
            format_user_error_message("<html><body>502 Bad Gateway</body></html>"),
            "The server returned an unexpected response."
        );

        // Arbitrary plugin IDs containing "cast" (like podcast-dac) must remain fixed-volume by default.
        assert!(zone_defaults_to_fixed_output(
            "plugin:com.example.podcast-dac:1",
            RendererKind::Plugin
        ));
        assert!(!zone_defaults_to_fixed_output(
            "plugin:org.resonance.renderer.sonos:RINCON_1",
            RendererKind::Plugin
        ));
        assert!(!zone_defaults_to_fixed_output(
            "plugin:org.resonance.renderer.chromecast:cast-1",
            RendererKind::Plugin
        ));
    }

    #[test]
    fn test_adaptive_periodic_sync_and_visual_tick_intervals() {
        // Idle + healthy WebSocket -> backs off to 5s polling.
        assert_eq!(
            ResonanceApp::periodic_sync_interval_ms(true, false, false, false),
            5_000
        );
        // Any active playback, local DAC, background scan/sync, or disconnected WS -> 1s polling.
        assert_eq!(
            ResonanceApp::periodic_sync_interval_ms(false, false, false, false),
            1_000
        );
        assert_eq!(
            ResonanceApp::periodic_sync_interval_ms(true, true, false, false),
            1_000
        );
        assert_eq!(
            ResonanceApp::periodic_sync_interval_ms(true, false, true, false),
            1_000
        );
        assert_eq!(
            ResonanceApp::periodic_sync_interval_ms(true, false, false, true),
            1_000
        );

        // Visual tick: 60 ms animating, 250 ms expiring banners, 500 ms fully idle.
        assert_eq!(ResonanceApp::visual_tick_interval_ms(true, false), 60);
        assert_eq!(ResonanceApp::visual_tick_interval_ms(true, true), 60);
        assert_eq!(ResonanceApp::visual_tick_interval_ms(false, true), 250);
        assert_eq!(ResonanceApp::visual_tick_interval_ms(false, false), 500);
    }

    #[test]
    fn test_zone_and_group_sync_family_detection_and_filtering() {
        let mk_zone = |id: &str, kind: RendererKind, proto: Vec<&str>| Zone {
            id: id.into(),
            name: id.into(),
            kind: ZoneKind::SingleRenderer,
            device_id: id.into(),
            renderer_kind: kind,
            queue_ownership: resonance_core::QueueOwnership::ServerOwned,
            bit_perfect_policy: resonance_core::BitPerfectPolicy::default(),
            capabilities: resonance_core::DeviceCapabilities {
                protocol_info: proto.into_iter().map(String::from).collect(),
                ..Default::default()
            },
            state: resonance_core::PlaybackState::default(),
            queue_len: 0,
            group: None,
            member_of_group_id: None,
        };

        let local_dac = mk_zone("local:alsa-1", RendererKind::LocalAlsa, vec!["alsa-exclusive"]);
        let client_dac = mk_zone("client-local:dac0", RendererKind::LocalCoreAudio, vec![]);
        let bridge_volumio = mk_zone(
            "bridge:volumio:hw0",
            RendererKind::ResonanceBridge,
            vec!["alsa-exclusive", "rasp"],
        );
        let bridge_minimal = mk_zone(
            "bridge:minimal:hw0",
            RendererKind::ResonanceBridge,
            vec![],
        );
        let sonos_lr = mk_zone(
            "plugin:org.resonance.renderer.sonos:uuid:RINCON_LR",
            RendererKind::Plugin,
            vec!["sonos-s2-lossless-24bit-48khz", "sonos-native-group", "native-group-sync"],
        );
        let sonos_kt = mk_zone(
            "plugin:org.resonance.renderer.sonos:uuid:RINCON_KT",
            RendererKind::Plugin,
            vec!["sonos-s1-lossless-16bit-48khz", "sonos-native-group", "native-group-sync"],
        );
        let openhome = mk_zone("openhome:volumio", RendererKind::OpenHome, vec![]);
        let upnp = mk_zone("upnp:streamer", RendererKind::UpnpAv, vec![]);
        let mpd = mk_zone("mpd:volumio", RendererKind::Mpd, vec![]);
        let slim = mk_zone("slimproto:box", RendererKind::SlimProto, vec![]);
        let airplay = mk_zone(
            "plugin:org.resonance.renderer.airplay:dev1",
            RendererKind::Plugin,
            vec!["airplay-raop"],
        );
        let cast = mk_zone(
            "plugin:org.resonance.renderer.chromecast:dev1",
            RendererKind::Plugin,
            vec!["google-cast"],
        );

        assert!(zone_supports_rasp(&local_dac));
        assert!(zone_supports_rasp(&client_dac));
        assert!(zone_supports_rasp(&bridge_volumio));
        assert!(zone_supports_rasp(&bridge_minimal));
        assert!(!zone_supports_rasp(&sonos_lr));
        assert!(!zone_supports_rasp(&openhome));

        assert_eq!(zone_sync_family(&local_dac), Some(GuiSyncFamily::Rasp));
        assert_eq!(zone_sync_family(&bridge_volumio), Some(GuiSyncFamily::Rasp));
        assert_eq!(zone_sync_family(&sonos_lr), Some(GuiSyncFamily::Sonos));
        assert_eq!(zone_sync_family(&sonos_kt), Some(GuiSyncFamily::Sonos));
        assert_eq!(zone_sync_family(&openhome), None);
        assert_eq!(zone_sync_family(&upnp), None);
        assert_eq!(zone_sync_family(&mpd), None);
        assert_eq!(zone_sync_family(&slim), None);
        assert_eq!(zone_sync_family(&airplay), None);
        assert_eq!(zone_sync_family(&cast), None);

        let all_zones = vec![
            local_dac,
            client_dac,
            bridge_volumio,
            bridge_minimal,
            sonos_lr,
            sonos_kt,
            openhome,
            upnp,
            mpd,
            slim,
            airplay,
            cast,
        ];

        // Only RASP and Sonos zones appear in filter_groupable_zones
        let groupable = filter_groupable_zones(&all_zones, None, None);
        let ids: Vec<&str> = groupable.iter().map(|z| z.id.as_str()).collect();
        assert_eq!(ids.len(), 6);
        assert!(ids.contains(&"local:alsa-1"));
        assert!(ids.contains(&"bridge:volumio:hw0"));
        assert!(ids.contains(&"plugin:org.resonance.renderer.sonos:uuid:RINCON_LR"));
        assert!(ids.contains(&"plugin:org.resonance.renderer.sonos:uuid:RINCON_KT"));
        assert!(!ids.contains(&"openhome:volumio"));
        assert!(!ids.contains(&"upnp:streamer"));
        assert!(!ids.contains(&"mpd:volumio"));
        assert!(!ids.contains(&"slimproto:box"));
        assert!(!ids.contains(&"plugin:org.resonance.renderer.airplay:dev1"));
        assert!(!ids.contains(&"plugin:org.resonance.renderer.chromecast:dev1"));

        let mk_group = |members: Vec<(&str, RendererKind)>| Zone {
            kind: ZoneKind::GroupedRenderers,
            group: Some(resonance_core::ZoneGroupInfo {
                leader_zone_id: members[0].0.into(),
                members: members
                    .into_iter()
                    .map(|(zid, kind)| resonance_core::GroupMemberSyncInfo {
                        zone_id: zid.into(),
                        name: zid.into(),
                        renderer_kind: kind,
                        sync_offset_ms: 0,
                        measured_drift_ms: 0,
                        measured_rtt_ms: 0,
                        status: PlaybackStatus::Stopped,
                    })
                    .collect(),
                max_drift_ms: 0,
                in_sync: true,
                sync_lead_ms: 40,
                last_sync_epoch_ms: None,
            }),
            ..mk_zone("grp-1", RendererKind::LocalAlsa, vec![])
        };

        let rasp_grp = mk_group(vec![
            ("local:alsa-1", RendererKind::LocalAlsa),
            ("bridge:volumio:hw0", RendererKind::ResonanceBridge),
        ]);
        let bridge_pair_grp = mk_group(vec![
            ("bridge:volumio:hw0", RendererKind::ResonanceBridge),
            ("bridge:minimal:hw0", RendererKind::ResonanceBridge),
        ]);
        let sonos_grp = mk_group(vec![
            ("plugin:org.resonance.renderer.sonos:uuid:RINCON_LR", RendererKind::Plugin),
            ("plugin:org.resonance.renderer.sonos:uuid:RINCON_KT", RendererKind::Plugin),
        ]);
        let mixed_rasp_sonos_grp = mk_group(vec![
            ("local:alsa-1", RendererKind::LocalAlsa),
            ("plugin:org.resonance.renderer.sonos:uuid:RINCON_LR", RendererKind::Plugin),
        ]);

        assert_eq!(group_sync_family(&rasp_grp, &all_zones), Some(GuiSyncFamily::Rasp));
        assert_eq!(group_sync_family(&bridge_pair_grp, &all_zones), Some(GuiSyncFamily::Rasp));
        assert_eq!(group_sync_family(&sonos_grp, &all_zones), Some(GuiSyncFamily::Sonos));
        assert_eq!(group_sync_family(&mixed_rasp_sonos_grp, &all_zones), None);
    }
}

