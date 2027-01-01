//! RASP (Resonance Audio Synchronization Protocol) unified multi-room group coordinator.
//!
//! Combines local hardware DACs (ALSA `hw:X,Y`, CoreAudio, WASAPI) and remote
//! `resonance-bridge` endpoints (including Volumio and desktop clients) into a single
//! sample-indexed clock domain:
//! - Single server-side decode (plus optional group DSP applied once) fanned out as
//!   integer PCM chunks with explicit `sample_index` timestamps.
//! - Deferred `StreamSetup` -> `StreamReady` across all members with atomic rollback
//!   (`BitPerfectBlocked`) if any DAC cannot lock the native format or exclusivity.
//! - Unified future `StartAt` instant translated through each remote endpoint's binary
//!   UDP Kalman clock discipline (`raw_monotonic_ns()` identity for local DACs).
//! - Elected Group Clock Master runs untouched bit-perfect integer PCM; followers track
//!   the Master's 4 Hz `ClockAnchor` broadcasts via continuous endpoint-local PLL.
//! - Gapless grouped transitions when consecutive tracks share sample rate, bit depth,
//!   and channel count; clean hardware clock re-lock when formats differ.

use crate::{GroupMemberEntry, RemoteAudioFetcher, VerifiedRemoteAudio};
use async_trait::async_trait;
use futures_util::future::join_all;
use resonance_audio::rasp_sink::{RaspEndpointHandle, RaspSinkFactory};
use resonance_audio::{
    AudioDspPipeline, BitPerfectDecoder, DspStageSummary, decode_pcm_bytes_to_f64,
    encode_f64_to_pcm_bytes_with_stats,
};
use resonance_core::{
    AudioCodec, AudioFormatSpec, AudioMeterSnapshot, BitPerfectPcmFormat, BitPerfectPolicy,
    BitPerfectVerdict, DeviceCapabilities, DiscoveredDevice, MAX_SYNC_OFFSET_MS, PlaybackStatus,
    PluginTrackUri, RendererKind, ResonanceError, Result, SignalPath, SignalPathStage,
    SignalStageStatus, Track, ZoneGroupInfo,
};
use resonance_protocol::rasp::{
    CHUNK_FLAG_END_OF_STREAM, CHUNK_FLAG_TRACK_BOUNDARY, RaspAudioChunk, RaspClockAnchor,
    RaspControlCmd, RaspDriftMode, RaspEndpointTelemetry, RaspRemoteDescriptor, RaspRole,
    RaspStartAt, RaspStreamReady, RaspStreamSetup, TELEMETRY_FLAG_TRACK_FINISHED,
    raw_monotonic_ns,
};
use resonance_protocol::{
    PlayableStream, Renderer, RendererClockSample, RendererTransportSnapshot,
};
use resonance_renderers::{BridgeClient, RaspEndpointInfo, RaspRemoteConnection};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, mpsc, oneshot};
use tracing::{debug, info, warn};

/// Optional test hook overriding the hardware sink factory for local RASP members by device path.
pub type LocalRaspSinkLookup =
    Arc<dyn Fn(&str) -> Option<RaspSinkFactory> + Send + Sync>;

/// Minimum scheduled start lead time (ns) so every DAC has pre-filled PCM before splicing.
const MIN_START_LEAD_NS: u64 = 200_000_000;
/// Extra safety runway above the slowest endpoint's live DMA ring delay (ns).
const HW_DELAY_HEADROOM_NS: u64 = 120_000_000;
/// Target PCM runway pushed ahead of the Master's acoustic playhead (~1.5 s, well under 4 s cap).
const FEEDER_RUNWAY_MS: u64 = 1_500;
/// Initial pre-roll PCM buffered on every endpoint before `StartAt` / `ResumeAt` (~350 ms).
const INITIAL_PREROLL_MS: u64 = 350;
/// Cadence for Master -> Follower `ClockAnchor` broadcasts.
const ANCHOR_BROADCAST_INTERVAL: Duration = Duration::from_millis(250);
/// Cadence for refreshing remote UDP Kalman clock discipline during continuous playback.
const UDP_CLOCK_REFRESH_INTERVAL: Duration = Duration::from_secs(2);
/// Feeder pacing tick interval.
const FEEDER_TICK_INTERVAL: Duration = Duration::from_millis(20);
/// Maximum allowed follower drift (ms) considered locked in sync.
const RASP_IN_SYNC_TOLERANCE_MS: u64 = 5;

/// True when every member in `members` supports RASP (Local DAC or RASP-capable `resonance-bridge`).
#[cfg(test)]
pub(crate) fn can_use_rasp_group(members: &[GroupMemberEntry]) -> bool {
    members.len() >= 2
        && members.iter().all(|m| {
            m.renderer.rasp_remote_descriptor().is_some()
                || m.renderer.rasp_local_hardware_path().is_some()
        })
}

fn wire_pcm_format_for_bits(bit_depth: u8) -> BitPerfectPcmFormat {
    if bit_depth <= 16 {
        BitPerfectPcmFormat::S16Le
    } else if bit_depth <= 24 {
        BitPerfectPcmFormat::S24_3Le
    } else {
        BitPerfectPcmFormat::S32Le
    }
}

enum RaspTarget {
    Local {
        hw_path: String,
        handle: RaspEndpointHandle,
    },
    Remote {
        descriptor: RaspRemoteDescriptor,
        conn: RaspRemoteConnection,
    },
}

impl RaspTarget {
    fn is_local(&self) -> bool {
        matches!(self, Self::Local { .. })
    }

    async fn setup_stream(&self, setup: RaspStreamSetup) -> Result<RaspStreamReady> {
        match self {
            Self::Local { handle, .. } => handle.setup_stream(setup).await,
            Self::Remote { conn, .. } => conn.setup_stream(setup).await,
        }
    }

    async fn push_chunk(&self, chunk: RaspAudioChunk) -> Result<()> {
        match self {
            Self::Local { handle, .. } => handle.push_chunk(chunk),
            Self::Remote { conn, .. } => conn.push_chunk(chunk).await,
        }
    }

    async fn start_at(&self, start: RaspStartAt) -> Result<()> {
        match self {
            Self::Local { handle, .. } => handle.start_at(start),
            Self::Remote { conn, .. } => conn.start_at(start).await,
        }
    }

    async fn update_anchor(&self, anchor: RaspClockAnchor) {
        match self {
            Self::Local { handle, .. } => handle.update_anchor(anchor),
            Self::Remote { conn, .. } => {
                let _ = conn.update_anchor(anchor).await;
            }
        }
    }

    async fn send_control(&self, cmd: RaspControlCmd) -> Result<()> {
        match self {
            Self::Local { handle, .. } => handle.send_control(cmd),
            Self::Remote { conn, .. } => conn.send_control(cmd).await,
        }
    }

    async fn stop_and_release(&self, stream_id: u32) {
        match self {
            Self::Local { handle, .. } => handle.stop_and_release(stream_id),
            Self::Remote { conn, .. } => {
                let _ = conn
                    .send_control(RaspControlCmd::StopAndRelease { stream_id })
                    .await;
            }
        }
    }

    fn shutdown(&self) {
        match self {
            Self::Local { handle, .. } => handle.shutdown(),
            Self::Remote { conn, .. } => conn.close(),
        }
    }

    fn latest_telemetry(&self) -> RaspEndpointTelemetry {
        match self {
            Self::Local { handle, .. } => handle.latest_telemetry(),
            Self::Remote { conn, .. } => conn.latest_telemetry(),
        }
    }

    async fn sync_clock(&self, probes: usize) -> Result<()> {
        match self {
            Self::Local { .. } => Ok(()),
            Self::Remote { conn, .. } => conn.clock().sync_burst(probes).await,
        }
    }

    fn server_ns_to_endpoint_ns(&self, server_ns: u64) -> Option<u64> {
        match self {
            Self::Local { .. } => Some(server_ns),
            Self::Remote { conn, .. } => conn.clock().server_ns_to_endpoint_ns(server_ns),
        }
    }

    fn endpoint_ns_to_server_ns(&self, endpoint_ns: u64) -> Option<u64> {
        match self {
            Self::Local { .. } => Some(endpoint_ns),
            Self::Remote { conn, .. } => conn.clock().endpoint_ns_to_server_ns(endpoint_ns),
        }
    }

    fn skew_ppm(&self) -> f64 {
        match self {
            Self::Local { .. } => 0.0,
            Self::Remote { conn, .. } => conn.clock().skew_ppm(),
        }
    }

    fn min_rtt_ms(&self) -> u32 {
        match self {
            Self::Local { .. } => 0,
            Self::Remote { conn, .. } => conn
                .clock()
                .min_rtt_us()
                .map(|us| us.div_ceil(1_000).min(5_000) as u32)
                .unwrap_or(0),
        }
    }

    fn matches_member(&self, member: &GroupMemberEntry) -> bool {
        match self {
            Self::Local { hw_path, .. } => {
                member.renderer.rasp_local_hardware_path().as_deref() == Some(hw_path.as_str())
            }
            Self::Remote { descriptor, .. } => {
                member.renderer.rasp_remote_descriptor().is_some_and(|d| {
                    d.host == descriptor.host
                        && d.clock_port == descriptor.clock_port
                        && d.audio_port == descriptor.audio_port
                        && d.remote_device_id == descriptor.remote_device_id
                })
            }
        }
    }
}

#[derive(Clone)]
struct ConnectedRaspMember {
    zone_id: String,
    name: String,
    sync_offset_ms: i32,
    target: Arc<RaspTarget>,
}

#[derive(Debug, Clone)]
struct RaspMemberLiveTelemetry {
    status: PlaybackStatus,
    measured_drift_ms: i64,
    measured_rtt_ms: u32,
}

#[derive(Debug, Clone)]
struct RaspLiveSnapshot {
    active: bool,
    status: PlaybackStatus,
    master_zone_id: String,
    output_sample_rate: u32,
    current_track_start_sample: u64,
    current_track_title: String,
    current_track_duration_ms: u64,
    pending_boundaries: VecDeque<(u64, String, u64)>,
    master_played_sample_index: u64,
    master_started_playing: bool,
    master_finished: bool,
    master_meters: AudioMeterSnapshot,
    member_telemetry: HashMap<String, RaspMemberLiveTelemetry>,
    max_drift_ms: u64,
    in_sync: bool,
    sync_lead_ms: u32,
    last_sync_epoch_ms: Option<i64>,
    signal_path: Option<SignalPath>,
}

impl Default for RaspLiveSnapshot {
    fn default() -> Self {
        Self {
            active: false,
            status: PlaybackStatus::Stopped,
            master_zone_id: String::new(),
            output_sample_rate: 0,
            current_track_start_sample: 0,
            current_track_title: String::new(),
            current_track_duration_ms: 0,
            pending_boundaries: VecDeque::new(),
            master_played_sample_index: 0,
            master_started_playing: false,
            master_finished: false,
            master_meters: AudioMeterSnapshot::default(),
            member_telemetry: HashMap::new(),
            max_drift_ms: 0,
            in_sync: true,
            sync_lead_ms: 0,
            last_sync_epoch_ms: None,
            signal_path: None,
        }
    }
}

enum FeederCmd {
    Pause {
        reply: oneshot::Sender<Result<()>>,
    },
    Resume {
        reply: oneshot::Sender<Result<()>>,
    },
    Seek {
        position_ms: u64,
        reply: oneshot::Sender<Result<()>>,
    },
    PreloadNext {
        stream: Box<PlayableStream>,
    },
    UpdateOffsets {
        offsets: HashMap<String, i32>,
    },
    Resync {
        expected_status: PlaybackStatus,
        reply: oneshot::Sender<Result<(PlaybackStatus, u64)>>,
    },
    Stop {
        reply: oneshot::Sender<()>,
    },
}

struct ActiveFeederHandle {
    tx: mpsc::Sender<FeederCmd>,
    stream_id: u32,
    members: Vec<ConnectedRaspMember>,
}

struct PreloadedRaspTrack {
    decoder: BitPerfectDecoder,
    track_title: String,
    duration_ms: u64,
    src_wire_fmt: BitPerfectPcmFormat,
}

/// Manages RASP multi-room connections, decoding, DSP, scheduling, and continuous telemetry
/// for a [`crate::ZoneGroupRenderer`] whenever all members support RASP.
pub(crate) struct RaspGroupCoordinator {
    group_id: String,
    remote_fetcher: Option<Arc<dyn RemoteAudioFetcher>>,
    dsp_pipeline: Option<Arc<dyn AudioDspPipeline>>,
    local_sink_factory: Option<LocalRaspSinkLookup>,
    /// Persistent pool of open RASP targets keyed by `zone_id` so TCP sessions & UDP Kalman
    /// clocks remain warm across track transitions.
    targets: Mutex<HashMap<String, Arc<RaspTarget>>>,
    feeder: Mutex<Option<ActiveFeederHandle>>,
    shared: Arc<StdRwLock<RaspLiveSnapshot>>,
    next_stream_id: AtomicU32,
    session_gen: AtomicU64,
}

impl Drop for RaspGroupCoordinator {
    fn drop(&mut self) {
        self.session_gen.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut guard) = self.feeder.try_lock()
            && let Some(active) = guard.take()
        {
            let (tx, _rx) = oneshot::channel();
            let _ = active.tx.try_send(FeederCmd::Stop { reply: tx });
        }
        if let Ok(mut map) = self.targets.try_lock() {
            for (_, target) in map.drain() {
                target.shutdown();
            }
        }
    }
}

