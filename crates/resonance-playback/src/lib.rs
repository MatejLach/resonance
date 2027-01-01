//! Multi-zone `PlaybackManager`, server-side Queue engine, strict hardware-synchronized
//! Zone Grouping (sub-millisecond RASP + Sonos native `x-rincon:` bonding), solo acoustic
//! VU clock estimation, and Local DAC + Bridge + SlimProto + MPD + UPnP/OpenHome + WASM plugin orchestration.

pub mod group;
pub mod rasp_group;
pub mod sync;

pub use group::{GroupMemberEntry, ZoneGroupRenderer, validate_group_sync_domain};
pub use rasp_group::RaspBridgeRenderer;
pub use resonance_renderers::SlimProtoServer;

/// Renderers reporting position at this resolution or finer do not need a companion MPD clock.
const MAX_PRECISE_RESOLUTION_MS: u32 = 20;

use async_trait::async_trait;
use chrono::Utc;
use reqwest::Client;
use resonance_audio::{
    AudioDspPipeline, HardwareOutputDevice, LocalBitPerfectPlayer, TrackMeterTimeline,
    enumerate_local_hardware_devices,
};
use resonance_core::{
    AutoplayRecommendationsRequest, AutoplayRecommendationsResponse, BitPerfectPolicy,
    CreateZoneGroupRequest, DEFAULT_AUTOPLAY_BATCH_SIZE, DeviceCapabilities, DeviceStatus,
    DiscoveredDevice, MAX_SYNC_OFFSET_MS, PREVIOUS_TRACK_RESTART_THRESHOLD_MS, PlaybackState,
    PlaybackStatus, PluginTrackUri, PreviousTrackAction, ProtocolsConfig, QueueItem,
    QueueOwnership, RendererKind, RepeatMode, ResonanceError, Result, ServerEvent, SignalPath,
    Track, UpdateZoneGroupRequest, Zone, ZoneKind, canonical_artist_key, resolve_next_queue_index,
    resolve_previous_track_action,
};
use resonance_protocol::{
    PlayableStream, Renderer, RendererClockSample, RendererTransportSnapshot,
};
use resonance_renderers::{
    MdnsServiceRecord, MpdRenderer, SlimProtoEvent, discover_bridge_devices,
    discover_mdns_services, discover_mpd_devices, inspect_bridge_endpoint, inspect_mpd_endpoint,
};
use resonance_upnp::{
    OpenHomeRenderer, UpnpAvRenderer, discover_ssdp_devices, discover_ssdp_devices_unicast,
    inspect_device_description_url, inspect_device_description_url_all,
};
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock, broadcast};
use tracing::{debug, info, warn};
use url::Url;
use uuid::Uuid;

/// Verified remote audio payload delivered by a `music_source` plugin.
pub enum VerifiedRemoteAudio {
    File(std::fs::File),
    Bytes(Vec<u8>),
}

/// Optional async provider capable of resolving and fetching verified unmodified audio
/// for remote `music_source` plugin tracks (`plugin://<plugin_id>/<external_id>`)
/// when playing directly through a local server DAC.
#[async_trait]
pub trait RemoteAudioFetcher: Send + Sync {
    async fn fetch_verified_raw_bytes(&self, track: &Track) -> Result<(Vec<u8>, String)>;

    /// Prefer disk-backed file descriptors so large tracks never duplicate in RAM.
    async fn fetch_verified_audio(&self, track: &Track) -> Result<(VerifiedRemoteAudio, String)> {
        let (bytes, label) = self.fetch_verified_raw_bytes(track).await?;
        Ok((VerifiedRemoteAudio::Bytes(bytes), label))
    }
}

fn sniff_audio_codec_from_file(file: &mut std::fs::File) -> Option<resonance_core::AudioCodec> {
    use std::io::{Read, Seek, SeekFrom};
    let mut header = [0u8; 4096];
    let n = file.read(&mut header).ok()?;
    let _ = file.seek(SeekFrom::Start(0));
    sniff_audio_codec_from_bytes(&header[..n])
}

fn build_dsp_stream_url(lossless_wav_url: &str, zone_id: &str) -> String {
    let base = lossless_wav_url.replace("/lossless.wav", "/dsp.wav");
    if let Ok(mut parsed) = Url::parse(&base) {
        parsed.query_pairs_mut().append_pair("zone_id", zone_id);
        return parsed.to_string();
    }
    let sep = if base.contains('?') { '&' } else { '?' };
    format!("{base}{sep}zone_id={zone_id}")
}

fn sniff_audio_codec_from_bytes(bytes: &[u8]) -> Option<resonance_core::AudioCodec> {
    if bytes.len() >= 4 {
        if &bytes[..4] == b"fLaC" {
            return Some(resonance_core::AudioCodec::Flac);
        }
        if &bytes[..4] == b"RIFF" {
            return Some(resonance_core::AudioCodec::Wav);
        }
        if &bytes[..4] == b"FORM" {
            return Some(resonance_core::AudioCodec::Aiff);
        }
        if &bytes[..4] == b"wvpk" {
            return Some(resonance_core::AudioCodec::WavPack);
        }
        if &bytes[..4] == b"DSD " || &bytes[..4] == b"FRM8" {
            return Some(resonance_core::AudioCodec::Dsd);
        }
        if &bytes[..4] == b"OggS" {
            if bytes.len() >= 36 && &bytes[28..36] == b"OpusHead" {
                return Some(resonance_core::AudioCodec::Opus);
            }
            return Some(resonance_core::AudioCodec::OggVorbis);
        }
    }
    if bytes.len() >= 8 && &bytes[4..8] == b"ftyp" {
        if bytes.windows(4).take(4096).any(|w| w == b"alac") {
            return Some(resonance_core::AudioCodec::Alac);
        }
        return Some(resonance_core::AudioCodec::Aac);
    }
    if (bytes.len() >= 3 && &bytes[..3] == b"ID3")
        || (bytes.len() >= 2 && bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0)
    {
        return Some(resonance_core::AudioCodec::Mp3);
    }
    None
}

/// Wraps `LocalBitPerfectPlayer` into the unified `Renderer` trait.
struct LocalHardwareRenderer {
    device: HardwareOutputDevice,
    player: LocalBitPerfectPlayer,
    remote_fetcher: Option<Arc<dyn RemoteAudioFetcher>>,
    dsp_pipeline: Option<Arc<dyn AudioDspPipeline>>,
}

impl LocalHardwareRenderer {
    fn new(
        device: HardwareOutputDevice,
        remote_fetcher: Option<Arc<dyn RemoteAudioFetcher>>,
        dsp_pipeline: Option<Arc<dyn AudioDspPipeline>>,
    ) -> Self {
        let player =
            LocalBitPerfectPlayer::spawn_with_dsp(device.hw_device_path.clone(), dsp_pipeline.clone());
        Self {
            device,
            player,
            remote_fetcher,
            dsp_pipeline,
        }
    }

    fn apply_stream_dsp_override(&self, stream: &PlayableStream) {
        let override_dsp = if stream.lossless_wav_url.contains("/dsp.wav") {
            Url::parse(&stream.lossless_wav_url)
                .ok()
                .and_then(|u| {
                    u.query_pairs()
                        .find(|(k, _)| k == "zone_id")
                        .map(|(_, v)| v.into_owned())
                })
                .filter(|zid| zid != &self.device.id)
                .and_then(|zid| self.dsp_pipeline.as_ref().and_then(|d| d.for_zone(&zid)))
        } else {
            None
        };
        self.player.set_dsp_override(override_dsp);
    }
}

#[async_trait]
impl Renderer for LocalHardwareRenderer {
    fn id(&self) -> &str {
        &self.device.id
    }

    fn name(&self) -> &str {
        &self.device.name
    }

    fn kind(&self) -> RendererKind {
        self.device.renderer_kind
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = self.device.capabilities.clone();
        if self
            .dsp_pipeline
            .as_ref()
            .and_then(|d| d.software_volume())
            .is_some()
        {
            caps.supports_hardware_volume = true;
        }
        caps
    }

    fn supports_sub_ms_scheduled_start(&self) -> bool {
        true
    }

    fn output_latency_ms(&self) -> u32 {
        self.player.snapshot().startup_latency_ms
    }

    async fn load_and_play(
        &self,
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
    ) -> Result<SignalPath> {
        self.apply_stream_dsp_override(stream);
        if PluginTrackUri::is_plugin_uri(&stream.track.file_path) {
            let fetcher = self.remote_fetcher.as_ref().ok_or_else(|| {
                ResonanceError::Protocol {
                    protocol: "RemoteSource".into(),
                    message: "remote audio source fetcher is not configured on this server".into(),
                }
            })?;
            let (audio, source_label) = fetcher.fetch_verified_audio(&stream.track).await?;
            let mut play_track = stream.track.clone();
            return match audio {
                VerifiedRemoteAudio::File(mut file) => {
                    if stream.lossless_wav_url.contains("/dsp.wav")
                        && let Some(real_codec) = sniff_audio_codec_from_file(&mut file)
                    {
                        play_track.codec = real_codec;
                    }
                    self.player
                        .play_remote_file(play_track, file, source_label, policy.clone(), None)
                        .await
                }
                VerifiedRemoteAudio::Bytes(raw_bytes) => {
                    if stream.lossless_wav_url.contains("/dsp.wav")
                        && let Some(real_codec) = sniff_audio_codec_from_bytes(&raw_bytes)
                    {
                        play_track.codec = real_codec;
                    }
                    self.player
                        .play_remote_bytes(play_track, raw_bytes, source_label, policy.clone())
                        .await
                }
            };
        }

        self.player
            .play_track(stream.track.clone(), policy.clone())
            .await
    }

    async fn prepare(
        &self,
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
    ) -> Result<SignalPath> {
        self.apply_stream_dsp_override(stream);
        if PluginTrackUri::is_plugin_uri(&stream.track.file_path) {
            let fetcher = self.remote_fetcher.as_ref().ok_or_else(|| {
                ResonanceError::Protocol {
                    protocol: "RemoteSource".into(),
                    message: "remote audio source fetcher is not configured on this server".into(),
                }
            })?;
            let (audio, source_label) = fetcher.fetch_verified_audio(&stream.track).await?;
            let mut play_track = stream.track.clone();
            return match audio {
                VerifiedRemoteAudio::File(mut file) => {
                    if stream.lossless_wav_url.contains("/dsp.wav")
                        && let Some(real_codec) = sniff_audio_codec_from_file(&mut file)
                    {
                        play_track.codec = real_codec;
                    }
                    self.player
                        .prepare_remote_file(play_track, file, source_label, policy.clone())
                        .await
                }
                VerifiedRemoteAudio::Bytes(raw_bytes) => {
                    if stream.lossless_wav_url.contains("/dsp.wav")
                        && let Some(real_codec) = sniff_audio_codec_from_bytes(&raw_bytes)
                    {
                        play_track.codec = real_codec;
                    }
                    self.player
                        .prepare_remote_bytes(play_track, raw_bytes, source_label, policy.clone())
                        .await
                }
            };
        }

        self.player
            .prepare_track(stream.track.clone(), policy.clone())
            .await
    }

    async fn trigger_prepared_at(&self, start_at: Instant) -> Result<()> {
        self.player.start_at(start_at).await
    }

    async fn resume_at(&self, start_at: Instant) -> Result<()> {
        self.player.resume_at_async(start_at).await
    }

    async fn adjust_phase_ms(&self, delta_ms: f64) -> Result<bool> {
        self.player.adjust_phase_ms(delta_ms);
        Ok(true)
    }

    fn phase_nudge_slew_rate_ms_per_sec(&self) -> Option<f64> {
        Some(resonance_protocol::PHASE_NUDGE_SLEW_RATE_MS_PER_SEC)
    }

    async fn pause(&self) -> Result<()> {
        self.player.pause_async().await
    }

    async fn resume(&self) -> Result<()> {
        self.player.resume_async().await
    }

    async fn stop(&self) -> Result<()> {
        self.player.stop_async().await
    }

    async fn seek(&self, position_ms: u64) -> Result<()> {
        self.player.seek_async(position_ms).await
    }

    async fn set_volume(&self, volume: u8) -> Result<()> {
        if let Some(ref dsp) = self.dsp_pipeline
            && dsp.set_software_volume(volume)?
        {
            return Ok(());
        }
        Err(ResonanceError::BitPerfectBlocked(
            "software volume attenuation is disabled in bit-perfect mode; adjust volume on your DAC/amplifier or enable a Software Volume plugin".into(),
        ))
    }

    async fn set_mute(&self, muted: bool) -> Result<()> {
        if let Some(ref dsp) = self.dsp_pipeline
            && dsp.set_software_mute(muted)?
        {
            return Ok(());
        }
        Err(ResonanceError::BitPerfectBlocked(
            "software mute is bypassed in bit-perfect pass-through mode; use Pause, amplifier mute, or a Software Volume plugin".into(),
        ))
    }

    async fn poll_state(&self) -> Result<RendererTransportSnapshot> {
        let snap = self.player.snapshot();
        if snap.track_finished {
            self.player.clear_finished_flag();
        }
        let sw_vol = self.dsp_pipeline.as_ref().and_then(|d| d.software_volume());
        let sw_muted = self
            .dsp_pipeline
            .as_ref()
            .and_then(|d| d.software_muted())
            .unwrap_or(false);
        Ok(RendererTransportSnapshot {
            status: snap.status,
            position_ms: snap.position_ms,
            duration_ms: snap.duration_ms,
            hardware_volume: sw_vol,
            muted: sw_muted,
            track_finished: snap.track_finished,
            gapless_advanced: false,
            clock_sample: Some(resonance_protocol::RendererClockSample {
                status: snap.status,
                position_ms: snap.position_ms,
                output_buffer_delay_ms: 0,
                sampled_at: snap.position_sampled_at.unwrap_or_else(Instant::now),
                rtt_ms: 0,
            }),
            position_unavailable: false,
        })
    }

    async fn poll_clock(&self) -> Result<resonance_protocol::RendererClockSample> {
        let snap = self.player.snapshot();
        // `LocalBitPerfectPlayer` already subtracts live hardware DMA delay from `position_ms`.
        Ok(resonance_protocol::RendererClockSample {
            status: snap.status,
            position_ms: snap.position_ms,
            output_buffer_delay_ms: 0,
            sampled_at: snap.position_sampled_at.unwrap_or_else(Instant::now),
            rtt_ms: 0,
        })
    }

    fn meter_snapshot(&self) -> resonance_core::AudioMeterSnapshot {
        self.player.snapshot().meters
    }

    fn current_signal_path(&self) -> Option<SignalPath> {
        self.player.snapshot().signal_path
    }

    fn rasp_local_hardware_path(&self) -> Option<String> {
        Some(self.device.hw_device_path.clone())
    }
}

/// Local playback session summary emitted when a track finishes, is skipped, or stops.
#[derive(Debug, Clone)]
pub struct PlaySessionRecord {
    pub track_id: String,
    pub zone_id: String,
    pub started_at: i64,
    pub ended_at: i64,
    pub listened_ms: u64,
    pub track_duration_ms: u64,
    pub completed: bool,
    pub skipped_early: bool,
    pub explicit_start: bool,
}

/// Sink notified whenever playback starts or finishes so the server can update local listening telemetry.
#[async_trait]
pub trait PlaybackTelemetrySink: Send + Sync {
    async fn record_play_started(&self, _track_id: String, _zone_id: String, _started_at: i64) {}
    async fn record_play_session(&self, record: PlaySessionRecord);
}

/// Async recommendation provider invoked when a zone's queue finishes with `autoplay = true`.
#[async_trait]
pub trait AutoplayRecommender: Send + Sync {
    async fn recommend_autoplay(
        &self,
        request: AutoplayRecommendationsRequest,
    ) -> Result<AutoplayRecommendationsResponse>;
}

const MAX_AUTOPLAY_SEED_TRACKS: usize = 16;

/// Per-zone Autoplay session state tracking the user's finished-queue acoustic seeds and
/// the artists/tracks already added to the auto-generated queue until the user resets their queue.
#[derive(Debug, Clone, Default)]
struct AutoplaySessionState {
    session_gen: u64,
    active: bool,
    /// Chronological user-queued track IDs listened to in this queue session (most recent last).
    listened_user_track_ids: Vec<String>,
    /// Canonical artist keys already added to the auto-generated queue in this session.
    auto_artist_keys: HashSet<String>,
    /// Track IDs already added to the auto-generated queue in this session.
    auto_track_ids: HashSet<String>,
}

impl AutoplaySessionState {
    fn reset(&mut self) {
        self.session_gen = self.session_gen.wrapping_add(1);
        self.active = false;
        self.listened_user_track_ids.clear();
        self.auto_artist_keys.clear();
        self.auto_track_ids.clear();
    }

