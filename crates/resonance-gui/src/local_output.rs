//! Local bit-perfect DAC playback engine for the GUI client machine.
//!
//! When running in GUI-only Remote Client mode (connecting to a `resonance-server` on
//! another machine on the LAN), this module enumerates direct hardware DACs attached to
//! **this** machine (e.g. Linux ALSA `hw:X,Y`), pulls unmodified lossless audio bytes over
//! HTTP from the remote server (`/stream/track/{id}.{ext}`), and plays them bit-perfectly
//! with zero resampling and zero software volume scaling.

use chrono::Utc;
use resonance_audio::{
    HardwareOutputDevice, LocalBitPerfectPlayer, ProgressiveCancelHandle, ProgressiveMediaSource,
    enumerate_local_hardware_devices,
};
use resonance_bridge::{
    BridgeConfig, PreAcquireHook, RunningBridge, sanitize_bridge_device_id,
    start_bridge_for_devices,
};
use resonance_client::ResonanceClient;
use resonance_core::{
    AudioCodec, AudioFormatSpec, AutoplayRecommendationsRequest, BitPerfectPolicy,
    BitPerfectVerdict, DEFAULT_AUTOPLAY_BATCH_SIZE, DeviceStatus, DiscoveredDevice, DspTelemetry,
    PREVIOUS_TRACK_RESTART_THRESHOLD_MS, PlaybackState, PlaybackStatus, PluginCapability,
    PreviousTrackAction, QueueItem, QueueOwnership, RepeatMode, ResonanceError, Result, SignalPath,
    SignalPathStage, SignalStageStatus, Track, Zone, ZoneDspChainStatus, ZoneKind,
    canonical_artist_key, resolve_next_queue_index, resolve_previous_track_action,
};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock};
use uuid::Uuid;

pub const CLIENT_LOCAL_PREFIX: &str = "client-local:";

pub fn is_client_local_zone(zone_id: &str) -> bool {
    zone_id.starts_with(CLIENT_LOCAL_PREFIX)
}

pub fn client_local_zone_id_to_bridge_zone_id(
    client_zone_id: &str,
    bridge_id: &str,
) -> Option<String> {
    let raw_hw_id = client_zone_id.strip_prefix(CLIENT_LOCAL_PREFIX)?;
    let safe_id = sanitize_bridge_device_id(raw_hw_id);
    Some(format!("bridge:{bridge_id}:{safe_id}"))
}

pub fn is_embedded_bridge_zone(zone_id: &str, embedded_bridge_id: Option<&str>) -> bool {
    let Some(bid) = embedded_bridge_id else {
        return false;
    };
    zone_id
        .strip_prefix("bridge:")
        .and_then(|rest| rest.strip_prefix(bid))
        .is_some_and(|tail| tail.starts_with(':'))
}

pub fn outbound_lan_ip_for_server(server_url: &str) -> IpAddr {
    if let Ok(parsed) = url::Url::parse(server_url.trim())
        && let Some(host) = parsed.host_str()
    {
        let clean = host.trim_matches(|c| c == '[' || c == ']');
        if clean.eq_ignore_ascii_case("localhost") || clean == "127.0.0.1" {
            return IpAddr::V4(Ipv4Addr::LOCALHOST);
        }
        if clean == "::1" {
            return IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
        }
        let port = parsed.port_or_known_default().unwrap_or(8765);
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
            && sock.connect((clean, port)).is_ok()
            && let Ok(local_addr) = sock.local_addr()
            && !local_addr.ip().is_unspecified()
        {
            return local_addr.ip();
        }
    }
    local_ip_address::local_ip().unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
}

fn client_bridge_display_name() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "This Machine".to_string())
}

#[derive(Debug, Clone)]
pub(crate) struct ClientDspStage {
    pub plugin_name: String,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub(crate) struct ClientDspOverlay {
    pub source_format: AudioFormatSpec,
    pub track_title: String,
    pub stages: Vec<ClientDspStage>,
    pub software_volume_bypassed: bool,
    pub telemetry: Option<DspTelemetry>,
}

impl ClientDspOverlay {
    pub(crate) fn apply_to(&self, signal_path: &mut SignalPath) {
        if !matches!(
            signal_path.verdict,
            BitPerfectVerdict::BlockedIncompatible { .. }
        ) {
            signal_path.verdict = BitPerfectVerdict::EnhancedByPlugins {
                plugin_names: self.stages.iter().map(|s| s.plugin_name.clone()).collect(),
            };
        }
        signal_path.source_format = self.source_format.clone();
        signal_path.software_volume_bypassed =
            signal_path.software_volume_bypassed && self.software_volume_bypassed;
        let mut stages = vec![SignalPathStage {
            name: "Source File".into(),
            detail: format!("{} ({})", self.source_format.display_badge(), self.track_title),
            status: if self.source_format.is_lossless() {
                SignalStageStatus::BitPerfect
            } else {
                SignalStageStatus::NonBitPerfect
            },
        }];
        for stage in &self.stages {
            stages.push(SignalPathStage {
                name: format!("Plugin DSP: {}", stage.plugin_name),
                detail: format!(
                    "{} (modifies audio samples — not bit-perfect)",
                    stage.detail
                ),
                status: SignalStageStatus::Enhanced,
            });
        }
        if let Some(last) = signal_path.stages.last() {
            stages.push(last.clone());
        }
        signal_path.stages = stages;
        signal_path.dsp_telemetry = self.telemetry.clone();
        signal_path.enforce_bit_perfect_invariants();
    }
}

pub(crate) fn build_client_dsp_overlay(
    track: &Track,
    dsp_status: &ZoneDspChainStatus,
    fallback_global_plugins: &[(String, bool)],
) -> Option<ClientDspOverlay> {
    if dsp_status.signal_path_bit_perfect {
        return None;
    }

    let mut stages = Vec::new();
    let mut has_sw_volume = false;
    for inst in dsp_status.instances.iter().filter(|i| i.enabled) {
        let name = if inst.label.trim().is_empty() || inst.label == inst.plugin_name {
            inst.plugin_name.clone()
        } else {
            format!("{} ({})", inst.plugin_name, inst.label)
        };
        if inst.settings.contains_key("volume") {
            has_sw_volume = true;
        }
        stages.push(ClientDspStage {
            plugin_name: name,
            detail: format!("Server-side zone DSP ({})", inst.plugin_name),
        });
    }

    if stages.is_empty() {
        for (name, is_sw_vol) in fallback_global_plugins {
            if *is_sw_vol {
                has_sw_volume = true;
            }
            stages.push(ClientDspStage {
                plugin_name: name.clone(),
                detail: format!("Server-side DSP ({name})"),
            });
        }
    }

    if stages.is_empty() {
        stages.push(ClientDspStage {
            plugin_name: "Zone DSP".into(),
            detail: "Server-side DSP processing".into(),
        });
    }

    Some(ClientDspOverlay {
        source_format: AudioFormatSpec {
            codec: track.codec,
            sample_rate: track.sample_rate,
            bit_depth: track.bit_depth,
            channels: track.channels,
        },
        track_title: track.title.clone(),
        stages,
        software_volume_bypassed: !has_sw_volume,
        telemetry: dsp_status.telemetry.clone(),
    })
}

struct EmbeddedClientBridge {
    bridge_id: String,
    auth_token: String,
    running: RunningBridge,
}

const MAX_LOCAL_AUTOPLAY_SEEDS: usize = 16;

#[derive(Debug, Clone, Default)]
struct LocalAutoplaySession {
    session_gen: u64,
    listened_user_track_ids: Vec<String>,
    auto_artist_keys: HashSet<String>,
    auto_track_ids: HashSet<String>,
}

impl LocalAutoplaySession {
    fn reset(&mut self) {
        self.session_gen = self.session_gen.wrapping_add(1);
        self.listened_user_track_ids.clear();
        self.auto_artist_keys.clear();
        self.auto_track_ids.clear();
    }

    fn record_user_track(&mut self, track_id: &str) {
        self.listened_user_track_ids.retain(|id| id != track_id);
        self.listened_user_track_ids.push(track_id.to_string());
        if self.listened_user_track_ids.len() > MAX_LOCAL_AUTOPLAY_SEEDS {
            let drain = self.listened_user_track_ids.len() - MAX_LOCAL_AUTOPLAY_SEEDS;
            self.listened_user_track_ids.drain(..drain);
        }
    }