impl RaspGroupCoordinator {
    pub(crate) fn new(
        group_id: String,
        remote_fetcher: Option<Arc<dyn RemoteAudioFetcher>>,
        dsp_pipeline: Option<Arc<dyn AudioDspPipeline>>,
        local_sink_factory: Option<LocalRaspSinkLookup>,
    ) -> Self {
        Self {
            group_id,
            remote_fetcher,
            dsp_pipeline,
            local_sink_factory,
            targets: Mutex::new(HashMap::new()),
            feeder: Mutex::new(None),
            shared: Arc::new(StdRwLock::new(RaspLiveSnapshot {
                in_sync: true,
                sync_lead_ms: (MIN_START_LEAD_NS / 1_000_000) as u32,
                ..RaspLiveSnapshot::default()
            })),
            next_stream_id: AtomicU32::new(1),
            session_gen: AtomicU64::new(0),
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.shared
            .read()
            .map(|s| s.active)
            .unwrap_or(false)
    }

    fn effective_dsp(&self) -> Option<Arc<dyn AudioDspPipeline>> {
        self.dsp_pipeline
            .as_ref()
            .and_then(|d| d.for_zone(&self.group_id))
            .or_else(|| self.dsp_pipeline.clone())
    }

    pub(crate) fn supports_software_volume(&self) -> bool {
        self.effective_dsp()
            .and_then(|d| d.software_volume())
            .is_some()
    }

    pub(crate) fn set_software_volume(&self, volume: u8) -> Result<bool> {
        if let Some(dsp) = self.effective_dsp() {
            return dsp.set_software_volume(volume);
        }
        Ok(false)
    }

    pub(crate) fn set_software_mute(&self, muted: bool) -> Result<bool> {
        if let Some(dsp) = self.effective_dsp() {
            return dsp.set_software_mute(muted);
        }
        Ok(false)
    }

    async fn stop_active_feeder(&self) {
        self.session_gen.fetch_add(1, Ordering::SeqCst);
        let prev = self.feeder.lock().await.take();
        if let Some(active) = prev {
            let (reply_tx, reply_rx) = oneshot::channel();
            if active.tx.send(FeederCmd::Stop { reply: reply_tx }).await.is_ok() {
                let _ = tokio::time::timeout(Duration::from_secs(2), reply_rx).await;
            } else {
                let stops = active
                    .members
                    .iter()
                    .map(|m| m.target.stop_and_release(active.stream_id));
                join_all(stops).await;
            }
        }
        if let Ok(mut sh) = self.shared.write() {
            sh.active = false;
            sh.status = PlaybackStatus::Stopped;
            sh.master_started_playing = false;
            sh.master_finished = false;
            sh.master_meters = AudioMeterSnapshot::default();
            sh.pending_boundaries.clear();
            sh.max_drift_ms = 0;
            sh.signal_path = None;
            for t in sh.member_telemetry.values_mut() {
                t.status = PlaybackStatus::Stopped;
                t.measured_drift_ms = 0;
            }
        }
    }

    pub(crate) async fn stop(&self) {
        self.stop_active_feeder().await;
    }

    pub(crate) async fn release_unused_targets(&self, members: &[GroupMemberEntry]) {
        let keep_ids: HashMap<&str, &GroupMemberEntry> = members
            .iter()
            .map(|m| (m.zone_id.as_str(), m))
            .collect();
        let mut pool = self.targets.lock().await;
        let stale: Vec<String> = pool
            .iter()
            .filter(|(zid, target)| {
                keep_ids
                    .get(zid.as_str())
                    .is_none_or(|m| !target.matches_member(m))
            })
            .map(|(zid, _)| zid.clone())
            .collect();
        for zid in stale {
            if let Some(old) = pool.remove(&zid) {
                old.stop_and_release(0).await;
                old.shutdown();
            }
        }
    }

    async fn ensure_targets(
        &self,
        members: &[GroupMemberEntry],
    ) -> Result<Vec<ConnectedRaspMember>> {
        self.release_unused_targets(members).await;

        let mut connected = Vec::with_capacity(members.len());
        let mut pool = self.targets.lock().await;

        for m in members {
            let existing = pool
                .get(&m.zone_id)
                .filter(|t| t.matches_member(m))
                .cloned();
            let target = if let Some(t) = existing {
                t
            } else if let Some(hw_path) = m.renderer.rasp_local_hardware_path() {
                // Stop any standalone local player first so the hardware DAC handle is free.
                let _ = m.renderer.stop().await;
                let handle = if let Some(ref lookup) = self.local_sink_factory
                    && let Some(factory) = lookup(&hw_path)
                {
                    RaspEndpointHandle::spawn_with_factory(hw_path.clone(), factory)
                } else {
                    RaspEndpointHandle::spawn(hw_path.clone())
                };
                let t = Arc::new(RaspTarget::Local { hw_path, handle });
                pool.insert(m.zone_id.clone(), Arc::clone(&t));
                t
            } else if let Some(desc) = m.renderer.rasp_remote_descriptor() {
                // Stop any solo RASP feeder on this bridge zone so the group owns the DAC cleanly.
                let _ = m.renderer.stop().await;
                let info = RaspEndpointInfo {
                    host: desc.host.clone(),
                    clock_port: desc.clock_port,
                    audio_port: desc.audio_port,
                    remote_device_id: desc.remote_device_id.clone(),
                    auth_token: desc.auth_token.clone(),
                };
                let conn = RaspRemoteConnection::connect(&info).await.map_err(|e| {
                    ResonanceError::AudioHardware(format!(
                        "Zone '{}' RASP connection failed: {e}",
                        m.name
                    ))
                })?;
                let t = Arc::new(RaspTarget::Remote {
                    descriptor: desc,
                    conn,
                });
                pool.insert(m.zone_id.clone(), Arc::clone(&t));
                t
            } else {
                return Err(ResonanceError::InvalidArgument(format!(
                    "Zone '{}' does not support RASP",
                    m.name
                )));
            };

            connected.push(ConnectedRaspMember {
                zone_id: m.zone_id.clone(),
                name: m.name.clone(),
                sync_offset_ms: m.sync_offset_ms,
                target,
            });
        }

        Ok(connected)
    }

    async fn open_decoder_for_track(
        remote_fetcher: &Option<Arc<dyn RemoteAudioFetcher>>,
        track: &Track,
    ) -> Result<(BitPerfectDecoder, String)> {
        if PluginTrackUri::is_plugin_uri(&track.file_path) {
            let fetcher = remote_fetcher.as_ref().ok_or_else(|| {
                ResonanceError::Protocol {
                    protocol: "RemoteSource".into(),
                    message: "remote audio source fetcher is not configured on this server".into(),
                }
            })?;
            let (audio, source_label) = fetcher.fetch_verified_audio(track).await?;
            let codec = track.codec;
            let label_for_open = source_label.clone();
            let decoder = tokio::task::spawn_blocking(move || match audio {
                VerifiedRemoteAudio::File(mut file) => {
                    let mut buf = Vec::new();
                    let _ = file.seek(SeekFrom::Start(0));
                    file.read_to_end(&mut buf).map_err(|e| {
                        ResonanceError::AudioHardware(format!("read remote audio file failed: {e}"))
                    })?;
                    BitPerfectDecoder::open_bytes(buf, codec, &label_for_open)
                }
                VerifiedRemoteAudio::Bytes(bytes) => {
                    BitPerfectDecoder::open_bytes(bytes, codec, &label_for_open)
                }
            })
            .await
            .map_err(|e| ResonanceError::AudioHardware(format!("decoder task panicked: {e}")))??;
            Ok((decoder, source_label))
        } else {
            let path = track.file_path.clone();
            let label = track.title.clone();
            let decoder =
                tokio::task::spawn_blocking(move || BitPerfectDecoder::open(Path::new(&path)))
                    .await
                    .map_err(|e| {
                        ResonanceError::AudioHardware(format!("decoder task panicked: {e}"))
                    })??;
            Ok((decoder, label))
        }
    }

    fn elect_master_index(members: &[ConnectedRaspMember]) -> usize {
        // Prefer a local hardware DAC (zero LAN RTT, exact raw monotonic clock).
        if let Some(idx) = members.iter().position(|m| m.target.is_local()) {
            return idx;
        }
        // Otherwise elect the lowest-RTT remote `resonance-bridge` member.
        members
            .iter()
            .enumerate()
            .min_by_key(|(idx, m)| (m.target.min_rtt_ms(), *idx))
            .map(|(idx, _)| idx)
            .unwrap_or(0)
    }

    /// Start synchronized RASP playback across all group members.
    pub(crate) async fn load_and_play(
        &self,
        group_name: &str,
        members: &[GroupMemberEntry],
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
    ) -> Result<SignalPath> {
        self.stop_active_feeder().await;
        let my_gen = self.session_gen.fetch_add(1, Ordering::SeqCst) + 1;

        let connected = self.ensure_targets(members).await?;

        // Refresh UDP clocks on all remote endpoints concurrently before scheduling.
        let sync_futs = connected.iter().map(|m| m.target.sync_clock(6));
        let _ = join_all(sync_futs).await;

        let (decoder, source_label) =
            Self::open_decoder_for_track(&self.remote_fetcher, &stream.track).await?;
        let source_spec = decoder.spec.clone();
        let src_wire_fmt = wire_pcm_format_for_bits(source_spec.bit_depth);

        // Negotiate optional group DSP chain once on the server.
        let group_dsp = self.effective_dsp();
        let dsp_session = group_dsp
            .as_ref()
            .and_then(|d| d.new_stream_session())
            .or_else(|| group_dsp.clone());
        let dsp_stages: Vec<DspStageSummary> = dsp_session
            .as_ref()
            .map(|d| d.active_stages())
            .unwrap_or_default();
        let has_dsp = !dsp_stages.is_empty();

        let (output_spec, wire_fmt) = if has_dsp
            && let Some(ref dsp) = dsp_session
        {
            let neg = dsp.negotiate_output_format(
                source_spec.sample_rate,
                source_spec.channels,
                source_spec.bit_depth,
            )?;
            dsp.reset();
            dsp.prepare_stream(
                source_spec.sample_rate,
                source_spec.channels,
                source_spec.bit_depth,
            )?;
            let out_bits = neg.bit_depth.max(24);
            (
                AudioFormatSpec {
                    codec: AudioCodec::Wav,
                    sample_rate: neg.sample_rate,
                    bit_depth: out_bits,
                    channels: neg.channels,
                },
                wire_pcm_format_for_bits(out_bits),
            )
        } else {
            (source_spec.clone(), src_wire_fmt)
        };

        let mut upstream_stages = vec![SignalPathStage {
            name: "Source File".into(),
            detail: format!("{} ({})", source_spec.display_badge(), source_label),
            status: if source_spec.is_lossless() && !decoder.is_float_source() {
                SignalStageStatus::BitPerfect
            } else {
                SignalStageStatus::NonBitPerfect
            },
        }];
        for st in &dsp_stages {
            upstream_stages.push(SignalPathStage {
                name: format!("Plugin DSP: {}", st.plugin_name),
                detail: st.detail.clone(),
                status: SignalStageStatus::Enhanced,
            });
        }

        let master_idx = Self::elect_master_index(&connected);
        let master_offset_ms = connected[master_idx].sync_offset_ms;
        let stream_id = self.next_stream_id.fetch_add(1, Ordering::Relaxed);
        let require_exclusive = policy.require_hardware_exclusive;
        let forbid_sw_vol = policy.forbid_software_volume
            && dsp_session
                .as_ref()
                .and_then(|d| d.software_volume())
                .is_none();

        // Phase 1: Concurrent deferred StreamSetup -> StreamReady across all members.
        let setup_futs = connected.iter().enumerate().map(|(idx, m)| {
            let role = if idx == master_idx {
                RaspRole::GroupMaster
            } else {
                RaspRole::GroupFollower
            };
            let drift_mode = if idx == master_idx {
                RaspDriftMode::None
            } else {
                RaspDriftMode::MicroAsrc
            };
            let static_offset_ns = (m.sync_offset_ms - master_offset_ms) as i64 * 1_000_000;
            let setup = RaspStreamSetup {
                stream_id,
                sample_rate: output_spec.sample_rate,
                bit_depth: output_spec.bit_depth,
                channels: output_spec.channels,
                wire_pcm_format: wire_fmt,
                role,
                drift_mode,
                require_exclusive,
                forbid_software_volume: forbid_sw_vol,
                source_codec: source_spec.codec,
                track_title: stream.track.title.clone(),
                duration_ms: stream.track.duration_ms.max(decoder.duration_ms),
                static_offset_ns,
                upstream_stages: upstream_stages.clone(),
            };
            let target = Arc::clone(&m.target);
            let mname = m.name.clone();
            async move {
                let res = target.setup_stream(setup).await;
                (idx, mname, res)
            }
        });
        let setup_results = join_all(setup_futs).await;

        let mut first_error: Option<ResonanceError> = None;
        let mut ready_infos: Vec<Option<RaspStreamReady>> = vec![None; connected.len()];
        let mut max_hw_delay_ns: u64 = 0;

        for (idx, mname, res) in setup_results {
            match res {
                Ok(ready) if ready.ok => {
                    max_hw_delay_ns = max_hw_delay_ns.max(ready.hw_delay_ns);
                    ready_infos[idx] = Some(ready);
                }
                Ok(ready) => {
                    if first_error.is_none() {
                        let reason = ready
                            .error
                            .unwrap_or_else(|| "endpoint rejected audio format".into());
                        first_error = Some(if ready.bit_perfect_blocked {
                            ResonanceError::BitPerfectBlocked(format!(
                                "Zone '{mname}' in group '{group_name}' blocked playback: {reason}"
                            ))
                        } else {
                            ResonanceError::AudioHardware(format!(
                                "Zone '{mname}' in group '{group_name}' failed to open DAC: {reason}"
                            ))
                        });
                    }
                }
                Err(e) => {
                    if first_error.is_none() {
                        first_error = Some(ResonanceError::AudioHardware(format!(
                            "Zone '{mname}' in group '{group_name}' RASP setup failed: {e}"
                        )));
                    }
                }
            }
        }

        if let Some(err) = first_error {
            let rollback = connected
                .iter()
                .map(|m| m.target.stop_and_release(stream_id));
            join_all(rollback).await;
            return Err(err);
        }

        // Phase 2: Pre-decode and push initial PCM runway so all DACs splice cleanly.
        let mut feeder_state = DecoderPumpState::new(
            decoder,
            src_wire_fmt,
            wire_fmt,
            output_spec.clone(),
            dsp_session.clone(),
            has_dsp,
        );
        let initial_target_frames =
            ((output_spec.sample_rate as u64 * INITIAL_PREROLL_MS) / 1_000).max(2048);
        let mut next_sample_index: u64 = 0;
        let mut eos_sent = false;
        while next_sample_index < initial_target_frames && !eos_sent {
            if let Some(chunk) = feeder_state.next_chunk(stream_id, next_sample_index, 0)? {
                let is_eos = (chunk.flags & CHUNK_FLAG_END_OF_STREAM) != 0;
                next_sample_index = next_sample_index.saturating_add(chunk.frame_count as u64);
                let push_futs = connected.iter().map(|m| m.target.push_chunk(chunk.clone()));
                for res in join_all(push_futs).await {
                    if let Err(e) = res {
                        let rollback = connected
                            .iter()
                            .map(|m| m.target.stop_and_release(stream_id));
                        join_all(rollback).await;
                        return Err(e);
                    }
                }
                if is_eos {
                    eos_sent = true;
                }
            } else {
                eos_sent = true;
                let eos = RaspAudioChunk {
                    stream_id,
                    sample_index: next_sample_index,
                    frame_count: 0,
                    flags: CHUNK_FLAG_END_OF_STREAM,
                    pcm_bytes: Vec::new(),
                };
                let push_futs = connected.iter().map(|m| m.target.push_chunk(eos.clone()));
                let _ = join_all(push_futs).await;
            }
        }

        // Phase 3: Compute unified future StartAt instant in each endpoint's raw clock.
        let lead_ns = max_hw_delay_ns
            .saturating_add(HW_DELAY_HEADROOM_NS)
            .max(MIN_START_LEAD_NS);
        let server_start_ns = raw_monotonic_ns().saturating_add(lead_ns);
        let start_futs = connected.iter().map(|m| {
            let start_endpoint_ns = m
                .target
                .server_ns_to_endpoint_ns(server_start_ns)
                .unwrap_or(server_start_ns);
            let static_offset_ns = (m.sync_offset_ms - master_offset_ms) as i64 * 1_000_000;
            m.target.start_at(RaspStartAt {
                stream_id,
                start_sample_index: 0,
                start_endpoint_ns,
                static_offset_ns,
            })
        });
        for res in join_all(start_futs).await {
            if let Err(e) = res {
                let rollback = connected
                    .iter()
                    .map(|m| m.target.stop_and_release(stream_id));
                join_all(rollback).await;
                return Err(e);
            }
        }

        let lead_ms = (lead_ns / 1_000_000) as u32;
        let group_signal_path = Self::build_group_signal_path(
            &connected,
            master_idx,
            &ready_infos,
            &source_spec,
            &output_spec,
            &stream.track.title,
            &dsp_stages,
            dsp_session.as_ref().and_then(|d| d.telemetry()),
            forbid_sw_vol,
            lead_ms,
        );

        let now_epoch_ms = chrono::Utc::now().timestamp_millis();
        let duration_ms = stream.track.duration_ms.max(feeder_state.decoder.duration_ms);
        {
            let mut sh = self.shared.write().unwrap_or_else(|e| e.into_inner());
            sh.active = true;
            sh.status = PlaybackStatus::Playing;
            sh.master_zone_id = connected[master_idx].zone_id.clone();
            sh.output_sample_rate = output_spec.sample_rate;
            sh.current_track_start_sample = 0;
            sh.current_track_title = stream.track.title.clone();
            sh.current_track_duration_ms = duration_ms;
            sh.pending_boundaries.clear();
            sh.master_played_sample_index = 0;
            sh.master_started_playing = false;
            sh.master_finished = false;
            sh.master_meters = AudioMeterSnapshot::default();
            sh.max_drift_ms = 0;
            sh.in_sync = true;
            sh.sync_lead_ms = lead_ms;
            sh.last_sync_epoch_ms = Some(now_epoch_ms);
            sh.signal_path = Some(group_signal_path.clone());
            sh.member_telemetry.clear();
            for m in &connected {
                sh.member_telemetry.insert(
                    m.zone_id.clone(),
                    RaspMemberLiveTelemetry {
                        status: PlaybackStatus::Buffering,
                        measured_drift_ms: 0,
                        measured_rtt_ms: m.target.min_rtt_ms(),
                    },
                );
            }
        }

        // Phase 4: Spawn dedicated feeder & ClockAnchor coordinator task.
        let (cmd_tx, cmd_rx) = mpsc::channel::<FeederCmd>(32);
        let shared_for_task = Arc::clone(&self.shared);
        let members_for_task = connected.clone();
        let remote_fetcher_for_task = self.remote_fetcher.clone();
        let session_gen_ref = Arc::new(AtomicU64::new(my_gen));
        let _ = session_gen_ref;

        tokio::spawn(async move {
            run_rasp_feeder_loop(
                stream_id,
                members_for_task,
                master_idx,
                feeder_state,
                next_sample_index,
                eos_sent,
                lead_ns,
                remote_fetcher_for_task,
                shared_for_task,
                cmd_rx,
            )
            .await;
        });

        *self.feeder.lock().await = Some(ActiveFeederHandle {
            tx: cmd_tx,
            stream_id,
            members: connected,
        });

        info!(
            group = %group_name,
            stream_id,
            rate_hz = output_spec.sample_rate,
            bit_depth = output_spec.bit_depth,
            lead_ms,
            "started RASP synchronized multi-room playback"
        );

        Ok(group_signal_path)
    }

    pub(crate) async fn preload_next(
        &self,
        stream: &PlayableStream,
        _policy: &BitPerfectPolicy,
    ) -> Result<()> {
        let tx = self.feeder.lock().await.as_ref().map(|f| f.tx.clone());
        if let Some(tx) = tx {
            let _ = tx
                .send(FeederCmd::PreloadNext {
                    stream: Box::new(stream.clone()),
                })
                .await;
        }
        Ok(())
    }

    pub(crate) async fn pause(&self) -> Result<()> {
        let tx = self.feeder.lock().await.as_ref().map(|f| f.tx.clone());
        let Some(tx) = tx else {
            return Ok(());
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(FeederCmd::Pause { reply: reply_tx })
            .await
            .map_err(|_| ResonanceError::AudioHardware("RASP feeder stopped".into()))?;
        reply_rx
            .await
            .map_err(|_| ResonanceError::AudioHardware("RASP pause reply dropped".into()))?
    }

    pub(crate) async fn resume(&self) -> Result<()> {
        let tx = self.feeder.lock().await.as_ref().map(|f| f.tx.clone());
        let Some(tx) = tx else {
            return Ok(());
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(FeederCmd::Resume { reply: reply_tx })
            .await
            .map_err(|_| ResonanceError::AudioHardware("RASP feeder stopped".into()))?;
        reply_rx
            .await
            .map_err(|_| ResonanceError::AudioHardware("RASP resume reply dropped".into()))?
    }

    pub(crate) async fn seek(&self, position_ms: u64) -> Result<()> {
        let tx = self.feeder.lock().await.as_ref().map(|f| f.tx.clone());
        let Some(tx) = tx else {
            return Ok(());
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(FeederCmd::Seek {
            position_ms,
            reply: reply_tx,
        })
        .await
        .map_err(|_| ResonanceError::AudioHardware("RASP feeder stopped".into()))?;
        reply_rx
            .await
            .map_err(|_| ResonanceError::AudioHardware("RASP seek reply dropped".into()))?
    }

    pub(crate) async fn update_member_offsets(&self, members: &[GroupMemberEntry]) {
        let tx = self.feeder.lock().await.as_ref().map(|f| f.tx.clone());
        if let Some(tx) = tx {
            let offsets: HashMap<String, i32> = members
                .iter()
                .map(|m| (m.zone_id.clone(), m.sync_offset_ms.clamp(-MAX_SYNC_OFFSET_MS, MAX_SYNC_OFFSET_MS)))
                .collect();
            let _ = tx.send(FeederCmd::UpdateOffsets { offsets }).await;
        }
    }

    pub(crate) async fn resync_with_status(
        &self,
        expected_status: PlaybackStatus,
    ) -> Result<(PlaybackStatus, u64)> {
        let tx = self.feeder.lock().await.as_ref().map(|f| f.tx.clone());
        let Some(tx) = tx else {
            return Ok((PlaybackStatus::Stopped, 0));
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(FeederCmd::Resync {
            expected_status,
            reply: reply_tx,
        })
        .await
        .map_err(|_| ResonanceError::AudioHardware("RASP feeder stopped".into()))?;
        reply_rx
            .await
            .map_err(|_| ResonanceError::AudioHardware("RASP resync reply dropped".into()))?
    }

    pub(crate) fn poll_state(&self) -> RendererTransportSnapshot {
        let sw_vol = self.effective_dsp().and_then(|d| d.software_volume());
        let sw_muted = self
            .effective_dsp()
            .and_then(|d| d.software_muted())
            .unwrap_or(false);
        let mut sh = self.shared.write().unwrap_or_else(|e| e.into_inner());
        if !sh.active {
            return RendererTransportSnapshot {
                status: PlaybackStatus::Stopped,
                position_ms: 0,
                duration_ms: 0,
                hardware_volume: sw_vol,
                muted: sw_muted,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: false,
            };
        }

        let mut gapless_advanced = false;
        while let Some(&(boundary_sample, _, _)) = sh.pending_boundaries.front() {
            if sh.master_played_sample_index >= boundary_sample {
                if let Some((b_sample, title, dur)) = sh.pending_boundaries.pop_front() {
                    sh.current_track_start_sample = b_sample;
                    sh.current_track_title = title;
                    sh.current_track_duration_ms = dur;
                    gapless_advanced = true;
                }
            } else {
                break;
            }
        }

        let sr = sh.output_sample_rate.max(1) as u64;
        let rel_samples = sh
            .master_played_sample_index
            .saturating_sub(sh.current_track_start_sample);
        let mut position_ms = (rel_samples.saturating_mul(1_000)) / sr;
        if sh.current_track_duration_ms > 0 {
            position_ms = position_ms.min(sh.current_track_duration_ms);
        }

        let track_finished = sh.master_finished && sh.pending_boundaries.is_empty();
        if track_finished {
            sh.master_finished = false;
            sh.status = PlaybackStatus::Stopped;
        }

        RendererTransportSnapshot {
            status: sh.status,
            position_ms,
            duration_ms: sh.current_track_duration_ms,
            hardware_volume: sw_vol,
            muted: sw_muted,
            track_finished,
            gapless_advanced,
            clock_sample: Some(RendererClockSample {
                status: sh.status,
                position_ms,
                output_buffer_delay_ms: 0,
                sampled_at: Instant::now(),
                rtt_ms: 0,
            }),
            position_unavailable: false,
        }
    }

    pub(crate) fn try_acoustic_position_ms(&self) -> Option<Option<u64>> {
        let sh = self.shared.try_read().ok()?;
        if !sh.active {
            return None;
        }
        match sh.status {
            PlaybackStatus::Buffering => Some(None),
            PlaybackStatus::Playing => {
                if !sh.master_started_playing {
                    return Some(None);
                }
                let sr = sh.output_sample_rate.max(1) as u64;
                let rel_samples = sh
                    .master_played_sample_index
                    .saturating_sub(sh.current_track_start_sample);
                let mut pos = (rel_samples.saturating_mul(1_000)) / sr;
                if sh.current_track_duration_ms > 0 {
                    pos = pos.min(sh.current_track_duration_ms);
                }
                Some(Some(pos))
            }
            _ => None,
        }
    }

    pub(crate) fn meter_snapshot(&self) -> AudioMeterSnapshot {
        self.shared
            .read()
            .map(|sh| sh.master_meters.clone())
            .unwrap_or_default()
    }

    pub(crate) fn current_signal_path(&self) -> Option<SignalPath> {
        self.shared
            .read()
            .ok()
            .and_then(|sh| sh.signal_path.clone())
    }

    pub(crate) fn overlay_group_info(&self, base: &mut ZoneGroupInfo) {
        let Ok(sh) = self.shared.read() else {
            return;
        };
        if !sh.active {
            return;
        }
        if !sh.master_zone_id.is_empty() {
            base.leader_zone_id = sh.master_zone_id.clone();
        }
        base.max_drift_ms = sh.max_drift_ms;
        base.in_sync = sh.in_sync;
        base.sync_lead_ms = sh.sync_lead_ms;
        base.last_sync_epoch_ms = sh.last_sync_epoch_ms;
        for m in &mut base.members {
            if let Some(tel) = sh.member_telemetry.get(&m.zone_id) {
                m.status = tel.status;
                m.measured_drift_ms = tel.measured_drift_ms;
                m.measured_rtt_ms = tel.measured_rtt_ms;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_group_signal_path(
        connected: &[ConnectedRaspMember],
        master_idx: usize,
        ready_infos: &[Option<RaspStreamReady>],
        source_spec: &AudioFormatSpec,
        output_spec: &AudioFormatSpec,
        track_title: &str,
        dsp_stages: &[DspStageSummary],
        dsp_telemetry: Option<resonance_core::DspTelemetry>,
        forbid_software_volume: bool,
        lead_ms: u32,
    ) -> SignalPath {
        let mut stages = vec![
            SignalPathStage {
                name: "Source File".into(),
                detail: format!("{} ({})", source_spec.display_badge(), track_title),
                status: if source_spec.is_lossless() {
                    SignalStageStatus::BitPerfect
                } else {
                    SignalStageStatus::NonBitPerfect
                },
            },
            SignalPathStage {
                name: "RASP Synchronized Transport".into(),
                detail: format!(
                    "Sample-indexed integer PCM across {} zones ({} ms start lead)",
                    connected.len(),
                    lead_ms
                ),
                status: SignalStageStatus::BitPerfect,
            },
        ];

        for st in dsp_stages {
            stages.push(SignalPathStage {
                name: format!("Plugin DSP: {}", st.plugin_name),
                detail: st.detail.clone(),
                status: SignalStageStatus::Enhanced,
            });
        }

        let mut all_exclusive = true;
        let mut all_unity = true;
        let mut min_hw_rate = output_spec.sample_rate;

        for (idx, m) in connected.iter().enumerate() {
            let ready = ready_infos[idx].as_ref();
            let exclusive = ready.is_some_and(|r| r.exclusive);
            let unity = ready.is_some_and(|r| r.unity_volume);
            all_exclusive &= exclusive;
            all_unity &= unity;
            if let Some(sp) = ready.and_then(|r| r.signal_path.as_ref()) {
                min_hw_rate = min_hw_rate.min(sp.hardware_clock_rate_hz);
            }

            let offset_label = if m.sync_offset_ms == 0 {
                "offset 0 ms".to_string()
            } else if m.sync_offset_ms > 0 {
                format!("offset +{} ms", m.sync_offset_ms)
            } else {
                format!("offset {} ms", m.sync_offset_ms)
            };

            let (role_label, stage_status) = if idx == master_idx {
                let st = if !dsp_stages.is_empty() {
                    SignalStageStatus::Enhanced
                } else if exclusive && unity {
                    SignalStageStatus::HardwareExclusive
                } else {
                    SignalStageStatus::NonBitPerfect
                };
                ("DAC clock master, bit-perfect", st)
            } else {
                (
                    "RASP synced follower (Micro-ASRC clock lock)",
                    SignalStageStatus::NonBitPerfect,
                )
            };

            stages.push(SignalPathStage {
                name: format!("Member: {}", m.name),
                detail: format!(
                    "{} @ {} Hz ({offset_label}, {role_label})",
                    output_spec.display_badge(),
                    output_spec.sample_rate
                ),
                status: stage_status,
            });
        }

        let verdict = if !dsp_stages.is_empty() {
            BitPerfectVerdict::EnhancedByPlugins {
                plugin_names: dsp_stages.iter().map(|s| s.plugin_name.clone()).collect(),
            }
        } else {
            BitPerfectVerdict::NonBitPerfect {
                reason: "RASP multi-room follower Micro-ASRC active (Group Clock Master remains bit-perfect)"
                    .into(),
            }
        };

        let mut path = SignalPath {
            verdict,
            source_format: source_spec.clone(),
            output_format: output_spec.clone(),
            exclusive_mode: all_exclusive,
            software_volume_bypassed: all_unity && forbid_software_volume,
            hardware_clock_rate_hz: min_hw_rate,
            stages,
            dsp_telemetry,
        };
        path.enforce_bit_perfect_invariants();
        path
    }
}

struct DecoderPumpState {
    decoder: BitPerfectDecoder,
    src_wire_fmt: BitPerfectPcmFormat,
    out_wire_fmt: BitPerfectPcmFormat,
    output_spec: AudioFormatSpec,
    dsp_session: Option<Arc<dyn AudioDspPipeline>>,
    has_dsp: bool,
    f64_in: Vec<f64>,
    f64_out: Vec<f64>,
    pcm_out: Vec<u8>,
}

impl DecoderPumpState {
    fn new(
        decoder: BitPerfectDecoder,
        src_wire_fmt: BitPerfectPcmFormat,
        out_wire_fmt: BitPerfectPcmFormat,
        output_spec: AudioFormatSpec,
        dsp_session: Option<Arc<dyn AudioDspPipeline>>,
        has_dsp: bool,
    ) -> Self {
        Self {
            decoder,
            src_wire_fmt,
            out_wire_fmt,
            output_spec,
            dsp_session,
            has_dsp,
            f64_in: Vec::with_capacity(8192),
            f64_out: Vec::with_capacity(8192),
            pcm_out: Vec::with_capacity(16384),
        }
    }

    fn seek_ms(&mut self, position_ms: u64) -> Result<()> {
        self.decoder.seek_ms(position_ms)?;
        if let Some(ref dsp) = self.dsp_session
            && self.has_dsp
        {
            dsp.reset();
        }
        Ok(())
    }

    /// Decode the next packet (applying server-side group DSP once when active) and return
    /// a `RaspAudioChunk`, or `Ok(None)` when the current track reaches EOF.
    fn next_chunk(
        &mut self,
        stream_id: u32,
        sample_index: u64,
        extra_flags: u32,
    ) -> Result<Option<RaspAudioChunk>> {
        let Some(pkt) = self.decoder.next_packet(self.src_wire_fmt)? else {
            return Ok(None);
        };
        if self.has_dsp
            && let Some(ref dsp) = self.dsp_session
        {
            decode_pcm_bytes_to_f64(&pkt.bytes, self.src_wire_fmt, &mut self.f64_in);
            let (out_ch, _out_sr) = dsp.process_or_transform_f64(
                &self.f64_in,
                self.decoder.spec.channels,
                self.decoder.spec.sample_rate,
                &mut self.f64_out,
            )?;
            let stats =
                encode_f64_to_pcm_bytes_with_stats(&self.f64_out, self.out_wire_fmt, &mut self.pcm_out);
            dsp.record_quantize_stats(stats.clipped_samples, stats.peak_abs);
            let out_frames = if out_ch > 0 {
                self.f64_out.len() / out_ch as usize
            } else {
                0
            };
            Ok(Some(RaspAudioChunk {
                stream_id,
                sample_index,
                frame_count: out_frames as u32,
                flags: extra_flags,
                pcm_bytes: self.pcm_out.clone(),
            }))
        } else {
            Ok(Some(RaspAudioChunk {
                stream_id,
                sample_index,
                frame_count: pkt.frames as u32,
                flags: extra_flags,
                pcm_bytes: pkt.bytes,
            }))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_rasp_feeder_loop(
    stream_id: u32,
    mut members: Vec<ConnectedRaspMember>,
    master_idx: usize,
    mut pump: DecoderPumpState,
    mut next_sample_index: u64,
    mut eos_sent: bool,
    lead_ns: u64,
    remote_fetcher: Option<Arc<dyn RemoteAudioFetcher>>,
    shared: Arc<StdRwLock<RaspLiveSnapshot>>,
    mut cmd_rx: mpsc::Receiver<FeederCmd>,
) {
    let out_sr = pump.output_spec.sample_rate.max(1) as u64;
    let runway_frames = (out_sr * FEEDER_RUNWAY_MS) / 1_000;
    let preroll_frames = ((out_sr * INITIAL_PREROLL_MS) / 1_000).max(2048);

    let mut paused = false;
    let mut paused_sample_index: u64 = 0;
    let mut active_start_sample: u64 = 0;
    let mut preloaded_next: Option<PreloadedRaspTrack> = None;
    let mut next_chunk_flags: u32 = 0;
    let mut last_anchor_at = Instant::now() - ANCHOR_BROADCAST_INTERVAL;
    let mut last_clock_refresh_at = Instant::now();

    let mut ticker = tokio::time::interval(FEEDER_TICK_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    break;
                };
                match cmd {
                    FeederCmd::Stop { reply } => {
                        let stops = members.iter().map(|m| m.target.stop_and_release(stream_id));
                        join_all(stops).await;
                        let _ = reply.send(());
                        return;
                    }
                    FeederCmd::Pause { reply } => {
                        let master_tel = members[master_idx].target.latest_telemetry();
                        paused_sample_index = master_tel.played_sample_index;
                        paused = true;
                        let pauses = members
                            .iter()
                            .map(|m| m.target.send_control(RaspControlCmd::Pause { stream_id }));
                        let first_err = join_all(pauses).await.into_iter().find_map(Result::err);
                        if let Ok(mut sh) = shared.write() {
                            sh.status = PlaybackStatus::Paused;
                            sh.master_played_sample_index = paused_sample_index;
                            sh.master_meters = AudioMeterSnapshot::default();
                            for t in sh.member_telemetry.values_mut() {
                                t.status = PlaybackStatus::Paused;
                            }
                        }
                        let _ = reply.send(first_err.map_or(Ok(()), Err));
                    }
                    FeederCmd::Resume { reply } => {
                        let syncs = members.iter().map(|m| m.target.sync_clock(2));
                        let _ = join_all(syncs).await;

                        let track_start = shared
                            .read()
                            .map(|s| s.current_track_start_sample)
                            .unwrap_or(0);
                        let rel_samples = paused_sample_index.saturating_sub(track_start);
                        let resume_ms = (rel_samples.saturating_mul(1_000)) / out_sr;

                        if let Err(e) = pump.seek_ms(resume_ms) {
                            let _ = reply.send(Err(e));
                            continue;
                        }
                        let flushes = members.iter().map(|m| {
                            m.target.send_control(RaspControlCmd::Flush {
                                stream_id,
                                new_sample_index: paused_sample_index,
                            })
                        });
                        if let Some(err) = join_all(flushes).await.into_iter().find_map(Result::err) {
                            let _ = reply.send(Err(err));
                            continue;
                        }

                        next_sample_index = paused_sample_index;
                        active_start_sample = paused_sample_index;
                        eos_sent = false;
                        next_chunk_flags = 0;

                        // Pre-feed fresh PCM starting at `paused_sample_index`.
                        let target_pre = next_sample_index.saturating_add(preroll_frames);
                        let mut feed_err = None;
                        while next_sample_index < target_pre && !eos_sent {
                            match pump.next_chunk(stream_id, next_sample_index, 0) {
                                Ok(Some(chunk)) => {
                                    next_sample_index =
                                        next_sample_index.saturating_add(chunk.frame_count as u64);
                                    let pushes =
                                        members.iter().map(|m| m.target.push_chunk(chunk.clone()));
                                    if let Some(e) =
                                        join_all(pushes).await.into_iter().find_map(Result::err)
                                    {
                                        feed_err = Some(e);
                                        break;
                                    }
                                }
                                Ok(None) => {
                                    eos_sent = true;
                                    let eos = RaspAudioChunk {
                                        stream_id,
                                        sample_index: next_sample_index,
                                        frame_count: 0,
                                        flags: CHUNK_FLAG_END_OF_STREAM,
                                        pcm_bytes: Vec::new(),
                                    };
                                    let pushes =
                                        members.iter().map(|m| m.target.push_chunk(eos.clone()));
                                    let _ = join_all(pushes).await;
                                }
                                Err(e) => {
                                    feed_err = Some(e);
                                    break;
                                }
                            }
                        }
                        if let Some(e) = feed_err {
                            let _ = reply.send(Err(e));
                            continue;
                        }

                        let master_offset_ms = members[master_idx].sync_offset_ms;
                        let server_start_ns = raw_monotonic_ns().saturating_add(lead_ns);
                        let resumes = members.iter().map(|m| {
                            let start_endpoint_ns = m
                                .target
                                .server_ns_to_endpoint_ns(server_start_ns)
                                .unwrap_or(server_start_ns);
                            let static_offset_ns =
                                (m.sync_offset_ms - master_offset_ms) as i64 * 1_000_000;
                            m.target.send_control(RaspControlCmd::ResumeAt {
                                stream_id,
                                sample_index: paused_sample_index,
                                start_endpoint_ns,
                                static_offset_ns,
                            })
                        });
                        let first_err = join_all(resumes).await.into_iter().find_map(Result::err);
                        if first_err.is_none() {
                            paused = false;
                            if let Ok(mut sh) = shared.write() {
                                sh.status = PlaybackStatus::Playing;
                                sh.last_sync_epoch_ms = Some(chrono::Utc::now().timestamp_millis());
                            }
                        }
                        let _ = reply.send(first_err.map_or(Ok(()), Err));
                    }
                    FeederCmd::Seek { position_ms, reply } => {
                        let track_start = shared
                            .read()
                            .map(|s| s.current_track_start_sample)
                            .unwrap_or(0);
                        let target_rel = (position_ms.saturating_mul(out_sr)) / 1_000;
                        let target_abs = track_start.saturating_add(target_rel);

                        if let Err(e) = pump.seek_ms(position_ms) {
                            let _ = reply.send(Err(e));
                            continue;
                        }
                        let flushes = members.iter().map(|m| {
                            m.target.send_control(RaspControlCmd::Flush {
                                stream_id,
                                new_sample_index: target_abs,
                            })
                        });
                        if let Some(err) = join_all(flushes).await.into_iter().find_map(Result::err) {
                            let _ = reply.send(Err(err));
                            continue;
                        }

                        next_sample_index = target_abs;
                        active_start_sample = target_abs;
                        eos_sent = false;
                        next_chunk_flags = 0;

                        if paused {
                            paused_sample_index = target_abs;
                            let pauses = members.iter().map(|m| {
                                m.target.send_control(RaspControlCmd::Pause { stream_id })
                            });
                            let _ = join_all(pauses).await;
                            if let Ok(mut sh) = shared.write() {
                                sh.master_played_sample_index = target_abs;
                                sh.max_drift_ms = 0;
                                sh.last_sync_epoch_ms = Some(chrono::Utc::now().timestamp_millis());
                            }
                            let _ = reply.send(Ok(()));
                            continue;
                        }

                        // Pre-feed fresh PCM starting at `target_abs` and schedule sample-exact start.
                        let target_pre = next_sample_index.saturating_add(preroll_frames);
                        let mut feed_err = None;
                        while next_sample_index < target_pre && !eos_sent {
                            match pump.next_chunk(stream_id, next_sample_index, 0) {
                                Ok(Some(chunk)) => {
                                    next_sample_index =
                                        next_sample_index.saturating_add(chunk.frame_count as u64);
                                    let pushes =
                                        members.iter().map(|m| m.target.push_chunk(chunk.clone()));
                                    if let Some(e) =
                                        join_all(pushes).await.into_iter().find_map(Result::err)
                                    {
                                        feed_err = Some(e);
                                        break;
                                    }
                                }
                                Ok(None) => {
                                    eos_sent = true;
                                    let eos = RaspAudioChunk {
                                        stream_id,
                                        sample_index: next_sample_index,
                                        frame_count: 0,
                                        flags: CHUNK_FLAG_END_OF_STREAM,
                                        pcm_bytes: Vec::new(),
                                    };
                                    let pushes =
                                        members.iter().map(|m| m.target.push_chunk(eos.clone()));
                                    let _ = join_all(pushes).await;
                                }
                                Err(e) => {
                                    feed_err = Some(e);
                                    break;
                                }
                            }
                        }
                        if let Some(e) = feed_err {
                            let _ = reply.send(Err(e));
                            continue;
                        }

                        let master_offset_ms = members[master_idx].sync_offset_ms;
                        let server_start_ns = raw_monotonic_ns().saturating_add(lead_ns);
                        let starts = members.iter().map(|m| {
                            let start_endpoint_ns = m
                                .target
                                .server_ns_to_endpoint_ns(server_start_ns)
                                .unwrap_or(server_start_ns);
                            let static_offset_ns =
                                (m.sync_offset_ms - master_offset_ms) as i64 * 1_000_000;
                            m.target.start_at(RaspStartAt {
                                stream_id,
                                start_sample_index: target_abs,
                                start_endpoint_ns,
                                static_offset_ns,
                            })
                        });
                        let first_err = join_all(starts).await.into_iter().find_map(Result::err);
                        if first_err.is_none()
                            && let Ok(mut sh) = shared.write()
                        {
                            sh.master_played_sample_index = target_abs;
                            sh.max_drift_ms = 0;
                            sh.last_sync_epoch_ms = Some(chrono::Utc::now().timestamp_millis());
                        }
                        let _ = reply.send(first_err.map_or(Ok(()), Err));
                    }
                    FeederCmd::PreloadNext { stream } => {
                        match RaspGroupCoordinator::open_decoder_for_track(
                            &remote_fetcher,
                            &stream.track,
                        )
                        .await
                        {
                            Ok((next_dec, _)) => {
                                let next_src = next_dec.spec.clone();
                                let next_out = if pump.has_dsp
                                    && let Some(ref dsp) = pump.dsp_session
                                {
                                    dsp.negotiate_output_format(
                                        next_src.sample_rate,
                                        next_src.channels,
                                        next_src.bit_depth,
                                    )
                                    .ok()
                                    .map(|n| (n.sample_rate, n.bit_depth.max(24), n.channels))
                                } else {
                                    Some((
                                        next_src.sample_rate,
                                        next_src.bit_depth,
                                        next_src.channels,
                                    ))
                                };
                                let same_fmt = next_out.is_some_and(|(sr, bits, ch)| {
                                    sr == pump.output_spec.sample_rate
                                        && bits == pump.output_spec.bit_depth
                                        && ch == pump.output_spec.channels
                                });
                                if same_fmt {
                                    let dur = stream.track.duration_ms.max(next_dec.duration_ms);
                                    preloaded_next = Some(PreloadedRaspTrack {
                                        src_wire_fmt: wire_pcm_format_for_bits(next_src.bit_depth),
                                        decoder: next_dec,
                                        track_title: stream.track.title.clone(),
                                        duration_ms: dur,
                                    });
                                    debug!(
                                        next_track = %stream.track.title,
                                        "preloaded RASP gapless next track"
                                    );
                                } else {
                                    preloaded_next = None;
                                    debug!(
                                        next_track = %stream.track.title,
                                        "skipping RASP gapless splice because sample format differs"
                                    );
                                }
                            }
                            Err(e) => {
                                debug!(error = %e, "RASP preload_next open failed");
                                preloaded_next = None;
                            }
                        }
                    }
                    FeederCmd::UpdateOffsets { offsets } => {
                        for m in &mut members {
                            if let Some(&off) = offsets.get(&m.zone_id) {
                                m.sync_offset_ms = off;
                            }
                        }
                        let master_offset_ms = members[master_idx].sync_offset_ms;
                        let updates = members.iter().enumerate().map(|(idx, m)| {
                            let static_offset_ns = if idx == master_idx {
                                0
                            } else {
                                (m.sync_offset_ms - master_offset_ms) as i64 * 1_000_000
                            };
                            m.target.send_control(RaspControlCmd::UpdateOffset {
                                stream_id,
                                static_offset_ns,
                            })
                        });
                        let _ = join_all(updates).await;
                    }
                    FeederCmd::Resync {
                        expected_status,
                        reply,
                    } => {
                        let syncs = members.iter().map(|m| m.target.sync_clock(4));
                        let _ = join_all(syncs).await;
                        broadcast_master_anchor(
                            stream_id,
                            &members,
                            master_idx,
                            active_start_sample,
                        )
                        .await;
                        let (st, pos_ms) = {
                            let mut sh = shared.write().unwrap_or_else(|e| e.into_inner());
                            sh.last_sync_epoch_ms = Some(chrono::Utc::now().timestamp_millis());
                            let rel = sh
                                .master_played_sample_index
                                .saturating_sub(sh.current_track_start_sample);
                            let pos = (rel.saturating_mul(1_000)) / out_sr;
                            let status = if paused || expected_status == PlaybackStatus::Paused {
                                PlaybackStatus::Paused
                            } else {
                                sh.status
                            };
                            (status, pos)
                        };
                        let _ = reply.send(Ok((st, pos_ms)));
                    }
                }
            }
            _ = ticker.tick() => {
                // 1. Sample live telemetry from Master and all followers.
                let master_tel = members[master_idx].target.latest_telemetry();
                let mut max_drift_ms: u64 = 0;
                {
                    let mut sh = shared.write().unwrap_or_else(|e| e.into_inner());
                    if master_tel.stream_id == stream_id {
                        sh.master_played_sample_index = master_tel.played_sample_index;
                        if master_tel.status == PlaybackStatus::Playing {
                            sh.master_started_playing = true;
                        }
                        if (master_tel.flags & TELEMETRY_FLAG_TRACK_FINISHED) != 0 {
                            sh.master_finished = true;
                        }
                        if !paused {
                            sh.master_meters = master_tel.meters.clone();
                        }
                    }

                    for (idx, m) in members.iter().enumerate() {
                        let tel = m.target.latest_telemetry();
                        let drift_i64 = if idx == master_idx {
                            0
                        } else if tel.stream_id == stream_id && tel.status == PlaybackStatus::Playing {
                            tel.drift_ms.round() as i64
                        } else {
                            0
                        };
                        if idx != master_idx {
                            max_drift_ms = max_drift_ms.max(drift_i64.unsigned_abs());
                        }
                        sh.member_telemetry.insert(
                            m.zone_id.clone(),
                            RaspMemberLiveTelemetry {
                                status: if paused {
                                    PlaybackStatus::Paused
                                } else if tel.stream_id == stream_id {
                                    tel.status
                                } else {
                                    PlaybackStatus::Buffering
                                },
                                measured_drift_ms: drift_i64,
                                measured_rtt_ms: m.target.min_rtt_ms(),
                            },
                        );
                    }

                    sh.max_drift_ms = max_drift_ms;
                    sh.in_sync = max_drift_ms <= RASP_IN_SYNC_TOLERANCE_MS;
                }

                if paused {
                    continue;
                }

                // 2. Keep PCM runway topped up ~1.5 s ahead of the Master's acoustic playhead.
                let target_head = master_tel.played_sample_index.saturating_add(runway_frames);
                let mut chunks_this_tick = 0usize;
                while !eos_sent && next_sample_index < target_head && chunks_this_tick < 8 {
                    match pump.next_chunk(stream_id, next_sample_index, next_chunk_flags) {
                        Ok(Some(chunk)) => {
                            next_chunk_flags = 0;
                            next_sample_index =
                                next_sample_index.saturating_add(chunk.frame_count as u64);
                            let pushes = members.iter().map(|m| m.target.push_chunk(chunk.clone()));
                            let results = join_all(pushes).await;
                            if results.into_iter().any(|r| r.is_err()) {
                                warn!(stream_id, "RASP chunk push failed; ending feeder loop");
                                return;
                            }
                            chunks_this_tick += 1;
                        }
                        Ok(None) => {
                            if let Some(next_track) = preloaded_next.take() {
                                let boundary_sample = next_sample_index;
                                {
                                    let mut sh = shared.write().unwrap_or_else(|e| e.into_inner());
                                    sh.pending_boundaries.push_back((
                                        boundary_sample,
                                        next_track.track_title.clone(),
                                        next_track.duration_ms,
                                    ));
                                }
                                let trans = members.iter().map(|m| {
                                    m.target.send_control(RaspControlCmd::TrackTransition {
                                        stream_id,
                                        sample_index: boundary_sample,
                                        track_title: next_track.track_title.clone(),
                                        duration_ms: next_track.duration_ms,
                                    })
                                });
                                let _ = join_all(trans).await;
                                pump.decoder = next_track.decoder;
                                pump.src_wire_fmt = next_track.src_wire_fmt;
                                next_chunk_flags = CHUNK_FLAG_TRACK_BOUNDARY;
                                info!(
                                    next_track = %next_track.track_title,
                                    boundary_sample,
                                    "spliced gapless next track on RASP group timeline"
                                );
                            } else {
                                eos_sent = true;
                                let eos = RaspAudioChunk {
                                    stream_id,
                                    sample_index: next_sample_index,
                                    frame_count: 0,
                                    flags: CHUNK_FLAG_END_OF_STREAM,
                                    pcm_bytes: Vec::new(),
                                };
                                let pushes = members.iter().map(|m| m.target.push_chunk(eos.clone()));
                                let _ = join_all(pushes).await;
                            }
                        }
                        Err(e) => {
                            warn!(error = %e, "RASP server decoder error");
                            eos_sent = true;
                            let eos = RaspAudioChunk {
                                stream_id,
                                sample_index: next_sample_index,
                                frame_count: 0,
                                flags: CHUNK_FLAG_END_OF_STREAM,
                                pcm_bytes: Vec::new(),
                            };
                            let pushes = members.iter().map(|m| m.target.push_chunk(eos.clone()));
                            let _ = join_all(pushes).await;
                        }
                    }
                }

                // 3. Periodic UDP clock refresh to track thermal quartz skew.
                if last_clock_refresh_at.elapsed() >= UDP_CLOCK_REFRESH_INTERVAL {
                    last_clock_refresh_at = Instant::now();
                    let syncs = members.iter().map(|m| m.target.sync_clock(2));
                    let _ = join_all(syncs).await;
                }

                // 4. Broadcast Master ClockAnchor to all followers at ~4 Hz.
                if last_anchor_at.elapsed() >= ANCHOR_BROADCAST_INTERVAL {
                    last_anchor_at = Instant::now();
                    broadcast_master_anchor(stream_id, &members, master_idx, active_start_sample)
                        .await;
                }
            }
        }
    }
}

async fn broadcast_master_anchor(
    stream_id: u32,
    members: &[ConnectedRaspMember],
    master_idx: usize,
    active_start_sample: u64,
) {
    let master = &members[master_idx];
    let master_tel = master.target.latest_telemetry();
    if master_tel.stream_id != stream_id
        || master_tel.status != PlaybackStatus::Playing
        || master_tel.played_sample_index <= active_start_sample
    {
        return;
    }
    let Some(master_server_ns) = master
        .target
        .endpoint_ns_to_server_ns(master_tel.endpoint_raw_ns)
    else {
        return;
    };
    let master_skew_ppm = master.target.skew_ppm();
    let master_offset_ms = master.sync_offset_ms;

    let futs = members
        .iter()
        .enumerate()
        .filter(|(idx, _)| *idx != master_idx)
        .map(|(_, follower)| {
            let anchor_opt = follower
                .target
                .server_ns_to_endpoint_ns(master_server_ns)
                .map(|follower_anchor_ns| RaspClockAnchor {
                    stream_id,
                    anchor_endpoint_ns: follower_anchor_ns,
                    anchor_sample_index: master_tel.played_sample_index,
                    master_skew_ppm: master_skew_ppm - follower.target.skew_ppm(),
                    static_offset_ns: (follower.sync_offset_ms - master_offset_ms) as i64
                        * 1_000_000,
                });
            let target = Arc::clone(&follower.target);
            async move {
                if let Some(anchor) = anchor_opt {
                    target.update_anchor(anchor).await;
                }
            }
        });
    join_all(futs).await;
}

// -----------------------------------------------------------------------------
// Solo RASP Bridge Renderer (RASP-native playback for `resonance-bridge` zones)
// -----------------------------------------------------------------------------

const SOLO_MIN_START_LEAD_NS: u64 = 45_000_000;
const SOLO_HW_DELAY_HEADROOM_NS: u64 = 25_000_000;

struct PreparedSoloStream {
    stream_id: u32,
    member: ConnectedRaspMember,
    pump: DecoderPumpState,
    next_sample_index: u64,
    eos_sent: bool,
    lead_ns: u64,
    duration_ms: u64,
    track_title: String,
    signal_path: SignalPath,
}

/// RASP-native [`Renderer`] for a standalone `resonance-bridge` DAC zone.
///
/// Streams sample-indexed integer PCM directly from `resonance-server` over RASP binary TCP +
/// UDP clock discipline (`RaspRole::SoloMaster`, `RaspDriftMode::None`):
/// - Strictly bit-perfect (`VerifiedBitPerfect`) when no DSP plugin modifies the signal.
/// - Single-pass server-side DSP and Software Volume with zero HTTP WAV round-trips or remote
///   decoding/buffering on Raspberry Pi / Volumio endpoints.
/// - True sample-exact gapless transitions (`preload_next`) without closing the remote DAC.
/// - Acoustic-locked live VU/spectrum/waveform telemetry from the endpoint hardware delay.
/// - Exposes its remote descriptor for same-protocol RASP multi-room grouping (`SyncGroupDomain::Rasp`).
pub struct RaspBridgeRenderer {
    device: DiscoveredDevice,
    remote_device_id: String,
    client: BridgeClient,
    remote_fetcher: Option<Arc<dyn RemoteAudioFetcher>>,
    dsp_pipeline: Option<Arc<dyn AudioDspPipeline>>,
    target: Mutex<Option<Arc<RaspTarget>>>,
    prepared: Mutex<Option<PreparedSoloStream>>,
    feeder: Mutex<Option<ActiveFeederHandle>>,
    shared: Arc<StdRwLock<RaspLiveSnapshot>>,
    next_stream_id: AtomicU32,
}

impl Drop for RaspBridgeRenderer {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.feeder.try_lock()
            && let Some(active) = guard.take()
        {
            let (tx, _rx) = oneshot::channel();
            let _ = active.tx.try_send(FeederCmd::Stop { reply: tx });
        }
        if let Ok(mut t) = self.target.try_lock()
            && let Some(target) = t.take()
        {
            target.shutdown();
        }
    }
}

impl RaspBridgeRenderer {
    pub fn new(
        device: DiscoveredDevice,
        remote_device_id: String,
        client: BridgeClient,
        remote_fetcher: Option<Arc<dyn RemoteAudioFetcher>>,
        dsp_pipeline: Option<Arc<dyn AudioDspPipeline>>,
    ) -> Self {
        Self {
            device,
            remote_device_id,
            client,
            remote_fetcher,
            dsp_pipeline,
            target: Mutex::new(None),
            prepared: Mutex::new(None),
            feeder: Mutex::new(None),
            shared: Arc::new(StdRwLock::new(RaspLiveSnapshot::default())),
            next_stream_id: AtomicU32::new(1),
        }
    }

    fn effective_dsp(&self) -> Option<Arc<dyn AudioDspPipeline>> {
        self.dsp_pipeline
            .as_ref()
            .and_then(|d| d.for_zone(&self.device.id))
            .or_else(|| self.dsp_pipeline.clone())
    }

    fn effective_dsp_for_stream(&self, stream: &PlayableStream) -> Option<Arc<dyn AudioDspPipeline>> {
        if stream.lossless_wav_url.contains("/dsp.wav")
            && let Ok(parsed) = url::Url::parse(&stream.lossless_wav_url)
            && let Some(zid) = parsed
                .query_pairs()
                .find(|(k, _)| k == "zone_id")
                .map(|(_, v)| v.into_owned())
            && zid != self.device.id
            && let Some(group_dsp) = self.dsp_pipeline.as_ref().and_then(|d| d.for_zone(&zid))
        {
            return Some(group_dsp);
        }
        self.effective_dsp()
    }

    async fn stop_active_feeder(&self) {
        if let Some(prep) = self.prepared.lock().await.take() {
            prep.member.target.stop_and_release(prep.stream_id).await;
        }
        let prev = self.feeder.lock().await.take();
        if let Some(active) = prev {
            let (reply_tx, reply_rx) = oneshot::channel();
            if active.tx.send(FeederCmd::Stop { reply: reply_tx }).await.is_ok() {
                let _ = tokio::time::timeout(Duration::from_secs(2), reply_rx).await;
            } else {
                for m in &active.members {
                    m.target.stop_and_release(active.stream_id).await;
                }
            }
        }
        if let Ok(mut sh) = self.shared.write() {
            sh.active = false;
            sh.status = PlaybackStatus::Stopped;
            sh.master_started_playing = false;
            sh.master_finished = false;
            sh.master_meters = AudioMeterSnapshot::default();
            sh.pending_boundaries.clear();
            sh.signal_path = None;
        }
    }

    async fn connect_fresh_target(&self) -> Result<Arc<RaspTarget>> {
        let desc = match self.client.rasp_remote_descriptor(&self.remote_device_id) {
            Some(d) => d,
            None => {
                // Re-query bridge `/api/v1/info` if ports weren't cached yet.
                let _ = self.client.info().await?;
                self.client
                    .rasp_remote_descriptor(&self.remote_device_id)
                    .ok_or_else(|| {
                        ResonanceError::Network(format!(
                            "Bridge '{}' did not advertise RASP ports",
                            self.device.name
                        ))
                    })?
            }
        };
        let info = RaspEndpointInfo {
            host: desc.host.clone(),
            clock_port: desc.clock_port,
            audio_port: desc.audio_port,
            remote_device_id: desc.remote_device_id.clone(),
            auth_token: desc.auth_token.clone(),
        };
        let conn = RaspRemoteConnection::connect(&info).await.map_err(|e| {
            ResonanceError::AudioHardware(format!(
                "Bridge '{}' RASP connection failed: {e}",
                self.device.name
            ))
        })?;
        let target = Arc::new(RaspTarget::Remote {
            descriptor: desc,
            conn,
        });
        let mut slot = self.target.lock().await;
        if let Some(old) = slot.replace(Arc::clone(&target)) {
            old.shutdown();
        }
        Ok(target)
    }

    async fn ensure_target(&self) -> Result<Arc<RaspTarget>> {
        if let Some(existing) = self.target.lock().await.clone() {
            return Ok(existing);
        }
        self.connect_fresh_target().await
    }

    #[allow(clippy::too_many_arguments)]
    fn verify_solo_signal_path(
        &self,
        ready: &RaspStreamReady,
        source_spec: &AudioFormatSpec,
        output_spec: &AudioFormatSpec,
        track_title: &str,
        dsp_stages: &[DspStageSummary],
        dsp_telemetry: Option<resonance_core::DspTelemetry>,
        forbid_sw_vol: bool,
        policy: &BitPerfectPolicy,
    ) -> SignalPath {
        let has_dsp = !dsp_stages.is_empty();
        let mut sp = ready.signal_path.clone().unwrap_or_else(|| SignalPath {
            verdict: BitPerfectVerdict::VerifiedBitPerfect,
            source_format: source_spec.clone(),
            output_format: output_spec.clone(),
            exclusive_mode: ready.exclusive,
            software_volume_bypassed: ready.unity_volume && forbid_sw_vol,
            hardware_clock_rate_hz: output_spec.sample_rate,
            stages: vec![SignalPathStage {
                name: format!("Hardware Output ({})", self.device.name),
                detail: format!("{} ({track_title})", output_spec.display_badge()),
                status: if ready.exclusive && ready.unity_volume {
                    SignalStageStatus::HardwareExclusive
                } else {
                    SignalStageStatus::NonBitPerfect
                },
            }],
            dsp_telemetry: None,
        });

        sp.source_format = source_spec.clone();
        sp.exclusive_mode =
            sp.exclusive_mode && ready.exclusive && self.device.capabilities.exclusive_hardware_path;
        sp.software_volume_bypassed = sp.software_volume_bypassed
            && ready.unity_volume
            && forbid_sw_vol
            && policy.forbid_software_volume;

        if has_dsp {
            sp.dsp_telemetry = dsp_telemetry;
        } else if sp.output_format.sample_rate != source_spec.sample_rate
            || sp.output_format.bit_depth != source_spec.bit_depth
            || sp.hardware_clock_rate_hz != source_spec.sample_rate
        {
            sp.verdict = BitPerfectVerdict::NonBitPerfect {
                reason: format!(
                    "Bridge endpoint reported mismatched format ({} Hz / {}-bit vs source {} Hz / {}-bit)",
                    sp.hardware_clock_rate_hz,
                    sp.output_format.bit_depth,
                    source_spec.sample_rate,
                    source_spec.bit_depth
                ),
            };
        }

        sp.enforce_bit_perfect_invariants();
        sp
    }

    async fn prepare_internal(
        &self,
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
    ) -> Result<PreparedSoloStream> {
        self.stop_active_feeder().await;

        let (decoder, source_label) =
            RaspGroupCoordinator::open_decoder_for_track(&self.remote_fetcher, &stream.track)
                .await?;
        let source_spec = decoder.spec.clone();
        let src_wire_fmt = wire_pcm_format_for_bits(source_spec.bit_depth);

        let zone_dsp = self.effective_dsp_for_stream(stream);
        let dsp_session = zone_dsp
            .as_ref()
            .and_then(|d| d.new_stream_session())
            .or_else(|| zone_dsp.clone());
        let dsp_stages: Vec<DspStageSummary> = dsp_session
            .as_ref()
            .map(|d| d.active_stages())
            .unwrap_or_default();
        let has_dsp = !dsp_stages.is_empty();

        let (output_spec, wire_fmt) = if has_dsp
            && let Some(ref dsp) = dsp_session
        {
            let neg = dsp.negotiate_output_format(
                source_spec.sample_rate,
                source_spec.channels,
                source_spec.bit_depth,
            )?;
            dsp.reset();
            dsp.prepare_stream(
                source_spec.sample_rate,
                source_spec.channels,
                source_spec.bit_depth,
            )?;
            let out_bits = neg.bit_depth.max(24);
            (
                AudioFormatSpec {
                    codec: AudioCodec::Wav,
                    sample_rate: neg.sample_rate,
                    bit_depth: out_bits,
                    channels: neg.channels,
                },
                wire_pcm_format_for_bits(out_bits),
            )
        } else {
            (source_spec.clone(), src_wire_fmt)
        };

        let mut upstream_stages = vec![SignalPathStage {
            name: "Source File".into(),
            detail: format!("{} ({})", source_spec.display_badge(), source_label),
            status: if source_spec.is_lossless() && !decoder.is_float_source() {
                SignalStageStatus::BitPerfect
            } else {
                SignalStageStatus::NonBitPerfect
            },
        }];
        for st in &dsp_stages {
            upstream_stages.push(SignalPathStage {
                name: format!("Plugin DSP: {}", st.plugin_name),
                detail: st.detail.clone(),
                status: SignalStageStatus::Enhanced,
            });
        }

        let stream_id = self.next_stream_id.fetch_add(1, Ordering::Relaxed);
        let duration_ms = stream.track.duration_ms.max(decoder.duration_ms);
        let forbid_sw_vol = policy.forbid_software_volume
            && dsp_session
                .as_ref()
                .and_then(|d| d.software_volume())
                .is_none();

        let setup = RaspStreamSetup {
            stream_id,
            sample_rate: output_spec.sample_rate,
            bit_depth: output_spec.bit_depth,
            channels: output_spec.channels,
            wire_pcm_format: wire_fmt,
            role: RaspRole::SoloMaster,
            drift_mode: RaspDriftMode::None,
            require_exclusive: policy.require_hardware_exclusive,
            forbid_software_volume: forbid_sw_vol,
            source_codec: source_spec.codec,
            track_title: stream.track.title.clone(),
            duration_ms,
            static_offset_ns: 0,
            upstream_stages,
        };

        // Connect (or reuse warm TCP+UDP session), retrying once on stale connection.
        let mut target = self.ensure_target().await?;
        let ready = match target.setup_stream(setup.clone()).await {
            Ok(r) => r,
            Err(ResonanceError::Network(_)) => {
                target = self.connect_fresh_target().await?;
                target.setup_stream(setup).await?
            }
            Err(e) => return Err(e),
        };

        if !ready.ok {
            let reason = ready
                .error
                .unwrap_or_else(|| "bridge endpoint rejected audio format".into());
            return Err(if ready.bit_perfect_blocked {
                ResonanceError::BitPerfectBlocked(format!(
                    "Bridge '{}' blocked playback: {reason}",
                    self.device.name
                ))
            } else {
                ResonanceError::AudioHardware(format!(
                    "Bridge '{}' failed to open DAC: {reason}",
                    self.device.name
                ))
            });
        }

        let _ = target.sync_clock(4).await;

        let mut pump = DecoderPumpState::new(
            decoder,
            src_wire_fmt,
            wire_fmt,
            output_spec.clone(),
            dsp_session.clone(),
            has_dsp,
        );
        let initial_target_frames =
            ((output_spec.sample_rate as u64 * INITIAL_PREROLL_MS) / 1_000).max(2048);
        let mut next_sample_index: u64 = 0;
        let mut eos_sent = false;
        while next_sample_index < initial_target_frames && !eos_sent {
            if let Some(chunk) = pump.next_chunk(stream_id, next_sample_index, 0)? {
                let is_eos = (chunk.flags & CHUNK_FLAG_END_OF_STREAM) != 0;
                next_sample_index = next_sample_index.saturating_add(chunk.frame_count as u64);
                if let Err(e) = target.push_chunk(chunk).await {
                    target.stop_and_release(stream_id).await;
                    return Err(e);
                }
                if is_eos {
                    eos_sent = true;
                }
            } else {
                eos_sent = true;
                let eos = RaspAudioChunk {
                    stream_id,
                    sample_index: next_sample_index,
                    frame_count: 0,
                    flags: CHUNK_FLAG_END_OF_STREAM,
                    pcm_bytes: Vec::new(),
                };
                let _ = target.push_chunk(eos).await;
            }
        }

        let signal_path = self.verify_solo_signal_path(
            &ready,
            &source_spec,
            &output_spec,
            &stream.track.title,
            &dsp_stages,
            dsp_session.as_ref().and_then(|d| d.telemetry()),
            forbid_sw_vol,
            policy,
        );

        let lead_ns = ready
            .hw_delay_ns
            .saturating_add(SOLO_HW_DELAY_HEADROOM_NS)
            .max(SOLO_MIN_START_LEAD_NS);

        let member = ConnectedRaspMember {
            zone_id: self.device.id.clone(),
            name: self.device.name.clone(),
            sync_offset_ms: 0,
            target,
        };

        Ok(PreparedSoloStream {
            stream_id,
            member,
            pump,
            next_sample_index,
            eos_sent,
            lead_ns,
            duration_ms,
            track_title: stream.track.title.clone(),
            signal_path,
        })
    }

    async fn launch_prepared(&self, prep: PreparedSoloStream, server_start_ns: u64) -> Result<SignalPath> {
        let start_endpoint_ns = prep
            .member
            .target
            .server_ns_to_endpoint_ns(server_start_ns)
            .unwrap_or(server_start_ns);
        if let Err(e) = prep
            .member
            .target
            .start_at(RaspStartAt {
                stream_id: prep.stream_id,
                start_sample_index: 0,
                start_endpoint_ns,
                static_offset_ns: 0,
            })
            .await
        {
            prep.member.target.stop_and_release(prep.stream_id).await;
            return Err(e);
        }

        let signal_path = prep.signal_path.clone();
        {
            let mut sh = self.shared.write().unwrap_or_else(|e| e.into_inner());
            sh.active = true;
            sh.status = PlaybackStatus::Playing;
            sh.master_zone_id = self.device.id.clone();
            sh.output_sample_rate = prep.pump.output_spec.sample_rate;
            sh.current_track_start_sample = 0;
            sh.current_track_title = prep.track_title;
            sh.current_track_duration_ms = prep.duration_ms;
            sh.pending_boundaries.clear();
            sh.master_played_sample_index = 0;
            sh.master_started_playing = false;
            sh.master_finished = false;
            sh.master_meters = AudioMeterSnapshot::default();
            sh.max_drift_ms = 0;
            sh.in_sync = true;
            sh.sync_lead_ms = (prep.lead_ns / 1_000_000) as u32;
            sh.last_sync_epoch_ms = Some(chrono::Utc::now().timestamp_millis());
            sh.signal_path = Some(signal_path.clone());
            sh.member_telemetry.clear();
        }

        let (cmd_tx, cmd_rx) = mpsc::channel::<FeederCmd>(32);
        let members = vec![prep.member];
        let members_for_handle = members.clone();
        let shared_for_task = Arc::clone(&self.shared);
        let remote_fetcher_for_task = self.remote_fetcher.clone();
        let stream_id = prep.stream_id;

        tokio::spawn(async move {
            run_rasp_feeder_loop(
                stream_id,
                members,
                0,
                prep.pump,
                prep.next_sample_index,
                prep.eos_sent,
                prep.lead_ns,
                remote_fetcher_for_task,
                shared_for_task,
                cmd_rx,
            )
            .await;
        });

        *self.feeder.lock().await = Some(ActiveFeederHandle {
            tx: cmd_tx,
            stream_id,
            members: members_for_handle,
        });

        Ok(signal_path)
    }
}

#[async_trait]
impl Renderer for RaspBridgeRenderer {
    fn id(&self) -> &str {
        &self.device.id
    }

    fn name(&self) -> &str {
        &self.device.name
    }

    fn kind(&self) -> RendererKind {
        RendererKind::ResonanceBridge
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = self.device.capabilities.clone();
        if self
            .effective_dsp()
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
        15
    }

    async fn sync_clock(&self) -> Result<()> {
        let target = self.ensure_target().await?;
        target.sync_clock(6).await
    }

    async fn load_and_play(
        &self,
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
    ) -> Result<SignalPath> {
        let prep = self.prepare_internal(stream, policy).await?;
        let server_start_ns = raw_monotonic_ns().saturating_add(prep.lead_ns);
        self.launch_prepared(prep, server_start_ns).await
    }

    async fn prepare(
        &self,
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
    ) -> Result<SignalPath> {
        let prep = self.prepare_internal(stream, policy).await?;
        let sp = prep.signal_path.clone();
        {
            let mut sh = self.shared.write().unwrap_or_else(|e| e.into_inner());
            sh.active = true;
            sh.status = PlaybackStatus::Buffering;
            sh.output_sample_rate = prep.pump.output_spec.sample_rate;
            sh.current_track_start_sample = 0;
            sh.current_track_title = prep.track_title.clone();
            sh.current_track_duration_ms = prep.duration_ms;
            sh.master_played_sample_index = 0;
            sh.master_started_playing = false;
            sh.master_finished = false;
            sh.signal_path = Some(sp.clone());
        }
        *self.prepared.lock().await = Some(prep);
        Ok(sp)
    }

    async fn trigger_prepared_at(&self, start_at: Instant) -> Result<()> {
        let prep = self.prepared.lock().await.take().ok_or_else(|| {
            ResonanceError::InvalidArgument(format!(
                "Bridge '{}' has no prepared stream to trigger",
                self.device.name
            ))
        })?;
        let now = Instant::now();
        let now_raw = raw_monotonic_ns();
        let server_start_ns = if start_at > now {
            let delta = start_at
                .duration_since(now)
                .as_nanos()
                .min(10_000_000_000) as u64;
            now_raw.saturating_add(delta)
        } else {
            now_raw
        };
        let _ = self.launch_prepared(prep, server_start_ns).await?;
        Ok(())
    }

    async fn preload_next(
        &self,
        stream: &PlayableStream,
        _policy: &BitPerfectPolicy,
    ) -> Result<()> {
        let tx = self.feeder.lock().await.as_ref().map(|f| f.tx.clone());
        if let Some(tx) = tx {
            let _ = tx
                .send(FeederCmd::PreloadNext {
                    stream: Box::new(stream.clone()),
                })
                .await;
        }
        Ok(())
    }

    async fn pause(&self) -> Result<()> {
        let tx = self.feeder.lock().await.as_ref().map(|f| f.tx.clone());
        let Some(tx) = tx else {
            return Ok(());
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(FeederCmd::Pause { reply: reply_tx })
            .await
            .map_err(|_| ResonanceError::AudioHardware("RASP feeder stopped".into()))?;
        reply_rx
            .await
            .map_err(|_| ResonanceError::AudioHardware("RASP pause reply dropped".into()))?
    }

    async fn resume(&self) -> Result<()> {
        let tx = self.feeder.lock().await.as_ref().map(|f| f.tx.clone());
        let Some(tx) = tx else {
            return Ok(());
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(FeederCmd::Resume { reply: reply_tx })
            .await
            .map_err(|_| ResonanceError::AudioHardware("RASP feeder stopped".into()))?;
        reply_rx
            .await
            .map_err(|_| ResonanceError::AudioHardware("RASP resume reply dropped".into()))?
    }

    async fn stop(&self) -> Result<()> {
        let had_active = self.feeder.lock().await.is_some() || self.prepared.lock().await.is_some();
        self.stop_active_feeder().await;
        if !had_active {
            let _ = self.client.stop(&self.remote_device_id).await;
        }
        Ok(())
    }

    async fn seek(&self, position_ms: u64) -> Result<()> {
        let tx = self.feeder.lock().await.as_ref().map(|f| f.tx.clone());
        let Some(tx) = tx else {
            return Ok(());
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(FeederCmd::Seek {
            position_ms,
            reply: reply_tx,
        })
        .await
        .map_err(|_| ResonanceError::AudioHardware("RASP feeder stopped".into()))?;
        reply_rx
            .await
            .map_err(|_| ResonanceError::AudioHardware("RASP seek reply dropped".into()))?
    }

    async fn set_volume(&self, volume: u8) -> Result<()> {
        if let Some(dsp) = self.effective_dsp()
            && dsp.set_software_volume(volume)?
        {
            return Ok(());
        }
        Err(ResonanceError::BitPerfectBlocked(
            "software volume attenuation is disabled in bit-perfect mode; adjust volume on your DAC/amplifier or enable a Software Volume plugin".into(),
        ))
    }

    async fn set_mute(&self, muted: bool) -> Result<()> {
        if let Some(dsp) = self.effective_dsp()
            && dsp.set_software_mute(muted)?
        {
            return Ok(());
        }
        Err(ResonanceError::BitPerfectBlocked(
            "software mute is bypassed in bit-perfect pass-through mode; use Pause, amplifier mute, or a Software Volume plugin".into(),
        ))
    }

    async fn poll_state(&self) -> Result<RendererTransportSnapshot> {
        let sw_vol = self.effective_dsp().and_then(|d| d.software_volume());
        let sw_muted = self
            .effective_dsp()
            .and_then(|d| d.software_muted())
            .unwrap_or(false);
        let rtt_ms = self
            .target
            .lock()
            .await
            .as_ref()
            .map(|t| t.min_rtt_ms())
            .unwrap_or(0);
        let mut sh = self.shared.write().unwrap_or_else(|e| e.into_inner());
        if !sh.active {
            return Ok(RendererTransportSnapshot {
                status: PlaybackStatus::Stopped,
                position_ms: 0,
                duration_ms: 0,
                hardware_volume: sw_vol,
                muted: sw_muted,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: false,
            });
        }

        let mut gapless_advanced = false;
        while let Some(&(boundary_sample, _, _)) = sh.pending_boundaries.front() {
            if sh.master_played_sample_index >= boundary_sample {
                if let Some((b_sample, title, dur)) = sh.pending_boundaries.pop_front() {
                    sh.current_track_start_sample = b_sample;
                    sh.current_track_title = title;
                    sh.current_track_duration_ms = dur;
                    gapless_advanced = true;
                }
            } else {
                break;
            }
        }

        let sr = sh.output_sample_rate.max(1) as u64;
        let rel_samples = sh
            .master_played_sample_index
            .saturating_sub(sh.current_track_start_sample);
        let mut position_ms = (rel_samples.saturating_mul(1_000)) / sr;
        if sh.current_track_duration_ms > 0 {
            position_ms = position_ms.min(sh.current_track_duration_ms);
        }

        let track_finished = sh.master_finished && sh.pending_boundaries.is_empty();
        if track_finished {
            sh.master_finished = false;
            sh.status = PlaybackStatus::Stopped;
        }

        Ok(RendererTransportSnapshot {
            status: sh.status,
            position_ms,
            duration_ms: sh.current_track_duration_ms,
            hardware_volume: sw_vol,
            muted: sw_muted,
            track_finished,
            gapless_advanced,
            clock_sample: Some(RendererClockSample {
                status: sh.status,
                position_ms,
                output_buffer_delay_ms: 0,
                sampled_at: Instant::now(),
                rtt_ms,
            }),
            position_unavailable: false,
        })
    }

    async fn poll_clock(&self) -> Result<RendererClockSample> {
        let rtt_ms = self
            .target
            .lock()
            .await
            .as_ref()
            .map(|t| t.min_rtt_ms())
            .unwrap_or(0);
        let sh = self.shared.read().unwrap_or_else(|e| e.into_inner());
        let sr = sh.output_sample_rate.max(1) as u64;
        let rel_samples = sh
            .master_played_sample_index
            .saturating_sub(sh.current_track_start_sample);
        let mut position_ms = (rel_samples.saturating_mul(1_000)) / sr;
        if sh.current_track_duration_ms > 0 {
            position_ms = position_ms.min(sh.current_track_duration_ms);
        }
        // `played_sample_index` already subtracts live hardware DMA delay at the endpoint.
        Ok(RendererClockSample {
            status: sh.status,
            position_ms,
            output_buffer_delay_ms: 0,
            sampled_at: Instant::now(),
            rtt_ms,
        })
    }

    fn meter_snapshot(&self) -> AudioMeterSnapshot {
        self.shared
            .read()
            .map(|sh| sh.master_meters.clone())
            .unwrap_or_default()
    }

    fn current_signal_path(&self) -> Option<SignalPath> {
        self.shared
            .read()
            .ok()
            .and_then(|sh| sh.signal_path.clone())
    }

    fn rasp_remote_descriptor(&self) -> Option<RaspRemoteDescriptor> {
        self.client.rasp_remote_descriptor(&self.remote_device_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use resonance_audio::rasp_sink::{VirtualAcousticLog, VirtualClockSink};
    use resonance_bridge::{
        BridgeConfig, BridgeOutputBackend, RaspVirtualBridgeOutput, start_bridge_with_backends,
    };
    use resonance_core::{DeviceCapabilities, RendererKind};
    use resonance_protocol::{Renderer, RendererTransportSnapshot};
    use resonance_renderers::inspect_bridge_endpoint;
    use std::sync::Mutex as StdMutex;

    fn virtual_sink_factory(
        max_rate: u32,
        skew_ppm: f64,
        dma_ring_ms: u32,
        log: Arc<StdMutex<VirtualAcousticLog>>,
    ) -> RaspSinkFactory {
        Arc::new(move |spec, req_excl| {
            if spec.sample_rate > max_rate {
                return Err(ResonanceError::BitPerfectBlocked(format!(
                    "DAC max sample rate is {max_rate} Hz"
                )));
            }
            Ok(Box::new(VirtualClockSink::new(
                spec.clone(),
                &[BitPerfectPcmFormat::S16Le, BitPerfectPcmFormat::S24In32LowLe],
                skew_ppm,
                dma_ring_ms,
                req_excl,
                Arc::clone(&log),
            )?))
        })
    }

    fn write_test_wav(path: &Path, sample_rate: u32, duration_ms: u64, freq_hz: f64) -> Track {
        let channels = 2u16;
        let bits = 16u16;
        let total_frames = ((sample_rate as u64 * duration_ms) / 1_000) as usize;
        let data_bytes = (total_frames * channels as usize * 2) as u32;
        let mut out = Vec::with_capacity(44 + data_bytes as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&(sample_rate * channels as u32 * 2).to_le_bytes());
        out.extend_from_slice(&(channels * 2).to_le_bytes());
        out.extend_from_slice(&bits.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..total_frames {
            let phase = 2.0 * std::f64::consts::PI * freq_hz * (i as f64) / (sample_rate as f64);
            let s = (phase.sin() * 14_000.0).round() as i16;
            let b = s.to_le_bytes();
            out.extend_from_slice(&b);
            out.extend_from_slice(&b);
        }
        std::fs::write(path, &out).unwrap();
        Track {
            id: format!("trk-{freq_hz}"),
            album_id: None,
            album_title: Some("RASP Suite".into()),
            artist_id: None,
            artist_name: Some("Resonance Test".into()),
            title: format!("Tone {freq_hz} Hz"),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms,
            composer: None,
            genre: None,
            year: Some(2026),
            codec: AudioCodec::Wav,
            sample_rate,
            bit_depth: 16,
            channels: 2,
            file_path: path.to_string_lossy().into_owned(),
            file_size_bytes: out.len() as u64,
            artwork_id: None,
            created_at: 0,
        }
    }

    struct StubLocalRaspRenderer {
        id: String,
        name: String,
        hw_path: String,
        caps: DeviceCapabilities,
    }

    #[async_trait]
    impl Renderer for StubLocalRaspRenderer {
        fn id(&self) -> &str {
            &self.id
        }
        fn name(&self) -> &str {
            &self.name
        }
        fn kind(&self) -> RendererKind {
            RendererKind::LocalAlsa
        }
        fn capabilities(&self) -> DeviceCapabilities {
            self.caps.clone()
        }
        fn rasp_local_hardware_path(&self) -> Option<String> {
            Some(self.hw_path.clone())
        }
        async fn load_and_play(
            &self,
            _: &PlayableStream,
            _: &BitPerfectPolicy,
        ) -> Result<SignalPath> {
            unreachable!("RASP group should drive local DAC through RaspGroupCoordinator")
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
        async fn seek(&self, _: u64) -> Result<()> {
            Ok(())
        }
        async fn set_volume(&self, _: u8) -> Result<()> {
            Ok(())
        }
        async fn set_mute(&self, _: bool) -> Result<()> {
            Ok(())
        }
        async fn poll_state(&self) -> Result<RendererTransportSnapshot> {
            Ok(RendererTransportSnapshot {
                status: PlaybackStatus::Stopped,
                position_ms: 0,
                duration_ms: 0,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: false,
            })
        }
    }

    fn make_stream(track: Track) -> PlayableStream {
        PlayableStream {
            track,
            raw_stream_url: "http://127.0.0.1/raw.wav".into(),
            lossless_wav_url: "http://127.0.0.1/lossless.wav".into(),
            artwork_url: None,
        }
    }

    #[tokio::test]
    async fn test_rasp_group_local_dac_plus_remote_bridge_sync_pause_seek_offset_and_release() {
        let tmp = tempfile::tempdir().unwrap();
        let wav_path = tmp.path().join("tone_440.wav");
        let track = write_test_wav(&wav_path, 48_000, 4_000, 440.0);

        // Remote Bridge simulating a Volumio streamer with -35 ppm crystal & 40 ms DMA ring.
        let remote_log = Arc::new(StdMutex::new(VirtualAcousticLog::default()));
        let remote_backend = Arc::new(RaspVirtualBridgeOutput::new(
            "volumio-dac",
            "Volumio RASP DAC",
            96_000,
            virtual_sink_factory(96_000, -35.0, 40, Arc::clone(&remote_log)),
        ));
        let bridge = start_bridge_with_backends(
            BridgeConfig {
                bridge_id: "bridge-volumio".into(),
                name: "Volumio Bridge".into(),
                bind_address: "127.0.0.1".into(),
                port: 0,
                rasp_port: Some(0),
                auth_token: Some("rasp-secret".into()),
                enable_mdns: false,
                ..BridgeConfig::default()
            },
            vec![remote_backend as Arc<dyn BridgeOutputBackend>],
        )
        .await
        .unwrap();

        let devices = inspect_bridge_endpoint(
            &format!("http://{}", bridge.bound_addr),
            Some("rasp-secret".into()),
            "manual",
        )
        .await
        .unwrap();
        let (dev, remote_id, client) = devices.into_iter().next().unwrap();
        let remote_renderer: Arc<dyn Renderer> =
            Arc::new(RaspBridgeRenderer::new(dev, remote_id, client, None, None));
        assert!(remote_renderer.rasp_remote_descriptor().is_some());

        // Local USB DAC simulating +45 ppm crystal & 16 ms DMA ring.
        let local_log = Arc::new(StdMutex::new(VirtualAcousticLog::default()));
        let local_factory = virtual_sink_factory(96_000, 45.0, 16, Arc::clone(&local_log));
        let local_factory_lookup: LocalRaspSinkLookup = Arc::new(move |hw_path| {
            if hw_path == "hw:0,0" {
                Some(Arc::clone(&local_factory))
            } else {
                None
            }
        });

        let local_renderer: Arc<dyn Renderer> = Arc::new(StubLocalRaspRenderer {
            id: "local:hw0".into(),
            name: "Local USB DAC".into(),
            hw_path: "hw:0,0".into(),
            caps: DeviceCapabilities {
                supported_codecs: vec![AudioCodec::Flac, AudioCodec::Wav],
                native_sample_rates: vec![44_100, 48_000, 96_000],
                native_bit_depths: vec![16, 24],
                max_sample_rate: Some(96_000),
                max_bit_depth: Some(24),
                supports_gapless: true,
                supports_seek: true,
                supports_hardware_volume: false,
                exclusive_hardware_path: true,
                protocol_info: vec!["alsa-exclusive".into()],
            },
        });

        let members = vec![
            GroupMemberEntry {
                zone_id: "z-local".into(),
                name: "Local USB DAC".into(),
                renderer: local_renderer,
                sync_offset_ms: 0,
                measured_rtt_ms: 0,
                measured_drift_ms: 0,
                status: PlaybackStatus::Stopped,
            },
            GroupMemberEntry {
                zone_id: "z-volumio".into(),
                name: "Volumio RASP DAC".into(),
                renderer: remote_renderer,
                sync_offset_ms: 0,
                measured_rtt_ms: 0,
                measured_drift_ms: 0,
                status: PlaybackStatus::Stopped,
            },
        ];

        assert!(can_use_rasp_group(&members));

        let coord = RaspGroupCoordinator::new(
            "group-rasp-test".into(),
            None,
            None,
            Some(local_factory_lookup),
        );

        let sp = coord
            .load_and_play(
                "Living + Desk",
                &members,
                &make_stream(track),
                &BitPerfectPolicy::default(),
            )
            .await
            .unwrap();
        // Signal path must transparently show Local DAC as bit-perfect Clock Master and
        // follower Micro-ASRC as NonBitPerfect (never inflating group verdict).
        assert!(matches!(sp.verdict, BitPerfectVerdict::NonBitPerfect { .. }));
        assert!(
            sp.stages
                .iter()
                .any(|s| s.name.contains("Local USB DAC") && s.status == SignalStageStatus::HardwareExclusive)
        );

        // Wait for acoustic emergence & steady-state PLL lock.
        tokio::time::sleep(Duration::from_millis(750)).await;

        let local_t0 = local_log.lock().unwrap().first_audio_emerge_ns.expect("local emerged");
        let remote_t0 = remote_log.lock().unwrap().first_audio_emerge_ns.expect("remote emerged");
        let start_skew_ms = (local_t0 as i128 - remote_t0 as i128).abs() as f64 / 1e6;
        let max_start_skew_ms = if std::env::var_os("CI").is_some() {
            15.0
        } else {
            2.5
        };
        assert!(
            start_skew_ms < max_start_skew_ms,
            "expected <{max_start_skew_ms:.1} ms start skew between Local USB DAC & Remote Bridge, got {start_skew_ms:.3} ms"
        );

        let snap = coord.poll_state();
        assert_eq!(snap.status, PlaybackStatus::Playing);
        assert!(snap.position_ms > 200, "expected playback advancing, got {} ms", snap.position_ms);
        assert!(coord.meter_snapshot().live_hardware_tap);

        // Pause -> Seek -> Resume -> Live offset update -> Stop & immediate DAC release.
        coord.pause().await.unwrap();
        assert_eq!(coord.poll_state().status, PlaybackStatus::Paused);

        coord.seek(1_500).await.unwrap();
        assert_eq!(coord.poll_state().status, PlaybackStatus::Paused);
        assert!(coord.poll_state().position_ms >= 1_450);

        coord.resume().await.unwrap();
        tokio::time::sleep(Duration::from_millis(350)).await;
        assert_eq!(coord.poll_state().status, PlaybackStatus::Playing);

        let mut updated_members = members.clone();
        updated_members[1].sync_offset_ms = 12;
        coord.update_member_offsets(&updated_members).await;

        let before_local_drops = local_log.lock().unwrap().drop_count;
        let before_remote_drops = remote_log.lock().unwrap().drop_count;
        coord.stop().await;
        let release_deadline = Instant::now() + Duration::from_millis(1_500);
        while Instant::now() < release_deadline {
            if local_log.lock().unwrap().drop_count > before_local_drops
                && remote_log.lock().unwrap().drop_count > before_remote_drops
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        assert!(
            local_log.lock().unwrap().drop_count > before_local_drops,
            "local DAC must be released immediately on stop"
        );
        assert!(
            remote_log.lock().unwrap().drop_count > before_remote_drops,
            "remote bridge DAC must be released immediately on stop"
        );

        bridge.shutdown();
    }

    #[tokio::test]
    async fn test_rasp_group_atomic_bit_perfect_rollback_and_gapless_transition() {
        let tmp = tempfile::tempdir().unwrap();
        let wav_192 = write_test_wav(&tmp.path().join("hi_192.wav"), 192_000, 600, 880.0);
        let wav_a = write_test_wav(&tmp.path().join("gapless_a.wav"), 48_000, 450, 440.0);
        let wav_b = write_test_wav(&tmp.path().join("gapless_b.wav"), 48_000, 600, 660.0);

        let log_a = Arc::new(StdMutex::new(VirtualAcousticLog::default()));
        let log_b = Arc::new(StdMutex::new(VirtualAcousticLog::default()));
        let dac_a = Arc::new(RaspVirtualBridgeOutput::new(
            "vol-a",
            "Volumio A",
            192_000,
            virtual_sink_factory(192_000, 20.0, 20, Arc::clone(&log_a)),
        ));
        let dac_b = Arc::new(RaspVirtualBridgeOutput::new(
            "vol-b",
            "Volumio B (96k max)",
            96_000,
            virtual_sink_factory(96_000, -25.0, 32, Arc::clone(&log_b)),
        ));

        let bridge = start_bridge_with_backends(
            BridgeConfig {
                bridge_id: "bridge-dual".into(),
                name: "Dual Volumio Bridge".into(),
                bind_address: "127.0.0.1".into(),
                port: 0,
                rasp_port: Some(0),
                auth_token: None,
                enable_mdns: false,
                ..BridgeConfig::default()
            },
            vec![
                dac_a as Arc<dyn BridgeOutputBackend>,
                dac_b as Arc<dyn BridgeOutputBackend>,
            ],
        )
        .await
        .unwrap();

        let devices = inspect_bridge_endpoint(
            &format!("http://{}", bridge.bound_addr),
            None,
            "manual",
        )
        .await
        .unwrap();
        let mut iter = devices.into_iter();
        let (dev_a, rid_a, cli_a) = iter.next().unwrap();
        let (dev_b, rid_b, cli_b) = iter.next().unwrap();
        let members = vec![
            GroupMemberEntry {
                zone_id: "z-a".into(),
                name: "Volumio A".into(),
                renderer: Arc::new(RaspBridgeRenderer::new(dev_a, rid_a, cli_a, None, None)),
                sync_offset_ms: 0,
                measured_rtt_ms: 0,
                measured_drift_ms: 0,
                status: PlaybackStatus::Stopped,
            },
            GroupMemberEntry {
                zone_id: "z-b".into(),
                name: "Volumio B (96k max)".into(),
                renderer: Arc::new(RaspBridgeRenderer::new(dev_b, rid_b, cli_b, None, None)),
                sync_offset_ms: 0,
                measured_rtt_ms: 0,
                measured_drift_ms: 0,
                status: PlaybackStatus::Stopped,
            },
        ];

        let coord = RaspGroupCoordinator::new("group-dual".into(), None, None, None);

        // 192 kHz must atomically fail with BitPerfectBlocked and release Volumio A's DAC too!
        let err = coord
            .load_and_play(
                "Dual Volumio",
                &members,
                &make_stream(wav_192),
                &BitPerfectPolicy::default(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, ResonanceError::BitPerfectBlocked(_)),
            "expected BitPerfectBlocked, got {err:?}"
        );
        let rollback_deadline = Instant::now() + Duration::from_millis(1_500);
        while Instant::now() < rollback_deadline {
            if log_a.lock().unwrap().drop_count >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            log_a.lock().unwrap().drop_count >= 1,
            "Volumio A DAC must be rolled back & released when Volumio B rejects 192 kHz"
        );

        // Play Track A (450 ms) and immediately preload Track B (600 ms) at matching 48 kHz ->
        // verify gapless_advanced fires seamlessly without closing either DAC!
        coord
            .load_and_play(
                "Dual Volumio",
                &members,
                &make_stream(wav_a),
                &BitPerfectPolicy::default(),
            )
            .await
            .unwrap();
        let drops_during_a = log_a.lock().unwrap().drop_count;
        coord
            .preload_next(&make_stream(wav_b), &BitPerfectPolicy::default())
            .await
            .unwrap();

        let mut saw_gapless = false;
        let deadline = Instant::now() + Duration::from_millis(1_800);
        while Instant::now() < deadline {
            if coord.poll_state().gapless_advanced {
                saw_gapless = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(saw_gapless, "expected RASP gapless_advanced transition to Track B");
        assert_eq!(
            log_a.lock().unwrap().drop_count,
            drops_during_a,
            "DAC must stay open continuously across matching-format gapless transition"
        );

        coord.stop().await;
        bridge.shutdown();
    }

    #[tokio::test]
    async fn test_solo_rasp_bridge_renderer_bit_perfect_gapless_seek_and_release() {
        let tmp = tempfile::tempdir().unwrap();
        let wav_192 = write_test_wav(&tmp.path().join("solo_192.wav"), 192_000, 400, 880.0);
        let wav_a = write_test_wav(&tmp.path().join("solo_a.wav"), 48_000, 450, 440.0);
        let wav_b = write_test_wav(&tmp.path().join("solo_b.wav"), 48_000, 500, 660.0);

        let log = Arc::new(StdMutex::new(VirtualAcousticLog::default()));
        let dac = Arc::new(RaspVirtualBridgeOutput::new(
            "solo-dac",
            "Solo Reference DAC",
            96_000,
            virtual_sink_factory(96_000, 0.0, 20, Arc::clone(&log)),
        ));
        let bridge = start_bridge_with_backends(
            BridgeConfig {
                bridge_id: "bridge-solo".into(),
                name: "Solo RASP Bridge".into(),
                bind_address: "127.0.0.1".into(),
                port: 0,
                rasp_port: Some(0),
                auth_token: Some("solo-secret".into()),
                enable_mdns: false,
                ..BridgeConfig::default()
            },
            vec![dac as Arc<dyn BridgeOutputBackend>],
        )
        .await
        .unwrap();

        let found = inspect_bridge_endpoint(
            &format!("http://{}", bridge.bound_addr),
            Some("solo-secret".into()),
            "test",
        )
        .await
        .unwrap();
        let (dev, remote_id, client) = found.into_iter().next().unwrap();
        let renderer = RaspBridgeRenderer::new(dev, remote_id, client, None, None);
        let policy = BitPerfectPolicy::default();

        // 192 kHz must be blocked on 96 kHz remote DAC.
        assert!(matches!(
            renderer.load_and_play(&make_stream(wav_192), &policy).await,
            Err(ResonanceError::BitPerfectBlocked(_))
        ));

        // Software volume & mute must be refused in fixed bit-perfect mode.
        assert!(matches!(
            renderer.set_volume(50).await,
            Err(ResonanceError::BitPerfectBlocked(_))
        ));
        assert!(matches!(
            renderer.set_mute(true).await,
            Err(ResonanceError::BitPerfectBlocked(_))
        ));

        // 48 kHz solo RASP playback reports VerifiedBitPerfect, streams live meters,
        // handles pause/seek/resume, splices gapless next track, and releases DAC on stop.
        let sp = renderer
            .load_and_play(&make_stream(wav_a), &policy)
            .await
            .unwrap();
        assert_eq!(sp.verdict, BitPerfectVerdict::VerifiedBitPerfect);
        assert!(sp.exclusive_mode);
        assert!(sp.software_volume_bypassed);

        let drops_during_a = log.lock().unwrap().drop_count;
        renderer
            .preload_next(&make_stream(wav_b), &policy)
            .await
            .unwrap();

        let mut saw_gapless = false;
        let deadline = Instant::now() + Duration::from_millis(1_800);
        while Instant::now() < deadline {
            if renderer.poll_state().await.unwrap().gapless_advanced {
                saw_gapless = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(saw_gapless, "expected solo RASP gapless transition");
        assert_eq!(
            log.lock().unwrap().drop_count,
            drops_during_a,
            "solo RASP DAC must stay open continuously across matching-format gapless transition"
        );
        assert!(renderer.meter_snapshot().live_hardware_tap);

        renderer.pause().await.unwrap();
        assert_eq!(renderer.poll_state().await.unwrap().status, PlaybackStatus::Paused);
        renderer.seek(200).await.unwrap();
        assert!(renderer.poll_state().await.unwrap().position_ms >= 180);
        renderer.resume().await.unwrap();

        let drops_before_stop = log.lock().unwrap().drop_count;
        renderer.stop().await.unwrap();
        let release_deadline = Instant::now() + Duration::from_millis(1_500);
        while Instant::now() < release_deadline {
            if log.lock().unwrap().drop_count > drops_before_stop {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(log.lock().unwrap().drop_count > drops_before_stop);
        assert!(renderer.current_signal_path().is_none());

        bridge.shutdown();
    }
}