    fn record_user_track(&mut self, track_id: &str) {
        self.listened_user_track_ids.retain(|id| id != track_id);
        self.listened_user_track_ids.push(track_id.to_string());
        if self.listened_user_track_ids.len() > MAX_AUTOPLAY_SEED_TRACKS {
            let drain = self.listened_user_track_ids.len() - MAX_AUTOPLAY_SEED_TRACKS;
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
            if seed_track_ids.len() > MAX_AUTOPLAY_SEED_TRACKS {
                let drain = seed_track_ids.len() - MAX_AUTOPLAY_SEED_TRACKS;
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

#[derive(Debug, Clone)]
struct ActivePlaySession {
    track_id: String,
    started_at: i64,
    started_instant: Instant,
    track_duration_ms: u64,
    max_position_ms: u64,
    explicit_start: bool,
}

#[derive(Debug, Clone)]
struct ActiveNetworkDspOverlay {
    source_format: resonance_core::AudioFormatSpec,
    track_title: String,
    output_format: resonance_core::AudioFormatSpec,
    stages: Vec<resonance_audio::DspStageSummary>,
    software_volume_bypassed: bool,
}

impl ActiveNetworkDspOverlay {
    fn stage_names(&self) -> Vec<String> {
        self.stages.iter().map(|s| s.plugin_name.clone()).collect()
    }

    fn apply_to(
        &self,
        signal_path: &mut SignalPath,
        telemetry: Option<resonance_core::DspTelemetry>,
    ) {
        if !matches!(
            signal_path.verdict,
            resonance_core::BitPerfectVerdict::BlockedIncompatible { .. }
        ) {
            signal_path.verdict = resonance_core::BitPerfectVerdict::EnhancedByPlugins {
                plugin_names: self.stage_names(),
            };
        }
        signal_path.source_format = self.source_format.clone();
        signal_path.output_format = self.output_format.clone();
        signal_path.hardware_clock_rate_hz = self.output_format.sample_rate;
        signal_path.software_volume_bypassed =
            signal_path.software_volume_bypassed && self.software_volume_bypassed;
        let mut stages = vec![resonance_core::SignalPathStage {
            name: "Source File".into(),
            detail: format!("{} ({})", self.source_format.display_badge(), self.track_title),
            status: if self.source_format.is_lossless() {
                resonance_core::SignalStageStatus::BitPerfect
            } else {
                resonance_core::SignalStageStatus::NonBitPerfect
            },
        }];
        for d in &self.stages {
            stages.push(resonance_core::SignalPathStage {
                name: format!("Plugin DSP: {}", d.plugin_name),
                detail: format!("{} (modifies audio samples — not bit-perfect)", d.detail),
                status: resonance_core::SignalStageStatus::Enhanced,
            });
        }
        let last_idx = signal_path.stages.len().saturating_sub(1);
        for (idx, st) in signal_path.stages.iter().enumerate().skip(1) {
            let is_last = idx == last_idx;
            let keep_intermediate = !st.name.starts_with("Plugin DSP:")
                && (st.status == resonance_core::SignalStageStatus::NonBitPerfect
                    || st.name.starts_with("Group Member:"));
            if is_last || keep_intermediate {
                stages.push(st.clone());
            }
        }
        signal_path.stages = stages;
        signal_path.dsp_telemetry = telemetry;
        signal_path.enforce_bit_perfect_invariants();
    }
}

#[derive(Debug, Clone)]
struct PreloadedNextTrack {
    queue_index: usize,
    track_id: String,
    net_dsp_overlay: Option<ActiveNetworkDspOverlay>,
}

const SEEK_SETTLE_WINDOW: Duration = Duration::from_millis(1_800);
const SEEK_SETTLE_TOLERANCE_MS: u64 = 2_500;
const SUPERSEDED_LOAD_MSG: &str = "track load superseded by a newer command";

fn is_superseded_load_err(err: &ResonanceError) -> bool {
    matches!(err, ResonanceError::InvalidArgument(msg) if msg.contains(SUPERSEDED_LOAD_MSG))
}

const MAX_STALE_OFFLINE_ZONES: usize = 32;
const DEFAULT_OFFLINE_ZONE_TTL: Duration = Duration::from_secs(600);
const EPHEMERAL_BRIDGE_PROBE_AGE: Duration = Duration::from_secs(120);

fn same_renderer_endpoints(a: &DiscoveredDevice, b: &DiscoveredDevice) -> bool {
    a.renderer_kind == b.renderer_kind
        && a.address == b.address
        && a.control_url == b.control_url
        && a.rendering_control_url == b.rendering_control_url
        && a.connection_manager_url == b.connection_manager_url
        && a.openhome_playlist_url == b.openhome_playlist_url
        && a.openhome_volume_url == b.openhome_volume_url
        && a.openhome_time_url == b.openhome_time_url
}

const ACTIVE_METER_POLL_WINDOW: Duration = Duration::from_secs(5);
const MAX_LEARNED_METER_STARTUP_MS: u64 = 8_000;
const METER_COMPANION_PROBE_TIMEOUT: Duration = Duration::from_millis(400);
/// Consecutive companion-MPD probe misses tolerated before dropping a converged sub-second
/// acoustic clock back to the host OpenHome/UPnP renderer's coarse 1-second estimator.
const COMPANION_MISS_GRACE_POLLS: u8 = 2;
/// Staggered follow-up `poll_clock` delay for unconverged whole-second renderers while a meter
/// viewer is active. Paired with the 470 ms poll loop (190 ms / 280 ms intervals, coprime to
/// 1,000 ms), this cuts quantized lock-in time from ~8-10 s down to ~2.5 s.
const QUANTIZED_FAST_LOCK_FOLLOWUP_DELAY: Duration = Duration::from_millis(190);
const QUANTIZED_FAST_LOCK_TIMEOUT: Duration = Duration::from_millis(900);
/// If a renderer remains `Stopped` this long right after `load_and_play` returns `Ok` (never
/// entering `Playing`), issue one transparent `resume()` kick to recover silent cold-start drops.
const STARTUP_STOPPED_RECOVERY_DELAY: Duration = Duration::from_millis(2_500);
/// If a zone that is supposed to be `Playing` keeps reporting `Stopped` continuously for this
/// duration (even after startup recovery), transition it out of `Playing` into `Error` so the
/// UI never stays stuck at `0:00` showing Pause with silent output.
const UNEXPECTED_STOP_FAILSAFE_DELAY: Duration = Duration::from_millis(6_000);

fn default_meter_startup_delay_ms(renderer: &dyn Renderer, lead_ms: u32) -> u64 {
    let lead = lead_ms as u64;
    let out_lat = renderer.output_latency_ms() as u64;
    match renderer.kind() {
        RendererKind::LocalAlsa | RendererKind::LocalCoreAudio | RendererKind::LocalWasapi => 0,
        RendererKind::ResonanceBridge => out_lat,
        RendererKind::SlimProto => out_lat.max(lead).max(200),
        RendererKind::Mpd => out_lat.max(lead).saturating_add(250),
        RendererKind::OpenHome | RendererKind::UpnpAv => {
            if lead > 0 || out_lat > 0 {
                out_lat.max(lead).saturating_add(450)
            } else {
                0
            }
        }
        RendererKind::Plugin => {
            if out_lat > 0 {
                out_lat
            } else if lead > 0 {
                lead.saturating_add(300)
            } else {
                0
            }
        }
    }
}

struct ManagedZone {
    zone: Zone,
    queue: Vec<QueueItem>,
    renderer: Arc<dyn Renderer>,
    group_renderer: Option<Arc<ZoneGroupRenderer>>,
    active_session: Option<ActivePlaySession>,
    active_net_dsp: Option<ActiveNetworkDspOverlay>,
    preloaded_next: Option<PreloadedNextTrack>,
    position_anchor_ms: u64,
    position_anchor_at: Instant,
    acoustic_clock: sync::PlaybackClockEstimator,
    companion_mpd: Option<(String, String, Arc<MpdRenderer>)>,
    companion_miss_streak: u8,
    active_stream_urls: Vec<String>,
    renderer_buffering: bool,
    observed_playing_for_gen: bool,
    stopped_since: Option<Instant>,
    startup_recovery_attempted: bool,
    last_polled_raw_pos_ms: Option<u64>,
    playback_origin_started_at: Instant,
    playback_origin_base_ms: u64,
    expect_startup_delay: bool,
    learned_startup_delay_ms: Option<u64>,
    recorded_startup_for_gen: u64,
    last_meter_poll_at: std::sync::Mutex<Option<Instant>>,
    op_lock: Arc<tokio::sync::Mutex<()>>,
    transition_gen: u64,
    loading_track: bool,
    auto_advancing: bool,
    autoplay_fetching: bool,
    autoplay_session: AutoplaySessionState,
    seek_settle: Option<(Instant, u64)>,
    last_previous_restart_at: Option<Instant>,
    last_seen_at: Instant,
    offline_since: Option<Instant>,
}

impl ManagedZone {
    fn interpolated_position_ms(&self) -> u64 {
        if self.zone.state.status != PlaybackStatus::Playing {
            return self.zone.state.position_ms;
        }
        let elapsed = self.position_anchor_at.elapsed().as_millis() as u64;
        let est = self.position_anchor_ms.saturating_add(elapsed);
        let dur = self.zone.state.duration_ms;
        if dur > 0 { est.min(dur) } else { est }
    }

    fn effective_position_reporting_lead_ms(&self) -> u32 {
        let base = self.renderer.position_reporting_lead_ms();
        match self.companion_mpd.as_ref() {
            Some((_, _, mpd)) => base.max(mpd.position_reporting_lead_ms()),
            None => base,
        }
    }

    fn reset_acoustic_clock(&mut self, now: Instant, base_ms: u64, expect_startup_delay: bool) {
        self.acoustic_clock = sync::PlaybackClockEstimator::new(self.renderer.position_resolution_ms());
        self.companion_miss_streak = 0;
        self.renderer_buffering = false;
        self.last_polled_raw_pos_ms = None;
        self.playback_origin_started_at = now;
        self.playback_origin_base_ms = base_ms;
        self.expect_startup_delay = expect_startup_delay;
    }

    fn maybe_record_learned_startup(&mut self, tl: sync::AcousticTimeline) {
        if self.expect_startup_delay
            && self.playback_origin_base_ms == 0
            && self.recorded_startup_for_gen != self.transition_gen
            && tl.advancing
            && tl.uncertainty_ms <= 260.0
        {
            let origin_at = tl.instant_for_pos(0.0);
            if origin_at >= self.playback_origin_started_at {
                let measured = origin_at
                    .duration_since(self.playback_origin_started_at)
                    .as_millis()
                    .min(MAX_LEARNED_METER_STARTUP_MS as u128) as u64;
                self.learned_startup_delay_ms = Some(match self.learned_startup_delay_ms {
                    Some(prev) => ((prev as f64 * 0.5) + (measured as f64 * 0.5)).round() as u64,
                    None => measured,
                });
                self.recorded_startup_for_gen = self.transition_gen;
            }
        }
    }

    fn note_meter_poll(&self, now: Instant) {
        if let Ok(mut guard) = self.last_meter_poll_at.lock() {
            *guard = Some(now);
        }
    }

    fn meter_viewer_active(&self, now: Instant) -> bool {
        self.last_meter_poll_at
            .lock()
            .ok()
            .and_then(|g| *g)
            .is_some_and(|t| now.saturating_duration_since(t) <= ACTIVE_METER_POLL_WINDOW)
    }

    /// Estimate the acoustic speaker-cone playback position (ms) for VU meters.
    /// Returns `None` while paused, stopped, buffering, or still pre-filling the streamer's
    /// startup/output buffer so meters never run ahead of heard audio.
    fn meter_acoustic_position_ms(&self, now: Instant) -> Option<u64> {
        if self.zone.state.status != PlaybackStatus::Playing
            || self.loading_track
            || self.renderer_buffering
        {
            return None;
        }
        let dur = self.zone.state.duration_ms;
        let clamp_dur = |ms: u64| if dur > 0 { ms.min(dur) } else { ms };

        if let Some(ref gr) = self.group_renderer
            && let Some(group_pos) = gr.try_acoustic_position_ms()
        {
            return group_pos.map(clamp_dur);
        }

        let lead_ms = self.effective_position_reporting_lead_ms();
        let out_lat_ms = self.renderer.output_latency_ms() as u64;
        let startup_delay_ms = if self.expect_startup_delay && self.playback_origin_base_ms == 0 {
            self.learned_startup_delay_ms
                .unwrap_or_else(|| default_meter_startup_delay_ms(self.renderer.as_ref(), lead_ms))
        } else {
            out_lat_ms.max(lead_ms as u64)
        };
        let elapsed_since_origin_ms = now
            .saturating_duration_since(self.playback_origin_started_at)
            .as_secs_f64()
            * 1_000.0;
        let fallback_f64 =
            self.playback_origin_base_ms as f64 + elapsed_since_origin_ms - startup_delay_ms as f64;

        if let Some(tl) = self.acoustic_clock.timeline() {
            let est_f64 = tl.pos_at_f64(now);
            if tl.advancing {
                if est_f64 < 0.0 {
                    return None;
                }
                return Some(clamp_dur(est_f64.round() as u64));
            }
            // High-resolution renderers still reporting 0 ms (MPD/AirPlay buffer pre-fill)
            // have not started audible output yet.
            if self.acoustic_clock.resolution_ms() <= MAX_PRECISE_RESOLUTION_MS
                && self.last_polled_raw_pos_ms == Some(0)
            {
                return None;
            }
            // Whole-second renderers still reporting 0 s during cold start: wait for the
            // learned/default startup latency and never exceed the causal estimator bound.
            if self.playback_origin_base_ms == 0 {
                let capped = est_f64.min(fallback_f64);
                if capped < 0.0 {
                    return None;
                }
                return Some(clamp_dur(capped.round() as u64));
            }
            if est_f64 < 0.0 {
                return None;
            }
            return Some(clamp_dur(est_f64.round() as u64));
        }

        // Before the first post-start/seek poll arrives, wait out startup or output buffer refill.
        if self.expect_startup_delay && self.playback_origin_base_ms == 0 {
            if fallback_f64 < 0.0 {
                return None;
            }
            return Some(clamp_dur(fallback_f64.round() as u64));
        }
        if elapsed_since_origin_ms < startup_delay_ms as f64 {
            return None;
        }
        let pos = self
            .playback_origin_base_ms
            .saturating_add((elapsed_since_origin_ms - startup_delay_ms as f64).round() as u64);
        Some(clamp_dur(pos))
    }
}

enum MeterTimelineEntry {
    Loading,
    Ready {
        timeline: Arc<TrackMeterTimeline>,
        last_used: Instant,
    },
}

const MAX_CACHED_METER_TIMELINES: usize = 2;

/// Central playback & device coordinator for Resonance Core.
#[derive(Clone)]
pub struct PlaybackManager {
    inner: Arc<RwLock<PlaybackInner>>,
    stream_base_url: Arc<RwLock<String>>,
    policy: BitPerfectPolicy,
    events: broadcast::Sender<ServerEvent>,
    remote_fetcher: Option<Arc<dyn RemoteAudioFetcher>>,
    dsp_pipeline: Option<Arc<dyn AudioDspPipeline>>,
    telemetry_sink: Option<Arc<dyn PlaybackTelemetrySink>>,
    autoplay_recommender: Option<Arc<dyn AutoplayRecommender>>,
    meter_timelines: Arc<Mutex<HashMap<String, MeterTimelineEntry>>>,
    group_mutation_lock: Arc<Mutex<()>>,
}

struct PlaybackInner {
    devices: HashMap<String, DiscoveredDevice>,
    zones: HashMap<String, ManagedZone>,
}

impl PlaybackManager {
    pub fn new(
        stream_base_url: String,
        policy: BitPerfectPolicy,
        events: broadcast::Sender<ServerEvent>,
    ) -> Self {
        Self {
            inner: Arc::new(RwLock::new(PlaybackInner {
                devices: HashMap::new(),
                zones: HashMap::new(),
            })),
            stream_base_url: Arc::new(RwLock::new(stream_base_url)),
            policy,
            events,
            remote_fetcher: None,
            dsp_pipeline: None,
            telemetry_sink: None,
            autoplay_recommender: None,
            meter_timelines: Arc::new(Mutex::new(HashMap::new())),
            group_mutation_lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn with_remote_fetcher(mut self, fetcher: Arc<dyn RemoteAudioFetcher>) -> Self {
        self.remote_fetcher = Some(fetcher);
        self
    }

    pub fn with_dsp_pipeline(mut self, dsp: Arc<dyn AudioDspPipeline>) -> Self {
        self.dsp_pipeline = Some(dsp);
        self
    }

    pub fn with_telemetry_sink(mut self, sink: Arc<dyn PlaybackTelemetrySink>) -> Self {
        self.telemetry_sink = Some(sink);
        self
    }

    pub fn with_autoplay_recommender(mut self, recommender: Arc<dyn AutoplayRecommender>) -> Self {
        self.autoplay_recommender = Some(recommender);
        self
    }

    async fn flush_play_session(&self, zone_id: &str, natural_finish: bool) {
        let session = {
            let mut guard = self.inner.write().await;
            guard
                .zones
                .get_mut(zone_id)
                .and_then(|mz| mz.active_session.take())
        };
        let Some(session) = session else {
            return;
        };
        let Some(ref sink) = self.telemetry_sink else {
            return;
        };

        let ended_at = Utc::now().timestamp();
        let wall_ms = session.started_instant.elapsed().as_millis() as u64;
        let dur = session.track_duration_ms;
        let listened_ms = if natural_finish {
            dur.max(session.max_position_ms)
        } else {
            let approx = if dur > 0 { wall_ms.min(dur) } else { wall_ms };
            session.max_position_ms.max(approx)
        };

        if !natural_finish && listened_ms < 2_000 {
            return;
        }

        let complete_threshold = if dur >= 45_000 {
            ((dur as f64 * 0.70) as u64).clamp(30_000, 240_000)
        } else {
            (dur * 7) / 10
        };
        let completed = natural_finish || (dur > 0 && listened_ms >= complete_threshold);
        let skip_cap = (dur / 4).clamp(5_000, 30_000);
        let skipped_early = !completed && listened_ms >= 2_000 && (dur == 0 || listened_ms < skip_cap);

        let record = PlaySessionRecord {
            track_id: session.track_id,
            zone_id: zone_id.to_string(),
            started_at: session.started_at,
            ended_at,
            listened_ms,
            track_duration_ms: dur,
            completed,
            skipped_early,
            explicit_start: session.explicit_start,
        };
        let sink = Arc::clone(sink);
        tokio::spawn(async move {
            sink.record_play_session(record).await;
        });
    }

    pub async fn set_stream_base_url(&self, base_url: String) {
        *self.stream_base_url.write().await = base_url;
    }

    /// Discover local direct-hardware DACs (ALSA `hw:X,Y`) and register them as zones.
    pub async fn refresh_local_devices(&self) -> Vec<DiscoveredDevice> {
        let hw_devices = tokio::task::spawn_blocking(enumerate_local_hardware_devices)
            .await
            .unwrap_or_default();

        let live_ids: std::collections::HashSet<String> =
            hw_devices.iter().map(|d| d.id.clone()).collect();

        // Prune unplugged local DACs so their audio worker threads shut down cleanly.
        {
            let mut guard = self.inner.write().await;
            let stale_local_ids: Vec<String> = guard
                .zones
                .iter()
                .filter(|(id, mz)| {
                    mz.zone.kind == ZoneKind::LocalOutput && !live_ids.contains(*id)
                })
                .map(|(id, _)| id.clone())
                .collect();
            for stale_id in stale_local_ids {
                guard.zones.remove(&stale_id);
                guard.devices.remove(&stale_id);
            }
        }

        let mut added = Vec::new();
        for hw in hw_devices {
            let discovery_method = match hw.renderer_kind {
                RendererKind::LocalAlsa => "alsa-hardware",
                RendererKind::LocalCoreAudio => "coreaudio-hardware",
                RendererKind::LocalWasapi => "wasapi-hardware",
                _ => "local-hardware",
            };
            let discovered = DiscoveredDevice {
                id: hw.id.clone(),
                name: hw.name.clone(),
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

            let already_registered = {
                let guard = self.inner.read().await;
                guard.zones.contains_key(&hw.id)
            };
            if already_registered {
                let mut guard = self.inner.write().await;
                guard.devices.insert(discovered.id.clone(), discovered.clone());
                if let Some(mz) = guard.zones.get_mut(&discovered.id) {
                    mz.zone.name = discovered.name.clone();
                    mz.zone.capabilities = discovered.capabilities.clone();
                }
                added.push(discovered);
                continue;
            }

            let zone_dsp = self
                .dsp_pipeline
                .as_ref()
                .and_then(|d| d.for_zone(&hw.id))
                .or_else(|| self.dsp_pipeline.clone());
            let renderer: Arc<dyn Renderer> = Arc::new(LocalHardwareRenderer::new(
                hw,
                self.remote_fetcher.clone(),
                zone_dsp,
            ));
            self.register_device_and_zone(discovered.clone(), renderer, ZoneKind::LocalOutput)
                .await;
            added.push(discovered);
        }

        added
    }

    /// Start the SlimProto (Squeezelite) control server so Eversolo, WiiM, Volumio,
    /// piCorePlayer, Moode, and Holo Audio Red players connect automatically over TCP/UDP 3483.
    pub async fn start_slimproto_server(
        &self,
        bind_addr: &str,
        http_port: u16,
        enable_udp_discovery: bool,
    ) -> Result<SlimProtoServer> {
        let (server, mut events_rx) =
            SlimProtoServer::start(bind_addr, http_port, enable_udp_discovery).await?;
        let manager = self.clone();
        tokio::spawn(async move {
            while let Some(ev) = events_rx.recv().await {
                match ev {
                    SlimProtoEvent::PlayerConnected { device, renderer } => {
                        let r: Arc<dyn Renderer> = renderer;
                        manager
                            .register_device_and_zone(*device, r, ZoneKind::SingleRenderer)
                            .await;
                    }
                    SlimProtoEvent::PlayerDisconnected { device_id } => {
                        let mut guard = manager.inner.write().await;
                        if let Some(mz) = guard.zones.get_mut(&device_id) {
                            mz.offline_since.get_or_insert_with(Instant::now);
                        }
                        if let Some(dev) = guard.devices.get_mut(&device_id) {
                            dev.status = DeviceStatus::Offline;
                            let updated = dev.clone();
                            drop(guard);
                            let _ = manager
                                .events
                                .send(ServerEvent::DeviceUpdated { device: updated });
                        }
                    }
                }
            }
        });
        Ok(server)
    }

    /// Run a full LAN discovery sweep across all enabled open playback protocols
    /// (UPnP/DLNA, OpenHome, Sonos, Google Cast, AirPlay 1 RAOP, MPD Direct, and Resonance Bridge).
    pub async fn discover_network_devices(&self, timeout: Duration) -> Result<Vec<DiscoveredDevice>> {
        self.discover_network_devices_with_config(timeout, &ProtocolsConfig::default())
            .await
    }

    /// Run a LAN discovery sweep for core open protocols filtered by the server's [`ProtocolsConfig`].
    pub async fn discover_network_devices_with_config(
        &self,
        timeout: Duration,
        protocols: &ProtocolsConfig,
    ) -> Result<Vec<DiscoveredDevice>> {
        let run_ssdp = protocols.enable_upnp || protocols.enable_openhome;
        let run_mpd = protocols.enable_mpd;
        let run_bridge = protocols.enable_resonance_bridge;
        let run_volumio_mdns = run_ssdp || run_mpd;

        let (ssdp_res, mpd_devs, bridge_devs, volumio_mdns) = tokio::join!(
            async {
                if run_ssdp {
                    discover_ssdp_devices(timeout).await.unwrap_or_default()
                } else {
                    Vec::new()
                }
            },
            async {
                if run_mpd {
                    discover_mpd_devices(timeout).await
                } else {
                    Vec::new()
                }
            },
            async {
                if run_bridge {
                    discover_bridge_devices(timeout).await
                } else {
                    Vec::new()
                }
            },
            async {
                if run_volumio_mdns {
                    discover_mdns_services(
                        &["_Volumio._tcp.local", "_Volumio5._tcp.local"],
                        timeout,
                    )
                    .await
                } else {
                    Vec::new()
                }
            }
        );

        let mut found = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();

        for dev in ssdp_res {
            let allowed = match dev.renderer_kind {
                RendererKind::UpnpAv => protocols.enable_upnp,
                RendererKind::OpenHome => protocols.enable_openhome,
                _ => true,
            };
            if !allowed {
                continue;
            }
            if let Ok(renderer) = build_network_renderer(dev.clone()) {
                seen_ids.insert(dev.id.clone());
                self.register_device_and_zone(dev.clone(), renderer, ZoneKind::SingleRenderer)
                    .await;
                found.push(dev);
            }
        }

        for dev in mpd_devs {
            if let Ok(renderer) = build_network_renderer(dev.clone()) {
                seen_ids.insert(dev.id.clone());
                self.register_device_and_zone(dev.clone(), renderer, ZoneKind::SingleRenderer)
                    .await;
                found.push(dev);
            }
        }

        for (dev, remote_id, client) in bridge_devs {
            let zone_dsp = self.zone_dsp_pipeline(&dev.id);
            let renderer: Arc<dyn Renderer> = Arc::new(RaspBridgeRenderer::new(
                dev.clone(),
                remote_id,
                client,
                self.remote_fetcher.clone(),
                zone_dsp,
            ));
            seen_ids.insert(dev.id.clone());
            self.register_device_and_zone(dev.clone(), renderer, ZoneKind::SingleRenderer)
                .await;
            found.push(dev);
        }

        let existing_devices: Vec<DiscoveredDevice> = {
            let guard = self.inner.read().await;
            guard.devices.values().cloned().collect()
        };
        let volumio_candidates = extract_volumio_mdns_candidates(&volumio_mdns);
        let profiles = build_discovered_host_profiles(&existing_devices, &volumio_candidates);
        if !profiles.is_empty() {
            let extra = self
                .probe_host_profiles(profiles, &mut seen_ids, protocols)
                .await;
            found.extend(extra);
        }

        // Health-check idle, ungrouped ephemeral GUI client bridges (`bridge:rb-client-*`) that
        // have not been seen recently so disconnected desktop sessions are marked offline and pruned.
        let stale_ephemeral: Vec<(String, Arc<dyn Renderer>)> = {
            let guard = self.inner.read().await;
            guard
                .zones
                .iter()
                .filter(|(id, mz)| {
                    id.starts_with("bridge:rb-client-")
                        && mz.zone.member_of_group_id.is_none()
                        && matches!(
                            mz.zone.state.status,
                            PlaybackStatus::Stopped | PlaybackStatus::Error
                        )
                        && mz.last_seen_at.elapsed() >= EPHEMERAL_BRIDGE_PROBE_AGE
                })
                .map(|(id, mz)| (id.clone(), Arc::clone(&mz.renderer)))
                .collect()
        };
        for (zid, renderer) in stale_ephemeral {
            let alive = tokio::time::timeout(Duration::from_secs(1), renderer.poll_state())
                .await
                .is_ok_and(|r| r.is_ok());
            let mut guard = self.inner.write().await;
            if alive {
                if let Some(mz) = guard.zones.get_mut(&zid) {
                    mz.last_seen_at = Instant::now();
                    mz.offline_since = None;
                }
            } else {
                if let Some(mz) = guard.zones.get_mut(&zid) {
                    mz.offline_since.get_or_insert_with(Instant::now);
                }
                if let Some(dev) = guard.devices.get_mut(&zid) {
                    dev.status = DeviceStatus::Offline;
                }
            }
        }

        let _ = self.prune_stale_offline_zones(DEFAULT_OFFLINE_ZONE_TTL).await;

        Ok(found)
    }

    /// Cross-probe LAN host IPs from `seed_devices` (such as plugin-discovered AirPlay, Sonos,
    /// or Chromecast renderers) for any additional enabled open protocols (OpenHome, UPnP/DLNA,
    /// MPD Direct, and Resonance Bridge).
    pub async fn probe_hosts_for_additional_protocols(
        &self,
        seed_devices: &[DiscoveredDevice],
        protocols: &ProtocolsConfig,
    ) -> Vec<DiscoveredDevice> {
        let seed_ips: HashSet<IpAddr> = seed_devices
            .iter()
            .filter(|d| !is_ephemeral_client_bridge_device(d))
            .filter_map(|d| extract_lan_probe_ip(&d.address))
            .collect();
        if seed_ips.is_empty() {
            return Vec::new();
        }

        let (existing_devices, mut seen_ids) = {
            let guard = self.inner.read().await;
            let devs: Vec<DiscoveredDevice> = guard.devices.values().cloned().collect();
            let ids: HashSet<String> = guard.devices.keys().cloned().collect();
            (devs, ids)
        };
        let mut all_profiles = build_discovered_host_profiles(&existing_devices, &[]);
        all_profiles.retain(|ip, _| seed_ips.contains(ip));
        if all_profiles.is_empty() {
            return Vec::new();
        }

        self.probe_host_profiles(all_profiles, &mut seen_ids, protocols)
            .await
    }

    async fn probe_host_profiles(
        &self,
        profiles: HashMap<IpAddr, DiscoveredHostProfile>,
        seen_ids: &mut HashSet<String>,
        protocols: &ProtocolsConfig,
    ) -> Vec<DiscoveredDevice> {
        let ssdp_targets: Vec<IpAddr> = profiles
            .values()
            .filter(|p| {
                (protocols.enable_openhome && !p.has_openhome)
                    || (protocols.enable_upnp && !p.has_upnp)
            })
            .map(|p| p.ip)
            .collect();

        let mpd_targets: Vec<DiscoveredHostProfile> = if protocols.enable_mpd {
            profiles
                .values()
                .filter(|p| !p.has_mpd)
                .cloned()
                .collect()
        } else {
            Vec::new()
        };

        let bridge_targets: Vec<IpAddr> = if protocols.enable_resonance_bridge {
            profiles
                .values()
                .filter(|p| !p.has_bridge)
                .map(|p| p.ip)
                .collect()
        } else {
            Vec::new()
        };

        let (unicast_ssdp_devs, mpd_probed, bridge_probed) = tokio::join!(
            async {
                if ssdp_targets.is_empty() {
                    Vec::new()
                } else {
                    discover_ssdp_devices_unicast(&ssdp_targets, Duration::from_millis(1800))
                        .await
                        .unwrap_or_default()
                }
            },
            probe_mpd_hosts(&mpd_targets),
            probe_bridge_hosts(&bridge_targets),
        );

        let mut found = Vec::new();
        let mut ssdp_found_ips: HashSet<IpAddr> = HashSet::new();

        for dev in unicast_ssdp_devs {
            let allowed = match dev.renderer_kind {
                RendererKind::UpnpAv => protocols.enable_upnp,
                RendererKind::OpenHome => protocols.enable_openhome,
                _ => false,
            };
            if !allowed {
                continue;
            }
            if let Some(ip) = extract_lan_probe_ip(&dev.address) {
                ssdp_found_ips.insert(ip);
            }
            if seen_ids.insert(dev.id.clone())
                && let Ok(renderer) = build_network_renderer(dev.clone())
            {
                info!(
                    device = %dev.name,
                    kind = ?dev.renderer_kind,
                    address = %dev.address,
                    method = %dev.discovery_method,
                    "discovered additional protocol via unicast SSDP"
                );
                self.register_device_and_zone(dev.clone(), renderer, ZoneKind::SingleRenderer)
                    .await;
                found.push(dev);
            }
        }

        // Fall back to direct HTTP /description.xml checks for hosts that did not answer UDP 1900
        // unicast SSDP and still have neither OpenHome nor UPnP/AV.
        let http_fallback_ips: Vec<IpAddr> = ssdp_targets
            .into_iter()
            .filter(|ip| {
                !ssdp_found_ips.contains(ip)
                    && profiles
                        .get(ip)
                        .is_some_and(|p| !p.has_openhome && !p.has_upnp)
            })
            .collect();
        if !http_fallback_ips.is_empty() {
            let http_devs = probe_http_upnp_fallback_hosts(&http_fallback_ips, protocols).await;
            for dev in http_devs {
                if seen_ids.insert(dev.id.clone())
                    && let Ok(renderer) = build_network_renderer(dev.clone())
                {
                    info!(
                        device = %dev.name,
                        kind = ?dev.renderer_kind,
                        address = %dev.address,
                        method = %dev.discovery_method,
                        "discovered additional UPnP/OpenHome protocol via HTTP probe"
                    );
                    self.register_device_and_zone(dev.clone(), renderer, ZoneKind::SingleRenderer)
                        .await;
                    found.push(dev);
                }
            }
        }

        for dev in mpd_probed {
            if seen_ids.insert(dev.id.clone())
                && let Ok(renderer) = build_network_renderer(dev.clone())
            {
                info!(
                    device = %dev.name,
                    kind = ?dev.renderer_kind,
                    address = %dev.address,
                    method = %dev.discovery_method,
                    "discovered additional MPD protocol on LAN host"
                );
                self.register_device_and_zone(dev.clone(), renderer, ZoneKind::SingleRenderer)
                    .await;
                found.push(dev);
            }
        }

        for (dev, remote_id, client) in bridge_probed {
            if seen_ids.insert(dev.id.clone()) {
                let zone_dsp = self.zone_dsp_pipeline(&dev.id);
                let renderer: Arc<dyn Renderer> = Arc::new(RaspBridgeRenderer::new(
                    dev.clone(),
                    remote_id,
                    client,
                    self.remote_fetcher.clone(),
                    zone_dsp,
                ));
                info!(
                    device = %dev.name,
                    kind = ?dev.renderer_kind,
                    address = %dev.address,
                    method = %dev.discovery_method,
                    "discovered additional Resonance Bridge on LAN host"
                );
                self.register_device_and_zone(dev.clone(), renderer, ZoneKind::SingleRenderer)
                    .await;
                found.push(dev);
            }
        }

        found
    }

    /// Manually inspect and register an open-protocol LAN renderer by URI:
    /// - `mpd://host:6600` (or `mpd://:password@host:6600`)
    /// - `bridge://host:8766` (or `bridge://token@host:8766`)
    /// - `http://.../description.xml` (UPnP / OpenHome XML or Resonance Bridge HTTP base)
    pub async fn add_manual_device(&self, target: &str) -> Result<DiscoveredDevice> {
        let trimmed = target.trim();
        let parsed = Url::parse(trimmed).map_err(|e| {
            ResonanceError::InvalidArgument(format!("invalid device URI '{trimmed}': {e}"))
        })?;

        match parsed.scheme() {
            "mpd" => {
                let host = parsed
                    .host_str()
                    .ok_or_else(|| ResonanceError::InvalidArgument("MPD URI missing host".into()))?;
                let port = parsed.port().unwrap_or(6600);
                let password = parsed.password();
                let dev = inspect_mpd_endpoint(host, port, password, None, "manual-mpd").await?;
                let renderer: Arc<dyn Renderer> = Arc::new(MpdRenderer::new(
                    dev.clone(),
                    host.to_string(),
                    port,
                    password.map(str::to_string),
                ));
                self.register_device_and_zone(dev.clone(), renderer, ZoneKind::SingleRenderer)
                    .await;
                Ok(dev)
            }
            "bridge" => {
                let host = parsed.host_str().ok_or_else(|| {
                    ResonanceError::InvalidArgument("Bridge URI missing host".into())
                })?;
                let port = parsed.port().unwrap_or(8766);
                let token = if !parsed.username().is_empty() {
                    Some(parsed.username().to_string())
                } else {
                    parsed.password().map(str::to_string)
                };
                let base_url = format!("http://{host}:{port}");
                let entries = inspect_bridge_endpoint(&base_url, token, "manual-bridge").await?;
                let first = entries
                    .first()
                    .map(|(d, _, _)| d.clone())
                    .ok_or_else(|| ResonanceError::Protocol {
                        protocol: "ResonanceBridge".into(),
                        message: format!("Resonance Bridge at {base_url} exposed no audio devices"),
                    })?;
                for (dev, remote_id, client) in entries {
                    let zone_dsp = self.zone_dsp_pipeline(&dev.id);
                    let renderer: Arc<dyn Renderer> = Arc::new(RaspBridgeRenderer::new(
                        dev.clone(),
                        remote_id,
                        client,
                        self.remote_fetcher.clone(),
                        zone_dsp,
                    ));
                    self.register_device_and_zone(dev, renderer, ZoneKind::SingleRenderer)
                        .await;
                }
                Ok(first)
            }
            _ => {
                let client = Client::builder()
                    .timeout(Duration::from_secs(5))
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .unwrap_or_default();
                if let Ok(Some(dev)) =
                    inspect_device_description_url(&client, trimmed, "manual").await
                {
                    let renderer = build_network_renderer(dev.clone())?;
                    self.register_device_and_zone(dev.clone(), renderer, ZoneKind::SingleRenderer)
                        .await;
                    return Ok(dev);
                }
                // Fall back to probing a Resonance Bridge HTTP endpoint directly
                if let Ok(entries) = inspect_bridge_endpoint(trimmed, None, "manual-bridge").await
                    && let Some(first) = entries.first().map(|(d, _, _)| d.clone())
                {
                    for (dev, remote_id, client) in entries {
                        let zone_dsp = self.zone_dsp_pipeline(&dev.id);
                        let renderer: Arc<dyn Renderer> = Arc::new(RaspBridgeRenderer::new(
                            dev.clone(),
                            remote_id,
                            client,
                            self.remote_fetcher.clone(),
                            zone_dsp,
                        ));
                        self.register_device_and_zone(dev, renderer, ZoneKind::SingleRenderer)
                            .await;
                    }
                    return Ok(first);
                }
                Err(ResonanceError::Protocol {
                    protocol: "NetworkRenderer".into(),
                    message: format!(
                        "URL '{trimmed}' is not a supported open-protocol UPnP/OpenHome/Bridge/MPD audio renderer (for Sonos, Chromecast, or AirPlay, install the official plugin in Settings -> Plugins)"
                    ),
                })
            }
        }
    }

    /// Register a custom renderer & device directly (used by plugins, tests, and virtual reference DACs).
    pub async fn register_custom_device_and_zone(
        &self,
        device: DiscoveredDevice,
        renderer: Arc<dyn Renderer>,
        zone_kind: ZoneKind,
    ) {
        self.register_device_and_zone(device, renderer, zone_kind)
            .await;
    }

    /// Remove all devices and zones belonging to a disabled or uninstalled renderer plugin.
    pub async fn remove_plugin_devices(&self, plugin_id: &str) {
        let prefix = format!("plugin:{plugin_id}:");
        let removed_ids: Vec<String> = {
            let mut guard = self.inner.write().await;
            let ids: Vec<String> = guard
                .devices
                .keys()
                .filter(|id| id.starts_with(&prefix))
                .cloned()
                .collect();
            for id in &ids {
                guard.devices.remove(id);
                guard.zones.remove(id);
            }
            ids
        };
        for id in removed_ids {
            let _ = self.events.send(ServerEvent::DeviceLost { device_id: id });
        }
    }

    /// Remove stale offline single-renderer zones (including disconnected ephemeral client bridges)
    /// that are not playing and not members of a group once they exceed `max_offline_age` or the
    /// bounded offline zone cap (`MAX_STALE_OFFLINE_ZONES`).
    pub async fn prune_stale_offline_zones(&self, max_offline_age: Duration) -> usize {
        let removed_ids: Vec<String> = {
            let mut guard = self.inner.write().await;
            let mut expired: Vec<String> = Vec::new();
            let mut remaining_offline: Vec<(String, Instant)> = Vec::new();

            for (id, mz) in &guard.zones {
                if mz.zone.kind != ZoneKind::SingleRenderer
                    || mz.zone.member_of_group_id.is_some()
                    || !matches!(
                        mz.zone.state.status,
                        PlaybackStatus::Stopped | PlaybackStatus::Error
                    )
                {
                    continue;
                }
                let Some(since) = mz.offline_since else {
                    continue;
                };
                if since.elapsed() >= max_offline_age {
                    expired.push(id.clone());
                } else {
                    remaining_offline.push((id.clone(), since));
                }
            }

            if remaining_offline.len() > MAX_STALE_OFFLINE_ZONES {
                remaining_offline.sort_by_key(|(_, since)| *since);
                let excess = remaining_offline.len() - MAX_STALE_OFFLINE_ZONES;
                for (id, _) in remaining_offline.into_iter().take(excess) {
                    expired.push(id);
                }
            }

            for id in &expired {
                guard.zones.remove(id);
                guard.devices.remove(id);
            }
            expired
        };

        let count = removed_ids.len();
        for id in removed_ids {
            let _ = self.events.send(ServerEvent::DeviceLost { device_id: id });
        }
        count
    }

    async fn register_device_and_zone(
        &self,
        device: DiscoveredDevice,
        renderer: Arc<dyn Renderer>,
        zone_kind: ZoneKind,
    ) {
        let mut guard = self.inner.write().await;
        let prev_device = guard.devices.get(&device.id).cloned();
        let is_new = prev_device.is_none();
        guard.devices.insert(device.id.clone(), device.clone());
        let now = Instant::now();

        if let Some(existing) = guard.zones.get_mut(&device.id) {
            let should_preserve_renderer = prev_device.as_ref().is_some_and(|prev| {
                prev.status == DeviceStatus::Online
                    && device.status == DeviceStatus::Online
                    && device.renderer_kind != RendererKind::SlimProto
                    && same_renderer_endpoints(prev, &device)
            });
            if !should_preserve_renderer {
                existing.renderer = renderer;
                existing.companion_mpd = None;
                existing.companion_miss_streak = 0;
                existing.reset_acoustic_clock(now, 0, false);
            }
            existing.zone.name = device.name.clone();
            existing.zone.capabilities = device.capabilities.clone();
            existing.last_seen_at = now;
            if device.status == DeviceStatus::Online {
                existing.offline_since = None;
            } else {
                existing.offline_since.get_or_insert(now);
            }
        } else {
            let queue_ownership = match device.renderer_kind {
                RendererKind::OpenHome => QueueOwnership::Hybrid,
                _ => QueueOwnership::ServerOwned,
            };
            let zone = Zone {
                id: device.id.clone(),
                name: device.name.clone(),
                kind: zone_kind,
                device_id: device.id.clone(),
                renderer_kind: device.renderer_kind,
                queue_ownership,
                bit_perfect_policy: self.policy.clone(),
                capabilities: device.capabilities.clone(),
                state: PlaybackState::default(),
                queue_len: 0,
                group: None,
                member_of_group_id: None,
            };
            let res_ms = renderer.position_resolution_ms();
            guard.zones.insert(
                device.id.clone(),
                ManagedZone {
                    zone,
                    queue: Vec::new(),
                    renderer,
                    group_renderer: None,
                    active_session: None,
                    active_net_dsp: None,
                    preloaded_next: None,
                    position_anchor_ms: 0,
                    position_anchor_at: now,
                    acoustic_clock: sync::PlaybackClockEstimator::new(res_ms),
                    companion_mpd: None,
                    companion_miss_streak: 0,
                    active_stream_urls: Vec::new(),
                    renderer_buffering: false,
                    observed_playing_for_gen: false,
                    stopped_since: None,
                    startup_recovery_attempted: false,
                    last_polled_raw_pos_ms: None,
                    playback_origin_started_at: now,
                    playback_origin_base_ms: 0,
                    expect_startup_delay: false,
                    learned_startup_delay_ms: None,
                    recorded_startup_for_gen: 0,
                    last_meter_poll_at: std::sync::Mutex::new(None),
                    op_lock: Arc::new(tokio::sync::Mutex::new(())),
                    transition_gen: 0,
                    loading_track: false,
                    auto_advancing: false,
                    autoplay_fetching: false,
                    autoplay_session: AutoplaySessionState::default(),
                    seek_settle: None,
                    last_previous_restart_at: None,
                    last_seen_at: now,
                    offline_since: (device.status != DeviceStatus::Online).then_some(now),
                },
            );
        }

        drop(guard);

        let _ = self.events.send(if is_new {
            ServerEvent::DeviceDiscovered { device }
        } else {
            ServerEvent::DeviceUpdated { device }
        });
    }

    // -------------------------------------------------------------------------
    // Synchronized Multi-Zone Grouping
    // -------------------------------------------------------------------------

    /// Create a new millisecond-synchronized multi-zone group from 2 or more existing zones.
    pub async fn create_zone_group(&self, req: CreateZoneGroupRequest) -> Result<Zone> {
        self.create_zone_group_with_id(None, req).await
    }

    /// Create (or restore from DB) a synchronized multi-zone group with an optional fixed ID.
    pub async fn create_zone_group_with_id(
        &self,
        explicit_id: Option<String>,
        mut req: CreateZoneGroupRequest,
    ) -> Result<Zone> {
        req.validate()?;
        let _group_guard = self.group_mutation_lock.lock().await;

        let group_id = explicit_id
            .unwrap_or_else(|| format!("group-{}", &Uuid::new_v4().simple().to_string()[..10]));

        // Validate every member exists, is not itself a group, and is not already in another group
        let member_entries: Vec<GroupMemberEntry> = {
            let guard = self.inner.read().await;
            if guard.zones.contains_key(&group_id) {
                return Err(ResonanceError::InvalidArgument(format!(
                    "zone group '{group_id}' already exists"
                )));
            }

            let mut entries = Vec::with_capacity(req.member_zone_ids.len());
            for zid in &req.member_zone_ids {
                let mz = guard
                    .zones
                    .get(zid)
                    .ok_or_else(|| ResonanceError::ZoneNotFound(zid.clone()))?;
                if mz.zone.kind == ZoneKind::GroupedRenderers {
                    return Err(ResonanceError::InvalidArgument(format!(
                        "cannot nest grouped zone '{}' inside another group",
                        mz.zone.name
                    )));
                }
                if let Some(ref existing_gid) = mz.zone.member_of_group_id {
                    return Err(ResonanceError::InvalidArgument(format!(
                        "zone '{}' is already grouped in '{existing_gid}'; ungroup it first",
                        mz.zone.name
                    )));
                }
                let offset_ms = req
                    .member_offsets_ms
                    .get(zid)
                    .copied()
                    .unwrap_or(0)
                    .clamp(-MAX_SYNC_OFFSET_MS, MAX_SYNC_OFFSET_MS);
                entries.push(GroupMemberEntry {
                    zone_id: mz.zone.id.clone(),
                    name: mz.zone.name.clone(),
                    renderer: Arc::clone(&mz.renderer),
                    sync_offset_ms: offset_ms,
                    measured_rtt_ms: 0,
                    measured_drift_ms: 0,
                    status: PlaybackStatus::Stopped,
                });
            }
            entries
        };

        // Validate strict hardware sync-domain compatibility before stopping any member zone.
        validate_group_sync_domain(&member_entries)?;

        // Stop any independent playback on member zones before handing control to the group
        for m in &member_entries {
            let _ = m.renderer.stop().await;
        }

        let group_renderer = Arc::new(ZoneGroupRenderer::new_with_services(
            group_id.clone(),
            req.name.clone(),
            member_entries,
            self.remote_fetcher.clone(),
            self.dsp_pipeline.clone(),
        )?);
        let group_info = group_renderer.group_info().await;
        let capabilities = group_renderer.current_capabilities().await;
        let primary_kind = group_info
            .members
            .first()
            .map(|m| m.renderer_kind)
            .unwrap_or(RendererKind::LocalAlsa);

        let group_zone = Zone {
            id: group_id.clone(),
            name: req.name,
            kind: ZoneKind::GroupedRenderers,
            device_id: group_id.clone(),
            renderer_kind: primary_kind,
            queue_ownership: QueueOwnership::ServerOwned,
            bit_perfect_policy: self.policy.clone(),
            capabilities,
            state: PlaybackState::default(),
            queue_len: 0,
            group: Some(group_info),
            member_of_group_id: None,
        };

        {
            let mut guard = self.inner.write().await;
            if guard.zones.contains_key(&group_id) {
                return Err(ResonanceError::InvalidArgument(format!(
                    "zone group '{group_id}' already exists"
                )));
            }
            for zid in &req.member_zone_ids {
                let mz = guard
                    .zones
                    .get(zid)
                    .ok_or_else(|| ResonanceError::ZoneNotFound(zid.clone()))?;
                if mz.zone.kind == ZoneKind::GroupedRenderers {
                    return Err(ResonanceError::InvalidArgument(format!(
                        "cannot nest grouped zone '{}' inside another group",
                        mz.zone.name
                    )));
                }
                if let Some(ref existing_gid) = mz.zone.member_of_group_id {
                    return Err(ResonanceError::InvalidArgument(format!(
                        "zone '{}' is already grouped in '{existing_gid}'; ungroup it first",
                        mz.zone.name
                    )));
                }
            }
            let now = Instant::now();
            for zid in &req.member_zone_ids {
                if let Some(mz) = guard.zones.get_mut(zid) {
                    mz.zone.member_of_group_id = Some(group_id.clone());
                    mz.zone.state.status = PlaybackStatus::Stopped;
                    mz.zone.state.position_ms = 0;
                    mz.active_net_dsp = None;
                    mz.preloaded_next = None;
                    mz.position_anchor_ms = 0;
                    mz.position_anchor_at = now;
                    mz.active_stream_urls.clear();
                    mz.observed_playing_for_gen = false;
                    mz.stopped_since = None;
                    mz.startup_recovery_attempted = false;
                    mz.reset_acoustic_clock(now, 0, false);
                }
            }
            let group_res_ms = group_renderer.position_resolution_ms();
            guard.zones.insert(
                group_id.clone(),
                ManagedZone {
                    zone: group_zone.clone(),
                    queue: Vec::new(),
                    renderer: Arc::clone(&group_renderer) as Arc<dyn Renderer>,
                    group_renderer: Some(group_renderer),
                    active_session: None,
                    active_net_dsp: None,
                    preloaded_next: None,
                    position_anchor_ms: 0,
                    position_anchor_at: now,
                    acoustic_clock: sync::PlaybackClockEstimator::new(group_res_ms),
                    companion_mpd: None,
                    companion_miss_streak: 0,
                    active_stream_urls: Vec::new(),
                    renderer_buffering: false,
                    observed_playing_for_gen: false,
                    stopped_since: None,
                    startup_recovery_attempted: false,
                    last_polled_raw_pos_ms: None,
                    playback_origin_started_at: now,
                    playback_origin_base_ms: 0,
                    expect_startup_delay: false,
                    learned_startup_delay_ms: None,
                    recorded_startup_for_gen: 0,
                    last_meter_poll_at: std::sync::Mutex::new(None),
                    op_lock: Arc::new(tokio::sync::Mutex::new(())),
                    transition_gen: 0,
                    loading_track: false,
                    auto_advancing: false,
                    autoplay_fetching: false,
                    autoplay_session: AutoplaySessionState::default(),
                    seek_settle: None,
                    last_previous_restart_at: None,
                    last_seen_at: now,
                    offline_since: None,
                },
            );
        }

        info!(
            group_id = %group_zone.id,
            name = %group_zone.name,
            members = req.member_zone_ids.len(),
            "created synchronized multi-zone group"
        );
        let _ = self.events.send(ServerEvent::ZoneGroupCreated {
            zone: group_zone.clone(),
        });

        Ok(group_zone)
    }

    /// Update a zone group's name, member zones, and/or per-member millisecond sync offsets.
    pub async fn update_zone_group(
        &self,
        group_id: &str,
        req: UpdateZoneGroupRequest,
    ) -> Result<Zone> {
        let _group_guard = self.group_mutation_lock.lock().await;
        let (group_renderer, op_lock) = {
            let guard = self.inner.read().await;
            let mz = guard
                .zones
                .get(group_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(group_id.to_string()))?;
            let gr = mz.group_renderer.clone().ok_or_else(|| {
                ResonanceError::InvalidArgument(format!("zone '{group_id}' is not a grouped zone"))
            })?;
            (gr, Arc::clone(&mz.op_lock))
        };
        let _op_guard = op_lock.lock().await;

        if let Some(new_name) = req.name {
            let trimmed = new_name.trim().to_string();
            if trimmed.is_empty() {
                return Err(ResonanceError::InvalidArgument(
                    "zone group name cannot be empty".into(),
                ));
            }
            group_renderer.set_name(trimmed.clone()).await;
            let mut guard = self.inner.write().await;
            if let Some(mz) = guard.zones.get_mut(group_id) {
                mz.zone.name = trimmed;
            }
        }

        if let Some(mut new_member_ids) = req.member_zone_ids {
            let mut seen = std::collections::HashSet::new();
            new_member_ids.retain(|id| !id.trim().is_empty() && seen.insert(id.clone()));
            if new_member_ids.len() < 2 {
                return Err(ResonanceError::InvalidArgument(
                    "a synchronized zone group requires at least 2 distinct member zones".into(),
                ));
            }

            let old_member_ids = group_renderer.member_zone_ids().await;
            let existing_offsets: HashMap<String, i32> =
                group_renderer.member_offsets().await.into_iter().collect();

            let entries: Vec<GroupMemberEntry> = {
                let guard = self.inner.read().await;
                if !guard.zones.contains_key(group_id) {
                    return Err(ResonanceError::ZoneNotFound(group_id.to_string()));
                }
                let mut list = Vec::with_capacity(new_member_ids.len());
                for zid in &new_member_ids {
                    let mz = guard
                        .zones
                        .get(zid)
                        .ok_or_else(|| ResonanceError::ZoneNotFound(zid.clone()))?;
                    if mz.zone.kind == ZoneKind::GroupedRenderers {
                        return Err(ResonanceError::InvalidArgument(
                            "cannot nest grouped zones".into(),
                        ));
                    }
                    if let Some(ref existing_gid) = mz.zone.member_of_group_id
                        && existing_gid != group_id
                    {
                        return Err(ResonanceError::InvalidArgument(format!(
                            "zone '{}' is already in another group '{existing_gid}'",
                            mz.zone.name
                        )));
                    }
                    let offset_ms = req
                        .member_offsets_ms
                        .as_ref()
                        .and_then(|m| m.get(zid).copied())
                        .or_else(|| existing_offsets.get(zid).copied())
                        .unwrap_or(0)
                        .clamp(-MAX_SYNC_OFFSET_MS, MAX_SYNC_OFFSET_MS);
                    list.push(GroupMemberEntry {
                        zone_id: mz.zone.id.clone(),
                        name: mz.zone.name.clone(),
                        renderer: Arc::clone(&mz.renderer),
                        sync_offset_ms: offset_ms,
                        measured_rtt_ms: 0,
                        measured_drift_ms: 0,
                        status: PlaybackStatus::Stopped,
                    });
                }
                list
            };

            // Validate before stopping playback so invalid updates do not disrupt the group.
            validate_group_sync_domain(&entries)?;

            let _ = group_renderer.stop().await;
            group_renderer.replace_members(entries).await?;

            let mut guard = self.inner.write().await;
            if !guard.zones.contains_key(group_id) {
                return Err(ResonanceError::ZoneNotFound(group_id.to_string()));
            }
            for old_id in &old_member_ids {
                if let Some(mz) = guard.zones.get_mut(old_id)
                    && mz.zone.member_of_group_id.as_deref() == Some(group_id)
                {
                    mz.zone.member_of_group_id = None;
                }
            }
            for new_id in &new_member_ids {
                if let Some(mz) = guard.zones.get_mut(new_id) {
                    mz.zone.member_of_group_id = Some(group_id.to_string());
                }
            }
        } else if let Some(offsets) = req.member_offsets_ms {
            for (zid, off) in offsets {
                group_renderer.set_member_offset(&zid, off).await?;
            }
        }

        let updated = self.refresh_group_zone_snapshot(group_id).await?;
        let _ = self.events.send(ServerEvent::ZoneGroupUpdated {
            zone: updated.clone(),
        });
        Ok(updated)
    }

    /// Adjust a single member's millisecond sync offset (`-5000..=5000 ms`) inside a group.
    pub async fn set_group_member_sync_offset(
        &self,
        group_id: &str,
        member_zone_id: &str,
        offset_ms: i32,
    ) -> Result<Zone> {
        let _group_guard = self.group_mutation_lock.lock().await;
        let group_renderer = self.get_group_renderer(group_id).await?;
        group_renderer
            .set_member_offset(member_zone_id, offset_ms)
            .await?;
        let updated = self.refresh_group_zone_snapshot(group_id).await?;
        let _ = self.events.send(ServerEvent::ZoneGroupUpdated {
            zone: updated.clone(),
        });
        Ok(updated)
    }

    /// Re-align a synchronized zone group while preserving playback state
    /// (paused groups stay paused, stopped groups remain stopped).
    pub async fn resync_zone_group(&self, group_id: &str) -> Result<Zone> {
        let (group_renderer, expected_status) = {
            let guard = self.inner.read().await;
            let mz = guard
                .zones
                .get(group_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(group_id.to_string()))?;
            let gr = mz.group_renderer.clone().ok_or_else(|| {
                ResonanceError::InvalidArgument(format!("zone '{group_id}' is not a grouped zone"))
            })?;
            (gr, mz.zone.state.status)
        };

        let (final_status, final_pos_ms) = group_renderer
            .resync_with_status(expected_status)
            .await?;
        let info = group_renderer.group_info().await;
        let caps = group_renderer.current_capabilities().await;

        let (updated, state) = {
            let mut guard = self.inner.write().await;
            let mz = guard
                .zones
                .get_mut(group_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(group_id.to_string()))?;
            mz.zone.state.status = final_status;
            mz.zone.state.position_ms = final_pos_ms;
            mz.position_anchor_ms = final_pos_ms;
            mz.position_anchor_at = Instant::now();
            mz.zone.group = Some(info);
            mz.zone.capabilities = caps;
            (mz.zone.clone(), mz.zone.state.clone())
        };

        let _ = self.events.send(ServerEvent::ZoneStateChanged {
            zone_id: group_id.to_string(),
            state,
        });
        let _ = self.events.send(ServerEvent::ZoneGroupUpdated {
            zone: updated.clone(),
        });
        Ok(updated)
    }

    /// Stop and disband a synchronized zone group, releasing all member zones back to standalone control.
    pub async fn disband_zone_group(&self, group_id: &str) -> Result<()> {
        let _group_guard = self.group_mutation_lock.lock().await;
        let (group_renderer, op_lock) = {
            let guard = self.inner.read().await;
            let mz = guard
                .zones
                .get(group_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(group_id.to_string()))?;
            let gr = mz.group_renderer.clone().ok_or_else(|| {
                ResonanceError::InvalidArgument(format!("zone '{group_id}' is not a grouped zone"))
            })?;
            (gr, Arc::clone(&mz.op_lock))
        };
        let _op_guard = op_lock.lock().await;
        let member_ids = group_renderer.member_zone_ids().await;
        group_renderer.disband().await;

        {
            let mut guard = self.inner.write().await;
            guard.zones.remove(group_id);
            for zid in &member_ids {
                if let Some(mz) = guard.zones.get_mut(zid)
                    && mz.zone.member_of_group_id.as_deref() == Some(group_id)
                {
                    mz.zone.member_of_group_id = None;
                }
            }
        }

        info!(group_id, "disbanded synchronized zone group");
        let _ = self.events.send(ServerEvent::ZoneGroupDisbanded {
            group_id: group_id.to_string(),
        });
        Ok(())
    }

    /// Stop all active playback, disband every zone group, clear queues, and drop all
    /// registered devices/zones so the server returns to a fresh state.
    pub async fn factory_reset(&self) {
        let (group_ids, zone_ids): (Vec<String>, Vec<String>) = {
            let guard = self.inner.read().await;
            let groups = guard
                .zones
                .iter()
                .filter(|(_, mz)| mz.group_renderer.is_some())
                .map(|(id, _)| id.clone())
                .collect();
            let zones = guard.zones.keys().cloned().collect();
            (groups, zones)
        };

        for gid in group_ids {
            let _ = self.disband_zone_group(&gid).await;
        }
        for zid in zone_ids {
            let _ = self.stop(&zid).await;
        }

        {
            let mut guard = self.inner.write().await;
            guard.zones.clear();
            guard.devices.clear();
        }
        {
            let mut timelines = self.meter_timelines.lock().await;
            for entry in timelines.values() {
                if let MeterTimelineEntry::Ready { timeline, .. } = entry {
                    timeline.cancel();
                }
            }
            timelines.clear();
        }
    }

    /// Export a group's current `(name, vec![(member_id, offset_ms)])` for SQLite persistence.
    pub async fn export_group_persistence(
        &self,
        group_id: &str,
    ) -> Result<(String, Vec<(String, i32)>)> {
        let gr = self.get_group_renderer(group_id).await?;
        Ok((gr.current_name().await, gr.member_offsets().await))
    }

    async fn get_group_renderer(&self, group_id: &str) -> Result<Arc<ZoneGroupRenderer>> {
        let guard = self.inner.read().await;
        let mz = guard
            .zones
            .get(group_id)
            .ok_or_else(|| ResonanceError::ZoneNotFound(group_id.to_string()))?;
        mz.group_renderer.clone().ok_or_else(|| {
            ResonanceError::InvalidArgument(format!("zone '{group_id}' is not a grouped zone"))
        })
    }

    async fn refresh_group_zone_snapshot(&self, group_id: &str) -> Result<Zone> {
        let gr = self.get_group_renderer(group_id).await?;
        let info = gr.group_info().await;
        let caps = gr.current_capabilities().await;
        let mut guard = self.inner.write().await;
        let mz = guard
            .zones
            .get_mut(group_id)
            .ok_or_else(|| ResonanceError::ZoneNotFound(group_id.to_string()))?;
        mz.zone.group = Some(info);
        mz.zone.capabilities = caps;
        Ok(mz.zone.clone())
    }

    fn zone_dsp_pipeline(&self, zone_id: &str) -> Option<Arc<dyn AudioDspPipeline>> {
        self.dsp_pipeline
            .as_ref()
            .and_then(|d| d.for_zone(zone_id))
            .or_else(|| self.dsp_pipeline.clone())
    }

    fn live_zone_snapshot(&self, mz: &ManagedZone) -> Zone {
        let mut zone = mz.zone.clone();
        let live_caps = mz.renderer.capabilities();
        if zone.kind == ZoneKind::GroupedRenderers {
            let group_dsp = self.zone_dsp_pipeline(&zone.id);
            let group_sw_vol = group_dsp.as_ref().and_then(|d| d.software_volume());
            let group_sw_muted = group_dsp.as_ref().and_then(|d| d.software_muted());
            let has_vol = live_caps.supports_hardware_volume || group_sw_vol.is_some();
            zone.capabilities.supports_hardware_volume = has_vol;
            if let Some(v) = group_sw_vol {
                zone.state.hardware_volume = Some(v);
                zone.state.muted = group_sw_muted.unwrap_or(false);
            } else if !has_vol {
                zone.state.hardware_volume = None;
                zone.state.muted = false;
            } else if let Some(leader_id) = zone
                .group
                .as_ref()
                .map(|g| g.leader_zone_id.as_str())
                .filter(|id| !id.is_empty())
                && let Some(zdsp) = self.zone_dsp_pipeline(leader_id)
                && let Some(sw_vol) = zdsp.software_volume()
            {
                zone.state.hardware_volume = Some(sw_vol);
                zone.state.muted = zdsp.software_muted().unwrap_or(false);
            }
            return zone;
        }

        let zone_dsp = self.zone_dsp_pipeline(&zone.id);
        let sw_vol = zone_dsp.as_ref().and_then(|d| d.software_volume());
        let sw_muted = zone_dsp.as_ref().and_then(|d| d.software_muted());
        let has_vol = live_caps.supports_hardware_volume || sw_vol.is_some();
        zone.capabilities.supports_hardware_volume = has_vol;
        if let Some(v) = sw_vol {
            zone.state.hardware_volume = Some(v);
            zone.state.muted = sw_muted.unwrap_or(false);
        } else if !has_vol {
            zone.state.hardware_volume = None;
            zone.state.muted = false;
        }
        zone
    }

    pub async fn list_devices(&self) -> Vec<DiscoveredDevice> {
        let guard = self.inner.read().await;
        let mut list: Vec<_> = guard.devices.values().cloned().collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        list
    }

    pub async fn list_zones(&self) -> Vec<Zone> {
        let guard = self.inner.read().await;
        let mut list: Vec<_> = guard
            .zones
            .values()
            .map(|mz| self.live_zone_snapshot(mz))
            .collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        list
    }

    pub async fn get_zone(&self, zone_id: &str) -> Result<Zone> {
        let guard = self.inner.read().await;
        guard
            .zones
            .get(zone_id)
            .map(|mz| self.live_zone_snapshot(mz))
            .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))
    }

    pub async fn get_queue(&self, zone_id: &str) -> Result<Vec<QueueItem>> {
        let guard = self.inner.read().await;
        guard
            .zones
            .get(zone_id)
            .map(|mz| mz.queue.clone())
            .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))
    }

    pub async fn get_zone_meters(&self, zone_id: &str) -> Result<resonance_core::AudioMeterSnapshot> {
        let now = Instant::now();
        let (renderer, playing_track, acoustic_pos_ms) = {
            let guard = self.inner.read().await;
            let mz = guard
                .zones
                .get(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            mz.note_meter_poll(now);
            let track = if mz.zone.state.status == PlaybackStatus::Playing {
                mz.zone.state.current_track.clone()
            } else {
                None
            };
            (
                Arc::clone(&mz.renderer),
                track,
                mz.meter_acoustic_position_ms(now),
            )
        };

        let snap = renderer.meter_snapshot();
        if snap.live_hardware_tap {
            return Ok(snap);
        }

        let Some(track) = playing_track else {
            return Ok(snap);
        };

        // Always warm the read-only meter timeline while playing (even during initial streamer
        // buffering) so the first frame is ready the instant audible playback begins.
        let timeline = self.meter_timeline_for_track(&track).await;
        let Some(live_pos_ms) = acoustic_pos_ms else {
            return Ok(resonance_core::AudioMeterSnapshot::default());
        };

        if let Some(timeline) = timeline
            && let Some(measured) = timeline.snapshot_at_ms(live_pos_ms)
        {
            return Ok(measured);
        }

        Ok(snap)
    }

    async fn meter_timeline_for_track(&self, track: &Track) -> Option<Arc<TrackMeterTimeline>> {
        let mut cache = self.meter_timelines.lock().await;
        if let Some(entry) = cache.get_mut(&track.id) {
            return match entry {
                MeterTimelineEntry::Loading => None,
                MeterTimelineEntry::Ready {
                    timeline,
                    last_used,
                } => {
                    *last_used = Instant::now();
                    Some(Arc::clone(timeline))
                }
            };
        }

        if PluginTrackUri::is_plugin_uri(&track.file_path) {
            let fetcher = self.remote_fetcher.as_ref().map(Arc::clone)?;
            cache.insert(track.id.clone(), MeterTimelineEntry::Loading);
            drop(cache);

            let timelines = Arc::clone(&self.meter_timelines);
            let track_cloned = track.clone();
            tokio::spawn(async move {
                match fetcher.fetch_verified_audio(&track_cloned).await {
                    Ok((audio, label)) => {
                        let ext = Some(track_cloned.codec.file_extension().to_string());
                        let timeline = match audio {
                            VerifiedRemoteAudio::File(file) => {
                                TrackMeterTimeline::start_from_file(file, ext, label)
                            }
                            VerifiedRemoteAudio::Bytes(bytes) => {
                                TrackMeterTimeline::start_from_bytes(bytes, ext, label)
                            }
                        };
                        let mut cache = timelines.lock().await;
                        evict_oldest_meter_timeline(&mut cache);
                        cache.insert(
                            track_cloned.id,
                            MeterTimelineEntry::Ready {
                                timeline,
                                last_used: Instant::now(),
                            },
                        );
                    }
                    Err(e) => {
                        debug!(
                            track_id = %track_cloned.id,
                            error = %e,
                            "meter timeline skipped remote plugin track"
                        );
                        let mut cache = timelines.lock().await;
                        cache.remove(&track_cloned.id);
                    }
                }
            });
            return None;
        }

        evict_oldest_meter_timeline(&mut cache);
        let timeline = TrackMeterTimeline::start_from_path(PathBuf::from(&track.file_path));
        cache.insert(
            track.id.clone(),
            MeterTimelineEntry::Ready {
                timeline: Arc::clone(&timeline),
                last_used: Instant::now(),
            },
        );
        Some(timeline)
    }

    /// Replace the zone's queue with `tracks` and immediately begin bit-perfect playback at `start_index`.
    pub async fn play_tracks(
        &self,
        zone_id: &str,
        tracks: Vec<Track>,
        start_index: usize,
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
            let mut guard = self.inner.write().await;
            let mz = guard
                .zones
                .get_mut(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            mz.autoplay_session.reset();
            mz.autoplay_fetching = false;
            mz.queue = items.clone();
            mz.zone.queue_len = mz.queue.len();
            mz.zone.state.current_queue_index = Some(idx);
        }

        let _ = self.events.send(ServerEvent::ZoneQueueChanged {
            zone_id: zone_id.to_string(),
            items,
            current_index: Some(idx),
        });

        self.start_queue_index(zone_id, idx).await
    }

    /// Append tracks to the end of a zone's queue (or insert right after current track if `play_next`).
    pub async fn enqueue_tracks(
        &self,
        zone_id: &str,
        tracks: Vec<Track>,
        play_next: bool,
    ) -> Result<Vec<QueueItem>> {
        let now = Utc::now().timestamp();
        let new_items: Vec<QueueItem> = tracks
            .into_iter()
            .map(|track| QueueItem {
                id: Uuid::new_v4().to_string(),
                track,
                added_at: now,
                auto_queued: false,
                auto_reason: None,
            })
            .collect();

        let (full_queue, current_idx) = {
            let mut guard = self.inner.write().await;
            let mz = guard
                .zones
                .get_mut(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            if mz.queue.is_empty() {
                mz.autoplay_session.reset();
                mz.autoplay_fetching = false;
            }
            if play_next {
                let insert_at = mz
                    .zone
                    .state
                    .current_queue_index
                    .map(|i| (i + 1).min(mz.queue.len()))
                    .unwrap_or(0);
                for (offset, item) in new_items.into_iter().enumerate() {
                    mz.queue.insert(insert_at + offset, item);
                }
            } else {
                mz.queue.extend(new_items);
            }
            mz.zone.queue_len = mz.queue.len();
            (mz.queue.clone(), mz.zone.state.current_queue_index)
        };

        let _ = self.events.send(ServerEvent::ZoneQueueChanged {
            zone_id: zone_id.to_string(),
            items: full_queue.clone(),
            current_index: current_idx,
        });

        Ok(full_queue)
    }

    pub async fn clear_queue(&self, zone_id: &str) -> Result<()> {
        self.stop(zone_id).await?;
        {
            let mut guard = self.inner.write().await;
            let mz = guard
                .zones
                .get_mut(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            mz.autoplay_session.reset();
            mz.autoplay_fetching = false;
            mz.queue.clear();
            mz.preloaded_next = None;
            mz.zone.queue_len = 0;
            mz.zone.state.current_queue_index = None;
            mz.zone.state.current_track = None;
        }
        let _ = self.events.send(ServerEvent::ZoneQueueChanged {
            zone_id: zone_id.to_string(),
            items: Vec::new(),
            current_index: None,
        });
        Ok(())
    }

    /// Load and begin bit-perfect playback of queue entry `index`.
    pub async fn start_queue_index(&self, zone_id: &str, index: usize) -> Result<SignalPath> {
        self.flush_play_session(zone_id, false).await;
        let (renderer, group_renderer, op_lock, track, policy, my_gen, buffering_state) = {
            let mut guard = self.inner.write().await;
            let mz = guard
                .zones
                .get_mut(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            let item = mz.queue.get(index).ok_or_else(|| {
                ResonanceError::InvalidArgument(format!("queue index {index} out of bounds"))
            })?;
            let track = item.track.clone();
            let is_auto_queued = item.auto_queued;
            if !is_auto_queued {
                mz.autoplay_session.record_user_track(&track.id);
            }
            mz.transition_gen = mz.transition_gen.wrapping_add(1);
            let my_gen = mz.transition_gen;
            mz.loading_track = true;
            mz.preloaded_next = None;
            mz.seek_settle = None;
            mz.last_previous_restart_at = None;
            mz.zone.state.status = PlaybackStatus::Buffering;
            mz.zone.state.current_track = Some(track.clone());
            mz.zone.state.current_queue_index = Some(index);
            mz.zone.state.position_ms = 0;
            mz.position_anchor_ms = 0;
            mz.position_anchor_at = Instant::now();
            mz.zone.state.duration_ms = track.duration_ms;
            mz.zone.state.last_error = None;
            (
                Arc::clone(&mz.renderer),
                mz.group_renderer.clone(),
                Arc::clone(&mz.op_lock),
                track,
                mz.zone.bit_perfect_policy.clone(),
                my_gen,
                mz.zone.state.clone(),
            )
        };

        // Publish the target track immediately so concurrent polls never flash the previous track.
        let _ = self.events.send(ServerEvent::ZoneStateChanged {
            zone_id: zone_id.to_string(),
            state: buffering_state,
        });

        let mut stream = self.build_playable_stream(&track).await;
        let is_group = group_renderer.is_some();
        let is_rasp_group = group_renderer
            .as_ref()
            .is_some_and(|g| g.is_rasp_enabled());
        let is_local_or_plugin = is_rasp_group
            || (!is_group
                && matches!(
                    renderer.kind(),
                    RendererKind::LocalAlsa
                        | RendererKind::LocalCoreAudio
                        | RendererKind::LocalWasapi
                        | RendererKind::ResonanceBridge
                        | RendererKind::Plugin
                ));
        let zone_dsp = self
            .dsp_pipeline
            .as_ref()
            .and_then(|d| d.for_zone(zone_id))
            .or_else(|| self.dsp_pipeline.clone());
        let active_net_dsp = if !is_local_or_plugin {
            zone_dsp
                .as_ref()
                .map(|d| d.active_stages())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut net_out_fmt = None;
        if !active_net_dsp.is_empty()
            && let Some(ref zdsp) = zone_dsp
        {
            let out_fmt = zdsp
                .negotiate_output_format(track.sample_rate, track.channels, track.bit_depth)
                .unwrap_or(resonance_audio::DspOutputFormat {
                    sample_rate: track.sample_rate,
                    channels: track.channels,
                    bit_depth: track.bit_depth,
                });
            let dsp_url = build_dsp_stream_url(&stream.lossless_wav_url, zone_id);
            stream.raw_stream_url = dsp_url.clone();
            stream.lossless_wav_url = dsp_url;
            stream.track.codec = resonance_core::AudioCodec::Wav;
            stream.track.sample_rate = out_fmt.sample_rate;
            stream.track.bit_depth = out_fmt.bit_depth;
            stream.track.channels = out_fmt.channels;
            net_out_fmt = Some(out_fmt);
        }

        let op_guard = op_lock.lock().await;
        {
            let guard = self.inner.read().await;
            let Some(mz) = guard.zones.get(zone_id) else {
                return Err(ResonanceError::ZoneNotFound(zone_id.to_string()));
            };
            if mz.transition_gen != my_gen {
                return Err(ResonanceError::InvalidArgument(SUPERSEDED_LOAD_MSG.into()));
            }
        }

        match renderer.load_and_play(&stream, &policy).await {
            Ok(mut signal_path) => {
                let net_dsp_overlay = if !active_net_dsp.is_empty()
                    && let Some(out_fmt) = net_out_fmt
                {
                    let source_spec = resonance_core::AudioFormatSpec {
                        codec: track.codec,
                        sample_rate: track.sample_rate,
                        bit_depth: track.bit_depth,
                        channels: track.channels,
                    };
                    let overlay = ActiveNetworkDspOverlay {
                        source_format: source_spec,
                        track_title: track.title.clone(),
                        output_format: resonance_core::AudioFormatSpec {
                            codec: resonance_core::AudioCodec::Wav,
                            sample_rate: out_fmt.sample_rate,
                            bit_depth: out_fmt.bit_depth,
                            channels: out_fmt.channels,
                        },
                        stages: active_net_dsp.clone(),
                        software_volume_bypassed: zone_dsp
                            .as_ref()
                            .and_then(|d| d.software_volume())
                            .is_none(),
                    };
                    overlay.apply_to(
                        &mut signal_path,
                        zone_dsp.as_ref().and_then(|d| d.telemetry()),
                    );
                    Some(overlay)
                } else {
                    signal_path.enforce_bit_perfect_invariants();
                    None
                };

                let updated_group_info = match group_renderer {
                    Some(ref gr) => Some(gr.group_info().await),
                    None => None,
                };

                let started_at = Utc::now().timestamp();
                let state = {
                    let mut guard = self.inner.write().await;
                    let inner = &mut *guard;
                    let mz = inner
                        .zones
                        .get_mut(zone_id)
                        .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
                    if mz.transition_gen != my_gen {
                        return Err(ResonanceError::InvalidArgument(SUPERSEDED_LOAD_MSG.into()));
                    }
                    let now = Instant::now();
                    mz.loading_track = false;
                    mz.seek_settle = Some((now + SEEK_SETTLE_WINDOW, 0));
                    mz.zone.state.status = PlaybackStatus::Playing;
                    mz.zone.state.current_track = Some(track.clone());
                    mz.zone.state.current_queue_index = Some(index);
                    mz.zone.state.position_ms = 0;
                    mz.position_anchor_ms = 0;
                    mz.position_anchor_at = now;
                    mz.observed_playing_for_gen = false;
                    mz.stopped_since = None;
                    mz.startup_recovery_attempted = false;
                    mz.reset_acoustic_clock(now, 0, true);
                    mz.active_stream_urls = vec![
                        stream.raw_stream_url.clone(),
                        stream.lossless_wav_url.clone(),
                    ];
                    if mz.group_renderer.is_none() {
                        mz.companion_mpd = resolve_companion_mpd(
                            &inner.devices,
                            &mz.zone.device_id,
                            mz.renderer.as_ref(),
                            mz.companion_mpd.as_ref(),
                        );
                    }
                    mz.zone.state.duration_ms = track.duration_ms;
                    mz.zone.state.signal_path = Some(signal_path.clone());
                    mz.active_net_dsp = net_dsp_overlay;
                    mz.zone.state.last_error = None;
                    mz.active_session = Some(ActivePlaySession {
                        track_id: track.id.clone(),
                        started_at,
                        started_instant: now,
                        track_duration_ms: track.duration_ms,
                        max_position_ms: 0,
                        explicit_start: true,
                    });
                    if let Some(ginfo) = updated_group_info {
                        mz.zone.group = Some(ginfo);
                    }
                    mz.zone.state.clone()
                };

                drop(op_guard);

                if let Some(ref sink) = self.telemetry_sink {
                    let sink = Arc::clone(sink);
                    let tid = track.id.clone();
                    let zid = zone_id.to_string();
                    tokio::spawn(async move {
                        sink.record_play_started(tid, zid, started_at).await;
                    });
                }

                let _ = self.events.send(ServerEvent::SignalPathChanged {
                    zone_id: zone_id.to_string(),
                    signal_path: signal_path.clone(),
                });
                let _ = self.events.send(ServerEvent::ZoneStateChanged {
                    zone_id: zone_id.to_string(),
                    state,
                });

                // Preload the following track asynchronously on non-grouped renderers and RASP
                // groups so gapless transitions stay tracked without delaying transport controls.
                if !is_group || is_rasp_group {
                    self.schedule_preload_next(
                        zone_id.to_string(),
                        index,
                        track.id.clone(),
                        my_gen,
                        Arc::clone(&renderer),
                        Arc::clone(&op_lock),
                        zone_dsp.clone(),
                        active_net_dsp,
                        policy.clone(),
                    );
                }

                Ok(signal_path)
            }
            Err(e) => {
                let reason = e.to_string();
                let source_spec = resonance_core::AudioFormatSpec {
                    codec: track.codec,
                    sample_rate: track.sample_rate,
                    bit_depth: track.bit_depth,
                    channels: track.channels,
                };
                let blocked_path = SignalPath {
                    verdict: resonance_core::BitPerfectVerdict::BlockedIncompatible {
                        reason: reason.clone(),
                    },
                    source_format: source_spec.clone(),
                    output_format: source_spec,
                    exclusive_mode: policy.require_hardware_exclusive,
                    software_volume_bypassed: policy.forbid_software_volume,
                    hardware_clock_rate_hz: 0,
                    stages: vec![
                        resonance_core::SignalPathStage {
                            name: "Source File".into(),
                            detail: format!("{} ({})", track.format_badge(), track.title),
                            status: if track.codec.is_lossless() {
                                resonance_core::SignalStageStatus::BitPerfect
                            } else {
                                resonance_core::SignalStageStatus::NonBitPerfect
                            },
                        },
                        resonance_core::SignalPathStage {
                            name: renderer.name().to_string(),
                            detail: format!("BLOCKED: {reason}"),
                            status: resonance_core::SignalStageStatus::Blocked,
                        },
                    ],
                    dsp_telemetry: None,
                };
                let state = {
                    let mut guard = self.inner.write().await;
                    if let Some(mz) = guard.zones.get_mut(zone_id) {
                        if mz.transition_gen != my_gen {
                            return Err(ResonanceError::InvalidArgument(SUPERSEDED_LOAD_MSG.into()));
                        }
                        mz.loading_track = false;
                        mz.zone.state.status = PlaybackStatus::Error;
                        mz.zone.state.last_error = Some(reason.clone());
                        mz.zone.state.signal_path = Some(blocked_path.clone());
                        Some(mz.zone.state.clone())
                    } else {
                        None
                    }
                };
                let _ = self.events.send(ServerEvent::SignalPathChanged {
                    zone_id: zone_id.to_string(),
                    signal_path: blocked_path,
                });
                let _ = self.events.send(ServerEvent::BitPerfectBlocked {
                    zone_id: zone_id.to_string(),
                    track_id: track.id.clone(),
                    reason,
                });
                if let Some(st) = state {
                    let _ = self.events.send(ServerEvent::ZoneStateChanged {
                        zone_id: zone_id.to_string(),
                        state: st,
                    });
                }
                Err(e)
            }
        }
    }

    pub async fn pause(&self, zone_id: &str) -> Result<()> {
        let (renderer, op_lock, my_gen) = self.get_renderer_and_lock(zone_id).await?;
        let _op_guard = op_lock.lock().await;
        {
            let guard = self.inner.read().await;
            if guard
                .zones
                .get(zone_id)
                .is_some_and(|mz| mz.transition_gen != my_gen)
            {
                return Ok(());
            }
        }
        renderer.pause().await?;
        self.update_status_if_gen(zone_id, PlaybackStatus::Paused, my_gen)
            .await;
        Ok(())
    }

    pub async fn resume(&self, zone_id: &str) -> Result<()> {
        let action = {
            let guard = self.inner.read().await;
            let mz = guard
                .zones
                .get(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            match mz.zone.state.status {
                PlaybackStatus::Paused => Some((
                    None,
                    Arc::clone(&mz.renderer),
                    Arc::clone(&mz.op_lock),
                    mz.transition_gen,
                )),
                PlaybackStatus::Stopped | PlaybackStatus::Error => {
                    if mz.queue.is_empty() {
                        None
                    } else {
                        let idx = mz
                            .zone
                            .state
                            .current_queue_index
                            .unwrap_or(0)
                            .min(mz.queue.len() - 1);
                        Some((
                            Some(idx),
                            Arc::clone(&mz.renderer),
                            Arc::clone(&mz.op_lock),
                            mz.transition_gen,
                        ))
                    }
                }
                PlaybackStatus::Playing | PlaybackStatus::Buffering => None,
            }
        };
        match action {
            Some((Some(idx), _, _, _)) => match self.start_queue_index(zone_id, idx).await {
                Ok(_) => Ok(()),
                Err(e) if is_superseded_load_err(&e) => Ok(()),
                Err(e) => Err(e),
            },
            Some((None, renderer, op_lock, my_gen)) => {
                let _op_guard = op_lock.lock().await;
                {
                    let guard = self.inner.read().await;
                    if guard
                        .zones
                        .get(zone_id)
                        .is_some_and(|mz| mz.transition_gen != my_gen)
                    {
                        return Ok(());
                    }
                }
                renderer.resume().await?;
                self.update_status_if_gen(zone_id, PlaybackStatus::Playing, my_gen)
                    .await;
                Ok(())
            }
            None => Ok(()),
        }
    }

    pub async fn stop(&self, zone_id: &str) -> Result<()> {
        self.flush_play_session(zone_id, false).await;
        let (renderer, op_lock, my_gen) = {
            let mut guard = self.inner.write().await;
            let mz = guard
                .zones
                .get_mut(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            mz.transition_gen = mz.transition_gen.wrapping_add(1);
            let my_gen = mz.transition_gen;
            mz.loading_track = false;
            mz.preloaded_next = None;
            mz.seek_settle = None;
            mz.last_previous_restart_at = None;
            (Arc::clone(&mz.renderer), Arc::clone(&mz.op_lock), my_gen)
        };
        let _op_guard = op_lock.lock().await;
        {
            let guard = self.inner.read().await;
            if guard
                .zones
                .get(zone_id)
                .is_some_and(|mz| mz.transition_gen != my_gen)
            {
                return Ok(());
            }
        }
        renderer.stop().await?;
        let state = {
            let mut guard = self.inner.write().await;
            let mz = guard
                .zones
                .get_mut(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            if mz.transition_gen != my_gen {
                return Ok(());
            }
            mz.zone.state.status = PlaybackStatus::Stopped;
            mz.zone.state.position_ms = 0;
            mz.zone.state.signal_path = None;
            mz.active_net_dsp = None;
            mz.preloaded_next = None;
            let now = Instant::now();
            mz.position_anchor_ms = 0;
            mz.position_anchor_at = now;
            mz.active_stream_urls.clear();
            mz.observed_playing_for_gen = false;
            mz.stopped_since = None;
            mz.startup_recovery_attempted = false;
            mz.reset_acoustic_clock(now, 0, false);
            mz.seek_settle = None;
            mz.last_previous_restart_at = None;
            mz.zone.state.clone()
        };
        let _ = self.events.send(ServerEvent::ZoneStateChanged {
            zone_id: zone_id.to_string(),
            state,
        });
        Ok(())
    }

    /// Gracefully stop any active (playing, paused, or buffering) zones affected by a
    /// structural DSP or Bit-Perfect Mode toggle, preserving their queue and current track index
    /// so playback never runs with a stale signal path and can be cleanly resumed via Play.
    pub async fn stop_zones_for_dsp_change(&self, target_zone_id: Option<&str>) {
        let candidates: Vec<String> = {
            let guard = self.inner.read().await;
            guard
                .zones
                .iter()
                .filter_map(|(zid, mz)| {
                    if let Some(target) = target_zone_id {
                        let is_target = zid == target;
                        let contains_target = mz
                            .zone
                            .group
                            .as_ref()
                            .is_some_and(|g| g.members.iter().any(|m| m.zone_id == target));
                        if !is_target && !contains_target {
                            return None;
                        }
                    }
                    if !matches!(
                        mz.zone.state.status,
                        PlaybackStatus::Playing | PlaybackStatus::Paused | PlaybackStatus::Buffering
                    ) {
                        return None;
                    }
                    Some(zid.clone())
                })
                .collect()
        };

        for zid in candidates {
            info!(
                zone = %zid,
                "DSP or Bit-Perfect state changed during active playback; stopping zone cleanly"
            );
            let _ = tokio::time::timeout(Duration::from_secs(2), self.stop(&zid)).await;
        }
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
        let (renderer, op_lock, clamped_ms, seek_gen) = {
            let guard = self.inner.read().await;
            let mz = guard
                .zones
                .get(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            let dur = mz.zone.state.duration_ms;
            let clamped = if dur > 0 {
                position_ms.min(dur)
            } else {
                position_ms
            };
            (
                Arc::clone(&mz.renderer),
                Arc::clone(&mz.op_lock),
                clamped,
                mz.transition_gen,
            )
        };
        let _op_guard = op_lock.lock().await;
        {
            let guard = self.inner.read().await;
            if guard
                .zones
                .get(zone_id)
                .is_some_and(|mz| mz.transition_gen != seek_gen)
            {
                return Ok(());
            }
        }
        renderer.seek(clamped_ms).await?;
        let duration_ms = {
            let mut guard = self.inner.write().await;
            let mz = guard
                .zones
                .get_mut(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            if mz.transition_gen != seek_gen {
                return Ok(());
            }
            let now = Instant::now();
            mz.zone.state.position_ms = clamped_ms;
            mz.position_anchor_ms = clamped_ms;
            mz.position_anchor_at = now;
            mz.stopped_since = None;
            mz.reset_acoustic_clock(now, clamped_ms, false);
            mz.seek_settle = Some((now + SEEK_SETTLE_WINDOW, clamped_ms));
            if !preserve_prev_restart {
                mz.last_previous_restart_at = None;
            }
            mz.zone.state.duration_ms
        };
        let _ = self.events.send(ServerEvent::TrackPositionChanged {
            zone_id: zone_id.to_string(),
            position_ms: clamped_ms,
            duration_ms,
        });
        Ok(())
    }

    /// Manual Next Track skip: advances forward in the queue (even when Repeat-Track is on)
    /// and wraps back to index 0 from the last track.
    pub async fn next_track(&self, zone_id: &str) -> Result<()> {
        self.advance_queue(zone_id, true).await
    }

    /// Automatic end-of-track advance: honors Repeat-Track before advancing to the next queue item.
    async fn auto_advance_track(&self, zone_id: &str) -> Result<()> {
        self.advance_queue(zone_id, false).await
    }

    async fn advance_queue(&self, zone_id: &str, manual_skip: bool) -> Result<()> {
        struct AutoplayFetchGuard {
            inner: Arc<RwLock<PlaybackInner>>,
            zone_id: String,
            session_gen: u64,
        }
        impl Drop for AutoplayFetchGuard {
            fn drop(&mut self) {
                let inner = Arc::clone(&self.inner);
                let zid = std::mem::take(&mut self.zone_id);
                let session_gen = self.session_gen;
                if let Ok(mut guard) = inner.try_write() {
                    if let Some(mz) = guard.zones.get_mut(&zid)
                        && mz.autoplay_session.session_gen == session_gen
                    {
                        mz.autoplay_fetching = false;
                    }
                } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        let mut guard = inner.write().await;
                        if let Some(mz) = guard.zones.get_mut(&zid)
                            && mz.autoplay_session.session_gen == session_gen
                        {
                            mz.autoplay_fetching = false;
                        }
                    });
                }
            }
        }

        enum AdvancePlan {
            PlayIndex(usize),
            Stop,
            FetchAutoplay {
                request: AutoplayRecommendationsRequest,
                session_gen: u64,
                transition_gen: u64,
            },
            AlreadyFetching,
        }

        let plan = {
            let mut guard = self.inner.write().await;
            let mz = guard
                .zones
                .get_mut(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            let cur = mz.zone.state.current_queue_index.unwrap_or(0);
            let at_end = !mz.queue.is_empty() && cur + 1 >= mz.queue.len();
            let wants_autoplay = at_end
                && mz.zone.state.autoplay
                && mz.zone.state.repeat_mode == RepeatMode::Off
                && self.autoplay_recommender.is_some();

            if wants_autoplay {
                if mz.autoplay_fetching {
                    AdvancePlan::AlreadyFetching
                } else {
                    mz.autoplay_fetching = true;
                    AdvancePlan::FetchAutoplay {
                        request: mz.autoplay_session.build_request(&mz.queue, Some(cur)),
                        session_gen: mz.autoplay_session.session_gen,
                        transition_gen: mz.transition_gen,
                    }
                }
            } else {
                match resolve_next_queue_index(
                    cur,
                    mz.queue.len(),
                    mz.zone.state.repeat_mode,
                    manual_skip,
                ) {
                    Some(i) => AdvancePlan::PlayIndex(i),
                    None => AdvancePlan::Stop,
                }
            }
        };

        match plan {
            AdvancePlan::AlreadyFetching => Ok(()),
            AdvancePlan::PlayIndex(i) => match self.start_queue_index(zone_id, i).await {
                Ok(_) => Ok(()),
                Err(e) if is_superseded_load_err(&e) => Ok(()),
                Err(e) => Err(e),
            },
            AdvancePlan::Stop => {
                self.stop(zone_id).await?;
                Ok(())
            }
            AdvancePlan::FetchAutoplay {
                request,
                session_gen,
                transition_gen,
            } => {
                let _fetch_guard = AutoplayFetchGuard {
                    inner: Arc::clone(&self.inner),
                    zone_id: zone_id.to_string(),
                    session_gen,
                };
                let Some(ref recommender) = self.autoplay_recommender else {
                    if !manual_skip {
                        self.stop(zone_id).await?;
                    }
                    return Ok(());
                };

                let picks = match recommender.recommend_autoplay(request).await {
                    Ok(resp) => resp.tracks,
                    Err(e) => {
                        warn!(
                            zone = %zone_id,
                            error = %e,
                            "autoplay recommendation failed; ending queue gracefully"
                        );
                        Vec::new()
                    }
                };

                enum CommitOutcome {
                    Discard,
                    StartAppended {
                        first_idx: usize,
                        full_queue: Vec<QueueItem>,
                        current_idx: Option<usize>,
                    },
                    Exhausted {
                        fallback_idx: Option<usize>,
                    },
                }

                let now_ts = Utc::now().timestamp();
                let outcome = {
                    let mut guard = self.inner.write().await;
                    let Some(mz) = guard.zones.get_mut(zone_id) else {
                        return Ok(());
                    };
                    if mz.autoplay_session.session_gen != session_gen
                        || mz.transition_gen != transition_gen
                        || !mz.zone.state.autoplay
                        || mz.zone.state.repeat_mode != RepeatMode::Off
                    {
                        CommitOutcome::Discard
                    } else {
                        let existing_ids: HashSet<String> =
                            mz.queue.iter().map(|q| q.track.id.clone()).collect();
                        let mut new_items = Vec::new();
                        for pick in picks {
                            if existing_ids.contains(&pick.track.id)
                                || mz.autoplay_session.auto_track_ids.contains(&pick.track.id)
                            {
                                continue;
                            }
                            let reason = pick.reasons.first().cloned();
                            mz.autoplay_session
                                .auto_track_ids
                                .insert(pick.track.id.clone());
                            if let Some(ak) = canonical_artist_key(&pick.track) {
                                mz.autoplay_session.auto_artist_keys.insert(ak);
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
                            let cur = mz.zone.state.current_queue_index.unwrap_or(0);
                            let fallback_idx = resolve_next_queue_index(
                                cur,
                                mz.queue.len(),
                                mz.zone.state.repeat_mode,
                                manual_skip,
                            );
                            CommitOutcome::Exhausted { fallback_idx }
                        } else {
                            let first_idx = mz.queue.len();
                            mz.autoplay_session.active = true;
                            mz.queue.extend(new_items);
                            mz.zone.queue_len = mz.queue.len();
                            CommitOutcome::StartAppended {
                                first_idx,
                                full_queue: mz.queue.clone(),
                                current_idx: mz.zone.state.current_queue_index,
                            }
                        }
                    }
                };

                match outcome {
                    CommitOutcome::Discard => Ok(()),
                    CommitOutcome::StartAppended {
                        first_idx,
                        full_queue,
                        current_idx,
                    } => {
                        info!(
                            zone = %zone_id,
                            appended = full_queue.len().saturating_sub(first_idx),
                            "autoplay queued continuation tracks after queue completion"
                        );
                        let _ = self.events.send(ServerEvent::ZoneQueueChanged {
                            zone_id: zone_id.to_string(),
                            items: full_queue,
                            current_index: current_idx,
                        });
                        match self.start_queue_index(zone_id, first_idx).await {
                            Ok(_) => Ok(()),
                            Err(e) if is_superseded_load_err(&e) => Ok(()),
                            Err(e) => Err(e),
                        }
                    }
                    CommitOutcome::Exhausted { fallback_idx } => match fallback_idx {
                        Some(i) => match self.start_queue_index(zone_id, i).await {
                            Ok(_) => Ok(()),
                            Err(e) if is_superseded_load_err(&e) => Ok(()),
                            Err(e) => Err(e),
                        },
                        None => {
                            self.stop(zone_id).await?;
                            Ok(())
                        }
                    },
                }
            }
        }
    }

    /// Previous Track: restarts the current track to `0:00` if elapsed playback exceeds 3 seconds;
    /// otherwise (or on an immediate second press) switches to the preceding track in the queue.
    pub async fn previous_track(&self, zone_id: &str) -> Result<()> {
        let (action, status, supports_seek) = {
            let mut guard = self.inner.write().await;
            let mz = guard
                .zones
                .get_mut(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            let cur = mz.zone.state.current_queue_index.unwrap_or(0);
            let status = mz.zone.state.status;
            let pos_ms = mz.interpolated_position_ms();
            let force_previous = mz.last_previous_restart_at.is_some_and(|t| {
                t.elapsed().as_millis() < PREVIOUS_TRACK_RESTART_THRESHOLD_MS as u128
            });
            let action = resolve_previous_track_action(
                cur,
                mz.queue.len(),
                mz.zone.state.repeat_mode,
                pos_ms,
                status,
                force_previous,
            );
            if matches!(action, PreviousTrackAction::RestartCurrent(_)) {
                let now = Instant::now();
                mz.last_previous_restart_at = Some(now);
                mz.zone.state.position_ms = 0;
                mz.position_anchor_ms = 0;
                mz.position_anchor_at = now;
                mz.seek_settle = Some((now + SEEK_SETTLE_WINDOW, 0));
            } else {
                mz.last_previous_restart_at = None;
            }
            (action, status, mz.zone.capabilities.supports_seek)
        };

        match action {
            PreviousTrackAction::None => Ok(()),
            PreviousTrackAction::RestartCurrent(idx) => {
                if matches!(status, PlaybackStatus::Playing | PlaybackStatus::Paused)
                    && supports_seek
                    && self.seek_internal(zone_id, 0, true).await.is_ok()
                {
                    return Ok(());
                }
                match self.start_queue_index(zone_id, idx).await {
                    Ok(_) => {
                        let mut guard = self.inner.write().await;
                        if let Some(mz) = guard.zones.get_mut(zone_id) {
                            mz.last_previous_restart_at = Some(Instant::now());
                        }
                        Ok(())
                    }
                    Err(e) if is_superseded_load_err(&e) => Ok(()),
                    Err(e) => Err(e),
                }
            }
            PreviousTrackAction::GoToIndex(idx) => match self.start_queue_index(zone_id, idx).await {
                Ok(_) => Ok(()),
                Err(e) if is_superseded_load_err(&e) => Ok(()),
                Err(e) => Err(e),
            },
        }
    }

    pub async fn set_volume(&self, zone_id: &str, volume: u8) -> Result<()> {
        let renderer = {
            let guard = self.inner.read().await;
            let mz = guard
                .zones
                .get(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            Arc::clone(&mz.renderer)
        };
        let clamped = volume.min(100);
        let zone_dsp = self.zone_dsp_pipeline(zone_id);
        let handled_by_dsp = if let Some(ref zdsp) = zone_dsp {
            zdsp.set_software_volume(clamped)?
        } else {
            false
        };
        if !handled_by_dsp {
            renderer.set_volume(clamped).await?;
        }
        let refreshed_sp = renderer.current_signal_path();
        let dsp_telemetry = zone_dsp.as_ref().and_then(|d| d.telemetry());
        let (state, changed_sp) = {
            let mut guard = self.inner.write().await;
            let mz = guard
                .zones
                .get_mut(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            mz.zone.capabilities.supports_hardware_volume = true;
            mz.zone.state.hardware_volume = Some(clamped);
            let mut sp_changed = None;
            if let Some(mut sp) = refreshed_sp {
                if let Some(ref overlay) = mz.active_net_dsp {
                    overlay.apply_to(&mut sp, dsp_telemetry);
                } else {
                    sp.enforce_bit_perfect_invariants();
                }
                if mz.zone.state.signal_path.as_ref() != Some(&sp) {
                    mz.zone.state.signal_path = Some(sp.clone());
                    sp_changed = Some(sp);
                }
            }
            (mz.zone.state.clone(), sp_changed)
        };
        if let Some(sp) = changed_sp {
            let _ = self.events.send(ServerEvent::SignalPathChanged {
                zone_id: zone_id.to_string(),
                signal_path: sp,
            });
        }
        let _ = self.events.send(ServerEvent::ZoneStateChanged {
            zone_id: zone_id.to_string(),
            state,
        });
        Ok(())
    }

    pub async fn set_mute(&self, zone_id: &str, muted: bool) -> Result<()> {
        let renderer = {
            let guard = self.inner.read().await;
            let mz = guard
                .zones
                .get(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            Arc::clone(&mz.renderer)
        };
        let zone_dsp = self.zone_dsp_pipeline(zone_id);
        let handled_by_dsp = if let Some(ref zdsp) = zone_dsp {
            zdsp.set_software_mute(muted)?
        } else {
            false
        };
        if !handled_by_dsp {
            renderer.set_mute(muted).await?;
        }
        let refreshed_sp = renderer.current_signal_path();
        let dsp_telemetry = zone_dsp.as_ref().and_then(|d| d.telemetry());
        let (state, changed_sp) = {
            let mut guard = self.inner.write().await;
            let mz = guard
                .zones
                .get_mut(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            mz.zone.state.muted = muted;
            let mut sp_changed = None;
            if let Some(mut sp) = refreshed_sp {
                if let Some(ref overlay) = mz.active_net_dsp {
                    overlay.apply_to(&mut sp, dsp_telemetry);
                } else {
                    sp.enforce_bit_perfect_invariants();
                }
                if mz.zone.state.signal_path.as_ref() != Some(&sp) {
                    mz.zone.state.signal_path = Some(sp.clone());
                    sp_changed = Some(sp);
                }
            }
            (mz.zone.state.clone(), sp_changed)
        };
        if let Some(sp) = changed_sp {
            let _ = self.events.send(ServerEvent::SignalPathChanged {
                zone_id: zone_id.to_string(),
                signal_path: sp,
            });
        }
        let _ = self.events.send(ServerEvent::ZoneStateChanged {
            zone_id: zone_id.to_string(),
            state,
        });
        Ok(())
    }

    pub async fn set_repeat_mode(&self, zone_id: &str, mode: RepeatMode) -> Result<()> {
        let state = {
            let mut guard = self.inner.write().await;
            let mz = guard
                .zones
                .get_mut(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            mz.zone.state.repeat_mode = mode;
            mz.zone.state.clone()
        };
        let _ = self.events.send(ServerEvent::ZoneStateChanged {
            zone_id: zone_id.to_string(),
            state,
        });
        Ok(())
    }

    pub async fn set_shuffle(&self, zone_id: &str, shuffle: bool) -> Result<()> {
        let state = {
            let mut guard = self.inner.write().await;
            let mz = guard
                .zones
                .get_mut(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            mz.zone.state.shuffle = shuffle;
            mz.zone.state.clone()
        };
        let _ = self.events.send(ServerEvent::ZoneStateChanged {
            zone_id: zone_id.to_string(),
            state,
        });
        Ok(())
    }

    pub async fn set_autoplay(&self, zone_id: &str, autoplay: bool) -> Result<()> {
        let state = {
            let mut guard = self.inner.write().await;
            let mz = guard
                .zones
                .get_mut(zone_id)
                .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))?;
            mz.zone.state.autoplay = autoplay;
            mz.zone.state.clone()
        };
        let _ = self.events.send(ServerEvent::ZoneStateChanged {
            zone_id: zone_id.to_string(),
            state,
        });
        Ok(())
    }

    /// Spawn background task that polls active zones on a 470 ms coprime cadence for acoustic
    /// clock locking, live multi-zone drift telemetry, and automatic queue advancement.
    pub fn spawn_polling_loop(&self) {
        drop(self.spawn_polling_loop_inner(None));
    }

    /// Cancellable variant of [`Self::spawn_polling_loop`] used by `resonance-server`.
    pub fn spawn_polling_loop_with_shutdown(
        &self,
        shutdown_rx: tokio::sync::watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        self.spawn_polling_loop_inner(Some(shutdown_rx))
    }

    fn spawn_polling_loop_inner(
        &self,
        mut shutdown_rx: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> tokio::task::JoinHandle<()> {
        let manager = self.clone();
        tokio::spawn(async move {
            // 470 ms is coprime to 1,000 ms (gcd = 10 ms) so whole-second OpenHome/UPnP/Sonos
            // streamers sweep across second boundaries and tighten their acoustic clock without
            // adding any extra network polls compared to 500 ms.
            let mut ticker = tokio::time::interval(Duration::from_millis(470));
            loop {
                tokio::select! {
                    res = async {
                        match shutdown_rx.as_mut() {
                            Some(rx) => rx.changed().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        if res.is_err() || shutdown_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
                            break;
                        }
                    }
                    _ = ticker.tick() => {}
                }
                struct ActivePollTarget {
                    zone_id: String,
                    renderer: Arc<dyn Renderer>,
                    group_renderer: Option<Arc<ZoneGroupRenderer>>,
                    poll_gen: u64,
                    companion_probe: Option<(Arc<MpdRenderer>, Vec<String>)>,
                    wants_fast_clock_lock: bool,
                }
                let poll_now = Instant::now();
                let mut newly_resolved_companions = Vec::new();
                let active_renderers: Vec<ActivePollTarget> = {
                    let guard = manager.inner.read().await;
                    guard
                        .zones
                        .iter()
                        .filter(|(_, mz)| {
                            !mz.loading_track
                                && matches!(
                                    mz.zone.state.status,
                                    PlaybackStatus::Playing | PlaybackStatus::Buffering
                                )
                        })
                        .map(|(id, mz)| {
                            let viewer_active = mz.meter_viewer_active(poll_now);
                            let companion_probe = if mz.group_renderer.is_none()
                                && viewer_active
                                && !mz.active_stream_urls.is_empty()
                            {
                                if let Some((_, _, mpd)) = mz.companion_mpd.as_ref() {
                                    Some((Arc::clone(mpd), mz.active_stream_urls.clone()))
                                } else if let Some(resolved) = resolve_companion_mpd(
                                    &guard.devices,
                                    &mz.zone.device_id,
                                    mz.renderer.as_ref(),
                                    None,
                                ) {
                                    let mpd = Arc::clone(&resolved.2);
                                    newly_resolved_companions.push((id.clone(), resolved));
                                    Some((mpd, mz.active_stream_urls.clone()))
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            let wants_fast_clock_lock = mz.group_renderer.is_none()
                                && viewer_active
                                && mz.renderer.position_resolution_ms() > MAX_PRECISE_RESOLUTION_MS
                                && mz.acoustic_clock.resolution_ms() > MAX_PRECISE_RESOLUTION_MS
                                && !mz.acoustic_clock.is_tight_lock()
                                && mz.seek_settle.is_none();
                            ActivePollTarget {
                                zone_id: id.clone(),
                                renderer: Arc::clone(&mz.renderer),
                                group_renderer: mz.group_renderer.clone(),
                                poll_gen: mz.transition_gen,
                                companion_probe,
                                wants_fast_clock_lock,
                            }
                        })
                        .collect()
                };
                if !newly_resolved_companions.is_empty() {
                    let mut guard = manager.inner.write().await;
                    for (zid, resolved) in newly_resolved_companions {
                        if let Some(mz) = guard.zones.get_mut(&zid)
                            && mz.companion_mpd.is_none()
                        {
                            mz.companion_mpd = Some(resolved);
                        }
                    }
                }

                let poll_results = futures_util::future::join_all(
                    active_renderers.into_iter().map(|target| async move {
                        let state_fut = async {
                            let t0 = Instant::now();
                            let res = tokio::time::timeout(
                                Duration::from_secs(2),
                                target.renderer.poll_state(),
                            )
                            .await;
                            let elapsed = t0.elapsed();
                            let rtt_ms = elapsed.as_millis().min(5_000) as u32;
                            let sampled_at = t0 + elapsed / 2;
                            (res, sampled_at, rtt_ms)
                        };
                        let companion_fut = async {
                            let (mpd, expected_uris) = target.companion_probe?;
                            let res = tokio::time::timeout(
                                METER_COMPANION_PROBE_TIMEOUT,
                                mpd.clock_sample_if_current(&expected_uris),
                            )
                            .await
                            .ok()?
                            .ok()??;
                            Some((res, mpd.position_resolution_ms()))
                        };
                        let ((res, sampled_at, rtt_ms), companion_sample) =
                            tokio::join!(state_fut, companion_fut);
                        (
                            target.zone_id,
                            target.renderer,
                            target.group_renderer,
                            target.poll_gen,
                            target.wants_fast_clock_lock,
                            res,
                            sampled_at,
                            rtt_ms,
                            companion_sample,
                        )
                    }),
                )
                .await;

                for (
                    zone_id,
                    renderer,
                    group_renderer,
                    poll_gen,
                    wants_fast_clock_lock,
                    poll_res,
                    sampled_at,
                    rtt_ms,
                    companion_sample,
                ) in poll_results
                {
                    match poll_res {
                        Ok(Ok(snap)) => {
                            let schedule_fast_lock = wants_fast_clock_lock
                                && companion_sample.is_none()
                                && snap.status == PlaybackStatus::Playing
                                && !snap.track_finished
                                && !snap.gapless_advanced;
                            manager
                                .apply_poll_snapshot_timed(
                                    &zone_id,
                                    &renderer,
                                    group_renderer.as_ref(),
                                    poll_gen,
                                    snap,
                                    sampled_at,
                                    rtt_ms,
                                    companion_sample,
                                )
                                .await;
                            if schedule_fast_lock {
                                let mgr_clone = manager.clone();
                                let zid_clone = zone_id.clone();
                                let rend_clone = Arc::clone(&renderer);
                                tokio::spawn(async move {
                                    tokio::time::sleep(QUANTIZED_FAST_LOCK_FOLLOWUP_DELAY).await;
                                    let still_needed = {
                                        let guard = mgr_clone.inner.read().await;
                                        guard.zones.get(&zid_clone).is_some_and(|mz| {
                                            mz.transition_gen == poll_gen
                                                && !mz.loading_track
                                                && mz.zone.state.status == PlaybackStatus::Playing
                                                && mz.seek_settle.is_none()
                                                && mz.acoustic_clock.resolution_ms()
                                                    > MAX_PRECISE_RESOLUTION_MS
                                                && !mz.acoustic_clock.is_tight_lock()
                                        })
                                    };
                                    if !still_needed {
                                        return;
                                    }
                                    if let Ok(Ok(mut sample)) = tokio::time::timeout(
                                        QUANTIZED_FAST_LOCK_TIMEOUT,
                                        rend_clone.poll_clock(),
                                    )
                                    .await
                                        && sample.status == PlaybackStatus::Playing
                                    {
                                        let mut guard = mgr_clone.inner.write().await;
                                        if let Some(mz) = guard.zones.get_mut(&zid_clone)
                                            && mz.transition_gen == poll_gen
                                            && !mz.loading_track
                                            && mz.zone.state.status == PlaybackStatus::Playing
                                            && mz.seek_settle.is_none()
                                            && mz.acoustic_clock.resolution_ms()
                                                > MAX_PRECISE_RESOLUTION_MS
                                        {
                                            sample.output_buffer_delay_ms = sample
                                                .output_buffer_delay_ms
                                                .max(mz.effective_position_reporting_lead_ms());
                                            mz.last_polled_raw_pos_ms = Some(sample.position_ms);
                                            if let Some(tl) = mz.acoustic_clock.observe(&sample) {
                                                mz.maybe_record_learned_startup(tl);
                                            }
                                        }
                                    }
                                });
                            }
                        }
                        Ok(Err(e)) => {
                            debug!(zone = %zone_id, error = %e, "zone state poll failed");
                        }
                        Err(_) => {
                            debug!(zone = %zone_id, "zone state poll timed out");
                        }
                    }
                }
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn schedule_preload_next(
        &self,
        zone_id: String,
        cur_index: usize,
        cur_track_id: String,
        my_gen: u64,
        renderer: Arc<dyn Renderer>,
        op_lock: Arc<tokio::sync::Mutex<()>>,
        zone_dsp: Option<Arc<dyn AudioDspPipeline>>,
        active_net_dsp: Vec<resonance_audio::DspStageSummary>,
        policy: BitPerfectPolicy,
    ) {
        let mgr = self.clone();
        tokio::spawn(async move {
            let _guard = op_lock.lock().await;
            let next_target = {
                let guard = mgr.inner.read().await;
                let Some(mz) = guard.zones.get(&zone_id) else {
                    return;
                };
                if mz.transition_gen != my_gen
                    || mz.group_renderer.is_some()
                    || mz.loading_track
                    || !matches!(
                        mz.zone.state.status,
                        PlaybackStatus::Playing | PlaybackStatus::Buffering
                    )
                {
                    return;
                }
                let Some(next_idx) = resolve_next_queue_index(
                    cur_index,
                    mz.queue.len(),
                    mz.zone.state.repeat_mode,
                    false,
                ) else {
                    return;
                };
                // Skip hardware preload when the next item is the same track (e.g. Repeat-Track or
                // duplicate consecutive entries): UPnP AVTransport cannot distinguish identical
                // TrackURIs across a gapless boundary, so letting normal EOF advance avoids stale
                // metadata.
                let Some(next_item) = mz.queue.get(next_idx) else {
                    return;
                };
                if next_idx == cur_index || next_item.track.id == cur_track_id {
                    return;
                }
                (next_idx, next_item.track.clone())
            };

            let (next_idx, next_track) = next_target;
            let mut next_stream = mgr.build_playable_stream(&next_track).await;
            let next_net_dsp_overlay = if !active_net_dsp.is_empty()
                && let Some(ref zdsp) = zone_dsp
            {
                let next_out = zdsp
                    .negotiate_output_format(
                        next_track.sample_rate,
                        next_track.channels,
                        next_track.bit_depth,
                    )
                    .unwrap_or(resonance_audio::DspOutputFormat {
                        sample_rate: next_track.sample_rate,
                        channels: next_track.channels,
                        bit_depth: next_track.bit_depth,
                    });
                let dsp_url = build_dsp_stream_url(&next_stream.lossless_wav_url, &zone_id);
                next_stream.raw_stream_url = dsp_url.clone();
                next_stream.lossless_wav_url = dsp_url;
                next_stream.track.codec = resonance_core::AudioCodec::Wav;
                next_stream.track.sample_rate = next_out.sample_rate;
                next_stream.track.bit_depth = next_out.bit_depth;
                next_stream.track.channels = next_out.channels;
                Some(ActiveNetworkDspOverlay {
                    source_format: resonance_core::AudioFormatSpec {
                        codec: next_track.codec,
                        sample_rate: next_track.sample_rate,
                        bit_depth: next_track.bit_depth,
                        channels: next_track.channels,
                    },
                    track_title: next_track.title.clone(),
                    output_format: resonance_core::AudioFormatSpec {
                        codec: resonance_core::AudioCodec::Wav,
                        sample_rate: next_out.sample_rate,
                        bit_depth: next_out.bit_depth,
                        channels: next_out.channels,
                    },
                    stages: active_net_dsp,
                    software_volume_bypassed: zdsp.software_volume().is_none(),
                })
            } else {
                None
            };

            {
                let mut guard = mgr.inner.write().await;
                let Some(mz) = guard.zones.get_mut(&zone_id) else {
                    return;
                };
                if mz.transition_gen != my_gen || mz.loading_track {
                    return;
                }
                mz.preloaded_next = Some(PreloadedNextTrack {
                    queue_index: next_idx,
                    track_id: next_track.id.clone(),
                    net_dsp_overlay: next_net_dsp_overlay,
                });
                mz.active_stream_urls.push(next_stream.raw_stream_url.clone());
                mz.active_stream_urls
                    .push(next_stream.lossless_wav_url.clone());
                let excess = mz.active_stream_urls.len().saturating_sub(6);
                if excess > 0 {
                    mz.active_stream_urls.drain(..excess);
                }
            }

            if let Err(e) = renderer.preload_next(&next_stream, &policy).await {
                debug!(zone = %zone_id, error = %e, "renderer preload_next failed");
                let mut guard = mgr.inner.write().await;
                if let Some(mz) = guard.zones.get_mut(&zone_id)
                    && mz.transition_gen == my_gen
                {
                    mz.preloaded_next = None;
                }
            }
        });
    }

    async fn complete_gapless_advance(
        &self,
        zone_id: &str,
        expected_gen: u64,
        reported_pos_ms: u64,
        reported_dur_ms: u64,
        sampled_at: Instant,
        rtt_ms: u32,
    ) -> Result<()> {
        let renderer = {
            let guard = self.inner.read().await;
            let Some(mz) = guard.zones.get(zone_id) else {
                return Ok(());
            };
            if mz.transition_gen != expected_gen || mz.loading_track {
                return Ok(());
            }
            Arc::clone(&mz.renderer)
        };

        let zone_dsp = self.zone_dsp_pipeline(zone_id);
        let live_signal_path = renderer.current_signal_path();
        let dsp_telemetry = zone_dsp.as_ref().and_then(|d| d.telemetry());

        struct GaplessAdvance {
            next_idx: usize,
            next_track: Track,
            new_gen: u64,
            started_at: i64,
            state: PlaybackState,
            signal_path: Option<SignalPath>,
            op_lock: Arc<tokio::sync::Mutex<()>>,
            policy: BitPerfectPolicy,
            is_group: bool,
            is_local_or_plugin: bool,
        }

        enum GaplessOutcome {
            Ignore,
            FallbackReload,
            Advanced(Box<GaplessAdvance>),
        }

        let outcome = {
            let mut guard = self.inner.write().await;
            let Some(mz) = guard.zones.get_mut(zone_id) else {
                return Ok(());
            };
            if mz.transition_gen != expected_gen || mz.loading_track {
                GaplessOutcome::Ignore
            } else {
                let preloaded = mz.preloaded_next.take();
                let expected_next = mz.zone.state.current_queue_index.and_then(|cur| {
                    resolve_next_queue_index(cur, mz.queue.len(), mz.zone.state.repeat_mode, false)
                });
                match (preloaded, expected_next) {
                    (Some(pre), Some(exp_idx))
                        if pre.queue_index == exp_idx
                            && mz
                                .queue
                                .get(exp_idx)
                                .is_some_and(|q| q.track.id == pre.track_id) =>
                    {
                        let next_track = mz.queue[exp_idx].track.clone();
                        if !mz.queue[exp_idx].auto_queued {
                            mz.autoplay_session.record_user_track(&next_track.id);
                        }
                        mz.transition_gen = mz.transition_gen.wrapping_add(1);
                        let new_gen = mz.transition_gen;
                        let now = Instant::now();
                        let started_at = Utc::now().timestamp();
                        let dur_ms = if next_track.duration_ms > 0 {
                            next_track.duration_ms
                        } else {
                            reported_dur_ms
                        };
                        // Guard against a renderer sampling Track N's tail position right across
                        // the boundary before resetting elapsed time to 0 on Track N+1.
                        let raw_pos = if reported_pos_ms <= 5_000 {
                            reported_pos_ms
                        } else {
                            0
                        };
                        let pos_ms = if dur_ms > 0 {
                            raw_pos.min(dur_ms)
                        } else {
                            raw_pos
                        };

                        mz.zone.state.status = PlaybackStatus::Playing;
                        mz.zone.state.current_track = Some(next_track.clone());
                        mz.zone.state.current_queue_index = Some(exp_idx);
                        mz.zone.state.position_ms = pos_ms;
                        mz.zone.state.duration_ms = dur_ms;
                        mz.position_anchor_ms = pos_ms;
                        mz.position_anchor_at = now;
                        mz.observed_playing_for_gen = true;
                        mz.stopped_since = None;
                        mz.startup_recovery_attempted = false;
                        mz.reset_acoustic_clock(now, pos_ms, false);
                        let gapless_sample = RendererClockSample {
                            status: PlaybackStatus::Playing,
                            position_ms: pos_ms,
                            output_buffer_delay_ms: mz.effective_position_reporting_lead_ms(),
                            sampled_at,
                            rtt_ms,
                        };
                        mz.acoustic_clock.observe(&gapless_sample);
                        mz.last_polled_raw_pos_ms = Some(pos_ms);
                        mz.seek_settle = Some((now + SEEK_SETTLE_WINDOW, pos_ms));
                        mz.last_previous_restart_at = None;
                        mz.zone.state.last_error = None;
                        mz.active_net_dsp = pre.net_dsp_overlay;

                        let updated_sp = if let Some(mut sp) = live_signal_path {
                            if let Some(ref overlay) = mz.active_net_dsp {
                                overlay.apply_to(&mut sp, dsp_telemetry);
                            } else {
                                sp.enforce_bit_perfect_invariants();
                            }
                            mz.zone.state.signal_path = Some(sp.clone());
                            Some(sp)
                        } else {
                            mz.zone.state.signal_path.clone()
                        };

                        mz.active_session = Some(ActivePlaySession {
                            track_id: next_track.id.clone(),
                            started_at,
                            started_instant: now,
                            track_duration_ms: dur_ms,
                            max_position_ms: pos_ms,
                            explicit_start: false,
                        });

                        let is_rasp_group = mz
                            .group_renderer
                            .as_ref()
                            .is_some_and(|g| g.is_rasp_enabled());
                        let is_group = mz.group_renderer.is_some() && !is_rasp_group;
                        let is_local_or_plugin = is_rasp_group
                            || (!is_group
                                && matches!(
                                    mz.renderer.kind(),
                                    RendererKind::LocalAlsa
                                        | RendererKind::LocalCoreAudio
                                        | RendererKind::LocalWasapi
                                        | RendererKind::ResonanceBridge
                                        | RendererKind::Plugin
                                ));

                        GaplessOutcome::Advanced(Box::new(GaplessAdvance {
                            next_idx: exp_idx,
                            next_track,
                            new_gen,
                            started_at,
                            state: mz.zone.state.clone(),
                            signal_path: updated_sp,
                            op_lock: Arc::clone(&mz.op_lock),
                            policy: mz.zone.bit_perfect_policy.clone(),
                            is_group,
                            is_local_or_plugin,
                        }))
                    }
                    _ => GaplessOutcome::FallbackReload,
                }
            }
        };

        match outcome {
            GaplessOutcome::Ignore => Ok(()),
            GaplessOutcome::FallbackReload => self.auto_advance_track(zone_id).await,
            GaplessOutcome::Advanced(adv) => {
                let GaplessAdvance {
                    next_idx,
                    next_track,
                    new_gen,
                    started_at,
                    state,
                    signal_path,
                    op_lock,
                    policy,
                    is_group,
                    is_local_or_plugin,
                } = *adv;
                info!(
                    zone = %zone_id,
                    track = %next_track.title,
                    queue_index = next_idx,
                    "synced zone metadata after hardware gapless track advance"
                );
                if let Some(ref sink) = self.telemetry_sink {
                    let sink = Arc::clone(sink);
                    let tid = next_track.id.clone();
                    let zid = zone_id.to_string();
                    tokio::spawn(async move {
                        sink.record_play_started(tid, zid, started_at).await;
                    });
                }
                if let Some(sp) = signal_path {
                    let _ = self.events.send(ServerEvent::SignalPathChanged {
                        zone_id: zone_id.to_string(),
                        signal_path: sp,
                    });
                }
                let _ = self.events.send(ServerEvent::ZoneStateChanged {
                    zone_id: zone_id.to_string(),
                    state,
                });

                if !is_group {
                    let active_net_dsp = if !is_local_or_plugin {
                        zone_dsp
                            .as_ref()
                            .map(|d| d.active_stages())
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    self.schedule_preload_next(
                        zone_id.to_string(),
                        next_idx,
                        next_track.id,
                        new_gen,
                        renderer,
                        op_lock,
                        zone_dsp,
                        active_net_dsp,
                        policy,
                    );
                }
                Ok(())
            }
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    async fn apply_poll_snapshot(
        &self,
        zone_id: &str,
        renderer: &Arc<dyn Renderer>,
        group_renderer: Option<&Arc<ZoneGroupRenderer>>,
        poll_gen: u64,
        snap: RendererTransportSnapshot,
    ) {
        self.apply_poll_snapshot_timed(
            zone_id,
            renderer,
            group_renderer,
            poll_gen,
            snap,
            Instant::now(),
            0,
            None,
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_poll_snapshot_timed(
        &self,
        zone_id: &str,
        renderer: &Arc<dyn Renderer>,
        group_renderer: Option<&Arc<ZoneGroupRenderer>>,
        poll_gen: u64,
        snap: RendererTransportSnapshot,
        sampled_at: Instant,
        rtt_ms: u32,
        companion_sample: Option<(RendererClockSample, u32)>,
    ) {
        struct AutoAdvanceGuard {
            inner: Arc<RwLock<PlaybackInner>>,
            zone_id: String,
        }
        impl Drop for AutoAdvanceGuard {
            fn drop(&mut self) {
                let inner = Arc::clone(&self.inner);
                let zid = std::mem::take(&mut self.zone_id);
                if let Ok(mut guard) = inner.try_write() {
                    if let Some(mz) = guard.zones.get_mut(&zid) {
                        mz.auto_advancing = false;
                    }
                } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        let mut guard = inner.write().await;
                        if let Some(mz) = guard.zones.get_mut(&zid) {
                            mz.auto_advancing = false;
                        }
                    });
                }
            }
        }

        if snap.gapless_advanced {
            let allow_gapless = {
                let mut guard = self.inner.write().await;
                match guard.zones.get_mut(zone_id) {
                    Some(mz)
                        if mz.transition_gen == poll_gen
                            && !mz.loading_track
                            && !mz.auto_advancing
                            && matches!(
                                mz.zone.state.status,
                                PlaybackStatus::Playing | PlaybackStatus::Buffering
                            ) =>
                    {
                        mz.auto_advancing = true;
                        true
                    }
                    _ => false,
                }
            };
            if !allow_gapless {
                return;
            }
            let manager = self.clone();
            let zid = zone_id.to_string();
            let reported_pos_ms = snap.position_ms;
            let reported_dur_ms = snap.duration_ms;
            let (gapless_sampled_at, gapless_rtt_ms) = match snap.clock_sample {
                Some(cs) => (cs.sampled_at, cs.rtt_ms),
                None => (sampled_at, rtt_ms),
            };
            tokio::spawn(async move {
                let _advance_guard = AutoAdvanceGuard {
                    inner: Arc::clone(&manager.inner),
                    zone_id: zid.clone(),
                };
                manager.flush_play_session(&zid, true).await;
                let still_current = {
                    let guard = manager.inner.read().await;
                    guard
                        .zones
                        .get(&zid)
                        .is_some_and(|mz| mz.transition_gen == poll_gen && !mz.loading_track)
                };
                if !still_current {
                    return;
                }
                if let Err(e) = manager
                    .complete_gapless_advance(
                        &zid,
                        poll_gen,
                        reported_pos_ms,
                        reported_dur_ms,
                        gapless_sampled_at,
                        gapless_rtt_ms,
                    )
                    .await
                {
                    warn!(zone = %zid, error = %e, "gapless queue advance failed");
                }
            });
            return;
        }

        if snap.track_finished {
            let allow_finish = {
                let mut guard = self.inner.write().await;
                match guard.zones.get_mut(zone_id) {
                    Some(mz)
                        if mz.transition_gen == poll_gen
                            && !mz.loading_track
                            && !mz.auto_advancing
                            && matches!(
                                mz.zone.state.status,
                                PlaybackStatus::Playing | PlaybackStatus::Buffering
                            ) =>
                    {
                        let now = Instant::now();
                        let allowed = if let Some((deadline, _target_ms)) = mz.seek_settle
                            && now < deadline
                        {
                            let expected = mz.interpolated_position_ms();
                            let dur = mz.zone.state.duration_ms;
                            dur > 0 && expected + SEEK_SETTLE_TOLERANCE_MS >= dur
                        } else {
                            true
                        };
                        if allowed {
                            mz.auto_advancing = true;
                        } else {
                            // Suppressed startup transient Stopped: keep VU meters silent and start
                            // the stopped timer so persistent silence still recovers/fails cleanly.
                            mz.renderer_buffering = true;
                            mz.stopped_since.get_or_insert(sampled_at);
                        }
                        allowed
                    }
                    _ => false,
                }
            };
            if !allow_finish {
                return;
            }
            info!(zone = %zone_id, "track finished, advancing queue");
            let manager = self.clone();
            let zid = zone_id.to_string();
            tokio::spawn(async move {
                let _advance_guard = AutoAdvanceGuard {
                    inner: Arc::clone(&manager.inner),
                    zone_id: zid.clone(),
                };
                manager.flush_play_session(&zid, true).await;
                let still_current = {
                    let guard = manager.inner.read().await;
                    guard
                        .zones
                        .get(&zid)
                        .is_some_and(|mz| mz.transition_gen == poll_gen && !mz.loading_track)
                };
                if !still_current {
                    return;
                }
                if let Err(e) = manager.auto_advance_track(&zid).await {
                    warn!(zone = %zid, error = %e, "queue advance failed");
                }
            });
            return;
        }

        let fresh_group_info = match group_renderer {
            Some(gr) => Some(gr.group_info().await),
            None => None,
        };
        let live_signal_path = renderer.current_signal_path();
        let live_caps = renderer.capabilities();
        let zone_dsp = self.zone_dsp_pipeline(zone_id);
        let sw_vol = zone_dsp.as_ref().and_then(|d| d.software_volume());
        let sw_muted = zone_dsp.as_ref().and_then(|d| d.software_muted());
        let mut changed_pos = false;
        let mut changed_signal_path: Option<SignalPath> = None;
        type StartupRecoveryTarget = (Arc<dyn Renderer>, Arc<tokio::sync::Mutex<()>>);
        let mut startup_recovery: Option<StartupRecoveryTarget> = None;
        let mut unexpected_stop_state: Option<PlaybackState> = None;
        let mut delayed_eof_advance = false;
        let duration_ms;
        {
            let mut guard = self.inner.write().await;
            let Some(mz) = guard.zones.get_mut(zone_id) else {
                return;
            };
            if mz.transition_gen != poll_gen
                || mz.loading_track
                || !matches!(
                    mz.zone.state.status,
                    PlaybackStatus::Playing | PlaybackStatus::Buffering
                )
            {
                return;
            }

            let now = Instant::now();
            match snap.status {
                PlaybackStatus::Playing => {
                    mz.observed_playing_for_gen = true;
                    mz.stopped_since = None;
                }
                PlaybackStatus::Buffering => {
                    mz.stopped_since = None;
                    mz.renderer_buffering = true;
                }
                PlaybackStatus::Stopped => {
                    mz.renderer_buffering = true;
                    let since = *mz.stopped_since.get_or_insert(sampled_at);
                    let stopped_for = sampled_at.saturating_duration_since(since);
                    if !mz.observed_playing_for_gen
                        && !mz.startup_recovery_attempted
                        && stopped_for >= STARTUP_STOPPED_RECOVERY_DELAY
                    {
                        mz.startup_recovery_attempted = true;
                        startup_recovery = Some((Arc::clone(&mz.renderer), Arc::clone(&mz.op_lock)));
                    } else if stopped_for >= UNEXPECTED_STOP_FAILSAFE_DELAY && !mz.auto_advancing {
                        let expected = mz.interpolated_position_ms();
                        let dur = mz.zone.state.duration_ms;
                        if mz.observed_playing_for_gen
                            && dur > 0
                            && expected.saturating_add(5_000) >= dur
                        {
                            mz.auto_advancing = true;
                            delayed_eof_advance = true;
                        } else {
                            let msg = if !mz.observed_playing_for_gen {
                                "The playback device did not start audio output (it may be busy or switching inputs). Please try again."
                            } else {
                                "The playback device stopped unexpectedly. Please try again."
                            };
                            mz.zone.state.status = PlaybackStatus::Error;
                            mz.zone.state.last_error = Some(msg.to_string());
                            mz.renderer_buffering = false;
                            mz.stopped_since = None;
                            mz.preloaded_next = None;
                            mz.active_stream_urls.clear();
                            unexpected_stop_state = Some(mz.zone.state.clone());
                        }
                    }
                }
                PlaybackStatus::Paused | PlaybackStatus::Error => {}
            }

            let mut accept_position = unexpected_stop_state.is_none() && !delayed_eof_advance;
            if accept_position && let Some((deadline, _target_ms)) = mz.seek_settle {
                let expected = mz.interpolated_position_ms();
                let pos_matches = !snap.position_unavailable
                    && snap.position_ms.abs_diff(expected) <= SEEK_SETTLE_TOLERANCE_MS;
                if pos_matches || now >= deadline {
                    mz.seek_settle = None;
                } else {
                    accept_position = false;
                }
            }

            if accept_position {
                if snap.status == PlaybackStatus::Playing {
                    mz.renderer_buffering = false;
                    let effective_lead_ms = mz.effective_position_reporting_lead_ms();
                    let observed_tl = if let Some((comp_sample, comp_res)) = companion_sample
                        && comp_sample.status == PlaybackStatus::Playing
                    {
                        mz.companion_miss_streak = 0;
                        mz.acoustic_clock.ensure_resolution(comp_res);
                        mz.last_polled_raw_pos_ms = Some(comp_sample.position_ms);
                        mz.acoustic_clock.observe(&comp_sample)
                    } else {
                        let using_companion_clock =
                            mz.acoustic_clock.resolution_ms() <= MAX_PRECISE_RESOLUTION_MS
                                && renderer.position_resolution_ms() > MAX_PRECISE_RESOLUTION_MS;
                        let can_coast_companion = using_companion_clock
                            && mz.companion_miss_streak < COMPANION_MISS_GRACE_POLLS
                            && (snap.position_unavailable
                                || mz.acoustic_clock.timeline().is_some_and(|tl| {
                                    let pred_raw =
                                        tl.pos_at_f64(sampled_at) + effective_lead_ms as f64;
                                    let coarse_center = snap.position_ms as f64
                                        + (renderer.position_resolution_ms() as f64 * 0.5);
                                    (coarse_center - pred_raw).abs() <= 2_500.0
                                }));
                        if can_coast_companion {
                            mz.companion_miss_streak = mz.companion_miss_streak.saturating_add(1);
                            mz.acoustic_clock.timeline()
                        } else if snap.position_unavailable {
                            // Transient Time / GetPositionInfo failure while still Playing: preserve
                            // the existing acoustic clock instead of poisoning it with 0 ms.
                            mz.acoustic_clock.timeline()
                        } else {
                            mz.companion_miss_streak = 0;
                            mz.acoustic_clock
                                .ensure_resolution(renderer.position_resolution_ms());
                            let mut sample = snap.clock_sample.unwrap_or(RendererClockSample {
                                status: snap.status,
                                position_ms: snap.position_ms,
                                output_buffer_delay_ms: effective_lead_ms,
                                sampled_at,
                                rtt_ms,
                            });
                            sample.output_buffer_delay_ms =
                                sample.output_buffer_delay_ms.max(effective_lead_ms);
                            mz.last_polled_raw_pos_ms = Some(sample.position_ms);
                            mz.acoustic_clock.observe(&sample)
                        }
                    };

                    if let Some(tl) = observed_tl {
                        mz.maybe_record_learned_startup(tl);
                    }
                } else if matches!(
                    snap.status,
                    PlaybackStatus::Buffering | PlaybackStatus::Stopped
                ) {
                    mz.renderer_buffering = true;
                }

                if !snap.position_unavailable {
                    if mz.zone.state.position_ms != snap.position_ms {
                        mz.zone.state.position_ms = snap.position_ms;
                        mz.position_anchor_ms = snap.position_ms;
                        mz.position_anchor_at = now;
                        changed_pos = true;
                    } else if snap.position_ms == 0 {
                        // Prevent wall-clock anchor from racing ahead while the streamer sits at 0 ms.
                        mz.position_anchor_ms = 0;
                        mz.position_anchor_at = now;
                    }
                    if let Some(ref mut sess) = mz.active_session {
                        sess.max_position_ms = sess.max_position_ms.max(snap.position_ms);
                        if snap.duration_ms > 0 {
                            sess.track_duration_ms = snap.duration_ms;
                        }
                    }
                }
                if snap.duration_ms > 0 {
                    mz.zone.state.duration_ms = snap.duration_ms;
                }
            }

            if let Some(v) = sw_vol {
                mz.zone.capabilities.supports_hardware_volume = true;
                mz.zone.state.hardware_volume = Some(v);
                mz.zone.state.muted = sw_muted.unwrap_or(false);
            } else if live_caps.supports_hardware_volume {
                mz.zone.capabilities.supports_hardware_volume = true;
                mz.zone.state.hardware_volume = snap.hardware_volume;
                mz.zone.state.muted = snap.muted;
            } else {
                mz.zone.capabilities.supports_hardware_volume = false;
                mz.zone.state.hardware_volume = None;
                mz.zone.state.muted = false;
            }
            if let Some(mut sp) = live_signal_path {
                if let Some(ref overlay) = mz.active_net_dsp {
                    overlay.apply_to(&mut sp, zone_dsp.as_ref().and_then(|d| d.telemetry()));
                } else {
                    sp.enforce_bit_perfect_invariants();
                }
                if mz.zone.state.signal_path.as_ref() != Some(&sp) {
                    mz.zone.state.signal_path = Some(sp.clone());
                    changed_signal_path = Some(sp);
                }
            }
            if let Some(ginfo) = fresh_group_info {
                mz.zone.group = Some(ginfo);
            }
            duration_ms = mz.zone.state.duration_ms;
        }

        if let Some((rec_renderer, op_lock)) = startup_recovery {
            let manager = self.clone();
            let zid = zone_id.to_string();
            tokio::spawn(async move {
                let _op_guard = op_lock.lock().await;
                let still_waiting = {
                    let guard = manager.inner.read().await;
                    guard.zones.get(&zid).is_some_and(|mz| {
                        mz.transition_gen == poll_gen
                            && !mz.loading_track
                            && !mz.observed_playing_for_gen
                            && mz.zone.state.status == PlaybackStatus::Playing
                    })
                };
                if !still_waiting {
                    return;
                }
                match rec_renderer.resume().await {
                    Ok(()) => info!(
                        zone = %zid,
                        "re-triggered playback on streamer that remained Stopped after load"
                    ),
                    Err(e) => warn!(
                        zone = %zid,
                        error = %e,
                        "startup playback recovery kick failed"
                    ),
                }
            });
        }

        if delayed_eof_advance {
            let manager = self.clone();
            let zid = zone_id.to_string();
            tokio::spawn(async move {
                let _advance_guard = AutoAdvanceGuard {
                    inner: Arc::clone(&manager.inner),
                    zone_id: zid.clone(),
                };
                manager.flush_play_session(&zid, true).await;
                let still_current = {
                    let guard = manager.inner.read().await;
                    guard
                        .zones
                        .get(&zid)
                        .is_some_and(|mz| mz.transition_gen == poll_gen && !mz.loading_track)
                };
                if still_current && let Err(e) = manager.auto_advance_track(&zid).await {
                    warn!(zone = %zid, error = %e, "delayed EOF queue advance failed");
                }
            });
            return;
        }

        if let Some(failed_state) = unexpected_stop_state {
            self.flush_play_session(zone_id, false).await;
            warn!(
                zone = %zone_id,
                error = ?failed_state.last_error,
                "zone remained Stopped while expected to be Playing; transitioning out of Playing"
            );
            let _ = self.events.send(ServerEvent::ZoneStateChanged {
                zone_id: zone_id.to_string(),
                state: failed_state,
            });
            return;
        }

        if let Some(sp) = changed_signal_path {
            let _ = self.events.send(ServerEvent::SignalPathChanged {
                zone_id: zone_id.to_string(),
                signal_path: sp,
            });
        }
        if changed_pos {
            let _ = self.events.send(ServerEvent::TrackPositionChanged {
                zone_id: zone_id.to_string(),
                position_ms: snap.position_ms,
                duration_ms,
            });
        }
    }

    async fn get_renderer_and_lock(
        &self,
        zone_id: &str,
    ) -> Result<(Arc<dyn Renderer>, Arc<tokio::sync::Mutex<()>>, u64)> {
        let guard = self.inner.read().await;
        guard
            .zones
            .get(zone_id)
            .map(|mz| {
                (
                    Arc::clone(&mz.renderer),
                    Arc::clone(&mz.op_lock),
                    mz.transition_gen,
                )
            })
            .ok_or_else(|| ResonanceError::ZoneNotFound(zone_id.to_string()))
    }

    async fn update_status_if_gen(&self, zone_id: &str, status: PlaybackStatus, expected_gen: u64) {
        let state = {
            let mut guard = self.inner.write().await;
            let Some(mz) = guard.zones.get_mut(zone_id) else {
                return;
            };
            if mz.transition_gen != expected_gen {
                return;
            }
            let now = Instant::now();
            if status == PlaybackStatus::Paused
                && mz.zone.state.status == PlaybackStatus::Playing
            {
                let frozen = mz
                    .meter_acoustic_position_ms(now)
                    .unwrap_or_else(|| mz.interpolated_position_ms());
                mz.zone.state.position_ms = frozen;
                mz.position_anchor_ms = frozen;
                mz.position_anchor_at = now;
                mz.renderer_buffering = false;
                mz.stopped_since = None;
            } else if status == PlaybackStatus::Playing {
                let resume_pos = mz.zone.state.position_ms;
                mz.position_anchor_ms = resume_pos;
                mz.position_anchor_at = now;
                mz.stopped_since = None;
                mz.reset_acoustic_clock(now, resume_pos, false);
            }
            mz.zone.state.status = status;
            mz.zone.state.clone()
        };
        let _ = self.events.send(ServerEvent::ZoneStateChanged {
            zone_id: zone_id.to_string(),
            state,
        });
    }

    async fn build_playable_stream(&self, track: &Track) -> PlayableStream {
        let base = self.stream_base_url.read().await.clone();
        let ext = track.codec.file_extension();
        let raw_stream_url = format!("{base}/stream/track/{}.{ext}", track.id);
        let lossless_wav_url = format!("{base}/stream/track/{}/lossless.wav", track.id);
        let artwork_url = track
            .artwork_id
            .as_ref()
            .map(|aid| format!("{base}/api/v1/artwork/{aid}"));
        PlayableStream {
            track: track.clone(),
            raw_stream_url,
            lossless_wav_url,
            artwork_url,
        }
    }
}

fn extract_volumio_mdns_candidates(records: &[MdnsServiceRecord]) -> Vec<(String, String)> {
    let mut by_ip: HashMap<String, (String, bool)> = HashMap::new();
    for rec in records {
        let ip = rec.ip.to_string();
        let txt_name = rec
            .txt
            .iter()
            .find(|(k, v)| k.eq_ignore_ascii_case("volumioname") && !v.trim().is_empty())
            .map(|(_, v)| v.trim().to_string());
        let has_txt = txt_name.is_some();
        let name = txt_name
            .unwrap_or_else(|| rec.instance_name.trim_end_matches('.').trim().to_string());
        let name = if name.is_empty() {
            format!("Volumio ({ip})")
        } else {
            name
        };
        match by_ip.get_mut(&ip) {
            Some((existing_name, existing_from_txt)) => {
                if has_txt && !*existing_from_txt {
                    *existing_name = name;
                    *existing_from_txt = true;
                }
            }
            None => {
                by_ip.insert(ip, (name, has_txt));
            }
        }
    }
    let mut out: Vec<(String, String)> = by_ip
        .into_iter()
        .map(|(ip, (name, _))| (ip, name))
        .collect();
    out.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    out
}

#[derive(Debug, Clone)]
struct DiscoveredHostProfile {
    ip: IpAddr,
    friendly_name: Option<String>,
    name_priority: u8,
    is_volumio: bool,
    has_upnp: bool,
    has_openhome: bool,
    has_mpd: bool,
    has_bridge: bool,
}

impl DiscoveredHostProfile {
    fn new(ip: IpAddr) -> Self {
        Self {
            ip,
            friendly_name: None,
            name_priority: 0,
            is_volumio: false,
            has_upnp: false,
            has_openhome: false,
            has_mpd: false,
            has_bridge: false,
        }
    }

    fn record_name(&mut self, candidate: Option<String>, priority: u8) {
        if let Some(name) = candidate
            && !name.is_empty()
            && priority >= self.name_priority
            && (priority > self.name_priority || self.friendly_name.is_none())
        {
            self.friendly_name = Some(name);
            self.name_priority = priority;
        }
    }
}

fn is_ephemeral_client_bridge_device(dev: &DiscoveredDevice) -> bool {
    dev.id.starts_with("bridge:rb-client-")
}

fn extract_lan_probe_ip(address: &str) -> Option<IpAddr> {
    let first_token = address.split_whitespace().next().unwrap_or(address).trim();
    if first_token.is_empty() {
        return None;
    }
    let ip = if let Ok(url) = Url::parse(first_token)
        && let Some(host) = url.host_str()
    {
        host.trim_matches(|c| c == '[' || c == ']').parse::<IpAddr>().ok()?
    } else if let Ok(sa) = first_token.parse::<std::net::SocketAddr>() {
        sa.ip()
    } else if let Ok(ip) = first_token.parse::<IpAddr>() {
        ip
    } else {
        let (host, _) = parse_host_port(first_token, 0);
        host.trim_matches(|c| c == '[' || c == ']').parse::<IpAddr>().ok()?
    };

    let valid = match ip {
        IpAddr::V4(v4) => {
            !v4.is_loopback()
                && !v4.is_unspecified()
                && !v4.is_multicast()
                && v4 != std::net::Ipv4Addr::new(169, 254, 169, 254)
                && v4 != std::net::Ipv4Addr::new(100, 100, 100, 200)
        }
        IpAddr::V6(v6) => !v6.is_loopback() && !v6.is_unspecified() && !v6.is_multicast(),
    };
    valid.then_some(ip)
}

fn clean_host_friendly_name(raw: &str) -> Option<String> {
    let mut name = raw.trim();
    for suffix in [
        "-UPnP/AV",
        " - UPnP/AV",
        " (UPnP/AV)",
        " (UPnP)",
        " (OpenHome)",
        " (AirPlay)",
        " [AirPlay]",
        " (Chromecast)",
        " (MPD)",
    ] {
        if let Some(stripped) = name.strip_suffix(suffix) {
            name = stripped.trim();
        }
    }
    (!name.is_empty()).then(|| name.to_string())
}

fn build_discovered_host_profiles(
    devices: &[DiscoveredDevice],
    volumio_mdns_candidates: &[(String, String)],
) -> HashMap<IpAddr, DiscoveredHostProfile> {
    let mut profiles: HashMap<IpAddr, DiscoveredHostProfile> = HashMap::new();

    for dev in devices {
        if matches!(
            dev.renderer_kind,
            RendererKind::LocalAlsa | RendererKind::LocalCoreAudio | RendererKind::LocalWasapi
        ) || is_ephemeral_client_bridge_device(dev)
        {
            continue;
        }
        let Some(ip) = extract_lan_probe_ip(&dev.address) else {
            continue;
        };
        let entry = profiles
            .entry(ip)
            .or_insert_with(|| DiscoveredHostProfile::new(ip));
        match dev.renderer_kind {
            RendererKind::UpnpAv => {
                entry.has_upnp = true;
                entry.record_name(clean_host_friendly_name(&dev.name), 1);
            }
            RendererKind::OpenHome => {
                entry.has_openhome = true;
                entry.record_name(clean_host_friendly_name(&dev.name), 2);
            }
            RendererKind::Mpd => {
                entry.has_mpd = true;
                entry.record_name(clean_host_friendly_name(&dev.name), 2);
            }
            RendererKind::ResonanceBridge => {
                entry.has_bridge = true;
                entry.record_name(clean_host_friendly_name(&dev.name), 1);
            }
            _ => {
                entry.record_name(clean_host_friendly_name(&dev.name), 2);
            }
        }
        if dev
            .manufacturer
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case("volumio"))
            || dev.discovery_method.contains("volumio")
        {
            entry.is_volumio = true;
        }
    }

    for (ip_str, name) in volumio_mdns_candidates {
        let Some(ip) = extract_lan_probe_ip(ip_str) else {
            continue;
        };
        let entry = profiles
            .entry(ip)
            .or_insert_with(|| DiscoveredHostProfile::new(ip));
        entry.is_volumio = true;
        entry.record_name(clean_host_friendly_name(name), 3);
    }

    profiles
}

async fn probe_http_upnp_fallback_hosts(
    ips: &[IpAddr],
    protocols: &ProtocolsConfig,
) -> Vec<DiscoveredDevice> {
    let Ok(http) = Client::builder()
        .connect_timeout(Duration::from_millis(700))
        .timeout(Duration::from_millis(1200))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    else {
        return Vec::new();
    };

    let mut set = tokio::task::JoinSet::new();
    for &ip in ips {
        let host_url = match ip {
            IpAddr::V4(v4) => v4.to_string(),
            IpAddr::V6(v6) => format!("[{v6}]"),
        };
        for port in [49152_u16, 49153, 49154, 49155] {
            let c = http.clone();
            let url = format!("http://{host_url}:{port}/description.xml");
            set.spawn(async move {
                inspect_device_description_url_all(&c, &url, "host-probe-upnp")
                    .await
                    .unwrap_or_default()
            });
        }
    }

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    while let Some(joined) = set.join_next().await {
        let Ok(devs) = joined else {
            continue;
        };
        for dev in devs {
            let allowed = match dev.renderer_kind {
                RendererKind::UpnpAv => protocols.enable_upnp,
                RendererKind::OpenHome => protocols.enable_openhome,
                _ => false,
            };
            if allowed && seen.insert(dev.id.clone()) {
                out.push(dev);
            }
        }
    }
    out
}

async fn probe_mpd_hosts(targets: &[DiscoveredHostProfile]) -> Vec<DiscoveredDevice> {
    if targets.is_empty() {
        return Vec::new();
    }
    let mut set = tokio::task::JoinSet::new();
    for target in targets {
        let ip_str = target.ip.to_string();
        let friendly_name = target.friendly_name.clone();
        let is_volumio = target.is_volumio;
        let method = if is_volumio {
            "mdns-volumio-mpd"
        } else {
            "host-probe-mpd"
        };
        set.spawn(async move {
            let res = tokio::time::timeout(
                Duration::from_millis(900),
                inspect_mpd_endpoint(&ip_str, 6600, None, friendly_name, method),
            )
            .await;
            let Ok(Ok(mut dev)) = res else {
                return None;
            };
            if is_volumio {
                dev.manufacturer = Some("Volumio".into());
                if dev
                    .model
                    .as_deref()
                    .is_none_or(|m| m.is_empty() || m.starts_with("MPD"))
                {
                    dev.model = Some("Volumio (MPD)".into());
                }
            }
            Some(dev)
        });
    }

    let mut out = Vec::new();
    while let Some(joined) = set.join_next().await {
        if let Ok(Some(dev)) = joined {
            out.push(dev);
        }
    }
    out
}

async fn probe_bridge_hosts(
    ips: &[IpAddr],
) -> Vec<(
    DiscoveredDevice,
    String,
    resonance_renderers::bridge_client::BridgeClient,
)> {
    if ips.is_empty() {
        return Vec::new();
    }
    let mut set = tokio::task::JoinSet::new();
    for &ip in ips {
        let base_url = match ip {
            IpAddr::V4(v4) => format!("http://{v4}:8766"),
            IpAddr::V6(v6) => format!("http://[{v6}]:8766"),
        };
        set.spawn(async move {
            tokio::time::timeout(
                Duration::from_millis(900),
                inspect_bridge_endpoint(&base_url, None, "host-probe-bridge"),
            )
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default()
        });
    }

    let mut out = Vec::new();
    while let Some(joined) = set.join_next().await {
        if let Ok(entries) = joined {
            out.extend(entries);
        }
    }
    out
}

fn mpd_connection_params(device: &DiscoveredDevice) -> (String, u16, Option<String>) {
    device
        .control_url
        .as_deref()
        .and_then(|u| Url::parse(u).ok())
        .map(|u| {
            (
                u.host_str().unwrap_or("127.0.0.1").to_string(),
                u.port().unwrap_or(6600),
                u.password().map(str::to_string),
            )
        })
        .unwrap_or_else(|| {
            let (h, p) = parse_host_port(&device.address, 6600);
            (h, p, None)
        })
}

fn build_network_renderer(device: DiscoveredDevice) -> Result<Arc<dyn Renderer>> {
    match device.renderer_kind {
        RendererKind::OpenHome => Ok(Arc::new(OpenHomeRenderer::from_device(device)?)),
        RendererKind::UpnpAv => Ok(Arc::new(UpnpAvRenderer::from_device(device)?)),
        RendererKind::Mpd => {
            let (host, port, password) = mpd_connection_params(&device);
            Ok(Arc::new(MpdRenderer::new(device, host, port, password)))
        }
        other => Err(ResonanceError::Protocol {
            protocol: format!("{other:?}"),
            message: "unsupported network renderer kind".into(),
        }),
    }
}

/// Resolve (or reuse a cached) same-host [`MpdRenderer`] companion for a whole-second
/// OpenHome / UPnP AV zone (e.g. Volumio) so active VU meters can read MPD's sub-second
/// ALSA-compensated clock when MPD verifiably plays the same stream.
fn resolve_companion_mpd(
    devices: &HashMap<String, DiscoveredDevice>,
    device_id: &str,
    renderer: &dyn Renderer,
    existing: Option<&(String, String, Arc<MpdRenderer>)>,
) -> Option<(String, String, Arc<MpdRenderer>)> {
    let dev = devices.get(device_id)?;
    if !matches!(dev.renderer_kind, RendererKind::OpenHome | RendererKind::UpnpAv)
        || renderer.position_resolution_ms() <= MAX_PRECISE_RESOLUTION_MS
    {
        return None;
    }
    let ip = extract_lan_probe_ip(&dev.address)?;
    let mut mpd_candidates: Vec<&DiscoveredDevice> = devices
        .values()
        .filter(|d| {
            d.renderer_kind == RendererKind::Mpd && extract_lan_probe_ip(&d.address) == Some(ip)
        })
        .collect();
    mpd_candidates.sort_by(|a, b| a.id.cmp(&b.id));
    let mpd_dev = mpd_candidates.first()?;
    if let Some((cached_id, cached_addr, cached_mpd)) = existing
        && cached_id == &mpd_dev.id
        && cached_addr == &mpd_dev.address
    {
        return Some((
            cached_id.clone(),
            cached_addr.clone(),
            Arc::clone(cached_mpd),
        ));
    }
    let (host, port, password) = mpd_connection_params(mpd_dev);
    let mpd = Arc::new(MpdRenderer::new((*mpd_dev).clone(), host, port, password));
    Some((mpd_dev.id.clone(), mpd_dev.address.clone(), mpd))
}

fn evict_oldest_meter_timeline(cache: &mut HashMap<String, MeterTimelineEntry>) {
    while cache.len() >= MAX_CACHED_METER_TIMELINES {
        let oldest_key = cache
            .iter()
            .filter_map(|(k, v)| match v {
                MeterTimelineEntry::Ready { last_used, .. } => Some((k.clone(), *last_used)),
                MeterTimelineEntry::Loading => None,
            })
            .min_by_key(|(_, ts)| *ts)
            .map(|(k, _)| k);
        let Some(key) = oldest_key else {
            break;
        };
        if let Some(MeterTimelineEntry::Ready { timeline, .. }) = cache.remove(&key) {
            timeline.cancel();
        }
    }
}

fn parse_host_port(addr: &str, default_port: u16) -> (String, u16) {
    if let Some((h, p)) = addr.rsplit_once(':')
        && let Ok(port) = p.parse::<u16>()
    {
        return (h.to_string(), port);
    }
    (addr.to_string(), default_port)
}

#[cfg(test)]
mod multi_protocol_tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    struct StubNetworkRenderer {
        id: String,
    }

    #[async_trait]
    impl Renderer for StubNetworkRenderer {
        fn id(&self) -> &str {
            &self.id
        }

        fn name(&self) -> &str {
            "Stub Network Streamer"
        }

        fn kind(&self) -> RendererKind {
            RendererKind::OpenHome
        }

        fn capabilities(&self) -> DeviceCapabilities {
            DeviceCapabilities::default()
        }

        async fn load_and_play(
            &self,
            stream: &PlayableStream,
            _policy: &BitPerfectPolicy,
        ) -> Result<SignalPath> {
            let spec = resonance_core::AudioFormatSpec {
                codec: stream.track.codec,
                sample_rate: stream.track.sample_rate,
                bit_depth: stream.track.bit_depth,
                channels: stream.track.channels,
            };
            Ok(SignalPath {
                verdict: resonance_core::BitPerfectVerdict::VerifiedBitPerfect,
                source_format: spec.clone(),
                output_format: spec,
                exclusive_mode: false,
                software_volume_bypassed: true,
                hardware_clock_rate_hz: stream.track.sample_rate,
                stages: Vec::new(),
                dsp_telemetry: None,
            })
        }

        async fn pause(&self) -> Result<()> {
            Ok(())
        }

        async fn resume(&self) -> Result<()> {
            Ok(())
        }

        async fn stop(&self) -> Result<()> {
            Ok(())
        }

        async fn seek(&self, _position_ms: u64) -> Result<()> {
            Ok(())
        }

        async fn set_volume(&self, _level: u8) -> Result<()> {
            Ok(())
        }

        async fn set_mute(&self, _muted: bool) -> Result<()> {
            Ok(())
        }

        async fn poll_state(&self) -> Result<RendererTransportSnapshot> {
            Ok(RendererTransportSnapshot {
                status: PlaybackStatus::Playing,
                position_ms: 0,
                duration_ms: 2_000,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: false,
            })
        }
    }

    #[tokio::test]
    async fn test_network_zone_meters_reflect_real_quiet_and_loud_pcm_levels() {
        use resonance_audio::build_pcm_wav_header;
        use std::f32::consts::PI;

        let sr = 44_100u32;
        let half_frames = sr as usize; // 1.0s quiet (-38 dBFS), 1.0s loud (-6 dBFS)
        let mut pcm = Vec::with_capacity(half_frames * 2 * 4);
        for i in 0..half_frames {
            let phase = 2.0 * PI * 440.0 * (i as f32) / (sr as f32);
            let s = (phase.sin() * 0.0126 * 32767.0).round() as i16;
            pcm.extend_from_slice(&s.to_le_bytes());
            pcm.extend_from_slice(&s.to_le_bytes());
        }
        for i in 0..half_frames {
            let phase = 2.0 * PI * 1000.0 * (i as f32) / (sr as f32);
            let s = (phase.sin() * 0.5 * 32767.0).round() as i16;
            pcm.extend_from_slice(&s.to_le_bytes());
            pcm.extend_from_slice(&s.to_le_bytes());
        }

        let wav_path = std::env::temp_dir().join(format!("resonance_meter_test_{}.wav", Uuid::new_v4()));
        {
            let header = build_pcm_wav_header(2, sr, 16, Some(pcm.len() as u32));
            let mut full = Vec::with_capacity(44 + pcm.len());
            full.extend_from_slice(&header);
            full.extend_from_slice(&pcm);
            std::fs::write(&wav_path, &full).unwrap();
        }

        let (ev_tx, _) = broadcast::channel(32);
        let pm = PlaybackManager::new(
            "http://127.0.0.1:8765".into(),
            BitPerfectPolicy::default(),
            ev_tx,
        );
        let zone_id = "stub-openhome-1".to_string();
        let dev = DiscoveredDevice {
            id: zone_id.clone(),
            name: "Stub Network Streamer".into(),
            manufacturer: Some("Test".into()),
            model: Some("Streamer".into()),
            address: "127.0.0.1".into(),
            renderer_kind: RendererKind::OpenHome,
            status: DeviceStatus::Online,
            capabilities: DeviceCapabilities::default(),
            discovery_method: "test".into(),
            control_url: None,
            rendering_control_url: None,
            connection_manager_url: None,
            openhome_playlist_url: None,
            openhome_volume_url: None,
            openhome_time_url: None,
            last_error: None,
        };
        pm.register_device_and_zone(
            dev,
            Arc::new(StubNetworkRenderer {
                id: zone_id.clone(),
            }),
            ZoneKind::SingleRenderer,
        )
        .await;

        let track = Track {
            id: Uuid::new_v4().to_string(),
            album_id: Some("al1".into()),
            album_title: Some("Test Album".into()),
            artist_id: Some("a1".into()),
            artist_name: Some("Test".into()),
            title: "Quiet Then Loud".into(),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 2_000,
            composer: None,
            genre: None,
            year: None,
            codec: resonance_core::AudioCodec::Wav,
            sample_rate: sr,
            bit_depth: 16,
            channels: 2,
            file_path: wav_path.display().to_string(),
            file_size_bytes: (44 + pcm.len()) as u64,
            artwork_id: None,
            created_at: 0,
        };

        // Before playback starts, meters are at silence floor
        let idle = pm.get_zone_meters(&zone_id).await.unwrap();
        assert!(idle.left_rms_db <= -59.9);

        pm.play_tracks(&zone_id, vec![track], 0).await.unwrap();

        // Seek to quiet first half (500 ms) and wait briefly for background timeline decode
        pm.seek(&zone_id, 500).await.unwrap();
        let mut quiet = resonance_core::AudioMeterSnapshot::default();
        for _ in 0..30 {
            quiet = pm.get_zone_meters(&zone_id).await.unwrap();
            if quiet.left_rms_db > -59.0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            quiet.left_rms_db < -34.0 && quiet.left_rms_db > -48.0,
            "quiet passage should read around -41 dBFS, got {}",
            quiet.left_rms_db
        );

        // Seek to loud second half (1500 ms) and wait briefly if the second batch is still flushing
        pm.seek(&zone_id, 1500).await.unwrap();
        let mut loud = resonance_core::AudioMeterSnapshot::default();
        for _ in 0..30 {
            loud = pm.get_zone_meters(&zone_id).await.unwrap();
            if loud.left_rms_db > -59.0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            loud.left_rms_db > -13.0,
            "loud passage should read near -9 dBFS, got {}",
            loud.left_rms_db
        );
        assert!(loud.left_rms_db > quiet.left_rms_db + 25.0);

        // Pausing immediately drops meters back to silent floor
        pm.pause(&zone_id).await.unwrap();
        let paused = pm.get_zone_meters(&zone_id).await.unwrap();
        assert!(paused.left_rms_db <= -59.9);

        let _ = std::fs::remove_file(&wav_path);
    }

    #[tokio::test]
    async fn test_playback_manager_open_protocol_registration_for_mpd_and_slimproto() {
        let (ev_tx, _) = broadcast::channel(64);
        let pm = PlaybackManager::new(
            "http://127.0.0.1:8765".into(),
            BitPerfectPolicy::default(),
            ev_tx,
        );

        // Live mock MPD registration (`mpd://`)
        let mpd_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mpd_port = mpd_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (sock, _) = mpd_listener.accept().await.unwrap();
            let (r, mut w) = sock.into_split();
            let mut reader = BufReader::new(r);
            w.write_all(b"OK MPD 0.23.15\n").await.unwrap();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    break;
                }
                let cmd = line.trim();
                if cmd == "decoders" {
                    w.write_all(b"plugin: flac\nsuffix: flac\nOK\n").await.unwrap();
                } else if cmd == "status" {
                    w.write_all(b"volume: 100\nstate: stop\nOK\n").await.unwrap();
                } else {
                    w.write_all(b"OK\n").await.unwrap();
                }
            }
        });
        let mpd_dev = pm
            .add_manual_device(&format!("mpd://127.0.0.1:{mpd_port}"))
            .await
            .expect("register mpd://");
        assert_eq!(mpd_dev.renderer_kind, RendererKind::Mpd);

        // SlimProto server auto-registers a live connecting Squeezelite player
        let slim_srv = pm
            .start_slimproto_server("127.0.0.1:0", 8765, false)
            .await
            .expect("start SlimProto server");
        let mut client = TcpStream::connect(slim_srv.bound_addr()).await.unwrap();
        let mut helo = vec![0u8; 36];
        helo[0] = 12;
        helo[2..8].copy_from_slice(&[0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc]);
        helo.extend_from_slice(b"ModelName=Eversolo DMP-A6,MaxSampleRate=768000,flc,pcm");
        let mut frame = Vec::with_capacity(8 + helo.len());
        frame.extend_from_slice(b"HELO");
        frame.extend_from_slice(&(helo.len() as u32).to_be_bytes());
        frame.extend_from_slice(&helo);
        client.write_all(&frame).await.unwrap();

        tokio::time::sleep(Duration::from_millis(80)).await;
        let devices = pm.list_devices().await;
        assert!(devices.iter().any(|d| d.renderer_kind == RendererKind::SlimProto));
        assert!(devices.iter().any(|d| d.renderer_kind == RendererKind::Mpd));
    }

    #[test]
    fn test_volumio_mdns_candidate_dedup_and_host_key() {
        let mut txt_v3 = HashMap::new();
        txt_v3.insert("volumioName".into(), "Bedroom Rivo Plus SE".into());
        let records = vec![
            MdnsServiceRecord {
                service_type: "_volumio5._tcp.local".into(),
                instance_name: "bedroom-rivo-plus-se".into(),
                host_name: "bedroom-rivo-plus-se.local".into(),
                ip: std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 143)),
                port: 7331,
                txt: HashMap::new(),
            },
            MdnsServiceRecord {
                service_type: "_volumio._tcp.local".into(),
                instance_name: "Bedroom Rivo Plus SE".into(),
                host_name: "bedroom-rivo-plus-se.local".into(),
                ip: std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 143)),
                port: 3000,
                txt: txt_v3,
            },
            MdnsServiceRecord {
                service_type: "_volumio._tcp.local".into(),
                instance_name: "Office Primo v3".into(),
                host_name: "office-primo-v3.local".into(),
                ip: std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 144)),
                port: 3000,
                txt: HashMap::new(),
            },
        ];

        let candidates = extract_volumio_mdns_candidates(&records);
        assert_eq!(
            candidates,
            vec![
                ("192.168.1.143".to_string(), "Bedroom Rivo Plus SE".to_string()),
                ("192.168.1.144".to_string(), "Office Primo v3".to_string()),
            ]
        );

        assert_eq!(
            extract_lan_probe_ip("192.168.1.143"),
            Some(IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 143)))
        );
        assert_eq!(
            extract_lan_probe_ip("192.168.1.143:6600"),
            Some(IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 143)))
        );
        assert_eq!(
            extract_lan_probe_ip("http://192.168.1.143:49152/description.xml"),
            Some(IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 143)))
        );
        assert_eq!(
            extract_lan_probe_ip("http://192.168.1.143:8766 (hw:2,0)"),
            Some(IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 143)))
        );
        assert_eq!(extract_lan_probe_ip("hw:2,0"), None);
        assert_eq!(extract_lan_probe_ip("127.0.0.1:6600"), None);
        assert_eq!(extract_lan_probe_ip("169.254.169.254"), None);
    }

    #[test]
    fn test_discovered_host_profiles_track_missing_protocols_across_all_device_types() {
        let mk_dev = |id: &str, name: &str, address: &str, kind: RendererKind| DiscoveredDevice {
            id: id.into(),
            name: name.into(),
            manufacturer: None,
            model: None,
            address: address.into(),
            renderer_kind: kind,
            status: DeviceStatus::Online,
            capabilities: DeviceCapabilities::default(),
            discovery_method: "test".into(),
            control_url: None,
            rendering_control_url: None,
            connection_manager_url: None,
            openhome_playlist_url: None,
            openhome_volume_url: None,
            openhome_time_url: None,
            last_error: None,
        };

        let devices = vec![
            // Local ALSA DAC and ephemeral client bridge must be ignored
            mk_dev("alsa:hw:0,0", "Local DAC", "hw:0,0", RendererKind::LocalAlsa),
            mk_dev(
                "bridge:rb-client-abc123:alsa-hw-2,0",
                "laptop — USB DAC",
                "http://192.168.1.50:55443 (hw:2,0)",
                RendererKind::ResonanceBridge,
            ),
            // Streamer discovered only via UPnP/AV -> still missing OpenHome, MPD, Bridge
            mk_dev(
                "upnp:living-room",
                "Living Room Rivo Plus-UPnP/AV",
                "192.168.1.102",
                RendererKind::UpnpAv,
            ),
            // Streamer discovered via AirPlay plugin -> missing OpenHome, UPnP/AV, MPD, Bridge
            mk_dev(
                "plugin:airplay:192.168.1.167",
                "Office Primo (AirPlay)",
                "192.168.1.167:5000",
                RendererKind::Plugin,
            ),
            // Streamer discovered via MPD -> still missing OpenHome, UPnP/AV, Bridge
            mk_dev(
                "mpd:192.168.1.167:6600",
                "Office Primo",
                "192.168.1.167:6600",
                RendererKind::Mpd,
            ),
        ];

        let volumio = vec![("192.168.1.167".to_string(), "Office Primo v3".to_string())];
        let profiles = build_discovered_host_profiles(&devices, &volumio);

        assert!(!profiles.contains_key(&IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 50))));

        let rivo = profiles
            .get(&IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 102)))
            .expect("rivo host profile");
        assert!(rivo.has_upnp);
        assert!(!rivo.has_openhome);
        assert!(!rivo.has_mpd);
        assert!(!rivo.has_bridge);
        assert_eq!(rivo.friendly_name.as_deref(), Some("Living Room Rivo Plus"));

        let primo = profiles
            .get(&IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 167)))
            .expect("primo host profile");
        assert!(primo.is_volumio);
        assert!(primo.has_mpd);
        assert!(!primo.has_openhome);
        assert!(!primo.has_upnp);
        assert!(!primo.has_bridge);
        assert_eq!(primo.friendly_name.as_deref(), Some("Office Primo v3"));
    }