    fn build_request(
        &self,
        queue: &[QueueItem],
        current_idx: Option<usize>,
    ) -> AutoplayRecommendationsRequest {
        let mut seed_track_ids = self.listened_user_track_ids.clone();
        if seed_track_ids.is_empty() {
            let up_to = current_idx
                .map(|i| (i + 1).min(queue.len()))
                .unwrap_or(queue.len());
            for item in queue[..up_to].iter().filter(|q| !q.auto_queued) {
                seed_track_ids.retain(|id| id != &item.track.id);
                seed_track_ids.push(item.track.id.clone());
            }
            if seed_track_ids.is_empty() {
                for item in queue.iter().filter(|q| !q.auto_queued) {
                    seed_track_ids.retain(|id| id != &item.track.id);
                    seed_track_ids.push(item.track.id.clone());
                }
            }
            if seed_track_ids.len() > MAX_LOCAL_AUTOPLAY_SEEDS {
                let drain = seed_track_ids.len() - MAX_LOCAL_AUTOPLAY_SEEDS;
                seed_track_ids.drain(..drain);
            }
        }

        let mut excluded_tracks: HashSet<String> = self.auto_track_ids.clone();
        let mut excluded_artists: HashSet<String> = self.auto_artist_keys.clone();
        let mut seed_artists: HashSet<String> = HashSet::new();

        for item in queue {
            excluded_tracks.insert(item.track.id.clone());
            if let Some(ak) = canonical_artist_key(&item.track) {
                if item.auto_queued {
                    excluded_artists.insert(ak);
                } else {
                    seed_artists.insert(ak);
                }
            }
        }

        AutoplayRecommendationsRequest {
            seed_track_ids,
            excluded_track_ids: excluded_tracks.into_iter().collect(),
            excluded_artist_keys: excluded_artists.into_iter().collect(),
            seed_artist_keys: seed_artists.into_iter().collect(),
            count: DEFAULT_AUTOPLAY_BATCH_SIZE,
            seed: None,
        }
    }
}

struct LocalClientZone {
    hw: HardwareOutputDevice,
    zone: Zone,
    device: DiscoveredDevice,
    queue: Vec<QueueItem>,
    player: LocalBitPerfectPlayer,
    active_dsp_overlay: Option<ClientDspOverlay>,
    active_stream_cancel: Option<(ProgressiveCancelHandle, Option<tokio::task::AbortHandle>)>,
    bridged_playback: bool,
    load_generation: u64,
    last_previous_restart_at: Option<Instant>,
    autoplay_fetching: bool,
    autoplay_session: LocalAutoplaySession,
}

impl LocalClientZone {
    fn cancel_active_stream(&mut self) {
        if let Some((cancel_handle, abort_handle)) = self.active_stream_cancel.take() {
            cancel_handle.cancel();
            if let Some(abort) = abort_handle {
                abort.abort();
            }
        }
    }
}

/// Manages local hardware DACs attached to the machine running `resonance-gui`.
#[derive(Clone)]
pub struct LocalClientPlayback {
    zones: Arc<RwLock<HashMap<String, LocalClientZone>>>,
    embedded_bridge: Arc<Mutex<Option<EmbeddedClientBridge>>>,
    playback_op_lock: Arc<Mutex<()>>,
    dsp_reload_gen: Arc<AtomicU64>,
    dsp_reload_notify: Arc<tokio::sync::Notify>,
    policy: BitPerfectPolicy,
}

impl LocalClientPlayback {
    pub fn new() -> Self {
        Self {
            zones: Arc::new(RwLock::new(HashMap::new())),
            embedded_bridge: Arc::new(Mutex::new(None)),
            playback_op_lock: Arc::new(Mutex::new(())),
            dsp_reload_gen: Arc::new(AtomicU64::new(0)),
            dsp_reload_notify: Arc::new(tokio::sync::Notify::new()),
            policy: BitPerfectPolicy::default(),
        }
    }

    /// Discover direct physical ALSA hardware DACs (`hw:X,Y`) connected to this client machine.
    pub async fn refresh_local_dacs(&self) {
        let hw_devices = tokio::task::spawn_blocking(enumerate_local_hardware_devices)
            .await
            .unwrap_or_default();

        let live_ids: HashSet<String> = hw_devices
            .iter()
            .map(|hw| format!("{CLIENT_LOCAL_PREFIX}{}", hw.id))
            .collect();

        let mut changed = false;
        let snapshot_players = {
            let mut guard = self.zones.write().await;
            let before = guard.len();
            guard.retain(|id, lz| {
                let keep = live_ids.contains(id);
                if !keep {
                    lz.cancel_active_stream();
                    lz.player.stop();
                }
                keep
            });
            if guard.len() != before {
                changed = true;
            }

            for hw in hw_devices {
                let id = format!("{CLIENT_LOCAL_PREFIX}{}", hw.id);
                if guard.contains_key(&id) {
                    continue;
                }
                changed = true;
                let display_name = format!("[This Machine] {}", hw.name);
                let discovery_method = match hw.renderer_kind {
                    resonance_core::RendererKind::LocalAlsa => "local-client-alsa",
                    resonance_core::RendererKind::LocalCoreAudio => "local-client-coreaudio",
                    resonance_core::RendererKind::LocalWasapi => "local-client-wasapi",
                    _ => "local-client-hardware",
                };
                let device = DiscoveredDevice {
                    id: id.clone(),
                    name: display_name.clone(),
                    manufacturer: hw.manufacturer.clone(),
                    model: hw.model.clone(),
                    address: hw.hw_device_path.clone(),
                    renderer_kind: hw.renderer_kind,
                    status: DeviceStatus::Online,
                    capabilities: hw.capabilities.clone(),
                    discovery_method: discovery_method.into(),
                    control_url: None,
                    rendering_control_url: None,
                    connection_manager_url: None,
                    openhome_playlist_url: None,
                    openhome_volume_url: None,
                    openhome_time_url: None,
                    last_error: None,
                };
                let zone = Zone {
                    id: id.clone(),
                    name: display_name,
                    kind: ZoneKind::LocalOutput,
                    device_id: id.clone(),
                    renderer_kind: hw.renderer_kind,
                    queue_ownership: QueueOwnership::ServerOwned,
                    bit_perfect_policy: self.policy.clone(),
                    capabilities: hw.capabilities.clone(),
                    state: PlaybackState::default(),
                    queue_len: 0,
                    group: None,
                    member_of_group_id: None,
                };
                let player = LocalBitPerfectPlayer::spawn(hw.hw_device_path.clone());
                guard.insert(
                    id,
                    LocalClientZone {
                        hw,
                        zone,
                        device,
                        queue: Vec::new(),
                        player,
                        active_dsp_overlay: None,
                        active_stream_cancel: None,
                        bridged_playback: false,
                        load_generation: 0,
                        last_previous_restart_at: None,
                        autoplay_fetching: false,
                        autoplay_session: LocalAutoplaySession::default(),
                    },
                );
            }

            if changed {
                Some(
                    guard
                        .values()
                        .map(|lz| {
                            let p = lz.player.clone();
                            let hook: PreAcquireHook = Arc::new(move || p.stop());
                            (lz.hw.clone(), Some(hook))
                        })
                        .collect::<Vec<_>>(),
                )
            } else {
                None
            }
        };

        if let Some(devices) = snapshot_players {
            let bridge_guard = self.embedded_bridge.lock().await;
            if let Some(ref bridge) = *bridge_guard {
                bridge.running.sync_devices(devices).await;
            }
        }
    }