    struct TransportMockRenderer {
        id: String,
        load_delay: Duration,
        rasp_hw_path: Option<String>,
        fail_seek: std::sync::atomic::AtomicBool,
        loaded_ids: std::sync::Mutex<Vec<String>>,
        seeks: std::sync::Mutex<Vec<u64>>,
        in_flight_loads: std::sync::atomic::AtomicUsize,
        max_concurrent_loads: std::sync::atomic::AtomicUsize,
    }

    impl TransportMockRenderer {
        fn new(id: &str, load_delay: Duration) -> Self {
            Self {
                id: id.into(),
                load_delay,
                rasp_hw_path: None,
                fail_seek: std::sync::atomic::AtomicBool::new(false),
                loaded_ids: std::sync::Mutex::new(Vec::new()),
                seeks: std::sync::Mutex::new(Vec::new()),
                in_flight_loads: std::sync::atomic::AtomicUsize::new(0),
                max_concurrent_loads: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn new_rasp(id: &str, load_delay: Duration) -> Self {
            let mut r = Self::new(id, load_delay);
            r.rasp_hw_path = Some(format!("hw:mock,{id}"));
            r
        }
    }

    #[async_trait]
    impl Renderer for TransportMockRenderer {
        fn id(&self) -> &str {
            &self.id
        }

        fn name(&self) -> &str {
            "Transport Mock Streamer"
        }

        fn kind(&self) -> RendererKind {
            if self.rasp_hw_path.is_some() {
                RendererKind::LocalAlsa
            } else {
                RendererKind::OpenHome
            }
        }

        fn capabilities(&self) -> DeviceCapabilities {
            DeviceCapabilities::default()
        }

        fn rasp_local_hardware_path(&self) -> Option<String> {
            self.rasp_hw_path.clone()
        }

        async fn load_and_play(
            &self,
            stream: &PlayableStream,
            _policy: &BitPerfectPolicy,
        ) -> Result<SignalPath> {
            let active = self
                .in_flight_loads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            self.max_concurrent_loads
                .fetch_max(active, std::sync::atomic::Ordering::SeqCst);
            if !self.load_delay.is_zero() {
                tokio::time::sleep(self.load_delay).await;
            }
            self.loaded_ids
                .lock()
                .unwrap()
                .push(stream.track.id.clone());
            self.in_flight_loads
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            let spec = resonance_core::AudioFormatSpec {
                codec: stream.track.codec,
                sample_rate: stream.track.sample_rate,
                bit_depth: stream.track.bit_depth,
                channels: stream.track.channels,
            };
            Ok(SignalPath {
                verdict: resonance_core::BitPerfectVerdict::VerifiedBitPerfect,
                source_format: spec.clone(),
                output_format: spec,
                exclusive_mode: false,
                software_volume_bypassed: true,
                hardware_clock_rate_hz: stream.track.sample_rate,
                stages: Vec::new(),
                dsp_telemetry: None,
            })
        }

        async fn pause(&self) -> Result<()> {
            Ok(())
        }

        async fn resume(&self) -> Result<()> {
            Ok(())
        }

        async fn stop(&self) -> Result<()> {
            Ok(())
        }

        async fn seek(&self, position_ms: u64) -> Result<()> {
            if self.fail_seek.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(ResonanceError::Protocol {
                    protocol: "mock".into(),
                    message: "seek unsupported".into(),
                });
            }
            self.seeks.lock().unwrap().push(position_ms);
            Ok(())
        }

        async fn set_volume(&self, _level: u8) -> Result<()> {
            Ok(())
        }

        async fn set_mute(&self, _muted: bool) -> Result<()> {
            Ok(())
        }

        async fn poll_state(&self) -> Result<RendererTransportSnapshot> {
            Ok(RendererTransportSnapshot {
                status: PlaybackStatus::Playing,
                position_ms: 0,
                duration_ms: 180_000,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: false,
            })
        }
    }

    fn make_mock_track(id: &str, title: &str, duration_ms: u64) -> Track {
        Track {
            id: id.into(),
            album_id: Some("album-1".into()),
            album_title: Some("Mock Album".into()),
            artist_id: Some("artist-1".into()),
            artist_name: Some("Mock Artist".into()),
            title: title.into(),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms,
            composer: None,
            genre: None,
            year: Some(2025),
            codec: resonance_core::AudioCodec::Flac,
            sample_rate: 44_100,
            bit_depth: 16,
            channels: 2,
            file_path: format!("/tmp/{id}.flac"),
            file_size_bytes: 1_000_000,
            artwork_id: None,
            created_at: 0,
        }
    }

    async fn setup_mock_transport_zone(
        zone_id: &str,
        load_delay: Duration,
    ) -> (PlaybackManager, Arc<TransportMockRenderer>) {
        let (ev_tx, _) = broadcast::channel(64);
        let pm = PlaybackManager::new(
            "http://127.0.0.1:8765".into(),
            BitPerfectPolicy::default(),
            ev_tx,
        );
        let renderer = Arc::new(TransportMockRenderer::new(zone_id, load_delay));
        let dev = DiscoveredDevice {
            id: zone_id.into(),
            name: "Transport Mock Streamer".into(),
            manufacturer: Some("Test".into()),
            model: Some("Mock".into()),
            address: "127.0.0.1".into(),
            renderer_kind: RendererKind::OpenHome,
            status: DeviceStatus::Online,
            capabilities: DeviceCapabilities::default(),
            discovery_method: "test".into(),
            control_url: None,
            rendering_control_url: None,
            connection_manager_url: None,
            openhome_playlist_url: None,
            openhome_volume_url: None,
            openhome_time_url: None,
            last_error: None,
        };
        pm.register_device_and_zone(dev, renderer.clone(), ZoneKind::SingleRenderer)
            .await;
        (pm, renderer)
    }