    /// Ensure an in-process `resonance-bridge` is running and registered with the remote server
    /// so any `[This Machine]` DACs can join server-managed synchronized Zone Groups.
    pub async fn ensure_embedded_bridge_registered(
        &self,
        client: &ResonanceClient,
        server_url: &str,
        client_zone_ids: &[String],
    ) -> Result<(String, HashMap<String, String>)> {
        let devices = {
            let mut guard = self.zones.write().await;
            for zid in client_zone_ids {
                if let Some(lz) = guard.get_mut(zid) {
                    lz.player.stop();
                    lz.bridged_playback = true;
                    lz.active_dsp_overlay = None;
                    lz.zone.state.status = PlaybackStatus::Stopped;
                    lz.zone.state.position_ms = 0;
                    lz.zone.state.signal_path = None;
                    lz.zone.state.last_error = None;
                }
            }
            guard
                .values()
                .map(|lz| {
                    let p = lz.player.clone();
                    let hook: PreAcquireHook = Arc::new(move || p.stop());
                    (lz.hw.clone(), Some(hook))
                })
                .collect::<Vec<_>>()
        };

        if devices.is_empty() {
            return Err(ResonanceError::DeviceNotFound(
                "No local hardware DACs detected on this machine".into(),
            ));
        }

        let (bridge_id, auth_token, port) = {
            let mut bridge_guard = self.embedded_bridge.lock().await;
            if let Some(ref existing) = *bridge_guard {
                existing.running.sync_devices(devices).await;
                (
                    existing.bridge_id.clone(),
                    existing.auth_token.clone(),
                    existing.running.bound_addr.port(),
                )
            } else {
                let short_id = &Uuid::new_v4().simple().to_string()[..12];
                let bridge_id = format!("rb-client-{short_id}");
                let auth_token = Uuid::new_v4().simple().to_string();
                let cfg = BridgeConfig {
                    bridge_id: bridge_id.clone(),
                    name: client_bridge_display_name(),
                    bind_address: "0.0.0.0".into(),
                    port: 0,
                    auth_token: Some(auth_token.clone()),
                    enable_mdns: false,
                    ..BridgeConfig::default()
                };
                let running = start_bridge_for_devices(cfg, devices).await?;
                let port = running.bound_addr.port();
                *bridge_guard = Some(EmbeddedClientBridge {
                    bridge_id: bridge_id.clone(),
                    auth_token: auth_token.clone(),
                    running,
                });
                (bridge_id, auth_token, port)
            }
        };

        let lan_ip = outbound_lan_ip_for_server(server_url);
        let bridge_uri = match lan_ip {
            IpAddr::V4(v4) => format!("bridge://{auth_token}@{v4}:{port}"),
            IpAddr::V6(v6) => format!("bridge://{auth_token}@[{v6}]:{port}"),
        };
        client.add_manual_device(&bridge_uri).await.map_err(|e| {
            ResonanceError::Network(format!(
                "Could not register this machine's DAC with the remote server ({lan_ip}:{port}) — check that the server can reach this machine on your LAN: {e}"
            ))
        })?;

        let mut mapped = HashMap::new();
        for zid in client_zone_ids {
            if let Some(bridge_zid) = client_local_zone_id_to_bridge_zone_id(zid, &bridge_id) {
                mapped.insert(zid.clone(), bridge_zid);
            }
        }
        Ok((bridge_id, mapped))
    }

    /// Stop all active local DAC playback, cancel in-flight progressive streams and DSP reloads,
    /// clear bridged state, and shut down any running in-process `resonance-bridge`.
    pub async fn shutdown_all(&self) {
        self.dsp_reload_gen.fetch_add(1, Ordering::SeqCst);
        self.dsp_reload_notify.notify_waiters();

        {
            let mut guard = self.zones.write().await;
            for lz in guard.values_mut() {
                lz.load_generation = lz.load_generation.wrapping_add(1);
                lz.cancel_active_stream();
                lz.player.stop();
                lz.bridged_playback = false;
                lz.active_dsp_overlay = None;
                lz.queue.clear();
                lz.zone.state.status = PlaybackStatus::Stopped;
                lz.zone.state.current_track = None;
                lz.zone.state.position_ms = 0;
                lz.zone.state.signal_path = None;
                lz.zone.state.last_error = None;
            }
        }

        let mut bridge_guard = self.embedded_bridge.lock().await;
        if let Some(bridge) = bridge_guard.take() {
            bridge.running.shutdown();
        }
    }

    /// Synchronize playback positions from local hardware audio threads and auto-advance finished tracks.
    pub async fn poll_and_advance(&self, client: &ResonanceClient) {
        let mut finished_zones = Vec::new();
        {
            let mut guard = self.zones.write().await;
            for (id, lz) in guard.iter_mut() {
                if lz.bridged_playback || lz.zone.state.status == PlaybackStatus::Buffering {
                    continue;
                }
                let snap = lz.player.snapshot();
                let keep_blocked_error = lz.zone.state.status == PlaybackStatus::Error
                    && snap.status == PlaybackStatus::Stopped
                    && lz
                        .zone
                        .state
                        .signal_path
                        .as_ref()
                        .is_some_and(|p| {
                            matches!(p.verdict, BitPerfectVerdict::BlockedIncompatible { .. })
                        });
                if !keep_blocked_error {
                    lz.zone.state.status = snap.status;
                    lz.zone.state.last_error = snap.last_error;
                    if snap.status == PlaybackStatus::Stopped {
                        lz.zone.state.signal_path = None;
                        lz.active_dsp_overlay = None;
                    } else if let Some(mut sp) = snap.signal_path {
                        if let Some(ref overlay) = lz.active_dsp_overlay {
                            overlay.apply_to(&mut sp);
                        }
                        lz.zone.state.signal_path = Some(sp);
                    }
                }
                lz.zone.state.position_ms = snap.position_ms;
                if snap.duration_ms > 0 {
                    lz.zone.state.duration_ms = snap.duration_ms;
                }
                if snap.track_finished {
                    lz.player.clear_finished_flag();
                    finished_zones.push(id.clone());
                }
            }
        }

        for zid in finished_zones {
            let _ = self.auto_advance_track(&zid, client).await;
        }
    }

    pub async fn list_devices(&self) -> Vec<DiscoveredDevice> {
        let guard = self.zones.read().await;
        let mut devs: Vec<_> = guard.values().map(|lz| lz.device.clone()).collect();
        devs.sort_by(|a, b| a.name.cmp(&b.name));
        devs
    }

    pub async fn list_zones(&self) -> Vec<Zone> {
        let guard = self.zones.read().await;
        let mut zones: Vec<_> = guard.values().map(|lz| lz.zone.clone()).collect();
        zones.sort_by(|a, b| a.name.cmp(&b.name));
        zones
    }

    pub async fn get_queue(&self, zone_id: &str) -> Vec<QueueItem> {
        let guard = self.zones.read().await;
        guard
            .get(zone_id)
            .map(|lz| lz.queue.clone())
            .unwrap_or_default()
    }

    pub async fn get_zone_meters(&self, zone_id: &str) -> resonance_core::AudioMeterSnapshot {
        let guard = self.zones.read().await;
        guard
            .get(zone_id)
            .map(|lz| lz.player.snapshot().meters)
            .unwrap_or_default()
    }