    #[tokio::test]
    async fn test_previous_track_restart_and_double_press_and_seek_fallback() {
        let zone_id = "mock-prev-zone";
        let (pm, renderer) = setup_mock_transport_zone(zone_id, Duration::ZERO).await;
        let tracks = vec![
            make_mock_track("t1", "Track One", 180_000),
            make_mock_track("t2", "Track Two", 180_000),
            make_mock_track("t3", "Track Three", 180_000),
        ];
        pm.play_tracks(zone_id, tracks, 1).await.unwrap();
        assert_eq!(renderer.loaded_ids.lock().unwrap().as_slice(), &["t2"]);

        // Further than 3s into Track Two: single Previous restarts Track Two via seek(0).
        pm.seek(zone_id, 15_000).await.unwrap();
        pm.previous_track(zone_id).await.unwrap();
        let z = pm.get_zone(zone_id).await.unwrap();
        assert_eq!(z.state.current_queue_index, Some(1));
        assert_eq!(z.state.current_track.as_ref().map(|t| t.id.as_str()), Some("t2"));
        assert!(z.state.position_ms < 1_000);
        assert_eq!(renderer.loaded_ids.lock().unwrap().as_slice(), &["t2"]);
        assert_eq!(renderer.seeks.lock().unwrap().as_slice(), &[15_000, 0]);

        // Even if a stale pre-seek poll arrives reporting 15s, it is ignored during settle
        // and an immediate second Previous jumps to Track One.
        let poll_gen = {
            let guard = pm.inner.read().await;
            guard.zones.get(zone_id).unwrap().transition_gen
        };
        let dyn_renderer: Arc<dyn Renderer> = renderer.clone();
        pm.apply_poll_snapshot(
            zone_id,
            &dyn_renderer,
            None,
            poll_gen,
            RendererTransportSnapshot {
                status: PlaybackStatus::Playing,
                position_ms: 15_500,
                duration_ms: 180_000,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: false,
            },
        )
        .await;
        let z_after_stale = pm.get_zone(zone_id).await.unwrap();
        assert!(
            z_after_stale.state.position_ms < 2_000,
            "stale pre-seek poll should not snap position back to 15.5s, got {}",
            z_after_stale.state.position_ms
        );

        pm.previous_track(zone_id).await.unwrap();
        let z_prev = pm.get_zone(zone_id).await.unwrap();
        assert_eq!(z_prev.state.current_queue_index, Some(0));
        assert_eq!(z_prev.state.current_track.as_ref().map(|t| t.id.as_str()), Some("t1"));

        // If renderer seek fails when restarting at >3s, fall back to reloading the current track.
        pm.seek(zone_id, 25_000).await.unwrap();
        renderer
            .fail_seek
            .store(true, std::sync::atomic::Ordering::SeqCst);
        pm.previous_track(zone_id).await.unwrap();
        let z_reloaded = pm.get_zone(zone_id).await.unwrap();
        assert_eq!(z_reloaded.state.current_queue_index, Some(0));
        assert_eq!(
            renderer.loaded_ids.lock().unwrap().as_slice(),
            &["t2", "t1", "t1"]
        );
    }

    #[tokio::test]
    async fn test_manual_next_wraps_around_while_auto_advance_honors_repeat() {
        let zone_id = "mock-next-wrap-zone";
        let (pm, _renderer) = setup_mock_transport_zone(zone_id, Duration::ZERO).await;
        let tracks = vec![
            make_mock_track("t1", "Track One", 120_000),
            make_mock_track("t2", "Track Two", 120_000),
        ];
        pm.play_tracks(zone_id, tracks, 1).await.unwrap();

        // Manual Next on the final track wraps back to track 0 even with RepeatMode::Off.
        pm.next_track(zone_id).await.unwrap();
        let z = pm.get_zone(zone_id).await.unwrap();
        assert_eq!(z.state.current_queue_index, Some(0));
        assert_eq!(z.state.current_track.as_ref().map(|t| t.id.as_str()), Some("t1"));

        // Manual Next under RepeatMode::Track still advances forward and wraps at the end.
        pm.set_repeat_mode(zone_id, RepeatMode::Track).await.unwrap();
        pm.next_track(zone_id).await.unwrap();
        assert_eq!(pm.get_zone(zone_id).await.unwrap().state.current_queue_index, Some(1));
        pm.next_track(zone_id).await.unwrap();
        assert_eq!(pm.get_zone(zone_id).await.unwrap().state.current_queue_index, Some(0));

        // Automatic EOF advance under RepeatMode::Track replays the current track.
        pm.auto_advance_track(zone_id).await.unwrap();
        assert_eq!(pm.get_zone(zone_id).await.unwrap().state.current_queue_index, Some(0));

        // Automatic EOF advance at the end of queue stops under RepeatMode::Off.
        pm.set_repeat_mode(zone_id, RepeatMode::Off).await.unwrap();
        pm.next_track(zone_id).await.unwrap();
        assert_eq!(pm.get_zone(zone_id).await.unwrap().state.current_queue_index, Some(1));
        pm.auto_advance_track(zone_id).await.unwrap();
        assert_eq!(
            pm.get_zone(zone_id).await.unwrap().state.status,
            PlaybackStatus::Stopped
        );
    }