    pub async fn play_tracks(
        &self,
        zone_id: &str,
        tracks: Vec<Track>,
        start_index: usize,
        client: &ResonanceClient,
    ) -> Result<SignalPath> {
        if tracks.is_empty() {
            return Err(ResonanceError::InvalidArgument(
                "cannot play an empty track list".into(),
            ));
        }
        let idx = start_index.min(tracks.len() - 1);
        let now = Utc::now().timestamp();
        let items: Vec<QueueItem> = tracks
            .into_iter()
            .map(|track| QueueItem {
                id: Uuid::new_v4().to_string(),
                track,
                added_at: now,
                auto_queued: false,
                auto_reason: None,
            })
            .collect();

        {
            let mut guard = self.zones.write().await;
            let lz = guard
                .get_mut(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            lz.autoplay_session.reset();
            lz.autoplay_fetching = false;
            lz.queue = items;
            lz.zone.queue_len = lz.queue.len();
            lz.zone.state.current_queue_index = Some(idx);
        }

        self.start_queue_index(zone_id, idx, client).await
    }

    pub async fn enqueue_tracks(
        &self,
        zone_id: &str,
        tracks: Vec<Track>,
        play_next: bool,
    ) -> Result<()> {
        let now = Utc::now().timestamp();
        let items: Vec<QueueItem> = tracks
            .into_iter()
            .map(|track| QueueItem {
                id: Uuid::new_v4().to_string(),
                track,
                added_at: now,
                auto_queued: false,
                auto_reason: None,
            })
            .collect();

        let mut guard = self.zones.write().await;
        let lz = guard
            .get_mut(zone_id)
            .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
        if lz.queue.is_empty() {
            lz.autoplay_session.reset();
            lz.autoplay_fetching = false;
        }

        if play_next {
            let insert_at = lz
                .zone
                .state
                .current_queue_index
                .map(|i| (i + 1).min(lz.queue.len()))
                .unwrap_or(0);
            for (offset, item) in items.into_iter().enumerate() {
                lz.queue.insert(insert_at + offset, item);
            }
        } else {
            lz.queue.extend(items);
        }
        lz.zone.queue_len = lz.queue.len();
        Ok(())
    }

    pub async fn start_queue_index(
        &self,
        zone_id: &str,
        index: usize,
        client: &ResonanceClient,
    ) -> Result<SignalPath> {
        if let Some(raw_hw_id) = zone_id.strip_prefix(CLIENT_LOCAL_PREFIX) {
            let safe_id = sanitize_bridge_device_id(raw_hw_id);
            let bridge_guard = self.embedded_bridge.lock().await;
            if let Some(ref bridge) = *bridge_guard {
                bridge.running.stop_device(&safe_id).await;
            }
        }

        let (player, track, policy, my_gen) = {
            let mut guard = self.zones.write().await;
            let lz = guard
                .get_mut(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            let item = lz.queue.get(index).ok_or_else(|| {
                ResonanceError::InvalidArgument(format!("queue index {index} out of bounds"))
            })?;
            let track = item.track.clone();
            if !item.auto_queued {
                lz.autoplay_session.record_user_track(&track.id);
            }
            lz.load_generation = lz.load_generation.wrapping_add(1);
            let my_gen = lz.load_generation;
            // Cancel any pending DSP setting reloads and active progressive HTTP stream before
            // halting the previous track so the audio worker can never block on a stalled read.
            self.dsp_reload_gen.fetch_add(1, Ordering::SeqCst);
            self.dsp_reload_notify.notify_waiters();
            lz.cancel_active_stream();
            lz.player.halt_for_track_switch();
            lz.bridged_playback = false;
            lz.active_dsp_overlay = None;
            lz.last_previous_restart_at = None;
            lz.zone.state.status = PlaybackStatus::Buffering;
            lz.zone.state.current_track = Some(track.clone());
            lz.zone.state.current_queue_index = Some(index);
            lz.zone.state.position_ms = 0;
            lz.zone.state.duration_ms = track.duration_ms;
            lz.zone.state.signal_path = None;
            lz.zone.state.last_error = None;
            (
                lz.player.clone(),
                track,
                lz.zone.bit_perfect_policy.clone(),
                my_gen,
            )
        };

        let dsp_status = client.get_zone_dsp(zone_id).await.ok();
        let fallback_globals = if dsp_status
            .as_ref()
            .is_some_and(|s| !s.signal_path_bit_perfect && s.instances.is_empty())
        {
            client
                .list_plugins()
                .await
                .map(|st| {
                    st.plugins
                        .into_iter()
                        .filter(|p| {
                            p.enabled && p.capabilities.contains(&PluginCapability::AudioDsp)
                        })
                        .map(|p| {
                            let is_sw_vol = p.settings.contains_key("volume");
                            (p.name, is_sw_vol)
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        let dsp_overlay = dsp_status
            .as_ref()
            .and_then(|s| build_client_dsp_overlay(&track, s, &fallback_globals));

        let streamed = if dsp_overlay.is_some() {
            match client.open_dsp_wav_stream(&track, zone_id).await {
                Ok((resp, url)) => match start_progressive_http_source(resp).await {
                    Ok((source, cancel_handle, abort_handle)) => {
                        let mut wav_track = track.clone();
                        wav_track.codec = AudioCodec::Wav;
                        Ok((wav_track, source, cancel_handle, abort_handle, url))
                    }
                    Err(e) => Err(e),
                },
                Err(e) => Err(e),
            }
        } else {
            match client.open_raw_track_stream(&track).await {
                Ok((resp, url)) => match start_progressive_http_source(resp).await {
                    Ok((source, cancel_handle, abort_handle)) => {
                        Ok((track.clone(), source, cancel_handle, abort_handle, url))
                    }
                    Err(e) => Err(e),
                },
                Err(e) => Err(e),
            }
        };

        let _op_guard = self.playback_op_lock.lock().await;
        let play_payload = match streamed {
            Ok((play_track, source, cancel_handle, abort_handle, url)) => {
                let mut guard = self.zones.write().await;
                let Some(lz) = guard.get_mut(zone_id) else {
                    cancel_handle.cancel();
                    if let Some(abort) = abort_handle {
                        abort.abort();
                    }
                    return Err(ResonanceError::ZoneNotFound(zone_id.to_string()));
                };
                if lz.load_generation != my_gen {
                    cancel_handle.cancel();
                    if let Some(abort) = abort_handle {
                        abort.abort();
                    }
                    return Err(ResonanceError::InvalidArgument(
                        "track load superseded by a newer command".into(),
                    ));
                }
                lz.cancel_active_stream();
                lz.active_stream_cancel = Some((cancel_handle, abort_handle));
                Ok((play_track, source, url))
            }
            Err(e) => {
                let guard = self.zones.read().await;
                let Some(lz) = guard.get(zone_id) else {
                    return Err(ResonanceError::ZoneNotFound(zone_id.to_string()));
                };
                if lz.load_generation != my_gen {
                    return Err(ResonanceError::InvalidArgument(
                        "track load superseded by a newer command".into(),
                    ));
                }
                Err(e)
            }
        };

        let play_res = match play_payload {
            Ok((play_track, source, url)) => {
                player
                    .play_remote_media_source(play_track, source, url, policy, None)
                    .await
            }
            Err(e) => Err(e),
        };

        let signal_path = match play_res {
            Ok(mut sp) => {
                if let Some(ref overlay) = dsp_overlay {
                    overlay.apply_to(&mut sp);
                } else {
                    sp.enforce_bit_perfect_invariants();
                }
                sp
            }
            Err(err) => {
                let mut guard = self.zones.write().await;
                if let Some(lz) = guard.get_mut(zone_id)
                    && lz.load_generation == my_gen
                {
                    lz.cancel_active_stream();
                    lz.player.stop();
                    lz.bridged_playback = false;
                    lz.active_dsp_overlay = None;
                    lz.zone.state.status = PlaybackStatus::Error;
                    lz.zone.state.current_track = Some(track.clone());
                    lz.zone.state.current_queue_index = Some(index);
                    lz.zone.state.position_ms = 0;
                    lz.zone.state.duration_ms = track.duration_ms;
                    lz.zone.state.last_error = Some(err.to_string());
                    lz.zone.state.signal_path = match &err {
                        ResonanceError::BitPerfectBlocked(reason) => {
                            let fmt = AudioFormatSpec {
                                codec: track.codec,
                                sample_rate: track.sample_rate,
                                bit_depth: track.bit_depth,
                                channels: track.channels,
                            };
                            Some(SignalPath {
                                verdict: BitPerfectVerdict::BlockedIncompatible {
                                    reason: reason.clone(),
                                },
                                source_format: fmt.clone(),
                                output_format: fmt,
                                exclusive_mode: false,
                                software_volume_bypassed: true,
                                hardware_clock_rate_hz: track.sample_rate,
                                stages: vec![SignalPathStage {
                                    name: "Bit-Perfect Guard".into(),
                                    detail: reason.clone(),
                                    status: SignalStageStatus::Blocked,
                                }],
                                dsp_telemetry: None,
                            })
                        }
                        _ => None,
                    };
                }
                return Err(err);
            }
        };

        let mut guard = self.zones.write().await;
        if let Some(lz) = guard.get_mut(zone_id) {
            if lz.load_generation != my_gen {
                lz.cancel_active_stream();
                lz.player.stop();
                return Ok(signal_path);
            }
            lz.bridged_playback = false;
            lz.active_dsp_overlay = dsp_overlay;
            lz.zone.state.status = PlaybackStatus::Playing;
            lz.zone.state.current_track = Some(track.clone());
            lz.zone.state.current_queue_index = Some(index);
            lz.zone.state.position_ms = 0;
            lz.zone.state.duration_ms = track.duration_ms;
            lz.zone.state.signal_path = Some(signal_path.clone());
            lz.zone.state.last_error = None;
        }
        drop(guard);
        let client_clone = client.clone();
        let tid = track.id.clone();
        tokio::spawn(async move {
            let _ = client_clone.mark_track_played(&tid).await;
        });
        Ok(signal_path)
    }

    /// Gracefully stop any playing/paused/buffering client-local DAC zone(s) before applying
    /// a structural DSP or Bit-Perfect Mode toggle, preserving queue & current track index so
    /// the user never sees a contradictory signal path and can resume cleanly with Play.
    pub async fn stop_if_active_for_dsp_change(&self, target_zone_id: Option<&str>) -> bool {
        self.dsp_reload_gen.fetch_add(1, Ordering::SeqCst);
        self.dsp_reload_notify.notify_waiters();
        let mut stopped_any = false;
        let mut guard = self.zones.write().await;
        for (id, lz) in guard.iter_mut() {
            if let Some(target) = target_zone_id
                && id != target
            {
                continue;
            }
            if lz.bridged_playback {
                continue;
            }
            if matches!(
                lz.zone.state.status,
                PlaybackStatus::Playing | PlaybackStatus::Paused | PlaybackStatus::Buffering
            ) {
                lz.load_generation = lz.load_generation.wrapping_add(1);
                lz.cancel_active_stream();
                lz.player.stop();
                lz.active_dsp_overlay = None;
                lz.last_previous_restart_at = None;
                lz.zone.state.status = PlaybackStatus::Stopped;
                lz.zone.state.position_ms = 0;
                lz.zone.state.signal_path = None;
                lz.zone.state.last_error = None;
                stopped_any = true;
            }
        }
        stopped_any
    }

    /// Debounced, serialized live reload of an active DSP parameter change (such as EQ band drag)
    /// on a client-local DAC. Keeps playback running while opening the updated progressive stream
    /// (spilling past 16 MiB to an anonymous temp file), cancels immediately if superseded by a
    /// newer DSP edit, and swaps directly at the latest live position so audio never restarts from 0:00.
    pub async fn reapply_dsp_if_playing(
        &self,
        zone_id: &str,
        client: &ResonanceClient,
        debounce_ms: u64,
    ) {
        let my_reload_gen = self.dsp_reload_gen.fetch_add(1, Ordering::SeqCst) + 1;
        self.dsp_reload_notify.notify_waiters();

        let is_superseded = || self.dsp_reload_gen.load(Ordering::SeqCst) != my_reload_gen;
        if debounce_ms > 0 {
            let notified = self.dsp_reload_notify.notified();
            tokio::pin!(notified);
            if is_superseded() {
                return;
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(debounce_ms)) => {}
                _ = &mut notified => {
                    if is_superseded() {
                        return;
                    }
                }
            }
            if is_superseded() {
                return;
            }
        }

        let (player, track, policy, idx, load_gen) = {
            let guard = self.zones.read().await;
            let Some(lz) = guard.get(zone_id) else {
                return;
            };
            if lz.bridged_playback {
                return;
            }
            if !matches!(
                lz.zone.state.status,
                PlaybackStatus::Playing | PlaybackStatus::Paused
            ) {
                return;
            }
            let Some(idx) = lz.zone.state.current_queue_index else {
                return;
            };
            let Some(item) = lz.queue.get(idx) else {
                return;
            };
            (
                lz.player.clone(),
                item.track.clone(),
                lz.zone.bit_perfect_policy.clone(),
                idx,
                lz.load_generation,
            )
        };

        let fetch_fut = async {
            let dsp_status = client.get_zone_dsp(zone_id).await.ok();
            let fallback_globals = if dsp_status
                .as_ref()
                .is_some_and(|s| !s.signal_path_bit_perfect && s.instances.is_empty())
            {
                client
                    .list_plugins()
                    .await
                    .map(|st| {
                        st.plugins
                            .into_iter()
                            .filter(|p| {
                                p.enabled && p.capabilities.contains(&PluginCapability::AudioDsp)
                            })
                            .map(|p| (p.name, p.settings.contains_key("volume")))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };

            let dsp_overlay = dsp_status
                .as_ref()
                .and_then(|s| build_client_dsp_overlay(&track, s, &fallback_globals));

            let streamed = if dsp_overlay.is_some() {
                match client.open_dsp_wav_stream(&track, zone_id).await {
                    Ok((resp, url)) => match start_progressive_http_source(resp).await {
                        Ok((source, cancel_handle, abort_handle)) => {
                            let mut wav_track = track.clone();
                            wav_track.codec = AudioCodec::Wav;
                            Ok((wav_track, source, cancel_handle, abort_handle, url))
                        }
                        Err(e) => Err(e),
                    },
                    Err(e) => Err(e),
                }
            } else {
                match client.open_raw_track_stream(&track).await {
                    Ok((resp, url)) => match start_progressive_http_source(resp).await {
                        Ok((source, cancel_handle, abort_handle)) => {
                            Ok((track.clone(), source, cancel_handle, abort_handle, url))
                        }
                        Err(e) => Err(e),
                    },
                    Err(e) => Err(e),
                }
            };
            (dsp_overlay, streamed)
        };

        let notified = self.dsp_reload_notify.notified();
        tokio::pin!(notified);
        if is_superseded() {
            return;
        }
        let (dsp_overlay, streamed) = tokio::select! {
            res = fetch_fut => res,
            _ = &mut notified => {
                if is_superseded() {
                    return;
                }
                return;
            }
        };

        let Ok((play_track, source, cancel_handle, abort_handle, url)) = streamed else {
            return;
        };

        let cancel_new = |ch: ProgressiveCancelHandle, ah: Option<tokio::task::AbortHandle>| {
            ch.cancel();
            if let Some(abort) = ah {
                abort.abort();
            }
        };

        if is_superseded() {
            cancel_new(cancel_handle, abort_handle);
            return;
        }

        let _op_guard = self.playback_op_lock.lock().await;
        if is_superseded() {
            cancel_new(cancel_handle, abort_handle);
            return;
        }

        let (resume_pos_ms, was_paused) = {
            let mut guard = self.zones.write().await;
            let Some(lz) = guard.get_mut(zone_id) else {
                cancel_new(cancel_handle, abort_handle);
                return;
            };
            if lz.bridged_playback
                || lz.load_generation != load_gen
                || lz.zone.state.current_queue_index != Some(idx)
                || !matches!(
                    lz.zone.state.status,
                    PlaybackStatus::Playing | PlaybackStatus::Paused
                )
            {
                cancel_new(cancel_handle, abort_handle);
                return;
            }
            lz.cancel_active_stream();
            lz.active_stream_cancel = Some((cancel_handle, abort_handle));
            let snap = lz.player.snapshot();
            let pos = if snap.position_ms > 0 {
                snap.position_ms
            } else {
                lz.zone.state.position_ms
            };
            (pos, lz.zone.state.status == PlaybackStatus::Paused)
        };

        let load_res = if was_paused {
            let res = player
                .prepare_remote_media_source(play_track, source, url, policy)
                .await;
            if res.is_ok() && resume_pos_ms > 0 {
                let _ = player.seek_async(resume_pos_ms).await;
            }
            res
        } else {
            player
                .play_remote_media_source(
                    play_track,
                    source,
                    url,
                    policy,
                    (resume_pos_ms > 0).then_some(resume_pos_ms),
                )
                .await
        };

        if let Ok(mut sp) = load_res {
            if let Some(ref overlay) = dsp_overlay {
                overlay.apply_to(&mut sp);
            } else {
                sp.enforce_bit_perfect_invariants();
            }
            let mut guard = self.zones.write().await;
            if let Some(lz) = guard.get_mut(zone_id)
                && lz.load_generation == load_gen
            {
                lz.active_dsp_overlay = dsp_overlay;
                lz.zone.state.status = if was_paused {
                    PlaybackStatus::Paused
                } else {
                    PlaybackStatus::Playing
                };
                lz.zone.state.position_ms = resume_pos_ms;
                lz.zone.state.signal_path = Some(sp);
                lz.zone.state.last_error = None;
            }
        }
    }

    pub async fn reapply_dsp_for_all_playing(&self, client: &ResonanceClient, debounce_ms: u64) {
        let active_ids: Vec<String> = {
            let guard = self.zones.read().await;
            guard
                .iter()
                .filter(|(_, lz)| {
                    !lz.bridged_playback
                        && matches!(
                            lz.zone.state.status,
                            PlaybackStatus::Playing | PlaybackStatus::Paused
                        )
                })
                .map(|(id, _)| id.clone())
                .collect()
        };
        for zid in active_ids {
            self.reapply_dsp_if_playing(&zid, client, debounce_ms).await;
        }
    }

    pub async fn pause(&self, zone_id: &str) -> Result<()> {
        let (player, my_gen) = {
            let guard = self.zones.read().await;
            let lz = guard
                .get(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            (lz.player.clone(), lz.load_generation)
        };
        let _op_guard = self.playback_op_lock.lock().await;
        {
            let guard = self.zones.read().await;
            if guard
                .get(zone_id)
                .is_some_and(|lz| lz.load_generation != my_gen)
            {
                return Ok(());
            }
        }
        let _ = player.pause_async().await;
        let snap = player.snapshot();
        let mut guard = self.zones.write().await;
        if let Some(lz) = guard.get_mut(zone_id)
            && lz.load_generation == my_gen
        {
            lz.zone.state.status = PlaybackStatus::Paused;
            lz.zone.state.position_ms = snap.position_ms;
        }
        Ok(())
    }

    pub async fn resume_or_start(
        &self,
        zone_id: &str,
        client: &ResonanceClient,
    ) -> Result<()> {
        enum ResumeAction {
            Resume(LocalBitPerfectPlayer, u64),
            Start(usize),
            None,
        }
        let action = {
            let guard = self.zones.read().await;
            let lz = guard
                .get(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            match lz.zone.state.status {
                PlaybackStatus::Paused => {
                    ResumeAction::Resume(lz.player.clone(), lz.load_generation)
                }
                PlaybackStatus::Stopped | PlaybackStatus::Error if !lz.queue.is_empty() => {
                    let idx = lz
                        .zone
                        .state
                        .current_queue_index
                        .unwrap_or(0)
                        .min(lz.queue.len() - 1);
                    ResumeAction::Start(idx)
                }
                _ => ResumeAction::None,
            }
        };
        match action {
            ResumeAction::Start(idx) => {
                match self.start_queue_index(zone_id, idx, client).await {
                    Ok(_) => Ok(()),
                    Err(e) if is_superseded_local_load(&e) => Ok(()),
                    Err(e) => Err(e),
                }
            }
            ResumeAction::Resume(player, my_gen) => {
                let _op_guard = self.playback_op_lock.lock().await;
                {
                    let guard = self.zones.read().await;
                    if guard
                        .get(zone_id)
                        .is_some_and(|lz| lz.load_generation != my_gen)
                    {
                        return Ok(());
                    }
                }
                let _ = player.resume_async().await;
                let snap = player.snapshot();
                let mut guard = self.zones.write().await;
                if let Some(lz) = guard.get_mut(zone_id)
                    && lz.load_generation == my_gen
                {
                    lz.zone.state.status = snap.status;
                    lz.zone.state.position_ms = snap.position_ms;
                }
                Ok(())
            }
            ResumeAction::None => Ok(()),
        }
    }

    pub async fn stop(&self, zone_id: &str) -> Result<()> {
        self.dsp_reload_gen.fetch_add(1, Ordering::SeqCst);
        let player = {
            let mut guard = self.zones.write().await;
            let lz = guard
                .get_mut(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            lz.load_generation = lz.load_generation.wrapping_add(1);
            lz.cancel_active_stream();
            lz.active_dsp_overlay = None;
            lz.last_previous_restart_at = None;
            lz.zone.state.status = PlaybackStatus::Stopped;
            lz.zone.state.position_ms = 0;
            lz.zone.state.signal_path = None;
            lz.zone.state.last_error = None;
            lz.player.clone()
        };
        let _ = player.stop_async().await;
        Ok(())
    }

    pub async fn clear_queue(&self, zone_id: &str) -> Result<()> {
        self.dsp_reload_gen.fetch_add(1, Ordering::SeqCst);
        let player = {
            let mut guard = self.zones.write().await;
            let lz = guard
                .get_mut(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            lz.load_generation = lz.load_generation.wrapping_add(1);
            lz.cancel_active_stream();
            lz.active_dsp_overlay = None;
            lz.last_previous_restart_at = None;
            lz.autoplay_session.reset();
            lz.autoplay_fetching = false;
            lz.queue.clear();
            lz.zone.queue_len = 0;
            lz.zone.state.status = PlaybackStatus::Stopped;
            lz.zone.state.current_track = None;
            lz.zone.state.current_queue_index = None;
            lz.zone.state.position_ms = 0;
            lz.zone.state.signal_path = None;
            lz.zone.state.last_error = None;
            lz.player.clone()
        };
        let _ = player.stop_async().await;
        Ok(())
    }

    /// Manual Next Track skip: advances forward even when Repeat-Track is on and wraps from the
    /// last track back to track 0 (or triggers Autoplay continuation when Autoplay is enabled).
    pub async fn next_track(&self, zone_id: &str, client: &ResonanceClient) -> Result<()> {
        self.advance_queue(zone_id, client, true).await
    }

    /// Automatic end-of-track advance: honors Repeat-Track before moving to the next queue item.
    async fn auto_advance_track(&self, zone_id: &str, client: &ResonanceClient) -> Result<()> {
        self.advance_queue(zone_id, client, false).await
    }

    async fn advance_queue(
        &self,
        zone_id: &str,
        client: &ResonanceClient,
        manual_skip: bool,
    ) -> Result<()> {
        struct LocalAutoplayFetchGuard {
            zones: Arc<RwLock<HashMap<String, LocalClientZone>>>,
            zone_id: String,
            session_gen: u64,
        }
        impl Drop for LocalAutoplayFetchGuard {
            fn drop(&mut self) {
                let zones = Arc::clone(&self.zones);
                let zid = std::mem::take(&mut self.zone_id);
                let session_gen = self.session_gen;
                if let Ok(mut guard) = zones.try_write() {
                    if let Some(lz) = guard.get_mut(&zid)
                        && lz.autoplay_session.session_gen == session_gen
                    {
                        lz.autoplay_fetching = false;
                    }
                } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        let mut guard = zones.write().await;
                        if let Some(lz) = guard.get_mut(&zid)
                            && lz.autoplay_session.session_gen == session_gen
                        {
                            lz.autoplay_fetching = false;
                        }
                    });
                }
            }
        }

        enum LocalAdvancePlan {
            PlayIndex(usize),
            Stop,
            FetchAutoplay {
                request: AutoplayRecommendationsRequest,
                session_gen: u64,
                load_gen: u64,
            },
            AlreadyFetching,
        }

        let plan = {
            let mut guard = self.zones.write().await;
            let lz = guard
                .get_mut(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            let cur = lz.zone.state.current_queue_index.unwrap_or(0);
            let at_end = !lz.queue.is_empty() && cur + 1 >= lz.queue.len();
            let wants_autoplay = at_end
                && lz.zone.state.autoplay
                && lz.zone.state.repeat_mode == RepeatMode::Off;

            if wants_autoplay {
                if lz.autoplay_fetching {
                    LocalAdvancePlan::AlreadyFetching
                } else {
                    lz.autoplay_fetching = true;
                    LocalAdvancePlan::FetchAutoplay {
                        request: lz.autoplay_session.build_request(&lz.queue, Some(cur)),
                        session_gen: lz.autoplay_session.session_gen,
                        load_gen: lz.load_generation,
                    }
                }
            } else {
                match resolve_next_queue_index(
                    cur,
                    lz.queue.len(),
                    lz.zone.state.repeat_mode,
                    manual_skip,
                ) {
                    Some(i) => LocalAdvancePlan::PlayIndex(i),
                    None => LocalAdvancePlan::Stop,
                }
            }
        };

        match plan {
            LocalAdvancePlan::AlreadyFetching => Ok(()),
            LocalAdvancePlan::PlayIndex(i) => match self.start_queue_index(zone_id, i, client).await
            {
                Ok(_) => Ok(()),
                Err(e) if is_superseded_local_load(&e) => Ok(()),
                Err(e) => Err(e),
            },
            LocalAdvancePlan::Stop => {
                self.stop(zone_id).await?;
                Ok(())
            }
            LocalAdvancePlan::FetchAutoplay {
                request,
                session_gen,
                load_gen,
            } => {
                let _fetch_guard = LocalAutoplayFetchGuard {
                    zones: Arc::clone(&self.zones),
                    zone_id: zone_id.to_string(),
                    session_gen,
                };
                let picks = match client.recommend_autoplay(&request).await {
                    Ok(resp) => resp.tracks,
                    Err(_) => Vec::new(),
                };

                let now_ts = Utc::now().timestamp();
                let next_action = {
                    let mut guard = self.zones.write().await;
                    let Some(lz) = guard.get_mut(zone_id) else {
                        return Ok(());
                    };
                    if lz.autoplay_session.session_gen != session_gen
                        || lz.load_generation != load_gen
                        || !lz.zone.state.autoplay
                        || lz.zone.state.repeat_mode != RepeatMode::Off
                    {
                        None
                    } else {
                        let existing_ids: HashSet<String> =
                            lz.queue.iter().map(|q| q.track.id.clone()).collect();
                        let mut new_items = Vec::new();
                        for pick in picks {
                            if existing_ids.contains(&pick.track.id)
                                || lz.autoplay_session.auto_track_ids.contains(&pick.track.id)
                            {
                                continue;
                            }
                            let reason = pick.reasons.first().cloned();
                            lz.autoplay_session
                                .auto_track_ids
                                .insert(pick.track.id.clone());
                            if let Some(ak) = canonical_artist_key(&pick.track) {
                                lz.autoplay_session.auto_artist_keys.insert(ak);
                            }
                            new_items.push(QueueItem {
                                id: Uuid::new_v4().to_string(),
                                track: pick.track,
                                added_at: now_ts,
                                auto_queued: true,
                                auto_reason: reason,
                            });
                        }
                        if new_items.is_empty() {
                            let cur = lz.zone.state.current_queue_index.unwrap_or(0);
                            Some(resolve_next_queue_index(
                                cur,
                                lz.queue.len(),
                                lz.zone.state.repeat_mode,
                                manual_skip,
                            ))
                        } else {
                            let first_idx = lz.queue.len();
                            lz.queue.extend(new_items);
                            lz.zone.queue_len = lz.queue.len();
                            Some(Some(first_idx))
                        }
                    }
                };

                match next_action {
                    None => Ok(()),
                    Some(Some(i)) => match self.start_queue_index(zone_id, i, client).await {
                        Ok(_) => Ok(()),
                        Err(e) if is_superseded_local_load(&e) => Ok(()),
                        Err(e) => Err(e),
                    },
                    Some(None) => {
                        self.stop(zone_id).await?;
                        Ok(())
                    }
                }
            }
        }
    }

    /// Previous Track: restarts the current track to `0:00` if elapsed playback exceeds 3 seconds;
    /// otherwise (or on an immediate second press) switches to the preceding track in the queue.
    pub async fn previous_track(&self, zone_id: &str, client: &ResonanceClient) -> Result<()> {
        let (action, status) = {
            let mut guard = self.zones.write().await;
            let lz = guard
                .get_mut(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            let cur = lz.zone.state.current_queue_index.unwrap_or(0);
            let status = lz.zone.state.status;
            let snap_pos = lz.player.snapshot().position_ms;
            let pos_ms = if matches!(status, PlaybackStatus::Playing | PlaybackStatus::Paused)
                && snap_pos > 0
            {
                snap_pos
            } else {
                lz.zone.state.position_ms
            };
            let force_previous = lz.last_previous_restart_at.is_some_and(|t| {
                t.elapsed().as_millis() < PREVIOUS_TRACK_RESTART_THRESHOLD_MS as u128
            });
            let action = resolve_previous_track_action(
                cur,
                lz.queue.len(),
                lz.zone.state.repeat_mode,
                pos_ms,
                status,
                force_previous,
            );
            if matches!(action, PreviousTrackAction::RestartCurrent(_)) {
                lz.last_previous_restart_at = Some(Instant::now());
            } else {
                lz.last_previous_restart_at = None;
            }
            (action, status)
        };

        match action {
            PreviousTrackAction::None => Ok(()),
            PreviousTrackAction::RestartCurrent(idx) => {
                if matches!(status, PlaybackStatus::Playing | PlaybackStatus::Paused)
                    && self.seek_internal(zone_id, 0, true).await.is_ok()
                {
                    return Ok(());
                }
                match self.start_queue_index(zone_id, idx, client).await {
                    Ok(_) => {
                        let mut guard = self.zones.write().await;
                        if let Some(lz) = guard.get_mut(zone_id) {
                            lz.last_previous_restart_at = Some(Instant::now());
                        }
                        Ok(())
                    }
                    Err(e) if is_superseded_local_load(&e) => Ok(()),
                    Err(e) => Err(e),
                }
            }
            PreviousTrackAction::GoToIndex(idx) => {
                match self.start_queue_index(zone_id, idx, client).await {
                    Ok(_) => Ok(()),
                    Err(e) if is_superseded_local_load(&e) => Ok(()),
                    Err(e) => Err(e),
                }
            }
        }
    }

    pub async fn set_repeat(&self, zone_id: &str, mode: RepeatMode) -> Result<()> {
        let mut guard = self.zones.write().await;
        let lz = guard
            .get_mut(zone_id)
            .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
        lz.zone.state.repeat_mode = mode;
        Ok(())
    }

    pub async fn set_autoplay(&self, zone_id: &str, autoplay: bool) -> Result<()> {
        let mut guard = self.zones.write().await;
        let lz = guard
            .get_mut(zone_id)
            .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
        lz.zone.state.autoplay = autoplay;
        Ok(())
    }

    pub async fn seek(&self, zone_id: &str, position_ms: u64) -> Result<()> {
        self.seek_internal(zone_id, position_ms, false).await
    }

    async fn seek_internal(
        &self,
        zone_id: &str,
        position_ms: u64,
        preserve_prev_restart: bool,
    ) -> Result<()> {
        let (player, my_gen, clamped_ms) = {
            let guard = self.zones.read().await;
            let lz = guard
                .get(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            let dur = lz.zone.state.duration_ms;
            let clamped = if dur > 0 {
                position_ms.min(dur)
            } else {
                position_ms
            };
            (lz.player.clone(), lz.load_generation, clamped)
        };
        let _op_guard = self.playback_op_lock.lock().await;
        {
            let guard = self.zones.read().await;
            if guard
                .get(zone_id)
                .is_some_and(|lz| lz.load_generation != my_gen)
            {
                return Ok(());
            }
        }
        player.seek_async(clamped_ms).await?;
        let mut guard = self.zones.write().await;
        if let Some(lz) = guard.get_mut(zone_id)
            && lz.load_generation == my_gen
        {
            lz.zone.state.position_ms = clamped_ms;
            if !preserve_prev_restart {
                lz.last_previous_restart_at = None;
            }
        }
        Ok(())
    }
}

fn is_superseded_local_load(err: &ResonanceError) -> bool {
    matches!(
        err,
        ResonanceError::InvalidArgument(msg) if msg == "track load superseded by a newer command"
    )
}

async fn start_progressive_http_source(
    mut resp: resonance_client::HttpStreamResponse,
) -> Result<(
    ProgressiveMediaSource,
    ProgressiveCancelHandle,
    Option<tokio::task::AbortHandle>,
)> {
    const INITIAL_HEADER_BYTES: usize = 16 * 1024;
    let known_len = resp.content_length();
    let (writer, source) = ProgressiveMediaSource::new_pair(known_len);
    let cancel_handle = source.cancel_handle();

    // Pre-read initial header bytes so WAV RIFF sizes and container headers are ready before
    // the audio worker thread probes Symphonia, then stream the remainder in the background.
    let mut initial_bytes = 0usize;
    let mut finished = false;
    while initial_bytes < INITIAL_HEADER_BYTES {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                initial_bytes += chunk.len();
                if !writer.push_chunk(&chunk) {
                    return Err(ResonanceError::InvalidArgument(
                        "track load superseded by a newer command".into(),
                    ));
                }
            }
            Ok(None) => {
                writer.finish();
                finished = true;
                break;
            }
            Err(e) => {
                let msg = format!("stream read failed: {e}");
                writer.fail(msg.clone());
                return Err(ResonanceError::Network(msg));
            }
        }
    }

    let abort_handle = if !finished {
        let handle = tokio::spawn(async move {
            loop {
                if writer.is_cancelled() {
                    break;
                }
                match resp.chunk().await {
                    Ok(Some(chunk)) => {
                        if !writer.push_chunk(&chunk) {
                            break;
                        }
                    }
                    Ok(None) => {
                        writer.finish();
                        break;
                    }
                    Err(e) => {
                        writer.fail(format!("stream read failed: {e}"));
                        break;
                    }
                }
            }
        });
        Some(handle.abort_handle())
    } else {
        None
    };

    Ok((source, cancel_handle, abort_handle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use resonance_core::{PluginStatus, ZoneDspInstanceInfo};
    use serde_json::Map;

    fn sample_track() -> Track {
        Track {
            id: "t1".into(),
            album_id: Some("a1".into()),
            album_title: Some("Test Album".into()),
            artist_id: Some("ar1".into()),
            artist_name: Some("Test Artist".into()),
            title: "Test Track".into(),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 180_000,
            composer: None,
            genre: None,
            year: Some(2024),
            codec: AudioCodec::Flac,
            sample_rate: 96_000,
            bit_depth: 24,
            channels: 2,
            file_path: "/music/test.flac".into(),
            file_size_bytes: 12_345,
            artwork_id: None,
            created_at: 0,
        }
    }

    #[test]
    fn client_local_id_maps_to_bridge_zone_id() {
        let mapped = client_local_zone_id_to_bridge_zone_id(
            "client-local:alsa:hw:2,0",
            "rb-client-abcdef123456",
        );
        assert_eq!(
            mapped.as_deref(),
            Some("bridge:rb-client-abcdef123456:alsa-hw-2,0")
        );
        assert!(is_embedded_bridge_zone(
            "bridge:rb-client-abcdef123456:alsa-hw-2,0",
            Some("rb-client-abcdef123456")
        ));
        assert!(!is_embedded_bridge_zone(
            "bridge:rb-other-host:alsa-hw-2,0",
            Some("rb-client-abcdef123456")
        ));
        assert_eq!(
            client_local_zone_id_to_bridge_zone_id("upnp:living-room", "rb-client-1"),
            None
        );
    }

    #[test]
    fn outbound_lan_ip_returns_loopback_for_localhost() {
        assert_eq!(
            outbound_lan_ip_for_server("http://127.0.0.1:8765"),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
        assert_eq!(
            outbound_lan_ip_for_server("http://localhost:8765"),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
    }

    #[test]
    fn client_dsp_overlay_marks_signal_path_enhanced() {
        let track = sample_track();
        let dsp_status = ZoneDspChainStatus {
            zone_id: "client-local:alsa:hw:2,0".into(),
            bit_perfect_mode: false,
            signal_path_bit_perfect: false,
            instances: vec![ZoneDspInstanceInfo {
                instance_id: "inst-1".into(),
                zone_id: "client-local:alsa:hw:2,0".into(),
                plugin_id: "resonance-peq".into(),
                plugin_name: "Parametric EQ".into(),
                label: "Headphones".into(),
                enabled: true,
                position: 0,
                settings_schema: Vec::new(),
                ui: None,
                settings: Map::new(),
                configured_secrets: Vec::new(),
                uploaded_blobs: Vec::new(),
                status: PluginStatus::Active,
                fault_count: 0,
                last_error: None,
            }],
            telemetry: None,
        };
        let overlay = build_client_dsp_overlay(&track, &dsp_status, &[])
            .expect("active DSP must produce overlay");

        let wav_fmt = AudioFormatSpec {
            codec: AudioCodec::Wav,
            sample_rate: 96_000,
            bit_depth: 24,
            channels: 2,
        };
        let mut sp = SignalPath {
            verdict: BitPerfectVerdict::VerifiedBitPerfect,
            source_format: wav_fmt.clone(),
            output_format: wav_fmt,
            exclusive_mode: true,
            software_volume_bypassed: true,
            hardware_clock_rate_hz: 96_000,
            stages: vec![SignalPathStage {
                name: "ALSA Direct Hardware".into(),
                detail: "hw:2,0".into(),
                status: SignalStageStatus::BitPerfect,
            }],
            dsp_telemetry: None,
        };
        overlay.apply_to(&mut sp);

        assert_eq!(
            sp.verdict,
            BitPerfectVerdict::EnhancedByPlugins {
                plugin_names: vec!["Parametric EQ (Headphones)".into()],
            }
        );
        assert_eq!(sp.source_format.codec, AudioCodec::Flac);
        assert_eq!(sp.stages.len(), 3);
        assert_eq!(sp.stages[1].status, SignalStageStatus::Enhanced);
    }

    #[test]
    fn local_queue_next_and_previous_navigation_rules() {
        assert_eq!(resolve_next_queue_index(0, 4, RepeatMode::Track, true), Some(1));
        assert_eq!(resolve_next_queue_index(1, 4, RepeatMode::Track, false), Some(1));
        assert_eq!(resolve_next_queue_index(3, 4, RepeatMode::Off, true), Some(0));
        assert_eq!(resolve_next_queue_index(3, 4, RepeatMode::Off, false), None);
        assert_eq!(resolve_next_queue_index(3, 4, RepeatMode::Queue, false), Some(0));
        assert_eq!(
            resolve_previous_track_action(2, 4, RepeatMode::Off, 8_000, PlaybackStatus::Playing, false),
            PreviousTrackAction::RestartCurrent(2)
        );
        assert_eq!(
            resolve_previous_track_action(2, 4, RepeatMode::Off, 8_000, PlaybackStatus::Playing, true),
            PreviousTrackAction::GoToIndex(1)
        );
        assert_eq!(
            resolve_previous_track_action(2, 4, RepeatMode::Off, 1_500, PlaybackStatus::Playing, false),
            PreviousTrackAction::GoToIndex(1)
        );
        assert_eq!(
            resolve_previous_track_action(0, 4, RepeatMode::Queue, 500, PlaybackStatus::Playing, false),
            PreviousTrackAction::GoToIndex(3)
        );
        assert_eq!(
            resolve_previous_track_action(0, 4, RepeatMode::Off, 500, PlaybackStatus::Playing, false),
            PreviousTrackAction::RestartCurrent(0)
        );
        assert!(is_superseded_local_load(&ResonanceError::InvalidArgument(
            "track load superseded by a newer command".into()
        )));
    }

    #[test]
    fn local_autoplay_session_tracks_seeds_and_resets_cleanly() {
        let make_item = |id: &str, artist: &str, auto_queued: bool| QueueItem {
            id: format!("q-{id}"),
            added_at: 0,
            auto_queued,
            auto_reason: auto_queued.then(|| "Discover".into()),
            track: Track {
                id: id.into(),
                album_id: None,
                album_title: None,
                artist_id: Some(format!("art-{artist}")),
                artist_name: Some(artist.into()),
                title: id.into(),
                track_number: None,
                disc_number: None,
                duration_ms: 180_000,
                composer: None,
                genre: None,
                year: None,
                codec: AudioCodec::Flac,
                sample_rate: 44_100,
                bit_depth: 16,
                channels: 2,
                file_path: format!("/music/{id}.flac"),
                file_size_bytes: 1000,
                artwork_id: None,
                created_at: 0,
            },
        };

        let mut sess = LocalAutoplaySession::default();
        let initial_gen = sess.session_gen;
        sess.record_user_track("u1");
        sess.record_user_track("u2");
        sess.auto_artist_keys.insert("name:auto one".into());
        sess.auto_track_ids.insert("a1".into());

        let queue = vec![
            make_item("u1", "Seed Artist", false),
            make_item("u2", "Seed Artist", false),
            make_item("a1", "Auto One", true),
        ];
        let req = sess.build_request(&queue, Some(2));
        assert_eq!(req.seed_track_ids, vec!["u1", "u2"]);
        assert!(req.excluded_artist_keys.iter().any(|k| k == "name:auto one"));
        assert!(req.seed_artist_keys.iter().any(|k| k == "name:seed artist"));
        assert!(req.excluded_track_ids.iter().any(|id| id == "a1"));

        sess.reset();
        assert_ne!(sess.session_gen, initial_gen);
        assert!(sess.listened_user_track_ids.is_empty());
        assert!(sess.auto_artist_keys.is_empty());
        assert!(sess.auto_track_ids.is_empty());
    }
}