    #[tokio::test]
    async fn test_rapid_skips_serialize_and_discard_stale_polls() {
        let zone_id = "mock-rapid-zone";
        let (pm, renderer) =
            setup_mock_transport_zone(zone_id, Duration::from_millis(60)).await;
        let tracks = vec![
            make_mock_track("t1", "Track One", 180_000),
            make_mock_track("t2", "Track Two", 180_000),
            make_mock_track("t3", "Track Three", 180_000),
            make_mock_track("t4", "Track Four", 180_000),
        ];
        pm.play_tracks(zone_id, tracks, 0).await.unwrap();

        let old_gen = {
            let guard = pm.inner.read().await;
            guard.zones.get(zone_id).unwrap().transition_gen
        };

        // Fire three rapid Next skips concurrently.
        let pm1 = pm.clone();
        let pm2 = pm.clone();
        let pm3 = pm.clone();
        let h1 = tokio::spawn(async move { pm1.next_track(zone_id).await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        let h2 = tokio::spawn(async move { pm2.next_track(zone_id).await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        let h3 = tokio::spawn(async move { pm3.next_track(zone_id).await });

        // Mid-transition, the zone already publishes the target track (t4) instead of flashing t1.
        tokio::time::sleep(Duration::from_millis(5)).await;
        let mid = pm.get_zone(zone_id).await.unwrap();
        assert_eq!(mid.state.current_queue_index, Some(3));
        assert_eq!(mid.state.current_track.as_ref().map(|t| t.id.as_str()), Some("t4"));

        // A stale poll from before the skips reporting track_finished must be completely ignored.
        let dyn_renderer: Arc<dyn Renderer> = renderer.clone();
        pm.apply_poll_snapshot(
            zone_id,
            &dyn_renderer,
            None,
            old_gen,
            RendererTransportSnapshot {
                status: PlaybackStatus::Stopped,
                position_ms: 179_500,
                duration_ms: 180_000,
                hardware_volume: None,
                muted: false,
                track_finished: true,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: false,
            },
        )
        .await;

        h1.await.unwrap().unwrap();
        h2.await.unwrap().unwrap();
        h3.await.unwrap().unwrap();

        assert_eq!(
            renderer
                .max_concurrent_loads
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "renderer load_and_play calls must be strictly serialized"
        );
        let final_zone = pm.get_zone(zone_id).await.unwrap();
        assert_eq!(final_zone.state.status, PlaybackStatus::Playing);
        assert_eq!(final_zone.state.current_queue_index, Some(3));
        assert_eq!(
            final_zone.state.current_track.as_ref().map(|t| t.id.as_str()),
            Some("t4")
        );

        // A spurious track_finished reported right after track start (during seek_settle) is suppressed.
        let cur_gen = {
            let guard = pm.inner.read().await;
            guard.zones.get(zone_id).unwrap().transition_gen
        };
        pm.apply_poll_snapshot(
            zone_id,
            &dyn_renderer,
            None,
            cur_gen,
            RendererTransportSnapshot {
                status: PlaybackStatus::Stopped,
                position_ms: 0,
                duration_ms: 180_000,
                hardware_volume: None,
                muted: false,
                track_finished: true,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: false,
            },
        )
        .await;
        assert_eq!(
            pm.get_zone(zone_id).await.unwrap().state.current_queue_index,
            Some(3)
        );
    }

    #[tokio::test]
    async fn test_seek_clamps_to_track_duration() {
        let zone_id = "mock-seek-clamp-zone";
        let (pm, renderer) = setup_mock_transport_zone(zone_id, Duration::ZERO).await;
        pm.play_tracks(zone_id, vec![make_mock_track("t1", "Short", 45_000)], 0)
            .await
            .unwrap();
        pm.seek(zone_id, 999_999).await.unwrap();
        assert_eq!(renderer.seeks.lock().unwrap().as_slice(), &[45_000]);
        assert_eq!(pm.get_zone(zone_id).await.unwrap().state.position_ms, 45_000);
    }

    #[tokio::test]
    async fn test_concurrent_zone_group_create_update_disband_serialized() {
        let (tx, _rx) = broadcast::channel(64);
        let pm = PlaybackManager::new(
            "http://127.0.0.1:8765".into(),
            BitPerfectPolicy::default(),
            tx,
        );

        for zid in ["z-a", "z-b", "z-c"] {
            let renderer = Arc::new(TransportMockRenderer::new_rasp(zid, Duration::from_millis(25)));
            let dev = DiscoveredDevice {
                id: zid.into(),
                name: zid.into(),
                manufacturer: Some("Mock".into()),
                model: Some("Mock".into()),
                address: format!("mock://{zid}"),
                renderer_kind: RendererKind::LocalAlsa,
                status: DeviceStatus::Online,
                capabilities: DeviceCapabilities::default(),
                discovery_method: "mock".into(),
                control_url: None,
                rendering_control_url: None,
                connection_manager_url: None,
                openhome_playlist_url: None,
                openhome_volume_url: None,
                openhome_time_url: None,
                last_error: None,
            };
            pm.register_device_and_zone(dev, renderer, ZoneKind::LocalOutput)
                .await;
        }

        // Non-syncable OpenHome zones must be rejected by create_zone_group cleanly.
        for zid in ["oh-a", "oh-b"] {
            let renderer = Arc::new(TransportMockRenderer::new(zid, Duration::from_millis(5)));
            let dev = DiscoveredDevice {
                id: zid.into(),
                name: zid.into(),
                manufacturer: Some("Mock".into()),
                model: Some("OpenHome".into()),
                address: format!("mock://{zid}"),
                renderer_kind: RendererKind::OpenHome,
                status: DeviceStatus::Online,
                capabilities: DeviceCapabilities::default(),
                discovery_method: "ssdp".into(),
                control_url: None,
                rendering_control_url: None,
                connection_manager_url: None,
                openhome_playlist_url: None,
                openhome_volume_url: None,
                openhome_time_url: None,
                last_error: None,
            };
            pm.register_device_and_zone(dev, renderer, ZoneKind::SingleRenderer)
                .await;
        }
        assert!(matches!(
            pm.create_zone_group(CreateZoneGroupRequest {
                name: "Invalid OpenHome Group".into(),
                member_zone_ids: vec!["oh-a".into(), "oh-b".into()],
                member_offsets_ms: HashMap::new(),
            })
            .await,
            Err(ResonanceError::InvalidArgument(_))
        ));
        assert!(matches!(
            pm.create_zone_group(CreateZoneGroupRequest {
                name: "Invalid Mixed Group".into(),
                member_zone_ids: vec!["z-a".into(), "oh-a".into()],
                member_offsets_ms: HashMap::new(),
            })
            .await,
            Err(ResonanceError::InvalidArgument(_))
        ));

        // 1. Race two create_zone_group calls sharing member "z-b": strictly one must succeed.
        let pm1 = pm.clone();
        let pm2 = pm.clone();
        let req1 = CreateZoneGroupRequest {
            name: "Group One".into(),
            member_zone_ids: vec!["z-a".into(), "z-b".into()],
            member_offsets_ms: HashMap::new(),
        };
        let req2 = CreateZoneGroupRequest {
            name: "Group Two".into(),
            member_zone_ids: vec!["z-b".into(), "z-c".into()],
            member_offsets_ms: HashMap::new(),
        };
        let (r1, r2) = tokio::join!(
            tokio::spawn(async move { pm1.create_zone_group(req1).await }),
            tokio::spawn(async move { pm2.create_zone_group(req2).await }),
        );
        let r1 = r1.unwrap();
        let r2 = r2.unwrap();
        let ok_count = usize::from(r1.is_ok()) + usize::from(r2.is_ok());
        assert_eq!(
            ok_count, 1,
            "overlapping concurrent create_zone_group calls must let strictly one succeed"
        );
        let winner = r1.or(r2).unwrap();

        // 2. Race update_zone_group vs disband_zone_group on the winning group: no dangling pointers.
        let gid_u = winner.id.clone();
        let gid_d = winner.id.clone();
        let pmu = pm.clone();
        let pmd = pm.clone();
        let (ru, rd) = tokio::join!(
            tokio::spawn(async move {
                pmu.update_zone_group(
                    &gid_u,
                    UpdateZoneGroupRequest {
                        name: Some("Renamed".into()),
                        member_zone_ids: Some(vec!["z-a".into(), "z-b".into(), "z-c".into()]),
                        member_offsets_ms: None,
                    },
                )
                .await
            }),
            tokio::spawn(async move { pmd.disband_zone_group(&gid_d).await }),
        );
        let _ = ru.unwrap();
        rd.unwrap().unwrap();

        assert!(pm.get_zone(&winner.id).await.is_err());
        for zid in ["z-a", "z-b", "z-c"] {
            let z = pm.get_zone(zid).await.unwrap();
            assert_eq!(
                z.member_of_group_id, None,
                "zone {zid} must have no dangling member_of_group_id after concurrent update+disband"
            );
        }
    }

    #[tokio::test]
    async fn test_rediscovery_preserves_stateful_renderer_and_prunes_stale_offline_zones() {
        let (tx, _) = broadcast::channel(64);
        let pm = PlaybackManager::new(
            "http://127.0.0.1:8765".into(),
            BitPerfectPolicy::default(),
            tx,
        );

        let make_dev = |id: &str, addr: &str| DiscoveredDevice {
            id: id.into(),
            name: format!("Streamer {id}"),
            manufacturer: Some("Volumio".into()),
            model: Some("Primo".into()),
            address: addr.into(),
            renderer_kind: RendererKind::OpenHome,
            status: DeviceStatus::Online,
            capabilities: DeviceCapabilities::default(),
            discovery_method: "ssdp".into(),
            control_url: Some(format!("{addr}/AVTransport/control")),
            rendering_control_url: None,
            connection_manager_url: None,
            openhome_playlist_url: Some(format!("{addr}/Playlist/control")),
            openhome_volume_url: None,
            openhome_time_url: Some(format!("{addr}/Time/control")),
            last_error: None,
        };

        let dev1 = make_dev("oh:1", "http://192.168.1.50:49152");
        let r1: Arc<dyn Renderer> = Arc::new(TransportMockRenderer::new("oh:1", Duration::ZERO));
        pm.register_device_and_zone(dev1.clone(), Arc::clone(&r1), ZoneKind::SingleRenderer)
            .await;

        // Re-discovering the same device with identical endpoints MUST preserve r1 (Arc::ptr_eq).
        let r2: Arc<dyn Renderer> = Arc::new(TransportMockRenderer::new("oh:1", Duration::ZERO));
        pm.register_device_and_zone(dev1.clone(), Arc::clone(&r2), ZoneKind::SingleRenderer)
            .await;
        {
            let guard = pm.inner.read().await;
            let active = &guard.zones["oh:1"].renderer;
            assert!(
                Arc::ptr_eq(active, &r1),
                "re-discovery with unchanged endpoints must keep the existing stateful renderer"
            );
        }

        // Changing endpoint URL MUST replace the renderer.
        let dev1_moved = make_dev("oh:1", "http://192.168.1.51:49152");
        pm.register_device_and_zone(dev1_moved, Arc::clone(&r2), ZoneKind::SingleRenderer)
            .await;
        {
            let guard = pm.inner.read().await;
            let active = &guard.zones["oh:1"].renderer;
            assert!(
                Arc::ptr_eq(active, &r2),
                "changed control_url must swap in the updated renderer"
            );
        }

        // Offline idle ungrouped zone past TTL is pruned, while online zone stays.
        let dev_off = make_dev("oh:offline", "http://192.168.1.60:49152");
        let r_off: Arc<dyn Renderer> =
            Arc::new(TransportMockRenderer::new("oh:offline", Duration::ZERO));
        pm.register_device_and_zone(dev_off, r_off, ZoneKind::SingleRenderer)
            .await;
        {
            let mut guard = pm.inner.write().await;
            let mz = guard.zones.get_mut("oh:offline").unwrap();
            mz.offline_since = Some(Instant::now() - Duration::from_secs(900));
            if let Some(d) = guard.devices.get_mut("oh:offline") {
                d.status = DeviceStatus::Offline;
            }
        }
        let pruned = pm.prune_stale_offline_zones(Duration::from_secs(600)).await;
        assert_eq!(pruned, 1);
        assert!(pm.get_zone("oh:offline").await.is_err());
        assert!(pm.get_zone("oh:1").await.is_ok());
    }

    #[tokio::test]
    async fn test_update_status_if_gen_ignores_stale_pause_or_resume_transitions() {
        let (tx, _) = broadcast::channel(64);
        let pm = PlaybackManager::new(
            "http://127.0.0.1:8765".into(),
            BitPerfectPolicy::default(),
            tx,
        );
        let dev = DiscoveredDevice {
            id: "z-gen".into(),
            name: "Gen Zone".into(),
            manufacturer: None,
            model: None,
            address: "mock://z-gen".into(),
            renderer_kind: RendererKind::LocalAlsa,
            status: DeviceStatus::Online,
            capabilities: DeviceCapabilities::default(),
            discovery_method: "mock".into(),
            control_url: None,
            rendering_control_url: None,
            connection_manager_url: None,
            openhome_playlist_url: None,
            openhome_volume_url: None,
            openhome_time_url: None,
            last_error: None,
        };
        let r: Arc<dyn Renderer> = Arc::new(TransportMockRenderer::new("z-gen", Duration::ZERO));
        pm.register_device_and_zone(dev, r, ZoneKind::LocalOutput)
            .await;

        let stale_gen = {
            let mut guard = pm.inner.write().await;
            let mz = guard.zones.get_mut("z-gen").unwrap();
            mz.zone.state.status = PlaybackStatus::Playing;
            let g = mz.transition_gen;
            mz.transition_gen = g.wrapping_add(1);
            g
        };

        // Stale pause completion carrying old generation must NOT overwrite Playing status.
        pm.update_status_if_gen("z-gen", PlaybackStatus::Paused, stale_gen)
            .await;
        assert_eq!(
            pm.get_zone("z-gen").await.unwrap().state.status,
            PlaybackStatus::Playing
        );

        // Matching generation applies cleanly.
        pm.update_status_if_gen("z-gen", PlaybackStatus::Paused, stale_gen.wrapping_add(1))
            .await;
        assert_eq!(
            pm.get_zone("z-gen").await.unwrap().state.status,
            PlaybackStatus::Paused
        );
    }

    #[tokio::test]
    async fn test_gapless_album_advances_title_telemetry_and_chains_preload() {
        struct GaplessMockRenderer {
            id: String,
            loaded_ids: std::sync::Mutex<Vec<String>>,
            preloaded_ids: std::sync::Mutex<Vec<String>>,
            current_sp: std::sync::Mutex<Option<SignalPath>>,
        }

        impl GaplessMockRenderer {
            fn new(id: &str) -> Self {
                Self {
                    id: id.into(),
                    loaded_ids: std::sync::Mutex::new(Vec::new()),
                    preloaded_ids: std::sync::Mutex::new(Vec::new()),
                    current_sp: std::sync::Mutex::new(None),
                }
            }

            fn signal_path_for(stream: &PlayableStream) -> SignalPath {
                let spec = resonance_core::AudioFormatSpec {
                    codec: stream.track.codec,
                    sample_rate: stream.track.sample_rate,
                    bit_depth: stream.track.bit_depth,
                    channels: stream.track.channels,
                };
                SignalPath {
                    verdict: resonance_core::BitPerfectVerdict::VerifiedBitPerfect,
                    source_format: spec.clone(),
                    output_format: spec,
                    exclusive_mode: true,
                    software_volume_bypassed: true,
                    hardware_clock_rate_hz: stream.track.sample_rate,
                    stages: vec![resonance_core::SignalPathStage {
                        name: "Source".into(),
                        detail: stream.track.title.clone(),
                        status: resonance_core::SignalStageStatus::BitPerfect,
                    }],
                    dsp_telemetry: None,
                }
            }
        }

        #[async_trait]
        impl Renderer for GaplessMockRenderer {
            fn id(&self) -> &str {
                &self.id
            }
            fn name(&self) -> &str {
                "Gapless Mock"
            }
            fn kind(&self) -> RendererKind {
                RendererKind::OpenHome
            }
            fn capabilities(&self) -> DeviceCapabilities {
                DeviceCapabilities {
                    supports_gapless: true,
                    ..DeviceCapabilities::default()
                }
            }
            async fn load_and_play(
                &self,
                stream: &PlayableStream,
                _policy: &BitPerfectPolicy,
            ) -> Result<SignalPath> {
                self.loaded_ids.lock().unwrap().push(stream.track.id.clone());
                let sp = Self::signal_path_for(stream);
                *self.current_sp.lock().unwrap() = Some(sp.clone());
                Ok(sp)
            }
            async fn preload_next(
                &self,
                stream: &PlayableStream,
                _policy: &BitPerfectPolicy,
            ) -> Result<()> {
                self.preloaded_ids
                    .lock()
                    .unwrap()
                    .push(stream.track.id.clone());
                Ok(())
            }
            async fn pause(&self) -> Result<()> {
                Ok(())
            }
            async fn resume(&self) -> Result<()> {
                Ok(())
            }
            async fn stop(&self) -> Result<()> {
                Ok(())
            }
            async fn seek(&self, _position_ms: u64) -> Result<()> {
                Ok(())
            }
            async fn set_volume(&self, _level: u8) -> Result<()> {
                Ok(())
            }
            async fn set_mute(&self, _muted: bool) -> Result<()> {
                Ok(())
            }
            async fn poll_state(&self) -> Result<RendererTransportSnapshot> {
                Ok(RendererTransportSnapshot {
                    status: PlaybackStatus::Playing,
                    position_ms: 0,
                    duration_ms: 180_000,
                    hardware_volume: None,
                    muted: false,
                    track_finished: false,
                    gapless_advanced: false,
                    clock_sample: None,
                    position_unavailable: false,
                })
            }
            fn current_signal_path(&self) -> Option<SignalPath> {
                self.current_sp.lock().unwrap().clone()
            }
        }

        struct RecordingTelemetry {
            started: std::sync::Mutex<Vec<String>>,
            sessions: std::sync::Mutex<Vec<(String, bool)>>,
        }

        #[async_trait]
        impl PlaybackTelemetrySink for RecordingTelemetry {
            async fn record_play_started(&self, track_id: String, _zone_id: String, _started_at: i64) {
                self.started.lock().unwrap().push(track_id);
            }
            async fn record_play_session(&self, record: PlaySessionRecord) {
                self.sessions
                    .lock()
                    .unwrap()
                    .push((record.track_id, record.completed));
            }
        }

        let (ev_tx, mut ev_rx) = broadcast::channel(64);
        let telemetry = Arc::new(RecordingTelemetry {
            started: std::sync::Mutex::new(Vec::new()),
            sessions: std::sync::Mutex::new(Vec::new()),
        });
        let pm = PlaybackManager::new(
            "http://127.0.0.1:8765".into(),
            BitPerfectPolicy::default(),
            ev_tx,
        )
        .with_telemetry_sink(telemetry.clone());

        let zone_id = "gapless-album-zone";
        let renderer = Arc::new(GaplessMockRenderer::new(zone_id));
        let dev = DiscoveredDevice {
            id: zone_id.into(),
            name: "Volumio Gapless".into(),
            manufacturer: Some("Volumio".into()),
            model: Some("Primo".into()),
            address: "127.0.0.1".into(),
            renderer_kind: RendererKind::OpenHome,
            status: DeviceStatus::Online,
            capabilities: DeviceCapabilities {
                supports_gapless: true,
                ..DeviceCapabilities::default()
            },
            discovery_method: "test".into(),
            control_url: None,
            rendering_control_url: None,
            connection_manager_url: None,
            openhome_playlist_url: None,
            openhome_volume_url: None,
            openhome_time_url: None,
            last_error: None,
        };
        pm.register_device_and_zone(dev, renderer.clone(), ZoneKind::SingleRenderer)
            .await;

        let tracks = vec![
            make_mock_track("t1", "Track One", 180_000),
            make_mock_track("t2", "Track Two", 210_000),
            make_mock_track("t3", "Track Three", 195_000),
        ];
        pm.play_tracks(zone_id, tracks, 0).await.unwrap();

        // Wait for async preload of Track Two.
        for _ in 0..40 {
            if renderer.preloaded_ids.lock().unwrap().as_slice() == ["t2"] {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(renderer.loaded_ids.lock().unwrap().as_slice(), &["t1"]);
        assert_eq!(renderer.preloaded_ids.lock().unwrap().as_slice(), &["t2"]);

        // Drain initial events.
        while ev_rx.try_recv().is_ok() {}

        // Simulate hardware gapless transition from Track One -> Track Two (including a stale tail
        // position from Track One that must be clamped to 0 ms on Track Two).
        let gen1 = { pm.inner.read().await.zones[zone_id].transition_gen };
        let dyn_r: Arc<dyn Renderer> = renderer.clone();
        pm.apply_poll_snapshot(
            zone_id,
            &dyn_r,
            None,
            gen1,
            RendererTransportSnapshot {
                status: PlaybackStatus::Playing,
                position_ms: 179_500,
                duration_ms: 210_000,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: true,
                clock_sample: None,
                position_unavailable: false,
            },
        )
        .await;

        // Wait for Track Two state update + chained preload of Track Three.
        for _ in 0..40 {
            let z = pm.get_zone(zone_id).await.unwrap();
            if z.state.current_queue_index == Some(1)
                && renderer.preloaded_ids.lock().unwrap().as_slice() == ["t2", "t3"]
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let z2 = pm.get_zone(zone_id).await.unwrap();
        assert_eq!(z2.state.current_queue_index, Some(1));
        assert_eq!(
            z2.state.current_track.as_ref().map(|t| t.title.as_str()),
            Some("Track Two")
        );
        assert_eq!(z2.state.duration_ms, 210_000);
        assert_eq!(z2.state.position_ms, 0);
        assert_eq!(
            renderer.loaded_ids.lock().unwrap().as_slice(),
            &["t1"],
            "gapless transition must update metadata in place without re-calling load_and_play"
        );
        assert_eq!(
            renderer.preloaded_ids.lock().unwrap().as_slice(),
            &["t2", "t3"],
            "completing gapless advance to Track 2 must preload Track 3"
        );

        let mut saw_track_two_event = false;
        while let Ok(ev) = ev_rx.try_recv() {
            if let ServerEvent::ZoneStateChanged { state, .. } = ev
                && state.current_track.as_ref().map(|t| t.title.as_str()) == Some("Track Two")
            {
                saw_track_two_event = true;
            }
        }
        assert!(
            saw_track_two_event,
            "ZoneStateChanged must broadcast Track Two so GUI and clients update immediately"
        );
        assert!(
            telemetry
                .sessions
                .lock()
                .unwrap()
                .iter()
                .any(|(tid, completed)| tid == "t1" && *completed),
            "Track One play session must be flushed as completed on gapless advance"
        );

        // Chain Track Two -> Track Three gaplessly as well.
        let gen2 = { pm.inner.read().await.zones[zone_id].transition_gen };
        pm.apply_poll_snapshot(
            zone_id,
            &dyn_r,
            None,
            gen2,
            RendererTransportSnapshot {
                status: PlaybackStatus::Playing,
                position_ms: 250,
                duration_ms: 195_000,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: true,
                clock_sample: None,
                position_unavailable: false,
            },
        )
        .await;

        for _ in 0..40 {
            if pm.get_zone(zone_id).await.unwrap().state.current_queue_index == Some(2) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let z3 = pm.get_zone(zone_id).await.unwrap();
        assert_eq!(z3.state.current_queue_index, Some(2));
        assert_eq!(
            z3.state.current_track.as_ref().map(|t| t.title.as_str()),
            Some("Track Three")
        );
        assert_eq!(z3.state.position_ms, 250);
        assert_eq!(renderer.loaded_ids.lock().unwrap().as_slice(), &["t1"]);

        // Now test queue-mutation fallback: start fresh on [t1, t2], wait for t2 preload,
        // insert t_bonus via Play Next, then receive gapless_advanced -> must reload t_bonus.
        pm.play_tracks(
            zone_id,
            vec![
                make_mock_track("t1", "Track One", 180_000),
                make_mock_track("t2", "Track Two", 180_000),
            ],
            0,
        )
        .await
        .unwrap();
        for _ in 0..40 {
            if pm.inner.read().await.zones[zone_id].preloaded_next.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        pm.enqueue_tracks(zone_id, vec![make_mock_track("t-bonus", "Bonus Track", 120_000)], true)
            .await
            .unwrap();

        let gen_edit = { pm.inner.read().await.zones[zone_id].transition_gen };
        pm.apply_poll_snapshot(
            zone_id,
            &dyn_r,
            None,
            gen_edit,
            RendererTransportSnapshot {
                status: PlaybackStatus::Playing,
                position_ms: 100,
                duration_ms: 180_000,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: true,
                clock_sample: None,
                position_unavailable: false,
            },
        )
        .await;
        for _ in 0..40 {
            if pm
                .get_zone(zone_id)
                .await
                .unwrap()
                .state
                .current_track
                .as_ref()
                .map(|t| t.id.as_str())
                == Some("t-bonus")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let z_bonus = pm.get_zone(zone_id).await.unwrap();
        assert_eq!(
            z_bonus.state.current_track.as_ref().map(|t| t.id.as_str()),
            Some("t-bonus")
        );
        assert_eq!(
            renderer.loaded_ids.lock().unwrap().last().map(String::as_str),
            Some("t-bonus"),
            "when queue changed after preload, gapless advance must reload the new next track"
        );
    }

    #[tokio::test]
    async fn test_streamer_meters_wait_for_startup_subtract_lead_and_learn_startup_delay() {
        use resonance_audio::build_pcm_wav_header;
        use std::f32::consts::PI;

        struct VolumioLikeOpenHomeRenderer {
            id: String,
        }

        #[async_trait]
        impl Renderer for VolumioLikeOpenHomeRenderer {
            fn id(&self) -> &str {
                &self.id
            }
            fn name(&self) -> &str {
                "Volumio OpenHome"
            }
            fn kind(&self) -> RendererKind {
                RendererKind::OpenHome
            }
            fn capabilities(&self) -> DeviceCapabilities {
                DeviceCapabilities::default()
            }
            fn position_resolution_ms(&self) -> u32 {
                1_000
            }
            fn position_reporting_lead_ms(&self) -> u32 {
                500
            }
            async fn load_and_play(
                &self,
                stream: &PlayableStream,
                _policy: &BitPerfectPolicy,
            ) -> Result<SignalPath> {
                let spec = resonance_core::AudioFormatSpec {
                    codec: stream.track.codec,
                    sample_rate: stream.track.sample_rate,
                    bit_depth: stream.track.bit_depth,
                    channels: stream.track.channels,
                };
                Ok(SignalPath {
                    verdict: resonance_core::BitPerfectVerdict::VerifiedBitPerfect,
                    source_format: spec.clone(),
                    output_format: spec,
                    exclusive_mode: true,
                    software_volume_bypassed: true,
                    hardware_clock_rate_hz: stream.track.sample_rate,
                    stages: Vec::new(),
                    dsp_telemetry: None,
                })
            }
            async fn pause(&self) -> Result<()> {
                Ok(())
            }
            async fn resume(&self) -> Result<()> {
                Ok(())
            }
            async fn stop(&self) -> Result<()> {
                Ok(())
            }
            async fn seek(&self, _position_ms: u64) -> Result<()> {
                Ok(())
            }
            async fn set_volume(&self, _level: u8) -> Result<()> {
                Ok(())
            }
            async fn set_mute(&self, _muted: bool) -> Result<()> {
                Ok(())
            }
            async fn poll_state(&self) -> Result<RendererTransportSnapshot> {
                Ok(RendererTransportSnapshot {
                    status: PlaybackStatus::Playing,
                    position_ms: 0,
                    duration_ms: 3_000,
                    hardware_volume: None,
                    muted: false,
                    track_finished: false,
                    gapless_advanced: false,
                    clock_sample: None,
                    position_unavailable: false,
                })
            }
        }

        // Build a 3-second WAV: [0..1000ms) quiet (-38 dBFS), [1000..3000ms) loud (-6 dBFS).
        let sr = 44_100u32;
        let mut pcm = Vec::with_capacity((sr as usize) * 3 * 4);
        for i in 0..(sr as usize) {
            let phase = 2.0 * PI * 440.0 * (i as f32) / (sr as f32);
            let s = (phase.sin() * 0.0126 * 32767.0).round() as i16;
            pcm.extend_from_slice(&s.to_le_bytes());
            pcm.extend_from_slice(&s.to_le_bytes());
        }
        for i in 0..(sr as usize * 2) {
            let phase = 2.0 * PI * 1000.0 * (i as f32) / (sr as f32);
            let s = (phase.sin() * 0.5 * 32767.0).round() as i16;
            pcm.extend_from_slice(&s.to_le_bytes());
            pcm.extend_from_slice(&s.to_le_bytes());
        }
        let wav_path =
            std::env::temp_dir().join(format!("resonance_volumio_meter_{}.wav", Uuid::new_v4()));
        {
            let header = build_pcm_wav_header(2, sr, 16, Some(pcm.len() as u32));
            let mut full = Vec::with_capacity(44 + pcm.len());
            full.extend_from_slice(&header);
            full.extend_from_slice(&pcm);
            std::fs::write(&wav_path, &full).unwrap();
        }

        let (ev_tx, _) = broadcast::channel(32);
        let pm = PlaybackManager::new(
            "http://127.0.0.1:8765".into(),
            BitPerfectPolicy::default(),
            ev_tx,
        );
        let zone_id = "volumio-oh-meter".to_string();
        let renderer: Arc<dyn Renderer> = Arc::new(VolumioLikeOpenHomeRenderer {
            id: zone_id.clone(),
        });
        let dev = DiscoveredDevice {
            id: zone_id.clone(),
            name: "Volumio Living Room".into(),
            manufacturer: Some("Volumio".into()),
            model: Some("Volumio".into()),
            address: "192.168.1.42".into(),
            renderer_kind: RendererKind::OpenHome,
            status: DeviceStatus::Online,
            capabilities: DeviceCapabilities::default(),
            discovery_method: "ssdp".into(),
            control_url: None,
            rendering_control_url: None,
            connection_manager_url: None,
            openhome_playlist_url: None,
            openhome_volume_url: None,
            openhome_time_url: None,
            last_error: None,
        };
        pm.register_device_and_zone(dev, Arc::clone(&renderer), ZoneKind::SingleRenderer)
            .await;

        let track = Track {
            id: Uuid::new_v4().to_string(),
            album_id: Some("al1".into()),
            album_title: Some("Test Album".into()),
            artist_id: Some("a1".into()),
            artist_name: Some("Test Artist".into()),
            title: "Quiet Then Loud".into(),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 3_000,
            composer: None,
            genre: None,
            year: None,
            codec: resonance_core::AudioCodec::Wav,
            sample_rate: sr,
            bit_depth: 16,
            channels: 2,
            file_path: wav_path.display().to_string(),
            file_size_bytes: (44 + pcm.len()) as u64,
            artwork_id: None,
            created_at: 0,
        };

        pm.play_tracks(&zone_id, vec![track.clone()], 0)
            .await
            .unwrap();

        // 1. Right after load_and_play returns (before Volumio's HTTP + 500ms ALSA buffer fills),
        //    meters MUST stay at silence floor (not race ahead into the quiet/loud audio).
        let startup_snap = pm.get_zone_meters(&zone_id).await.unwrap();
        assert!(
            startup_snap.left_rms_db <= -59.9,
            "meters must stay silent during streamer startup delay, got {}",
            startup_snap.left_rms_db
        );

        // Wait briefly so the background TrackMeterTimeline finishes decoding the 3s WAV.
        tokio::time::sleep(Duration::from_millis(80)).await;

        // 2. While Volumio reports Buffering (or Playing at 0s during startup), meters stay silent.
        let poll_gen = { pm.inner.read().await.zones[&zone_id].transition_gen };
        let now = Instant::now();
        pm.apply_poll_snapshot_timed(
            &zone_id,
            &renderer,
            None,
            poll_gen,
            RendererTransportSnapshot {
                status: PlaybackStatus::Buffering,
                position_ms: 0,
                duration_ms: 3_000,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: false,
            },
            now,
            4,
            None,
        )
        .await;
        assert!(pm.get_zone_meters(&zone_id).await.unwrap().left_rms_db <= -59.9);

        // 3. Simulate Volumio crossing from 0s -> 1s with a real 1200ms startup delay:
        //    Move playback_origin_started_at back by 1800ms so true acoustic origin is +1200ms
        //    after load_and_play (i.e. 600ms ago -> acoustic_pos = 600ms inside the quiet [0..1000)ms
        //    passage, while raw decoder position is 1100ms -> integer-second report = 1000ms!).
        let t_now = Instant::now();
        {
            let mut guard = pm.inner.write().await;
            let mz = guard.zones.get_mut(&zone_id).unwrap();
            mz.playback_origin_started_at = t_now - Duration::from_millis(1_800);
            mz.seek_settle = None;
        }
        // Poll A at t_now - 200ms: decoder was 900ms -> reports 0s
        pm.apply_poll_snapshot_timed(
            &zone_id,
            &renderer,
            None,
            poll_gen,
            RendererTransportSnapshot {
                status: PlaybackStatus::Playing,
                position_ms: 0,
                duration_ms: 3_000,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: false,
            },
            t_now - Duration::from_millis(200),
            4,
            None,
        )
        .await;
        // Poll B at t_now: decoder is 1100ms -> reports 1000ms!
        // Acoustic speaker output is 1100 - 500 = 600ms (still in the QUIET passage, NOT loud!).
        pm.apply_poll_snapshot_timed(
            &zone_id,
            &renderer,
            None,
            poll_gen,
            RendererTransportSnapshot {
                status: PlaybackStatus::Playing,
                position_ms: 1_000,
                duration_ms: 3_000,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: false,
            },
            t_now,
            4,
            None,
        )
        .await;

        let quiet_snap = pm.get_zone_meters(&zone_id).await.unwrap();
        assert!(
            quiet_snap.left_rms_db < -34.0 && quiet_snap.left_rms_db > -48.0,
            "at raw 1000ms (acoustic ~600ms with 500ms lead), meters must read QUIET passage, got {} dBFS",
            quiet_snap.left_rms_db
        );

        // Startup delay EWMA should have learned Volumio's ~1200ms startup latency.
        let learned = { pm.inner.read().await.zones[&zone_id].learned_startup_delay_ms };
        assert!(
            learned.is_some_and(|ms| (950..=1_450).contains(&ms)),
            "expected learned startup delay near 1200ms, got {learned:?}"
        );

        // 4. Advance to raw 2000ms (decoder ~2100ms, acoustic ~1600ms inside LOUD [1000..3000)ms).
        let t_loud = Instant::now();
        pm.apply_poll_snapshot_timed(
            &zone_id,
            &renderer,
            None,
            poll_gen,
            RendererTransportSnapshot {
                status: PlaybackStatus::Playing,
                position_ms: 2_000,
                duration_ms: 3_000,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: false,
            },
            t_loud,
            4,
            None,
        )
        .await;
        let loud_snap = pm.get_zone_meters(&zone_id).await.unwrap();
        assert!(
            loud_snap.left_rms_db > -13.0,
            "at raw 2000ms (acoustic ~1600ms), meters must read LOUD passage, got {} dBFS",
            loud_snap.left_rms_db
        );

        // 5. Companion MPD sub-second clock on the same OpenHome zone overrides coarse 1s timing:
        //    Reset playback, feed companion MPD sample at elapsed=300ms (300 - 500 = -200ms -> silent),
        //    then elapsed=900ms (900 - 500 = 400ms -> quiet), then elapsed=1700ms (1700 - 500 = 1200ms -> loud).
        pm.play_tracks(&zone_id, vec![track], 0).await.unwrap();
        let gen2 = { pm.inner.read().await.zones[&zone_id].transition_gen };
        let t_comp = Instant::now();
        pm.apply_poll_snapshot_timed(
            &zone_id,
            &renderer,
            None,
            gen2,
            RendererTransportSnapshot {
                status: PlaybackStatus::Playing,
                position_ms: 0,
                duration_ms: 3_000,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: false,
            },
            t_comp,
            3,
            Some((
                RendererClockSample {
                    status: PlaybackStatus::Playing,
                    position_ms: 300,
                    output_buffer_delay_ms: 500,
                    sampled_at: t_comp,
                    rtt_ms: 2,
                },
                20,
            )),
        )
        .await;
        assert!(
            pm.get_zone_meters(&zone_id).await.unwrap().left_rms_db <= -59.9,
            "companion MPD elapsed=300ms with 500ms ALSA lead must remain silent (-200ms acoustic)"
        );

        pm.apply_poll_snapshot_timed(
            &zone_id,
            &renderer,
            None,
            gen2,
            RendererTransportSnapshot {
                status: PlaybackStatus::Playing,
                position_ms: 0,
                duration_ms: 3_000,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: false,
            },
            Instant::now(),
            3,
            Some((
                RendererClockSample {
                    status: PlaybackStatus::Playing,
                    position_ms: 900,
                    output_buffer_delay_ms: 500,
                    sampled_at: Instant::now(),
                    rtt_ms: 2,
                },
                20,
            )),
        )
        .await;
        let comp_quiet = pm.get_zone_meters(&zone_id).await.unwrap();
        assert!(
            comp_quiet.left_rms_db < -34.0 && comp_quiet.left_rms_db > -48.0,
            "companion MPD elapsed=900ms (400ms acoustic) should read quiet passage, got {}",
            comp_quiet.left_rms_db
        );

        pm.apply_poll_snapshot_timed(
            &zone_id,
            &renderer,
            None,
            gen2,
            RendererTransportSnapshot {
                status: PlaybackStatus::Playing,
                position_ms: 1_000,
                duration_ms: 3_000,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: false,
            },
            Instant::now(),
            3,
            Some((
                RendererClockSample {
                    status: PlaybackStatus::Playing,
                    position_ms: 1_700,
                    output_buffer_delay_ms: 500,
                    sampled_at: Instant::now(),
                    rtt_ms: 2,
                },
                20,
            )),
        )
        .await;
        let comp_loud = pm.get_zone_meters(&zone_id).await.unwrap();
        assert!(
            comp_loud.left_rms_db > -13.0,
            "companion MPD elapsed=1700ms (1200ms acoustic) should read loud passage, got {}",
            comp_loud.left_rms_db
        );

        let _ = std::fs::remove_file(&wav_path);
    }

    #[tokio::test]
    async fn test_meter_pipeline_handles_modern_mpd_lead_clock_sample_unavailable_and_companion_coasting()
    {
        use resonance_audio::build_pcm_wav_header;
        use std::f32::consts::PI;

        struct ModernMpdLikeRenderer {
            id: String,
            kind: RendererKind,
            res_ms: u32,
            lead_ms: u32,
        }

        #[async_trait::async_trait]
        impl Renderer for ModernMpdLikeRenderer {
            fn id(&self) -> &str {
                &self.id
            }
            fn name(&self) -> &str {
                "Living Room Streamer"
            }
            fn kind(&self) -> RendererKind {
                self.kind
            }
            fn capabilities(&self) -> DeviceCapabilities {
                DeviceCapabilities::default()
            }
            fn position_resolution_ms(&self) -> u32 {
                self.res_ms
            }
            fn position_reporting_lead_ms(&self) -> u32 {
                self.lead_ms
            }
            async fn load_and_play(
                &self,
                stream: &PlayableStream,
                _policy: &BitPerfectPolicy,
            ) -> Result<SignalPath> {
                let spec = resonance_core::AudioFormatSpec {
                    codec: stream.track.codec,
                    sample_rate: stream.track.sample_rate,
                    bit_depth: stream.track.bit_depth,
                    channels: stream.track.channels,
                };
                Ok(SignalPath {
                    verdict: resonance_core::BitPerfectVerdict::VerifiedBitPerfect,
                    source_format: spec.clone(),
                    output_format: spec,
                    exclusive_mode: true,
                    software_volume_bypassed: true,
                    hardware_clock_rate_hz: stream.track.sample_rate,
                    stages: Vec::new(),
                    dsp_telemetry: None,
                })
            }
            async fn pause(&self) -> Result<()> {
                Ok(())
            }
            async fn resume(&self) -> Result<()> {
                Ok(())
            }
            async fn stop(&self) -> Result<()> {
                Ok(())
            }
            async fn seek(&self, _position_ms: u64) -> Result<()> {
                Ok(())
            }
            async fn set_volume(&self, _level: u8) -> Result<()> {
                Ok(())
            }
            async fn set_mute(&self, _muted: bool) -> Result<()> {
                Ok(())
            }
            async fn poll_state(&self) -> Result<RendererTransportSnapshot> {
                Ok(RendererTransportSnapshot {
                    status: PlaybackStatus::Playing,
                    position_ms: 0,
                    duration_ms: 3_000,
                    hardware_volume: None,
                    muted: false,
                    track_finished: false,
                    gapless_advanced: false,
                    clock_sample: None,
                    position_unavailable: false,
                })
            }
        }

        // Build a 3-second WAV: [0..1000ms) quiet (-38 dBFS), [1000..3000ms) loud (-6 dBFS).
        let sr = 44_100u32;
        let mut pcm = Vec::with_capacity((sr as usize) * 3 * 4);
        for i in 0..(sr as usize) {
            let phase = 2.0 * PI * 440.0 * (i as f32) / (sr as f32);
            let s = (phase.sin() * 0.0126 * 32767.0).round() as i16;
            pcm.extend_from_slice(&s.to_le_bytes());
            pcm.extend_from_slice(&s.to_le_bytes());
        }
        for i in 0..(sr as usize * 2) {
            let phase = 2.0 * PI * 1000.0 * (i as f32) / (sr as f32);
            let s = (phase.sin() * 0.5 * 32767.0).round() as i16;
            pcm.extend_from_slice(&s.to_le_bytes());
            pcm.extend_from_slice(&s.to_le_bytes());
        }
        let wav_path =
            std::env::temp_dir().join(format!("resonance_mpd900_meter_{}.wav", Uuid::new_v4()));
        {
            let header = build_pcm_wav_header(2, sr, 16, Some(pcm.len() as u32));
            let mut full = Vec::with_capacity(44 + pcm.len());
            full.extend_from_slice(&header);
            full.extend_from_slice(&pcm);
            std::fs::write(&wav_path, &full).unwrap();
        }

        let track = Track {
            id: Uuid::new_v4().to_string(),
            album_id: Some("al-mpd900".into()),
            album_title: Some("Test Album".into()),
            artist_id: Some("ar-mpd900".into()),
            artist_name: Some("Test Artist".into()),
            title: "MPD 900ms Lead Test".into(),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 3_000,
            composer: None,
            genre: None,
            year: None,
            codec: resonance_core::AudioCodec::Wav,
            sample_rate: sr,
            bit_depth: 16,
            channels: 2,
            file_path: wav_path.display().to_string(),
            file_size_bytes: (44 + pcm.len()) as u64,
            artwork_id: None,
            created_at: 0,
        };

        let (ev_tx, _) = broadcast::channel(32);
        let pm = PlaybackManager::new(
            "http://127.0.0.1:8765".into(),
            BitPerfectPolicy::default(),
            ev_tx,
        );

        // 1. Modern MPD >= 0.21 (900ms ALSA double-buffer lead) + causal TrackMeterTimeline.
        let mpd_zone = "mpd-modern-900".to_string();
        let mpd_rend: Arc<dyn Renderer> = Arc::new(ModernMpdLikeRenderer {
            id: mpd_zone.clone(),
            kind: RendererKind::Mpd,
            res_ms: 20,
            lead_ms: 900,
        });
        let mpd_dev = DiscoveredDevice {
            id: mpd_zone.clone(),
            name: "MPD Streamer".into(),
            manufacturer: Some("MPD".into()),
            model: Some("MPD 0.23.15".into()),
            address: "192.168.1.77:6600".into(),
            renderer_kind: RendererKind::Mpd,
            status: DeviceStatus::Online,
            capabilities: DeviceCapabilities {
                protocol_info: vec!["mpd-output:alsa".into()],
                ..DeviceCapabilities::default()
            },
            discovery_method: "mdns".into(),
            control_url: None,
            rendering_control_url: None,
            connection_manager_url: None,
            openhome_playlist_url: None,
            openhome_volume_url: None,
            openhome_time_url: None,
            last_error: None,
        };
        pm.register_device_and_zone(mpd_dev, Arc::clone(&mpd_rend), ZoneKind::SingleRenderer)
            .await;
        pm.play_tracks(&mpd_zone, vec![track.clone()], 0)
            .await
            .unwrap();
        let _ = pm.get_zone_meters(&mpd_zone).await.unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        let mpd_gen = { pm.inner.read().await.zones[&mpd_zone].transition_gen };

        // At elapsed=850ms with 900ms lead, acoustic output is -50ms -> must remain silent.
        let t0 = Instant::now();
        pm.apply_poll_snapshot_timed(
            &mpd_zone,
            &mpd_rend,
            None,
            mpd_gen,
            RendererTransportSnapshot {
                status: PlaybackStatus::Playing,
                position_ms: 850,
                duration_ms: 3_000,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: Some(RendererClockSample {
                    status: PlaybackStatus::Playing,
                    position_ms: 850,
                    output_buffer_delay_ms: 900,
                    sampled_at: t0,
                    rtt_ms: 2,
                }),
                position_unavailable: false,
            },
            // Skewed outer poll timestamp/RTT must be overridden by snap.clock_sample!
            t0 + Duration::from_millis(300),
            600,
            None,
        )
        .await;
        assert!(
            pm.get_zone_meters(&mpd_zone).await.unwrap().left_rms_db <= -59.9,
            "MPD elapsed=850ms with 900ms ALSA lead must remain silent even if outer poll_state is skewed"
        );

        // At elapsed=1400ms (acoustic=500ms), meters read QUIET passage.
        let t1 = Instant::now();
        pm.apply_poll_snapshot_timed(
            &mpd_zone,
            &mpd_rend,
            None,
            mpd_gen,
            RendererTransportSnapshot {
                status: PlaybackStatus::Playing,
                position_ms: 1_400,
                duration_ms: 3_000,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: Some(RendererClockSample {
                    status: PlaybackStatus::Playing,
                    position_ms: 1_400,
                    output_buffer_delay_ms: 900,
                    sampled_at: t1,
                    rtt_ms: 2,
                }),
                position_unavailable: false,
            },
            t1,
            2,
            None,
        )
        .await;
        let q_snap = pm.get_zone_meters(&mpd_zone).await.unwrap();
        assert!(
            q_snap.left_rms_db < -34.0 && q_snap.left_rms_db > -48.0,
            "MPD elapsed=1400ms (acoustic 500ms) must read quiet passage, got {}",
            q_snap.left_rms_db
        );

        // Right at the quiet->loud boundary (elapsed=1900ms -> acoustic=1000ms), causal
        // TrackMeterTimeline must still show the completed [950..1000ms) quiet frame (never future bleed).
        let t2 = Instant::now();
        pm.apply_poll_snapshot_timed(
            &mpd_zone,
            &mpd_rend,
            None,
            mpd_gen,
            RendererTransportSnapshot {
                status: PlaybackStatus::Playing,
                position_ms: 1_900,
                duration_ms: 3_000,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: Some(RendererClockSample {
                    status: PlaybackStatus::Playing,
                    position_ms: 1_900,
                    output_buffer_delay_ms: 900,
                    sampled_at: t2,
                    rtt_ms: 2,
                }),
                position_unavailable: false,
            },
            t2,
            2,
            None,
        )
        .await;
        let boundary_snap = pm.get_zone_meters(&mpd_zone).await.unwrap();
        assert!(
            boundary_snap.left_rms_db < -34.0,
            "at exact acoustic boundary 1000ms, causal timeline must not bleed into loud [1000..1050ms), got {}",
            boundary_snap.left_rms_db
        );

        // At elapsed=2300ms (acoustic=1400ms), completed loud frames emerge.
        let t3 = Instant::now();
        pm.apply_poll_snapshot_timed(
            &mpd_zone,
            &mpd_rend,
            None,
            mpd_gen,
            RendererTransportSnapshot {
                status: PlaybackStatus::Playing,
                position_ms: 2_300,
                duration_ms: 3_000,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: Some(RendererClockSample {
                    status: PlaybackStatus::Playing,
                    position_ms: 2_300,
                    output_buffer_delay_ms: 900,
                    sampled_at: t3,
                    rtt_ms: 2,
                }),
                position_unavailable: false,
            },
            t3,
            2,
            None,
        )
        .await;
        let loud_snap = pm.get_zone_meters(&mpd_zone).await.unwrap();
        assert!(
            loud_snap.left_rms_db > -13.0,
            "MPD elapsed=2300ms (acoustic 1400ms) must read loud passage, got {}",
            loud_snap.left_rms_db
        );

        // 2. Renamed OpenHome device on the same IP as MPD:
        //    - companion_mpd upgrades effective_position_reporting_lead_ms from 450 -> 900 ms.
        //    - Transient companion miss (1-2 polls) coasts cleanly on the converged 20ms Kalman clock.
        //    - position_unavailable=true preserves zone position and acoustic clock instead of 0:00.
        let oh_zone = "renamed-oh-same-ip".to_string();
        let oh_rend: Arc<dyn Renderer> = Arc::new(ModernMpdLikeRenderer {
            id: oh_zone.clone(),
            kind: RendererKind::OpenHome,
            res_ms: 1_000,
            lead_ms: 450,
        });
        let oh_dev = DiscoveredDevice {
            id: oh_zone.clone(),
            name: "Kitchen".into(),
            manufacturer: Some("Generic".into()),
            model: Some("Custom".into()),
            address: "192.168.1.77".into(),
            renderer_kind: RendererKind::OpenHome,
            status: DeviceStatus::Online,
            capabilities: DeviceCapabilities::default(),
            discovery_method: "ssdp".into(),
            control_url: None,
            rendering_control_url: None,
            connection_manager_url: None,
            openhome_playlist_url: Some("http://192.168.1.77:55555/oh/playlist".into()),
            openhome_volume_url: None,
            openhome_time_url: Some("http://192.168.1.77:55555/oh/time".into()),
            last_error: None,
        };
        pm.register_device_and_zone(oh_dev, Arc::clone(&oh_rend), ZoneKind::SingleRenderer)
            .await;
        pm.play_tracks(&oh_zone, vec![track], 0).await.unwrap();
        let (oh_gen, eff_lead) = {
            let guard = pm.inner.read().await;
            let mz = &guard.zones[&oh_zone];
            (mz.transition_gen, mz.effective_position_reporting_lead_ms())
        };
        assert_eq!(
            eff_lead, 900,
            "same-host MPD companion should upgrade renamed OpenHome lead from 450ms to 900ms"
        );

        // Lock onto companion MPD sub-second clock (20ms resolution).
        let tc = Instant::now();
        pm.apply_poll_snapshot_timed(
            &oh_zone,
            &oh_rend,
            None,
            oh_gen,
            RendererTransportSnapshot {
                status: PlaybackStatus::Playing,
                position_ms: 2_000,
                duration_ms: 3_000,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: false,
            },
            tc,
            3,
            Some((
                RendererClockSample {
                    status: PlaybackStatus::Playing,
                    position_ms: 2_100,
                    output_buffer_delay_ms: 900,
                    sampled_at: tc,
                    rtt_ms: 2,
                },
                20,
            )),
        )
        .await;
        assert_eq!(
            pm.inner.read().await.zones[&oh_zone]
                .acoustic_clock
                .resolution_ms(),
            20
        );

        // Transient companion miss + position_unavailable=true: must preserve 20ms Kalman clock
        // and must NOT reset zone position to 0ms.
        pm.apply_poll_snapshot_timed(
            &oh_zone,
            &oh_rend,
            None,
            oh_gen,
            RendererTransportSnapshot {
                status: PlaybackStatus::Playing,
                position_ms: 0,
                duration_ms: 3_000,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: true,
            },
            Instant::now(),
            4,
            None,
        )
        .await;
        {
            let guard = pm.inner.read().await;
            let mz = &guard.zones[&oh_zone];
            assert_eq!(
                mz.acoustic_clock.resolution_ms(),
                20,
                "single transient companion miss must coast on 20ms Kalman clock"
            );
            assert_eq!(
                mz.zone.state.position_ms, 2_000,
                "position_unavailable=true must not overwrite zone position with 0ms"
            );
            assert_eq!(mz.companion_miss_streak, 1);
        }

        // Second transient companion miss (within grace window) with consistent 1s OpenHome
        // position also keeps the 20ms Kalman clock intact.
        pm.apply_poll_snapshot_timed(
            &oh_zone,
            &oh_rend,
            None,
            oh_gen,
            RendererTransportSnapshot {
                status: PlaybackStatus::Playing,
                position_ms: 2_000,
                duration_ms: 3_000,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: false,
            },
            Instant::now(),
            4,
            None,
        )
        .await;
        assert_eq!(
            pm.inner.read().await.zones[&oh_zone]
                .acoustic_clock
                .resolution_ms(),
            20,
            "second transient companion miss must still coast within grace period"
        );

        // Third consecutive miss exceeds grace -> falls back gracefully to renderer's 1000ms clock.
        pm.apply_poll_snapshot_timed(
            &oh_zone,
            &oh_rend,
            None,
            oh_gen,
            RendererTransportSnapshot {
                status: PlaybackStatus::Playing,
                position_ms: 2_000,
                duration_ms: 3_000,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: false,
            },
            Instant::now(),
            4,
            None,
        )
        .await;
        assert_eq!(
            pm.inner.read().await.zones[&oh_zone]
                .acoustic_clock
                .resolution_ms(),
            1_000,
            "sustained companion misses beyond grace must fall back to renderer clock"
        );

        let _ = std::fs::remove_file(&wav_path);
    }

    #[tokio::test]
    async fn test_silent_stopped_streamer_triggers_startup_recovery_and_failsafe_exits_playing() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct SilentStoppedRenderer {
            id: String,
            resume_calls: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl Renderer for SilentStoppedRenderer {
            fn id(&self) -> &str {
                &self.id
            }
            fn name(&self) -> &str {
                "Office Primo"
            }
            fn kind(&self) -> RendererKind {
                RendererKind::OpenHome
            }
            fn capabilities(&self) -> DeviceCapabilities {
                DeviceCapabilities {
                    supported_codecs: vec![
                        resonance_core::AudioCodec::Flac,
                        resonance_core::AudioCodec::Wav,
                    ],
                    native_sample_rates: vec![44_100],
                    native_bit_depths: vec![16, 24],
                    max_sample_rate: Some(192_000),
                    max_bit_depth: Some(24),
                    supports_gapless: true,
                    supports_seek: true,
                    supports_hardware_volume: false,
                    exclusive_hardware_path: true,
                    protocol_info: Vec::new(),
                }
            }
            async fn load_and_play(
                &self,
                stream: &PlayableStream,
                _policy: &BitPerfectPolicy,
            ) -> Result<SignalPath> {
                let spec = resonance_core::AudioFormatSpec {
                    codec: stream.track.codec,
                    sample_rate: stream.track.sample_rate,
                    bit_depth: stream.track.bit_depth,
                    channels: stream.track.channels,
                };
                Ok(SignalPath {
                    verdict: resonance_core::BitPerfectVerdict::VerifiedBitPerfect,
                    source_format: spec.clone(),
                    output_format: spec,
                    exclusive_mode: true,
                    software_volume_bypassed: true,
                    hardware_clock_rate_hz: stream.track.sample_rate,
                    stages: Vec::new(),
                    dsp_telemetry: None,
                })
            }
            async fn pause(&self) -> Result<()> {
                Ok(())
            }
            async fn resume(&self) -> Result<()> {
                self.resume_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            async fn stop(&self) -> Result<()> {
                Ok(())
            }
            async fn seek(&self, _position_ms: u64) -> Result<()> {
                Ok(())
            }
            async fn set_volume(&self, _volume: u8) -> Result<()> {
                Ok(())
            }
            async fn set_mute(&self, _muted: bool) -> Result<()> {
                Ok(())
            }
            async fn poll_state(&self) -> Result<RendererTransportSnapshot> {
                Ok(RendererTransportSnapshot {
                    status: PlaybackStatus::Stopped,
                    position_ms: 0,
                    duration_ms: 291_000,
                    hardware_volume: None,
                    muted: false,
                    track_finished: false,
                    gapless_advanced: false,
                    clock_sample: None,
                    position_unavailable: false,
                })
            }
        }

        let (tx, _rx) = broadcast::channel(32);
        let pm = PlaybackManager::new("http://127.0.0.1:8765".into(), BitPerfectPolicy::default(), tx);
        let zone_id = "oh-silent-zombie";
        let mock = Arc::new(SilentStoppedRenderer {
            id: zone_id.into(),
            resume_calls: AtomicUsize::new(0),
        });
        let renderer: Arc<dyn Renderer> = mock.clone();
        let dev = DiscoveredDevice {
            id: zone_id.into(),
            name: "Office Primo".into(),
            manufacturer: Some("Volumio".into()),
            model: Some("Primo".into()),
            address: "192.168.1.99".into(),
            renderer_kind: RendererKind::OpenHome,
            status: DeviceStatus::Online,
            capabilities: renderer.capabilities(),
            discovery_method: "ssdp".into(),
            control_url: None,
            rendering_control_url: None,
            connection_manager_url: None,
            openhome_playlist_url: Some("http://192.168.1.99:49152/oh/playlist".into()),
            openhome_volume_url: None,
            openhome_time_url: None,
            last_error: None,
        };
        pm.register_device_and_zone(dev, Arc::clone(&renderer), ZoneKind::SingleRenderer)
            .await;

        let track = make_mock_track("tr-ghost", "Giving Up The Ghost", 291_000);
        pm.play_tracks(zone_id, vec![track.clone()], 0).await.unwrap();
        let gen1 = { pm.inner.read().await.zones[zone_id].transition_gen };

        let stopped_snap = RendererTransportSnapshot {
            status: PlaybackStatus::Stopped,
            position_ms: 0,
            duration_ms: 291_000,
            hardware_volume: None,
            muted: false,
            track_finished: false,
            gapless_advanced: false,
            clock_sample: None,
            position_unavailable: false,
        };

        let t0 = Instant::now();
        // Initial Stopped poll starts the timer; meters stay silent and no recovery kick yet.
        pm.apply_poll_snapshot_timed(zone_id, &renderer, None, gen1, stopped_snap.clone(), t0, 3, None)
            .await;
        pm.apply_poll_snapshot_timed(
            zone_id,
            &renderer,
            None,
            gen1,
            stopped_snap.clone(),
            t0 + Duration::from_millis(1_000),
            3,
            None,
        )
        .await;
        tokio::task::yield_now().await;
        assert_eq!(mock.resume_calls.load(Ordering::SeqCst), 0);
        assert_eq!(pm.get_zone(zone_id).await.unwrap().state.status, PlaybackStatus::Playing);

        // Past STARTUP_STOPPED_RECOVERY_DELAY (2.5s): automatically triggers one resume() kick.
        pm.apply_poll_snapshot_timed(
            zone_id,
            &renderer,
            None,
            gen1,
            stopped_snap.clone(),
            t0 + Duration::from_millis(2_600),
            3,
            None,
        )
        .await;
        for _ in 0..20 {
            if mock.resume_calls.load(Ordering::SeqCst) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            mock.resume_calls.load(Ordering::SeqCst),
            1,
            "silent Stopped streamer past 2.5s must receive one transparent resume() recovery kick"
        );
        assert_eq!(pm.get_zone(zone_id).await.unwrap().state.status, PlaybackStatus::Playing);

        // Past UNEXPECTED_STOP_FAILSAFE_DELAY (6.0s) still Stopped: exit Playing into Error!
        pm.apply_poll_snapshot_timed(
            zone_id,
            &renderer,
            None,
            gen1,
            stopped_snap.clone(),
            t0 + Duration::from_millis(6_200),
            3,
            None,
        )
        .await;
        let failed = pm.get_zone(zone_id).await.unwrap();
        assert_eq!(failed.state.status, PlaybackStatus::Error);
        assert!(
            failed
                .state
                .last_error
                .as_deref()
                .is_some_and(|m| m.contains("did not start audio output")),
            "expected clear startup failure message, got {:?}",
            failed.state.last_error
        );
        assert_eq!(
            mock.resume_calls.load(Ordering::SeqCst),
            1,
            "startup recovery must fire at most once per track load"
        );

        // Self-healing case: if the recovery kick succeeds and streamer enters Playing, stay Playing.
        pm.play_tracks(zone_id, vec![track], 0).await.unwrap();
        let gen2 = { pm.inner.read().await.zones[zone_id].transition_gen };
        let t1 = Instant::now();
        pm.apply_poll_snapshot_timed(zone_id, &renderer, None, gen2, stopped_snap.clone(), t1, 3, None)
            .await;
        pm.apply_poll_snapshot_timed(
            zone_id,
            &renderer,
            None,
            gen2,
            stopped_snap,
            t1 + Duration::from_millis(2_600),
            3,
            None,
        )
        .await;
        pm.apply_poll_snapshot_timed(
            zone_id,
            &renderer,
            None,
            gen2,
            RendererTransportSnapshot {
                status: PlaybackStatus::Playing,
                position_ms: 1_000,
                duration_ms: 291_000,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: false,
            },
            t1 + Duration::from_millis(3_100),
            3,
            None,
        )
        .await;
        let healthy = pm.get_zone(zone_id).await.unwrap();
        assert_eq!(healthy.state.status, PlaybackStatus::Playing);
        assert_eq!(healthy.state.last_error, None);
    }

    struct MockAutoplayRecommender {
        catalog: Vec<(Track, String)>,
        requests: Arc<std::sync::Mutex<Vec<AutoplayRecommendationsRequest>>>,
        batch_limit: usize,
        gate: Option<Arc<tokio::sync::Notify>>,
        entered: Option<Arc<tokio::sync::Notify>>,
    }

    #[async_trait]
    impl AutoplayRecommender for MockAutoplayRecommender {
        async fn recommend_autoplay(
            &self,
            request: AutoplayRecommendationsRequest,
        ) -> Result<AutoplayRecommendationsResponse> {
            self.requests.lock().unwrap().push(request.clone());
            if let Some(ref entered) = self.entered {
                entered.notify_one();
            }
            if let Some(ref gate) = self.gate {
                gate.notified().await;
            }
            let excluded_tracks: HashSet<&str> = request
                .excluded_track_ids
                .iter()
                .map(String::as_str)
                .collect();
            let excluded_artists: HashSet<&str> = request
                .excluded_artist_keys
                .iter()
                .map(String::as_str)
                .collect();

            let mut picks = Vec::new();
            let mut batch_artists = HashSet::new();
            for (track, reason) in &self.catalog {
                if excluded_tracks.contains(track.id.as_str()) {
                    continue;
                }
                if let Some(ak) = canonical_artist_key(track)
                    && (excluded_artists.contains(ak.as_str()) || !batch_artists.insert(ak))
                {
                    continue;
                }
                picks.push(resonance_core::DiscoverTrackPick {
                    track: track.clone(),
                    score: 1.0,
                    reasons: vec![reason.clone()],
                    play_count: 0,
                    last_played_at: None,
                    loved: false,
                    bpm: Some(112.0),
                    dynamic_range_db: Some(12.0),
                });
                if picks.len() >= self.batch_limit {
                    break;
                }
            }

            Ok(AutoplayRecommendationsResponse {
                seed: 12345,
                tracks: picks,
            })
        }
    }

    fn make_artist_track(id: &str, title: &str, artist: &str) -> Track {
        let mut t = make_mock_track(id, title, 180_000);
        t.artist_id = Some(format!("art-{}", artist.to_ascii_lowercase().replace(' ', "-")));
        t.artist_name = Some(artist.to_string());
        t
    }

    #[tokio::test]
    async fn test_autoplay_lifecycle_queues_after_finish_tracks_artists_and_resets_on_clear_and_requeue()
    {
        let zone_id = "mock-autoplay-zone";
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let catalog = vec![
            (
                make_artist_track("a1", "Auto Song 1", "Auto Artist 1"),
                "Acoustic match · 112 BPM · DR 12 dB".into(),
            ),
            (
                make_artist_track("a2", "Auto Song 2", "Auto Artist 2"),
                "Discover · Untouched album".into(),
            ),
            (
                make_artist_track("a3", "Auto Song 3", "Auto Artist 3"),
                "Acoustic match · 110 BPM · DR 11 dB".into(),
            ),
            (
                make_artist_track("a4", "Auto Song 4", "Auto Artist 4"),
                "Discover · Album quiet 3 months".into(),
            ),
        ];
        let recommender = Arc::new(MockAutoplayRecommender {
            catalog,
            requests: Arc::clone(&requests),
            batch_limit: 2,
            gate: None,
            entered: None,
        });

        let (ev_tx, _) = broadcast::channel(64);
        let pm = PlaybackManager::new(
            "http://127.0.0.1:8765".into(),
            BitPerfectPolicy::default(),
            ev_tx,
        )
        .with_autoplay_recommender(recommender);
        let renderer = Arc::new(TransportMockRenderer::new(zone_id, Duration::ZERO));
        let dev = DiscoveredDevice {
            id: zone_id.into(),
            name: "Autoplay Mock".into(),
            manufacturer: Some("Test".into()),
            model: Some("Mock".into()),
            address: "127.0.0.1".into(),
            renderer_kind: RendererKind::OpenHome,
            status: DeviceStatus::Online,
            capabilities: DeviceCapabilities::default(),
            discovery_method: "test".into(),
            control_url: None,
            rendering_control_url: None,
            connection_manager_url: None,
            openhome_playlist_url: None,
            openhome_volume_url: None,
            openhome_time_url: None,
            last_error: None,
        };
        pm.register_device_and_zone(dev, renderer, ZoneKind::SingleRenderer)
            .await;

        let u1 = make_artist_track("u1", "User Track 1", "Seed Artist");
        let u2 = make_artist_track("u2", "User Track 2", "Seed Artist");

        // Default (autoplay = false): finishing the queue stops and never calls recommender.
        pm.play_tracks(zone_id, vec![u1.clone(), u2.clone()], 1)
            .await
            .unwrap();
        pm.auto_advance_track(zone_id).await.unwrap();
        assert_eq!(pm.get_zone(zone_id).await.unwrap().state.status, PlaybackStatus::Stopped);
        assert!(requests.lock().unwrap().is_empty());

        // Enable Autoplay; play user queue [u1, u2] from index 0. Queue stays untouched during user tracks.
        pm.set_autoplay(zone_id, true).await.unwrap();
        assert!(pm.get_zone(zone_id).await.unwrap().state.autoplay);
        pm.play_tracks(zone_id, vec![u1.clone(), u2.clone()], 0)
            .await
            .unwrap();
        pm.auto_advance_track(zone_id).await.unwrap(); // u1 -> u2
        assert_eq!(pm.get_queue(zone_id).await.unwrap().len(), 2);
        assert!(requests.lock().unwrap().is_empty());

        // RepeatMode::Track takes precedence over Autoplay.
        pm.set_repeat_mode(zone_id, RepeatMode::Track).await.unwrap();
        pm.auto_advance_track(zone_id).await.unwrap();
        assert_eq!(pm.get_zone(zone_id).await.unwrap().state.current_queue_index, Some(1));
        assert!(requests.lock().unwrap().is_empty());
        pm.set_repeat_mode(zone_id, RepeatMode::Off).await.unwrap();

        // Final user track u2 finishes -> Autoplay kicks in with seeds [u1, u2] and appends [a1, a2].
        pm.auto_advance_track(zone_id).await.unwrap();
        let q1 = pm.get_queue(zone_id).await.unwrap();
        assert_eq!(q1.len(), 4);
        assert!(!q1[0].auto_queued && !q1[1].auto_queued);
        assert!(q1[2].auto_queued && q1[3].auto_queued);
        assert!(q1[2].auto_reason.is_some());
        assert_eq!(pm.get_zone(zone_id).await.unwrap().state.current_queue_index, Some(2));
        assert_eq!(
            pm.get_zone(zone_id)
                .await
                .unwrap()
                .state
                .current_track
                .as_ref()
                .map(|t| t.id.as_str()),
            Some("a1")
        );
        {
            let reqs = requests.lock().unwrap();
            assert_eq!(reqs.len(), 1);
            assert_eq!(reqs[0].seed_track_ids, vec!["u1", "u2"]);
            assert!(reqs[0].excluded_artist_keys.is_empty());
        }

        // Advance through a1 -> a2 -> EOF triggers Batch 2 with Batch 1's artists excluded.
        pm.auto_advance_track(zone_id).await.unwrap(); // a1 -> a2
        pm.auto_advance_track(zone_id).await.unwrap(); // a2 EOF -> appends a3, a4
        let q2 = pm.get_queue(zone_id).await.unwrap();
        assert_eq!(q2.len(), 6);
        assert_eq!(q2[4].track.id, "a3");
        assert_eq!(q2[5].track.id, "a4");
        {
            let reqs = requests.lock().unwrap();
            assert_eq!(reqs.len(), 2);
            let ex_artists: HashSet<&str> = reqs[1]
                .excluded_artist_keys
                .iter()
                .map(String::as_str)
                .collect();
            assert!(ex_artists.contains("name:auto artist 1"));
            assert!(ex_artists.contains("name:auto artist 2"));
        }

        // Clearing the queue and re-queuing a fresh track u3 resets the Autoplay session.
        pm.clear_queue(zone_id).await.unwrap();
        let u3 = make_artist_track("u3", "Fresh User Track", "Fresh Artist");
        pm.enqueue_tracks(zone_id, vec![u3], false).await.unwrap();
        pm.start_queue_index(zone_id, 0).await.unwrap();
        assert_eq!(pm.get_queue(zone_id).await.unwrap().len(), 1);

        // When u3 finishes, Autoplay kicks in refreshed with seed ["u3"] and EMPTY excluded artists!
        pm.auto_advance_track(zone_id).await.unwrap();
        {
            let reqs = requests.lock().unwrap();
            assert_eq!(reqs.len(), 3);
            assert_eq!(reqs[2].seed_track_ids, vec!["u3"]);
            assert!(
                reqs[2].excluded_artist_keys.is_empty(),
                "excluded artists must reset after user clears queue and re-queues"
            );
            assert!(
                !reqs[2].excluded_track_ids.iter().any(|id| id == "a1"),
                "previous session auto-queued tracks must reset after clear_queue"
            );
        }
        let q3 = pm.get_queue(zone_id).await.unwrap();
        assert_eq!(q3.len(), 3);
        assert_eq!(q3[1].track.id, "a1");
        assert!(q3[1].auto_queued);
    }

    #[tokio::test]
    async fn test_autoplay_manual_next_at_end_and_stale_discard_on_clear_mid_flight() {
        let zone_id = "mock-autoplay-race-zone";
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let gate = Arc::new(tokio::sync::Notify::new());
        let entered = Arc::new(tokio::sync::Notify::new());
        let catalog = vec![
            (
                make_artist_track("r1", "Radio One", "Radio Artist 1"),
                "Acoustic match".into(),
            ),
            (
                make_artist_track("r2", "Radio Two", "Radio Artist 2"),
                "Discover · Hidden gem".into(),
            ),
        ];
        let recommender = Arc::new(MockAutoplayRecommender {
            catalog,
            requests: Arc::clone(&requests),
            batch_limit: 2,
            gate: Some(Arc::clone(&gate)),
            entered: Some(Arc::clone(&entered)),
        });

        let (ev_tx, _) = broadcast::channel(64);
        let pm = PlaybackManager::new(
            "http://127.0.0.1:8765".into(),
            BitPerfectPolicy::default(),
            ev_tx,
        )
        .with_autoplay_recommender(recommender);
        let renderer = Arc::new(TransportMockRenderer::new(zone_id, Duration::ZERO));
        let dev = DiscoveredDevice {
            id: zone_id.into(),
            name: "Autoplay Race Mock".into(),
            manufacturer: Some("Test".into()),
            model: Some("Mock".into()),
            address: "127.0.0.1".into(),
            renderer_kind: RendererKind::OpenHome,
            status: DeviceStatus::Online,
            capabilities: DeviceCapabilities::default(),
            discovery_method: "test".into(),
            control_url: None,
            rendering_control_url: None,
            connection_manager_url: None,
            openhome_playlist_url: None,
            openhome_volume_url: None,
            openhome_time_url: None,
            last_error: None,
        };
        pm.register_device_and_zone(dev, renderer, ZoneKind::SingleRenderer)
            .await;

        pm.set_autoplay(zone_id, true).await.unwrap();
        let u1 = make_artist_track("u1", "Only Track", "Solo Artist");
        pm.play_tracks(zone_id, vec![u1.clone()], 0).await.unwrap();

        // Start manual Next at end of queue while recommender blocks at gate.
        let pm_next = pm.clone();
        let next_task = tokio::spawn(async move { pm_next.next_track(zone_id).await });
        entered.notified().await;

        // Clear the queue mid-flight, then release the recommender gate.
        pm.clear_queue(zone_id).await.unwrap();
        gate.notify_one();
        next_task.await.unwrap().unwrap();

        // Stale recommendations MUST be discarded so queue remains empty and stopped.
        assert!(pm.get_queue(zone_id).await.unwrap().is_empty());
        assert_eq!(pm.get_zone(zone_id).await.unwrap().state.status, PlaybackStatus::Stopped);

        // Now start a fresh queue and allow manual Next at end to complete -> plays Radio One (index 1).
        pm.play_tracks(zone_id, vec![u1], 0).await.unwrap();
        let pm_next2 = pm.clone();
        let next_task2 = tokio::spawn(async move { pm_next2.next_track(zone_id).await });
        entered.notified().await;
        gate.notify_one();
        next_task2.await.unwrap().unwrap();

        let q = pm.get_queue(zone_id).await.unwrap();
        assert_eq!(q.len(), 3);
        assert_eq!(pm.get_zone(zone_id).await.unwrap().state.current_queue_index, Some(1));
        assert_eq!(
            pm.get_zone(zone_id)
                .await
                .unwrap()
                .state
                .current_track
                .as_ref()
                .map(|t| t.id.as_str()),
            Some("r1")
        );
    }
}
