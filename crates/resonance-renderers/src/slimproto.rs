//! SlimProto (Squeezelite) TCP server, UDP discovery responder, and `Renderer` implementation.
//!
//! Supported natively by audiophile streamers including **Eversolo** (DMP-A6 / A8 / A10),
//! **WiiM**, **Volumio** (Squeezelite plugin), **piCorePlayer**, **Moode**, **Holo Audio Red**,
//! **Innuos**, **Antipodes**, and **SOtM**.
//!
//! Guarantees strict bit-perfect playback:
//! - `replay_gain` is always `0` (unity pass-through, zero software gain/DSP).
//! - `trans_period = 0`, `trans_type = b'0'` (zero crossfade/mixing).
//! - Streams original unmodified lossless bytes (FLAC, WAV/PCM, AIFF, ALAC, DSD) up to
//!   the player's exact `MaxSampleRate` (up to 768 kHz) and refuses resampling.
//! - Supports split `prepare` (`autostart='0'`) + `trigger_prepared_at` (`strm 'u'`) for
//!   solo buffered start control (SlimProto zones are solo-only and do not participate in
//!   hardware-synced multi-room groups).

use async_trait::async_trait;
use resonance_core::{
    AudioCodec, BitPerfectPolicy, DeviceCapabilities, DeviceStatus, DiscoveredDevice,
    PlaybackStatus, RendererKind, ResonanceError, Result, SignalPath,
};
use resonance_protocol::{
    PlayableStream, Renderer, RendererTransportSnapshot, StreamTransportPlan,
    decide_bit_perfect_stream, sleep_until_precise,
};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, RwLock, mpsc};
use tracing::{debug, info, warn};
use url::Url;

pub const DEFAULT_SLIMPROTO_PORT: u16 = 3483;

/// Parsed capabilities from a SlimProto `HELO` packet.
#[derive(Debug, Clone)]
pub struct SlimProtoCapabilities {
    pub model: String,
    pub model_name: String,
    pub firmware: Option<String>,
    pub max_sample_rate: u32,
    pub codecs: Vec<AudioCodec>,
    pub accurate_play_points: bool,
    pub has_digital_out: bool,
    pub supports_hardware_volume: bool,
    pub raw_caps: String,
}

impl Default for SlimProtoCapabilities {
    fn default() -> Self {
        Self {
            model: "squeezelite".into(),
            model_name: "Squeezelite".into(),
            firmware: None,
            max_sample_rate: 48_000,
            codecs: vec![AudioCodec::Flac, AudioCodec::Wav, AudioCodec::Aiff],
            accurate_play_points: true,
            has_digital_out: true,
            supports_hardware_volume: true,
            raw_caps: String::new(),
        }
    }
}

/// Connected Squeezelite / SlimProto player identity & metadata.
#[derive(Debug, Clone)]
pub struct SlimProtoPlayerInfo {
    pub id: String,
    pub mac: String,
    pub device_id: u8,
    pub revision: u8,
    pub peer_addr: SocketAddr,
    pub capabilities: SlimProtoCapabilities,
}

/// Parsed SlimProto `STAT` heartbeat / state telemetry from a client.
#[derive(Debug, Clone, Default)]
pub struct SlimProtoStat {
    pub event_code: [u8; 4],
    pub stream_buf_size: u32,
    pub stream_buf_fullness: u32,
    pub bytes_received: u64,
    pub jiffies: u32,
    pub output_buf_size: u32,
    pub output_buf_fullness: u32,
    pub elapsed_seconds: u32,
    pub elapsed_milliseconds: u32,
    pub server_timestamp: u32,
    pub error_code: u16,
}

impl SlimProtoStat {
    pub fn event_str(&self) -> &str {
        std::str::from_utf8(&self.event_code).unwrap_or("????")
    }
}

/// Lifecycle events emitted by [`SlimProtoServer`] when players connect or disconnect.
#[derive(Clone)]
pub enum SlimProtoEvent {
    PlayerConnected {
        device: Box<DiscoveredDevice>,
        renderer: Arc<SlimProtoRenderer>,
    },
    PlayerDisconnected {
        device_id: String,
    },
}

/// Internal live state shared between the TCP connection task and [`SlimProtoRenderer`].
struct SlimProtoSessionState {
    status: PlaybackStatus,
    position_ms: u64,
    duration_ms: u64,
    hardware_volume: Option<u8>,
    muted: bool,
    track_finished: bool,
    gapless_advanced: bool,
    last_jiffies: u32,
    last_stat_at: Option<Instant>,
    stat_seq: u64,
    last_echo_ts: u32,
    stream_base_offset_ms: u64,
    current_stream: Option<PlayableStream>,
    pending_next_stream: Option<(PlayableStream, String, u8, SignalPath)>,
    queued_gapless_stream: Option<(PlayableStream, SignalPath)>,
    decoder_ready_for_next: bool,
    awaiting_gapless_stms: bool,
    connected: bool,
    base_signal_path: Option<SignalPath>,
    current_signal_path: Option<SignalPath>,
}

impl SlimProtoSessionState {
    fn clear_gapless_state(&mut self) {
        self.pending_next_stream = None;
        self.queued_gapless_stream = None;
        self.decoder_ready_for_next = false;
        self.awaiting_gapless_stms = false;
        self.gapless_advanced = false;
    }
}

impl Default for SlimProtoSessionState {
    fn default() -> Self {
        Self {
            status: PlaybackStatus::Stopped,
            position_ms: 0,
            duration_ms: 0,
            hardware_volume: Some(100),
            muted: false,
            track_finished: false,
            gapless_advanced: false,
            last_jiffies: 0,
            last_stat_at: None,
            stat_seq: 0,
            last_echo_ts: 0,
            stream_base_offset_ms: 0,
            current_stream: None,
            pending_next_stream: None,
            queued_gapless_stream: None,
            decoder_ready_for_next: false,
            awaiting_gapless_stms: false,
            connected: true,
            base_signal_path: None,
            current_signal_path: None,
        }
    }
}

fn apply_slimproto_volume_to_signal_path(base: &SignalPath, volume: u8, muted: bool) -> SignalPath {
    let mut path = base.clone();
    if muted || volume < 100 {
        path.software_volume_bypassed = false;
        path.stages.push(resonance_core::SignalPathStage {
            name: "SlimProto Digital Gain (audg)".into(),
            detail: if muted {
                "SlimProto digital gain muted (0.0)".into()
            } else {
                format!("SlimProto digital volume attenuated to {volume}% (dvc=1)")
            },
            status: resonance_core::SignalStageStatus::NonBitPerfect,
        });
    }
    path.enforce_bit_perfect_invariants();
    path
}

fn append_start_ms_query(base_url: &str, start_ms: u64) -> String {
    if base_url.contains('?') {
        format!("{base_url}&start_ms={start_ms}")
    } else {
        format!("{base_url}?start_ms={start_ms}")
    }
}

/// A connected SlimProto / Squeezelite player exposed through Resonance's unified [`Renderer`] trait.
pub struct SlimProtoRenderer {
    device: DiscoveredDevice,
    tx: mpsc::Sender<Vec<u8>>,
    state: Arc<RwLock<SlimProtoSessionState>>,
    stat_notify: Arc<Notify>,
    probe_seq: AtomicU32,
}

impl SlimProtoRenderer {
    pub fn device(&self) -> &DiscoveredDevice {
        &self.device
    }

    async fn send_frame(&self, opcode: &[u8; 4], payload: &[u8]) -> Result<()> {
        let frame = encode_server_frame(opcode, payload);
        match tokio::time::timeout(Duration::from_secs(2), self.tx.send(frame)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(ResonanceError::Protocol {
                protocol: "SlimProto".into(),
                message: format!("player '{}' disconnected", self.device.name),
            }),
            Err(_) => Err(ResonanceError::Protocol {
                protocol: "SlimProto".into(),
                message: format!(
                    "player '{}' outbound queue full (stalled connection)",
                    self.device.name
                ),
            }),
        }
    }

    async fn send_stream_plan(
        &self,
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
        autostart: u8,
    ) -> Result<SignalPath> {
        let (plan, signal_path) = decide_bit_perfect_stream(
            stream,
            &self.device.capabilities,
            policy,
            &self.device.name,
            "SlimProto",
        )?;

        let (stream_url, format_byte) = match &plan {
            StreamTransportPlan::OriginalPassThrough { url, codec, .. } => {
                (url.as_str(), codec_to_slimproto_format(*codec))
            }
            StreamTransportPlan::BitExactLosslessWavUnpack { url, .. } => (url.as_str(), b'p'),
        };

        let (server_ip, server_port, http_req) = build_http_get_for_stream(stream_url)?;

        // Flush any prior stream cleanly
        let stop_payload = build_strm_payload(
            b'q',
            b'0',
            format_byte,
            0,
            0,
            "",
        );
        self.send_frame(b"strm", &stop_payload).await?;

        // Start (or pre-buffer if autostart == b'0') exact unmodified stream with replay_gain=0
        let start_payload = build_strm_payload(
            b's',
            autostart,
            format_byte,
            server_ip,
            server_port,
            &http_req,
        );
        self.send_frame(b"strm", &start_payload).await?;

        let mut st = self.state.write().await;
        st.status = if autostart == b'0' {
            PlaybackStatus::Buffering
        } else {
            PlaybackStatus::Playing
        };
        st.position_ms = 0;
        st.stream_base_offset_ms = 0;
        st.current_stream = Some(stream.clone());
        st.duration_ms = stream.track.duration_ms;
        st.track_finished = false;
        st.clear_gapless_state();
        let vol = st.hardware_volume.unwrap_or(100);
        let muted = st.muted;
        let verified = apply_slimproto_volume_to_signal_path(&signal_path, vol, muted);
        st.base_signal_path = Some(signal_path);
        st.current_signal_path = Some(verified.clone());

        Ok(verified)
    }
}

#[async_trait]
impl Renderer for SlimProtoRenderer {
    fn id(&self) -> &str {
        &self.device.id
    }

    fn name(&self) -> &str {
        &self.device.name
    }

    fn kind(&self) -> RendererKind {
        RendererKind::SlimProto
    }

    fn capabilities(&self) -> DeviceCapabilities {
        self.device.capabilities.clone()
    }

    fn supports_sub_ms_scheduled_start(&self) -> bool {
        // `trigger_prepared_at` releases playback via an untimed TCP `strm 'u'` after host sleep
        // rather than a player-clocked PTS, so SlimProto does not support sub-ms hardware starts.
        false
    }

    async fn load_and_play(
        &self,
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
    ) -> Result<SignalPath> {
        self.send_stream_plan(stream, policy, b'1').await
    }

    async fn prepare(
        &self,
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
    ) -> Result<SignalPath> {
        self.send_stream_plan(stream, policy, b'0').await
    }

    async fn trigger_prepared_at(&self, start_at: Instant) -> Result<()> {
        sleep_until_precise(start_at).await;
        let payload = build_strm_payload(b'u', b'0', b'f', 0, 0, "");
        self.send_frame(b"strm", &payload).await?;
        let mut st = self.state.write().await;
        st.status = PlaybackStatus::Playing;
        Ok(())
    }

    async fn preload_next(
        &self,
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
    ) -> Result<()> {
        let (plan, next_signal_path) = decide_bit_perfect_stream(
            stream,
            &self.device.capabilities,
            policy,
            &self.device.name,
            "SlimProto",
        )?;
        let (stream_url, format_byte) = match &plan {
            StreamTransportPlan::OriginalPassThrough { url, codec, .. } => {
                (url.clone(), codec_to_slimproto_format(*codec))
            }
            StreamTransportPlan::BitExactLosslessWavUnpack { url, .. } => (url.clone(), b'p'),
        };
        let (server_ip, server_port, http_req) = build_http_get_for_stream(&stream_url)?;

        // SlimProto streams the next track only after the player signals `STMd` (decoder ready
        // for next track). Sending `strm 's'` earlier interrupts the active stream on Squeezelite.
        let immediate_payload = {
            let mut st = self.state.write().await;
            if st.decoder_ready_for_next {
                st.decoder_ready_for_next = false;
                st.pending_next_stream = None;
                st.queued_gapless_stream = Some((stream.clone(), next_signal_path));
                st.awaiting_gapless_stms = true;
                Some(build_strm_payload(
                    b's',
                    b'3',
                    format_byte,
                    server_ip,
                    server_port,
                    &http_req,
                ))
            } else {
                st.pending_next_stream =
                    Some((stream.clone(), stream_url, format_byte, next_signal_path));
                None
            }
        };
        if let Some(payload) = immediate_payload {
            self.send_frame(b"strm", &payload).await?;
        }
        Ok(())
    }

    async fn pause(&self) -> Result<()> {
        let payload = build_strm_payload(b'p', b'0', b'f', 0, 0, "");
        self.send_frame(b"strm", &payload).await?;
        self.state.write().await.status = PlaybackStatus::Paused;
        Ok(())
    }

    async fn resume(&self) -> Result<()> {
        let payload = build_strm_payload(b'u', b'0', b'f', 0, 0, "");
        self.send_frame(b"strm", &payload).await?;
        self.state.write().await.status = PlaybackStatus::Playing;
        Ok(())
    }

    async fn stop(&self) -> Result<()> {
        let payload = build_strm_payload(b'q', b'0', b'f', 0, 0, "");
        self.send_frame(b"strm", &payload).await?;
        let mut st = self.state.write().await;
        st.status = PlaybackStatus::Stopped;
        st.position_ms = 0;
        st.stream_base_offset_ms = 0;
        st.track_finished = false;
        st.clear_gapless_state();
        Ok(())
    }

    async fn seek(&self, position_ms: u64) -> Result<()> {
        let (status, cur_pos, active_stream) = {
            let st = self.state.read().await;
            if !st.connected {
                return Err(ResonanceError::Protocol {
                    protocol: "SlimProto".into(),
                    message: format!("player '{}' is offline", self.device.name),
                });
            }
            (st.status, st.position_ms, st.current_stream.clone())
        };

        // SlimProto `strm 'a'` is a relative forward skip over already-buffered PCM, not an
        // absolute seek. For lossless integer tracks we re-open `/lossless.wav?start_ms=` so both
        // forward and backward seeks land on the exact requested millisecond bit-identically.
        if let Some(stream) = active_stream {
            let can_seek_lossless_wav = matches!(
                stream.track.codec,
                AudioCodec::Flac
                    | AudioCodec::Wav
                    | AudioCodec::Aiff
                    | AudioCodec::Alac
                    | AudioCodec::WavPack
            ) && !stream.lossless_wav_url.is_empty();

            if can_seek_lossless_wav {
                let seek_url = if position_ms > 0 {
                    append_start_ms_query(&stream.lossless_wav_url, position_ms)
                } else {
                    stream.lossless_wav_url.clone()
                };
                let (server_ip, server_port, http_req) = build_http_get_for_stream(&seek_url)?;
                let autostart = if status == PlaybackStatus::Playing {
                    b'1'
                } else {
                    b'0'
                };
                let stop_payload = build_strm_payload(b'q', b'0', b'p', 0, 0, "");
                self.send_frame(b"strm", &stop_payload).await?;
                let start_payload =
                    build_strm_payload(b's', autostart, b'p', server_ip, server_port, &http_req);
                self.send_frame(b"strm", &start_payload).await?;
                let mut st = self.state.write().await;
                st.stream_base_offset_ms = position_ms;
                st.position_ms = position_ms;
                st.track_finished = false;
                st.decoder_ready_for_next = false;
                st.awaiting_gapless_stms = false;
                st.queued_gapless_stream = None;
                st.gapless_advanced = false;
                return Ok(());
            }

            if position_ms == 0 {
                let format_byte = codec_to_slimproto_format(stream.track.codec);
                let (server_ip, server_port, http_req) =
                    build_http_get_for_stream(&stream.raw_stream_url)?;
                let autostart = if status == PlaybackStatus::Playing {
                    b'1'
                } else {
                    b'0'
                };
                let stop_payload = build_strm_payload(b'q', b'0', format_byte, 0, 0, "");
                self.send_frame(b"strm", &stop_payload).await?;
                let start_payload = build_strm_payload(
                    b's',
                    autostart,
                    format_byte,
                    server_ip,
                    server_port,
                    &http_req,
                );
                self.send_frame(b"strm", &start_payload).await?;
                let mut st = self.state.write().await;
                st.stream_base_offset_ms = 0;
                st.position_ms = 0;
                st.track_finished = false;
                st.decoder_ready_for_next = false;
                st.awaiting_gapless_stms = false;
                st.queued_gapless_stream = None;
                st.gapless_advanced = false;
                return Ok(());
            }
        }

        if position_ms < cur_pos {
            return Err(ResonanceError::Protocol {
                protocol: "SlimProto".into(),
                message: format!(
                    "SlimProto backward seek to {position_ms} ms requires a lossless PCM stream"
                ),
            });
        }
        let delta_ms = position_ms.saturating_sub(cur_pos);
        if delta_ms > 0 {
            let mut payload = build_strm_payload(b'a', b'0', b'f', 0, 0, "");
            let ms_u32 = delta_ms.min(u32::MAX as u64) as u32;
            payload[14..18].copy_from_slice(&ms_u32.to_be_bytes());
            self.send_frame(b"strm", &payload).await?;
        }
        self.state.write().await.position_ms = position_ms;
        Ok(())
    }

    async fn set_volume(&self, volume: u8) -> Result<()> {
        let clamped = volume.min(100);
        let payload = build_audg_payload(clamped, false);
        self.send_frame(b"audg", &payload).await?;
        let mut st = self.state.write().await;
        st.hardware_volume = Some(clamped);
        st.muted = clamped == 0;
        if let Some(ref base) = st.base_signal_path {
            st.current_signal_path = Some(apply_slimproto_volume_to_signal_path(
                base, clamped, st.muted,
            ));
        }
        Ok(())
    }

    async fn set_mute(&self, muted: bool) -> Result<()> {
        let vol = {
            let st = self.state.read().await;
            st.hardware_volume.unwrap_or(100)
        };
        let payload = build_audg_payload(if muted { 0 } else { vol }, muted);
        self.send_frame(b"audg", &payload).await?;
        let mut st = self.state.write().await;
        st.muted = muted;
        if let Some(ref base) = st.base_signal_path {
            st.current_signal_path = Some(apply_slimproto_volume_to_signal_path(base, vol, muted));
        }
        Ok(())
    }

    fn position_reporting_lead_ms(&self) -> u32 {
        // Squeezelite's default ALSA output buffer is ~40 ms beyond reported elapsed_milliseconds.
        40
    }

    async fn poll_clock(&self) -> Result<resonance_protocol::RendererClockSample> {
        let seq_before = {
            let st = self.state.read().await;
            if !st.connected {
                return Err(ResonanceError::Protocol {
                    protocol: "SlimProto".into(),
                    message: format!("player '{}' is offline", self.device.name),
                });
            }
            st.stat_seq
        };

        let token = self.probe_seq.fetch_add(1, Ordering::Relaxed).wrapping_add(1).max(1);
        let mut status_req = build_strm_payload(b't', b'0', b'f', 0, 0, "");
        status_req[14..18].copy_from_slice(&token.to_be_bytes());

        let t0 = Instant::now();
        let deadline = t0 + Duration::from_millis(400);
        let mut notified = std::pin::pin!(self.stat_notify.notified());
        notified.as_mut().enable();
        self.send_frame(b"strm", &status_req).await?;

        loop {
            {
                let st = self.state.read().await;
                if !st.connected {
                    return Err(ResonanceError::Protocol {
                        protocol: "SlimProto".into(),
                        message: format!("player '{}' disconnected", self.device.name),
                    });
                }
                if st.stat_seq != seq_before && (st.last_echo_ts == token || st.last_echo_ts == 0) {
                    let elapsed = t0.elapsed();
                    return Ok(resonance_protocol::RendererClockSample {
                        status: st.status,
                        position_ms: st.position_ms,
                        output_buffer_delay_ms: self.position_reporting_lead_ms(),
                        sampled_at: t0 + elapsed / 2,
                        rtt_ms: elapsed.as_millis().min(5_000) as u32,
                    });
                }
            }
            if tokio::time::timeout_at(deadline.into(), notified.as_mut())
                .await
                .is_err()
            {
                return Err(ResonanceError::Protocol {
                    protocol: "SlimProto".into(),
                    message: format!("player '{}' timed out replying to strm 't'", self.device.name),
                });
            }
            notified.set(self.stat_notify.notified());
            notified.as_mut().enable();
        }
    }

    async fn adjust_phase_ms(&self, delta_ms: f64) -> Result<bool> {
        if !delta_ms.is_finite() || delta_ms.abs() < 1.0 {
            return Ok(true);
        }
        let ms_u32 = delta_ms.abs().round().min(500.0) as u32;
        if ms_u32 == 0 {
            return Ok(true);
        }
        // SlimProto native sync primitives: `strm 'a'` skips ahead `ms` (advances),
        // `strm 'p'` with non-zero interval pauses output for `ms` (delays).
        let cmd = if delta_ms > 0.0 { b'a' } else { b'p' };
        let mut payload = build_strm_payload(cmd, b'0', b'f', 0, 0, "");
        payload[14..18].copy_from_slice(&ms_u32.to_be_bytes());
        self.send_frame(b"strm", &payload).await?;
        Ok(true)
    }

    async fn poll_state(&self) -> Result<RendererTransportSnapshot> {
        let status_req = build_strm_payload(b't', b'0', b'f', 0, 0, "");
        let _ = self.send_frame(b"strm", &status_req).await;

        let mut st = self.state.write().await;
        if !st.connected {
            return Err(ResonanceError::Protocol {
                protocol: "SlimProto".into(),
                message: format!("player '{}' is offline", self.device.name),
            });
        }
        let finished = st.track_finished;
        if finished {
            st.track_finished = false;
        }
        let gapless_advanced = std::mem::take(&mut st.gapless_advanced);
        let clock_sample = st.last_stat_at.map(|sampled_at| {
            resonance_protocol::RendererClockSample {
                status: st.status,
                position_ms: st.position_ms,
                output_buffer_delay_ms: self.position_reporting_lead_ms(),
                sampled_at,
                rtt_ms: 0,
            }
        });
        Ok(RendererTransportSnapshot {
            status: st.status,
            position_ms: st.position_ms,
            duration_ms: st.duration_ms,
            hardware_volume: st.hardware_volume,
            muted: st.muted,
            track_finished: finished,
            gapless_advanced,
            clock_sample,
            position_unavailable: false,
        })
    }

    fn current_signal_path(&self) -> Option<SignalPath> {
        self.state
            .try_read()
            .ok()
            .and_then(|s| s.current_signal_path.clone())
    }
}

const SLIMPROTO_MAX_CONNECTIONS: usize = 64;
const SLIMPROTO_OUTBOUND_QUEUE_CAP: usize = 256;
const SLIMPROTO_IDLE_READ_TIMEOUT: Duration = Duration::from_secs(90);

/// Running SlimProto (Squeezelite) control server + UDP auto-discovery responder.
pub struct SlimProtoServer {
    bound_addr: SocketAddr,
    players: Arc<RwLock<HashMap<String, Arc<SlimProtoRenderer>>>>,
    shutdown_flag: Arc<std::sync::atomic::AtomicBool>,
    accept_task: tokio::task::JoinHandle<()>,
    active_conns: Arc<std::sync::Mutex<HashMap<u64, tokio::task::AbortHandle>>>,
}

impl SlimProtoServer {
    /// Bind and start the SlimProto TCP server (and optional UDP 3483 discovery responder).
    /// Returns the running handle and a receiver of player connect/disconnect events.
    pub async fn start(
        bind_addr: &str,
        http_port: u16,
        enable_udp_discovery: bool,
    ) -> Result<(Self, mpsc::UnboundedReceiver<SlimProtoEvent>)> {
        let listener = TcpListener::bind(bind_addr).await.map_err(|e| {
            ResonanceError::Network(format!("failed to bind SlimProto TCP on {bind_addr}: {e}"))
        })?;
        let bound_addr = listener.local_addr()?;
        let players: Arc<RwLock<HashMap<String, Arc<SlimProtoRenderer>>>> =
            Arc::new(RwLock::new(HashMap::new()));
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let shutdown_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let active_conns: Arc<std::sync::Mutex<HashMap<u64, tokio::task::AbortHandle>>> =
            Arc::new(std::sync::Mutex::new(HashMap::new()));
        let conn_sem = Arc::new(tokio::sync::Semaphore::new(SLIMPROTO_MAX_CONNECTIONS));

        if enable_udp_discovery {
            spawn_udp_discovery_responder(
                bound_addr.port(),
                http_port,
                Arc::clone(&shutdown_flag),
            );
        }

        let players_bg = Arc::clone(&players);
        let flag_bg = Arc::clone(&shutdown_flag);
        let conns_bg = Arc::clone(&active_conns);
        let accept_task = tokio::spawn(async move {
            info!(addr = %bound_addr, "SlimProto (Squeezelite) control server listening");
            let mut next_conn_id: u64 = 1;
            loop {
                if flag_bg.load(Ordering::Relaxed) {
                    break;
                }
                match listener.accept().await {
                    Ok((stream, peer)) => {
                        let Ok(permit) = Arc::clone(&conn_sem).try_acquire_owned() else {
                            warn!(
                                peer = %peer,
                                max = SLIMPROTO_MAX_CONNECTIONS,
                                "rejecting SlimProto connection: max concurrent player limit reached"
                            );
                            drop(stream);
                            continue;
                        };
                        let conn_id = next_conn_id;
                        next_conn_id = next_conn_id.wrapping_add(1);
                        let p_map = Arc::clone(&players_bg);
                        let ev_tx = event_tx.clone();
                        let conns_cleanup = Arc::clone(&conns_bg);
                        let handle = tokio::spawn(async move {
                            struct ConnCleanup {
                                id: u64,
                                map: Arc<std::sync::Mutex<HashMap<u64, tokio::task::AbortHandle>>>,
                                _permit: tokio::sync::OwnedSemaphorePermit,
                            }
                            impl Drop for ConnCleanup {
                                fn drop(&mut self) {
                                    if let Ok(mut g) = self.map.lock() {
                                        g.remove(&self.id);
                                    }
                                }
                            }
                            let _cleanup = ConnCleanup {
                                id: conn_id,
                                map: conns_cleanup,
                                _permit: permit,
                            };
                            handle_slimproto_connection(stream, peer, p_map, ev_tx).await;
                        });
                        if flag_bg.load(Ordering::SeqCst) {
                            handle.abort();
                        } else if let Ok(mut g) = conns_bg.lock() {
                            g.insert(conn_id, handle.abort_handle());
                        }
                    }
                    Err(e) => {
                        warn!(error = %e, "SlimProto TCP accept error");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
        });

        Ok((
            Self {
                bound_addr,
                players,
                shutdown_flag,
                accept_task,
                active_conns,
            },
            event_rx,
        ))
    }

    pub fn shutdown(&self) {
        self.shutdown_flag.store(true, Ordering::SeqCst);
        self.accept_task.abort();
        if let Ok(mut g) = self.active_conns.lock() {
            for (_, abort_handle) in g.drain() {
                abort_handle.abort();
            }
        }
    }

    pub fn bound_addr(&self) -> SocketAddr {
        self.bound_addr
    }

    pub async fn list_players(&self) -> Vec<Arc<SlimProtoRenderer>> {
        self.players.read().await.values().cloned().collect()
    }
}

impl Drop for SlimProtoServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

async fn handle_slimproto_connection(
    stream: TcpStream,
    peer: SocketAddr,
    players: Arc<RwLock<HashMap<String, Arc<SlimProtoRenderer>>>>,
    event_tx: mpsc::UnboundedSender<SlimProtoEvent>,
) {
    let _ = stream.set_nodelay(true);
    let (mut reader, mut writer) = stream.into_split();
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(SLIMPROTO_OUTBOUND_QUEUE_CAP);

    // Spawn dedicated writer task for server -> client SlimProto frames
    let writer_task = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if writer.write_all(&frame).await.is_err() {
                break;
            }
        }
    });

    struct WriterAbortGuard(tokio::task::AbortHandle);
    impl Drop for WriterAbortGuard {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _writer_guard = WriterAbortGuard(writer_task.abort_handle());

    let mut registered_session: Option<(String, Arc<SlimProtoRenderer>)> = None;
    let session_state = Arc::new(RwLock::new(SlimProtoSessionState::default()));
    let stat_notify = Arc::new(Notify::new());

    // Read client -> server SlimProto frames: [4-byte op][4-byte BE len][payload]
    loop {
        let mut hdr = [0u8; 8];
        match tokio::time::timeout(SLIMPROTO_IDLE_READ_TIMEOUT, reader.read_exact(&mut hdr)).await {
            Ok(Ok(_)) => {}
            Ok(Err(_)) => break,
            Err(_) => {
                debug!(peer = %peer, "closing idle SlimProto connection after read timeout");
                break;
            }
        }
        let op: [u8; 4] = [hdr[0], hdr[1], hdr[2], hdr[3]];
        let len = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
        if len > 256 * 1024 {
            warn!(peer = %peer, len, "dropping oversized SlimProto frame");
            break;
        }
        let mut payload = vec![0u8; len];
        if len > 0 {
            match tokio::time::timeout(
                SLIMPROTO_IDLE_READ_TIMEOUT,
                reader.read_exact(&mut payload),
            )
            .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(_)) => break,
                Err(_) => {
                    debug!(peer = %peer, "closing SlimProto connection after payload read timeout");
                    break;
                }
            }
        }

        match &op {
            b"HELO" => {
                if let Some(info) = parse_helo_payload(&payload, peer) {
                    let device = build_slimproto_device(&info);
                    if !info.capabilities.supports_hardware_volume {
                        session_state.write().await.hardware_volume = None;
                    }
                    let renderer = Arc::new(SlimProtoRenderer {
                        device: device.clone(),
                        tx: tx.clone(),
                        state: Arc::clone(&session_state),
                        stat_notify: Arc::clone(&stat_notify),
                        probe_seq: AtomicU32::new(0),
                    });
                    registered_session = Some((device.id.clone(), Arc::clone(&renderer)));
                    players
                        .write()
                        .await
                        .insert(device.id.clone(), Arc::clone(&renderer));

                    // Greet player with server version + unity pass-through gain
                    let _ = tx.try_send(encode_server_frame(b"vers", b"7.99.0"));
                    let _ = tx.try_send(encode_server_frame(b"audg", &build_audg_payload(100, false)));

                    info!(
                        player = %device.name,
                        mac = %info.mac,
                        max_rate = info.capabilities.max_sample_rate,
                        "SlimProto player connected"
                    );
                    let _ = event_tx.send(SlimProtoEvent::PlayerConnected {
                        device: Box::new(device),
                        renderer,
                    });
                }
            }
            b"STAT" => {
                if let Some(stat) = parse_stat_payload(&payload) {
                    {
                        let mut st = session_state.write().await;
                        st.last_jiffies = stat.jiffies;
                        st.last_stat_at = Some(Instant::now());
                        st.last_echo_ts = stat.server_timestamp;
                        st.stat_seq = st.stat_seq.wrapping_add(1);
                        if stat.elapsed_milliseconds > 0 {
                            st.position_ms = st
                                .stream_base_offset_ms
                                .saturating_add(stat.elapsed_milliseconds as u64);
                        } else if stat.elapsed_seconds > 0 {
                            st.position_ms = st
                                .stream_base_offset_ms
                                .saturating_add(stat.elapsed_seconds as u64 * 1000);
                        }
                        match stat.event_str() {
                            "STMs" => {
                                st.status = PlaybackStatus::Playing;
                                st.track_finished = false;
                                if st.awaiting_gapless_stms {
                                    st.awaiting_gapless_stms = false;
                                    st.decoder_ready_for_next = false;
                                    st.stream_base_offset_ms = 0;
                                    st.position_ms = if stat.elapsed_milliseconds > 0 {
                                        stat.elapsed_milliseconds as u64
                                    } else {
                                        stat.elapsed_seconds as u64 * 1000
                                    };
                                    if let Some((next_stream, next_base_path)) =
                                        st.queued_gapless_stream.take()
                                    {
                                        st.duration_ms = next_stream.track.duration_ms;
                                        st.current_stream = Some(next_stream);
                                        let vol = st.hardware_volume.unwrap_or(100);
                                        let muted = st.muted;
                                        let verified = apply_slimproto_volume_to_signal_path(
                                            &next_base_path,
                                            vol,
                                            muted,
                                        );
                                        st.base_signal_path = Some(next_base_path);
                                        st.current_signal_path = Some(verified);
                                    }
                                    st.gapless_advanced = true;
                                }
                            }
                            "STMr" => {
                                st.status = PlaybackStatus::Playing;
                                st.track_finished = false;
                            }
                            "STMd" => {
                                if let Some((next_stream, next_url, next_fmt, next_sp)) =
                                    st.pending_next_stream.take()
                                {
                                    if let Ok((server_ip, server_port, http_req)) =
                                        build_http_get_for_stream(&next_url)
                                    {
                                        let strm_payload = build_strm_payload(
                                            b's',
                                            b'3',
                                            next_fmt,
                                            server_ip,
                                            server_port,
                                            &http_req,
                                        );
                                        if tx
                                            .try_send(encode_server_frame(b"strm", &strm_payload))
                                            .is_ok()
                                        {
                                            st.queued_gapless_stream = Some((next_stream, next_sp));
                                            st.awaiting_gapless_stms = true;
                                            st.decoder_ready_for_next = false;
                                        }
                                    }
                                } else {
                                    st.decoder_ready_for_next = true;
                                }
                            }
                            "STMp" => st.status = PlaybackStatus::Paused,
                            "STMc" | "STMe" | "STMh" => {
                                if st.status == PlaybackStatus::Stopped {
                                    st.status = PlaybackStatus::Buffering;
                                }
                            }
                            "STMu" => {
                                if st.status == PlaybackStatus::Playing {
                                    st.status = PlaybackStatus::Stopped;
                                    st.track_finished = true;
                                    st.awaiting_gapless_stms = false;
                                    st.decoder_ready_for_next = false;
                                    st.queued_gapless_stream = None;
                                }
                            }
                            "STMf" => {
                                if st.status != PlaybackStatus::Playing {
                                    st.status = PlaybackStatus::Stopped;
                                }
                            }
                            "STMn" => {
                                st.status = PlaybackStatus::Error;
                            }
                            _ => {}
                        }
                    }
                    stat_notify.notify_waiters();
                }
            }
            b"BYE!" => {
                debug!(peer = %peer, "SlimProto player sent BYE!");
                break;
            }
            _ => {
                debug!(peer = %peer, op = ?std::str::from_utf8(&op), "ignoring SlimProto frame");
            }
        }
    }

    writer_task.abort();
    session_state.write().await.connected = false;
    stat_notify.notify_waiters();
    if let Some((id, my_renderer)) = registered_session {
        let removed_self = {
            let mut guard = players.write().await;
            if guard
                .get(&id)
                .is_some_and(|current| Arc::ptr_eq(current, &my_renderer))
            {
                guard.remove(&id);
                true
            } else {
                false
            }
        };
        if removed_self {
            let _ = event_tx.send(SlimProtoEvent::PlayerDisconnected { device_id: id });
        }
    }
}

// -----------------------------------------------------------------------------
// Wire Codecs (Spec-Exact SlimProto Binary Framing & UDP Discovery)
// -----------------------------------------------------------------------------

/// Encode a server -> client SlimProto frame: `[u16 BE (4 + payload.len())][4-byte op][payload]`.
pub fn encode_server_frame(opcode: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    const MAX_PAYLOAD: usize = (u16::MAX as usize) - 4;
    let bounded = &payload[..payload.len().min(MAX_PAYLOAD)];
    let body_len = (4 + bounded.len()) as u16;
    let mut out = Vec::with_capacity(2 + 4 + bounded.len());
    out.extend_from_slice(&body_len.to_be_bytes());
    out.extend_from_slice(opcode);
    out.extend_from_slice(bounded);
    out
}

/// Encode a client -> server SlimProto frame: `[4-byte op][u32 BE payload.len()][payload]`.
pub fn encode_client_frame(opcode: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(opcode);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// Parse a SlimProto `HELO` payload sent by Squeezelite / Squeezebox players.
pub fn parse_helo_payload(payload: &[u8], peer_addr: SocketAddr) -> Option<SlimProtoPlayerInfo> {
    if payload.len() < 8 {
        return None;
    }
    let device_id = payload[0];
    let revision = payload[1];
    let mac = format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        payload[2], payload[3], payload[4], payload[5], payload[6], payload[7]
    );

    // Capabilities string starts at byte 36 in standard HELO (after UUID + wlan + bytes + lang)
    let raw_caps = if payload.len() > 36 {
        String::from_utf8_lossy(&payload[36..])
            .trim_matches('\0')
            .to_string()
    } else {
        String::new()
    };

    let capabilities = parse_helo_capabilities(&raw_caps);
    let id = format!("slimproto:{mac}");
    Some(SlimProtoPlayerInfo {
        id,
        mac,
        device_id,
        revision,
        peer_addr,
        capabilities,
    })
}

/// Parse Squeezelite's comma-separated capability list from `HELO`.
pub fn parse_helo_capabilities(raw: &str) -> SlimProtoCapabilities {
    let mut caps = SlimProtoCapabilities {
        raw_caps: raw.to_string(),
        ..Default::default()
    };
    let mut codecs: Vec<AudioCodec> = Vec::new();

    for token in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if let Some((k, v)) = token.split_once('=') {
            match k {
                "Model" => caps.model = v.to_string(),
                "ModelName" => caps.model_name = v.to_string(),
                "Firmware" => caps.firmware = Some(v.to_string()),
                "MaxSampleRate" => {
                    if let Ok(sr) = v.parse::<u32>()
                        && sr >= 44_100
                    {
                        caps.max_sample_rate = sr;
                    }
                }
                "AccuratePlayPoints" => caps.accurate_play_points = v != "0",
                "HasDigitalOut" => caps.has_digital_out = v != "0",
                _ => {}
            }
        } else {
            let codec = match token.to_ascii_lowercase().as_str() {
                "flc" | "flac" => Some(AudioCodec::Flac),
                "pcm" | "wav" => Some(AudioCodec::Wav),
                "aif" | "aiff" => Some(AudioCodec::Aiff),
                "alc" | "alac" => Some(AudioCodec::Alac),
                "dsf" | "dff" | "dsd" | "dop" => Some(AudioCodec::Dsd),
                "mp3" => Some(AudioCodec::Mp3),
                "ogg" => Some(AudioCodec::OggVorbis),
                "aac" => Some(AudioCodec::Aac),
                _ => None,
            };
            if let Some(c) = codec
                && !codecs.contains(&c)
            {
                codecs.push(c);
            }
        }
    }

    if !codecs.is_empty() {
        caps.codecs = codecs;
    }
    caps
}

/// Parse a SlimProto `STAT` payload (minimum 47 bytes for full elapsed_ms telemetry).
pub fn parse_stat_payload(payload: &[u8]) -> Option<SlimProtoStat> {
    if payload.len() < 37 {
        return None;
    }
    let mut event_code = [0u8; 4];
    event_code.copy_from_slice(&payload[0..4]);

    let stream_buf_size = u32::from_be_bytes([payload[7], payload[8], payload[9], payload[10]]);
    let stream_buf_fullness =
        u32::from_be_bytes([payload[11], payload[12], payload[13], payload[14]]);
    let bytes_received = u64::from_be_bytes([
        payload[15],
        payload[16],
        payload[17],
        payload[18],
        payload[19],
        payload[20],
        payload[21],
        payload[22],
    ]);
    let jiffies = u32::from_be_bytes([payload[25], payload[26], payload[27], payload[28]]);
    let output_buf_size = u32::from_be_bytes([payload[29], payload[30], payload[31], payload[32]]);
    let output_buf_fullness =
        u32::from_be_bytes([payload[33], payload[34], payload[35], payload[36]]);
    let elapsed_seconds = if payload.len() >= 41 {
        u32::from_be_bytes([payload[37], payload[38], payload[39], payload[40]])
    } else {
        0
    };
    let elapsed_milliseconds = if payload.len() >= 47 {
        u32::from_be_bytes([payload[43], payload[44], payload[45], payload[46]])
    } else {
        elapsed_seconds.saturating_mul(1000)
    };
    let server_timestamp = if payload.len() >= 51 {
        u32::from_be_bytes([payload[47], payload[48], payload[49], payload[50]])
    } else {
        0
    };
    let error_code = if payload.len() >= 53 {
        u16::from_be_bytes([payload[51], payload[52]])
    } else {
        0
    };

    Some(SlimProtoStat {
        event_code,
        stream_buf_size,
        stream_buf_fullness,
        bytes_received,
        jiffies,
        output_buf_size,
        output_buf_fullness,
        elapsed_seconds,
        elapsed_milliseconds,
        server_timestamp,
        error_code,
    })
}

/// Build the 24-byte SlimProto `strm` command header + optional HTTP GET request.
///
/// Always forces `replay_gain = 0` and `trans_period = 0` / `trans_type = b'0'` to guarantee
/// zero software volume attenuation, zero crossfade, and strict bit-perfect transport.
pub fn build_strm_payload(
    command: u8,
    autostart: u8,
    format: u8,
    server_ip: u32,
    server_port: u16,
    http_request: &str,
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(24 + http_request.len());
    buf.push(command); // 0: command ('s', 'p', 'u', 'q', 't', 'f', 'a')
    buf.push(autostart); // 1: autostart ('0', '1', '3')
    buf.push(format); // 2: codec format ('f', 'p', 'a', 'l', 'm', 'o', 'd')
    buf.push(b'?'); // 3: pcm_sample_size (self-describing header)
    buf.push(b'?'); // 4: pcm_sample_rate
    buf.push(b'?'); // 5: pcm_channels
    buf.push(b'?'); // 6: pcm_endianness
    buf.push(255); // 7: threshold (KB)
    buf.push(0); // 8: spdif_enable (auto)
    buf.push(0); // 9: trans_period (0 = no crossfade)
    buf.push(b'0'); // 10: trans_type ('0' = none)
    buf.push(0); // 11: flags
    buf.push(0); // 12: output_threshold
    buf.push(0); // 13: reserved
    buf.extend_from_slice(&0u32.to_be_bytes()); // 14..18: replay_gain = 0 (BIT-PERFECT!)
    buf.extend_from_slice(&server_port.to_be_bytes()); // 18..20: HTTP server port
    buf.extend_from_slice(&server_ip.to_be_bytes()); // 20..24: HTTP server IPv4 (0 = same host)
    buf.extend_from_slice(http_request.as_bytes());
    buf
}

/// Build the 22-byte SlimProto `audg` gain/volume packet (`0..=100` -> 16.16 fixed-point gain).
pub fn build_audg_payload(volume_percent: u8, muted: bool) -> Vec<u8> {
    let gain: u32 = if muted || volume_percent == 0 {
        0
    } else if volume_percent >= 100 {
        0x0001_0000 // exact unity 1.0 in 16.16 fixed-point
    } else {
        // Perceptual dB taper matching Squeezelite/LMS volume curve
        let db = -50.0 * (1.0 - (volume_percent as f64 / 100.0));
        let linear = 10f64.powf(db / 20.0);
        (linear * 65536.0).round().clamp(1.0, 65536.0) as u32
    };
    let old_gain = (volume_percent.min(100) as u32 * 128) / 100;

    let mut buf = Vec::with_capacity(22);
    buf.extend_from_slice(&old_gain.to_be_bytes()); // 0..4 old left gain
    buf.extend_from_slice(&old_gain.to_be_bytes()); // 4..8 old right gain
    buf.push(1); // 8: dvc (digital/hardware volume control enabled)
    buf.push(255); // 9: preamp
    buf.extend_from_slice(&gain.to_be_bytes()); // 10..14 new left gain (16.16)
    buf.extend_from_slice(&gain.to_be_bytes()); // 14..18 new right gain (16.16)
    buf.extend_from_slice(&0u32.to_be_bytes()); // 18..22 seq_no
    buf
}

pub fn codec_to_slimproto_format(codec: AudioCodec) -> u8 {
    match codec {
        AudioCodec::Flac => b'f',
        AudioCodec::Wav | AudioCodec::Aiff => b'p',
        AudioCodec::Alac => b'l',
        AudioCodec::Dsd => b'd',
        AudioCodec::Mp3 => b'm',
        AudioCodec::OggVorbis => b'o',
        AudioCodec::Opus => b'u',
        AudioCodec::Aac => b'a',
        AudioCodec::WavPack | AudioCodec::Unknown => b'p',
    }
}

fn build_http_get_for_stream(stream_url: &str) -> Result<(u32, u16, String)> {
    let parsed = Url::parse(stream_url).map_err(|e| {
        ResonanceError::InvalidArgument(format!("invalid SlimProto stream URL '{stream_url}': {e}"))
    })?;
    let port = parsed.port_or_known_default().unwrap_or(8765);
    let host_str = parsed.host_str().unwrap_or("127.0.0.1");
    let ip_u32 = host_str
        .parse::<Ipv4Addr>()
        .map(u32::from)
        .unwrap_or(0);
    let mut path = parsed.path().to_string();
    if let Some(q) = parsed.query() {
        path.push('?');
        path.push_str(q);
    }
    let req = format!("GET {path} HTTP/1.0\r\nHost: {host_str}:{port}\r\n\r\n");
    Ok((ip_u32, port, req))
}

pub fn build_slimproto_device(info: &SlimProtoPlayerInfo) -> DiscoveredDevice {
    let standard_rates = [
        44_100u32, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000, 705_600, 768_000,
    ];
    let native_sample_rates: Vec<u32> = standard_rates
        .into_iter()
        .filter(|&r| r <= info.capabilities.max_sample_rate)
        .collect();

    DiscoveredDevice {
        id: info.id.clone(),
        name: format!("{} ({})", info.capabilities.model_name, info.peer_addr.ip()),
        manufacturer: Some("SlimProto / Squeezelite".into()),
        model: Some(info.capabilities.model.clone()),
        address: info.peer_addr.to_string(),
        renderer_kind: RendererKind::SlimProto,
        status: DeviceStatus::Online,
        capabilities: DeviceCapabilities {
            supported_codecs: info.capabilities.codecs.clone(),
            native_sample_rates,
            native_bit_depths: vec![16, 24, 32],
            max_sample_rate: Some(info.capabilities.max_sample_rate),
            max_bit_depth: Some(32),
            supports_gapless: true,
            supports_seek: true,
            supports_hardware_volume: info.capabilities.supports_hardware_volume,
            exclusive_hardware_path: true,
            protocol_info: vec![info.capabilities.raw_caps.clone()],
        },
        discovery_method: "slimproto-tcp".into(),
        control_url: Some(format!("slimproto://{}", info.peer_addr)),
        rendering_control_url: None,
        connection_manager_url: None,
        openhome_playlist_url: None,
        openhome_volume_url: None,
        openhome_time_url: None,
        last_error: None,
    }
}

/// Build the SlimProto UDP discovery reply (`'E'` + TLV tags) for Squeezelite `'e'` probes.
pub fn build_udp_discovery_reply(server_name: &str, http_port: u16, uuid: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(96);
    out.push(b'E');
    let mut push_tlv = |tag: &[u8; 4], val: &str| {
        out.extend_from_slice(tag);
        let bytes = val.as_bytes();
        out.push(bytes.len().min(255) as u8);
        out.extend_from_slice(&bytes[..bytes.len().min(255)]);
    };
    push_tlv(b"NAME", server_name);
    push_tlv(b"JSON", &http_port.to_string());
    push_tlv(b"VERS", "7.99.0");
    push_tlv(b"UUID", uuid);
    out
}

fn spawn_udp_discovery_responder(
    slimproto_port: u16,
    http_port: u16,
    shutdown_flag: Arc<std::sync::atomic::AtomicBool>,
) {
    let reply = build_udp_discovery_reply("Resonance", http_port, "resonance-slimproto-v1");
    std::thread::Builder::new()
        .name("resonance-slimproto-udp".into())
        .spawn(move || {
            let Ok(sock) = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)) else {
                return;
            };
            let _ = sock.set_reuse_address(true);
            let _ = sock.set_broadcast(true);
            if sock
                .bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, slimproto_port).into())
                .is_err()
            {
                debug!(
                    port = slimproto_port,
                    "SlimProto UDP discovery port already in use; skipping UDP responder"
                );
                return;
            }
            let std_sock: std::net::UdpSocket = sock.into();
            let _ = std_sock.set_read_timeout(Some(Duration::from_millis(500)));
            let mut buf = [0u8; 512];
            while !shutdown_flag.load(Ordering::Relaxed) {
                match std_sock.recv_from(&mut buf) {
                    Ok((n, src)) => {
                        if n > 0 && buf[0] == b'e' {
                            let _ = std_sock.send_to(&reply, src);
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(_) => break,
                }
            }
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;
    use resonance_core::{BitPerfectVerdict, Track};

    fn sample_track(codec: AudioCodec, sample_rate: u32, bit_depth: u8) -> Track {
        Track {
            id: "t-slim".into(),
            album_id: None,
            album_title: Some("Audiophile Reference".into()),
            artist_id: None,
            artist_name: Some("Reference Ensemble".into()),
            title: "Bit-Perfect Test".into(),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 215_000,
            composer: None,
            genre: None,
            year: Some(2025),
            codec,
            sample_rate,
            bit_depth,
            channels: 2,
            file_path: "/music/test.flac".into(),
            file_size_bytes: 80_000_000,
            artwork_id: None,
            created_at: 0,
        }
    }

    fn make_helo_payload(mac: [u8; 6], caps: &str) -> Vec<u8> {
        let mut buf = vec![0u8; 36];
        buf[0] = 12; // Squeezelite
        buf[1] = 1;
        buf[2..8].copy_from_slice(&mac);
        buf.extend_from_slice(caps.as_bytes());
        buf
    }

    fn make_stat_payload(event: &[u8; 4], elapsed_ms: u32, jiffies: u32) -> Vec<u8> {
        let mut buf = vec![0u8; 53];
        buf[0..4].copy_from_slice(event);
        buf[25..29].copy_from_slice(&jiffies.to_be_bytes());
        buf[37..41].copy_from_slice(&(elapsed_ms / 1000).to_be_bytes());
        buf[43..47].copy_from_slice(&elapsed_ms.to_be_bytes());
        buf
    }

    async fn read_server_frame(stream: &mut TcpStream) -> ([u8; 4], Vec<u8>) {
        let mut len_buf = [0u8; 2];
        stream.read_exact(&mut len_buf).await.unwrap();
        let total = u16::from_be_bytes(len_buf) as usize;
        let mut body = vec![0u8; total];
        stream.read_exact(&mut body).await.unwrap();
        let op = [body[0], body[1], body[2], body[3]];
        (op, body[4..].to_vec())
    }

    #[test]
    fn test_helo_capability_parsing_for_eversolo_and_wiim() {
        let raw = "Model=squeezelite,AccuratePlayPoints=1,HasDigitalOut=1,ModelName=Eversolo DMP-A8,MaxSampleRate=768000,flc,pcm,aif,alc,dsf,dff";
        let payload = make_helo_payload([0xaa, 0xbb, 0xcc, 0x11, 0x22, 0x33], raw);
        let peer: SocketAddr = "192.168.1.40:51234".parse().unwrap();
        let info = parse_helo_payload(&payload, peer).expect("parse HELO");

        assert_eq!(info.mac, "aa:bb:cc:11:22:33");
        assert_eq!(info.capabilities.model_name, "Eversolo DMP-A8");
        assert_eq!(info.capabilities.max_sample_rate, 768_000);
        assert!(info.capabilities.codecs.contains(&AudioCodec::Flac));
        assert!(info.capabilities.codecs.contains(&AudioCodec::Alac));
        assert!(info.capabilities.codecs.contains(&AudioCodec::Dsd));

        let dev = build_slimproto_device(&info);
        assert_eq!(dev.renderer_kind, RendererKind::SlimProto);
        assert!(dev.capabilities.supports_sample_rate(768_000));
        assert!(dev.capabilities.supports_gapless);
        assert!(dev.capabilities.supports_hardware_volume);
    }

    #[test]
    fn test_strm_payload_enforces_zero_replay_gain_and_no_crossfade() {
        let payload = build_strm_payload(
            b's',
            b'1',
            b'f',
            u32::from(Ipv4Addr::new(192, 168, 1, 10)),
            8765,
            "GET /stream/track/t1.flac HTTP/1.0\r\nHost: 192.168.1.10:8765\r\n\r\n",
        );
        assert_eq!(payload[0], b's');
        assert_eq!(payload[1], b'1');
        assert_eq!(payload[2], b'f');
        assert_eq!(payload[9], 0, "trans_period must be 0 (no crossfade)");
        assert_eq!(payload[10], b'0', "trans_type must be '0' (none)");
        assert_eq!(
            &payload[14..18],
            &0u32.to_be_bytes(),
            "replay_gain MUST be 0 for bit-perfect playback"
        );
        assert_eq!(&payload[18..20], &8765u16.to_be_bytes());
        assert_eq!(&payload[20..24], &[192, 168, 1, 10]);

        let reply = build_udp_discovery_reply("Resonance", 8765, "uuid-test");
        assert_eq!(reply[0], b'E');
        assert!(String::from_utf8_lossy(&reply).contains("NAME"));
        assert!(String::from_utf8_lossy(&reply).contains("Resonance"));
        assert!(String::from_utf8_lossy(&reply).contains("8765"));
    }

    #[tokio::test]
    async fn test_slimproto_end_to_end_live_tcp_session_and_bit_perfect_guard() {
        let (server, mut events) = SlimProtoServer::start("127.0.0.1:0", 8765, false)
            .await
            .expect("start SlimProto server");
        let addr = server.bound_addr();

        // Connect a simulated Squeezelite player (capped at 192 kHz)
        let mut client = TcpStream::connect(addr).await.expect("connect TCP");
        let helo = make_helo_payload(
            [0x00, 0x11, 0x22, 0x33, 0x44, 0x55],
            "Model=squeezelite,ModelName=WiiM Pro Plus,MaxSampleRate=192000,flc,pcm,aif",
        );
        client
            .write_all(&encode_client_frame(b"HELO", &helo))
            .await
            .unwrap();

        // Server should emit PlayerConnected and send `vers` + unity `audg`
        let (device, renderer) = match tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap()
        {
            SlimProtoEvent::PlayerConnected { device, renderer } => (device, renderer),
            _ => panic!("expected PlayerConnected"),
        };
        assert_eq!(device.id, "slimproto:00:11:22:33:44:55");
        assert_eq!(device.capabilities.max_sample_rate, Some(192_000));

        let (op1, _) = read_server_frame(&mut client).await;
        let (op2, audg_init) = read_server_frame(&mut client).await;
        assert_eq!(&op1, b"vers");
        assert_eq!(&op2, b"audg");
        // Unity pass-through gain = 0x00010000
        assert_eq!(&audg_init[10..14], &0x0001_0000u32.to_be_bytes());

        let policy = BitPerfectPolicy::default();

        // 384 kHz track on 192 kHz Squeezelite must be blocked (zero resampling)
        let hi_384 = PlayableStream {
            track: sample_track(AudioCodec::Flac, 384_000, 24),
            raw_stream_url: "http://127.0.0.1:8765/stream/track/t-384.flac".into(),
            lossless_wav_url: "http://127.0.0.1:8765/stream/track/t-384/lossless.wav".into(),
            artwork_url: None,
        };
        assert!(matches!(
            renderer.load_and_play(&hi_384, &policy).await,
            Err(ResonanceError::BitPerfectBlocked(_))
        ));

        // 24-bit/192 kHz FLAC plays bit-perfectly via `strm 'q'` then `strm 's'`
        let hi_192 = PlayableStream {
            track: sample_track(AudioCodec::Flac, 192_000, 24),
            raw_stream_url: "http://127.0.0.1:8765/stream/track/t-192.flac".into(),
            lossless_wav_url: "http://127.0.0.1:8765/stream/track/t-192/lossless.wav".into(),
            artwork_url: None,
        };
        let path = renderer.load_and_play(&hi_192, &policy).await.unwrap();
        assert_eq!(path.verdict, BitPerfectVerdict::VerifiedBitPerfect);
        assert_eq!(path.hardware_clock_rate_hz, 192_000);

        let (op_q, p_q) = read_server_frame(&mut client).await;
        assert_eq!(&op_q, b"strm");
        assert_eq!(p_q[0], b'q');

        let (op_s, p_s) = read_server_frame(&mut client).await;
        assert_eq!(&op_s, b"strm");
        assert_eq!(p_s[0], b's');
        assert_eq!(p_s[2], b'f'); // FLAC
        assert_eq!(&p_s[14..18], &0u32.to_be_bytes()); // replay_gain = 0
        let req_str = std::str::from_utf8(&p_s[24..]).unwrap();
        assert!(req_str.starts_with("GET /stream/track/t-192.flac HTTP/1.0"));

        // Player reports STMs + elapsed_ms telemetry -> poll_state reflects it
        client
            .write_all(&encode_client_frame(
                b"STAT",
                &make_stat_payload(b"STMs", 12_345, 999),
            ))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        let snap = renderer.poll_state().await.unwrap();
        assert_eq!(snap.status, PlaybackStatus::Playing);
        assert_eq!(snap.position_ms, 12_345);
        // Drain the `strm 't'` status request sent by poll_state
        let (op_t, p_t) = read_server_frame(&mut client).await;
        assert_eq!(&op_t, b"strm");
        assert_eq!(p_t[0], b't');

        // Pause / Resume / Volume / Stop wire verification
        renderer.pause().await.unwrap();
        let (_, p_p) = read_server_frame(&mut client).await;
        assert_eq!(p_p[0], b'p');

        renderer.resume().await.unwrap();
        let (_, p_u) = read_server_frame(&mut client).await;
        assert_eq!(p_u[0], b'u');

        renderer.set_volume(75).await.unwrap();
        let (op_v, _) = read_server_frame(&mut client).await;
        assert_eq!(&op_v, b"audg");
        let attenuated_sp = renderer.current_signal_path().unwrap();
        assert!(!attenuated_sp.software_volume_bypassed);
        assert!(attenuated_sp.verdict.is_non_bit_perfect());

        renderer.set_volume(100).await.unwrap();
        let (op_v2, _) = read_server_frame(&mut client).await;
        assert_eq!(&op_v2, b"audg");
        let unity_sp = renderer.current_signal_path().unwrap();
        assert!(unity_sp.software_volume_bypassed);
        assert_eq!(unity_sp.verdict, BitPerfectVerdict::VerifiedBitPerfect);

        assert_eq!(SlimProtoCapabilities::default().max_sample_rate, 48_000);
        assert_eq!(codec_to_slimproto_format(AudioCodec::Aiff), b'p');
        assert_eq!(codec_to_slimproto_format(AudioCodec::Opus), b'u');

        renderer.stop().await.unwrap();
        let (_, p_stop) = read_server_frame(&mut client).await;
        assert_eq!(p_stop[0], b'q');

        // Clean disconnect emits PlayerDisconnected
        client
            .write_all(&encode_client_frame(b"BYE!", &[0]))
            .await
            .unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(ev, SlimProtoEvent::PlayerDisconnected { device_id } if device_id == device.id));
    }

    #[tokio::test]
    async fn test_slimproto_absolute_seek_poll_clock_rtt_and_small_phase_nudges() {
        let (server, mut events) = SlimProtoServer::start("127.0.0.1:0", 8765, false)
            .await
            .expect("start SlimProto server");
        let mut client = TcpStream::connect(server.bound_addr()).await.unwrap();
        let helo = make_helo_payload(
            [0x10, 0x20, 0x30, 0x40, 0x50, 0x60],
            "Model=squeezelite,ModelName=TestSqueeze,MaxSampleRate=192000,flc,pcm",
        );
        client
            .write_all(&encode_client_frame(b"HELO", &helo))
            .await
            .unwrap();

        let renderer = match tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap()
        {
            SlimProtoEvent::PlayerConnected { renderer, .. } => renderer,
            _ => panic!("expected PlayerConnected"),
        };

        // Drain initial `vers` and `audg`
        let _ = read_server_frame(&mut client).await;
        let _ = read_server_frame(&mut client).await;

        assert!(
            !renderer.supports_sub_ms_scheduled_start(),
            "SlimProto untimed TCP strm 'u' must not claim sub-ms hardware scheduling"
        );

        let stream = PlayableStream {
            track: sample_track(AudioCodec::Flac, 44_100, 16),
            raw_stream_url: "http://127.0.0.1:8765/stream/track/t-slim.flac".into(),
            lossless_wav_url: "http://127.0.0.1:8765/stream/track/t-slim/lossless.wav".into(),
            artwork_url: None,
        };
        renderer
            .load_and_play(&stream, &BitPerfectPolicy::default())
            .await
            .unwrap();
        let _ = read_server_frame(&mut client).await; // strm 'q'
        let _ = read_server_frame(&mut client).await; // strm 's'

        // Absolute seek re-opens /lossless.wav?start_ms=95400 instead of relative strm 'a'.
        renderer.seek(95_400).await.unwrap();
        let (_, p_q) = read_server_frame(&mut client).await;
        assert_eq!(p_q[0], b'q');
        let (_, p_s) = read_server_frame(&mut client).await;
        assert_eq!(p_s[0], b's');
        assert_eq!(p_s[1], b'1'); // autostart while playing
        assert_eq!(p_s[2], b'p'); // lossless PCM WAV
        let req_str = std::str::from_utf8(&p_s[24..]).unwrap();
        assert!(
            req_str.starts_with("GET /stream/track/t-slim/lossless.wav?start_ms=95400 HTTP/1.0"),
            "unexpected seek HTTP request: {req_str}"
        );

        // poll_clock awaits the matching STAT reply, measures real RTT, and adds stream_base_offset_ms.
        let r_poll = Arc::clone(&renderer);
        let poll_task = tokio::spawn(async move { r_poll.poll_clock().await });
        let (op_t, p_t) = read_server_frame(&mut client).await;
        assert_eq!(&op_t, b"strm");
        assert_eq!(p_t[0], b't');
        let echo_ts = u32::from_be_bytes([p_t[14], p_t[15], p_t[16], p_t[17]]);
        assert_ne!(echo_ts, 0);
        tokio::time::sleep(Duration::from_millis(25)).await;
        let mut stat = make_stat_payload(b"STMt", 1_234, 555);
        stat[47..51].copy_from_slice(&echo_ts.to_be_bytes());
        client
            .write_all(&encode_client_frame(b"STAT", &stat))
            .await
            .unwrap();

        let sample = poll_task.await.unwrap().expect("poll_clock reply");
        assert_eq!(sample.position_ms, 95_400 + 1_234);
        assert!(
            sample.rtt_ms >= 20,
            "poll_clock should measure actual STAT round-trip latency, got {} ms",
            sample.rtt_ms
        );

        // Backward seek while paused keeps autostart = '0'.
        renderer.pause().await.unwrap();
        let _ = read_server_frame(&mut client).await;
        renderer.seek(12_000).await.unwrap();
        let _ = read_server_frame(&mut client).await; // strm 'q'
        let (_, p_back) = read_server_frame(&mut client).await;
        assert_eq!(p_back[0], b's');
        assert_eq!(p_back[1], b'0'); // stay paused
        let back_req = std::str::from_utf8(&p_back[24..]).unwrap();
        assert!(back_req.contains("start_ms=12000"));

        // Small 2 ms phase nudge actually emits strm 'a' / strm 'p' (no silent drop for 1..3 ms).
        assert!(renderer.adjust_phase_ms(2.0).await.unwrap());
        let (_, p_adv) = read_server_frame(&mut client).await;
        assert_eq!(p_adv[0], b'a');
        assert_eq!(u32::from_be_bytes([p_adv[14], p_adv[15], p_adv[16], p_adv[17]]), 2);

        assert!(renderer.adjust_phase_ms(-2.0).await.unwrap());
        let (_, p_del) = read_server_frame(&mut client).await;
        assert_eq!(p_del[0], b'p');
        assert_eq!(u32::from_be_bytes([p_del[14], p_del[15], p_del[16], p_del[17]]), 2);
    }

    #[test]
    fn test_encode_server_frame_bounds_oversized_payload_without_u16_wrap() {
        let huge = vec![0xABu8; 70_000];
        let frame = encode_server_frame(b"strm", &huge);
        let declared_len = u16::from_be_bytes([frame[0], frame[1]]) as usize;
        assert_eq!(declared_len, u16::MAX as usize);
        assert_eq!(frame.len(), 2 + declared_len);
        assert_eq!(&frame[2..6], b"strm");
    }

    #[tokio::test]
    async fn test_slimproto_reconnect_ptr_guard_and_shutdown_cleans_tasks() {
        let (server, mut rx) = SlimProtoServer::start("127.0.0.1:0", 8765, false)
            .await
            .unwrap();
        let addr = server.bound_addr();

        let make_helo = || {
            let mut helo = vec![0u8; 36];
            helo[0] = 12; // Squeezelite
            helo[2..8].copy_from_slice(&[0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0x99]);
            helo.extend_from_slice(b"ModelName=Squeezelite,Name=ReconnectTest,MaxSampleRate=192000");
            encode_client_frame(b"HELO", &helo)
        };

        // 1. First client connects and registers.
        let mut client1 = tokio::net::TcpStream::connect(addr).await.unwrap();
        client1.write_all(&make_helo()).await.unwrap();
        let first_id = match tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap()
        {
            SlimProtoEvent::PlayerConnected { device, .. } => device.id,
            _ => panic!("expected PlayerConnected"),
        };
        let _ = read_server_frame(&mut client1).await; // vers
        let _ = read_server_frame(&mut client1).await; // audg

        // 2. Second client reconnects with the SAME MAC before client1 drops.
        let mut client2 = tokio::net::TcpStream::connect(addr).await.unwrap();
        client2.write_all(&make_helo()).await.unwrap();
        let second_id = match tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap()
        {
            SlimProtoEvent::PlayerConnected { device, .. } => device.id,
            _ => panic!("expected second PlayerConnected"),
        };
        assert_eq!(first_id, second_id);
        let _ = read_server_frame(&mut client2).await;
        let _ = read_server_frame(&mut client2).await;

        // 3. Stale client1 disconnects: active player entry for client2 MUST remain intact,
        // and no bogus PlayerDisconnected event may fire for the replaced session.
        drop(client1);
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            rx.try_recv().is_err(),
            "stale socket disconnect must not emit PlayerDisconnected after replacement"
        );
        let active = server.list_players().await;
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id(), second_id);

        // 4. Shutdown aborts active connection tasks cleanly.
        server.shutdown();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(server.active_conns.lock().unwrap().is_empty());
        drop(client2);
    }

    #[tokio::test]
    async fn test_slimproto_gapless_waits_for_stmd_and_reports_stms_advance() {
        let (server, mut events) = SlimProtoServer::start("127.0.0.1:0", 8765, false)
            .await
            .expect("start SlimProto server");
        let mut client = TcpStream::connect(server.bound_addr()).await.unwrap();
        let helo = make_helo_payload(
            [0x11, 0x22, 0x33, 0x44, 0x55, 0x66],
            "Model=squeezelite,ModelName=GaplessSqueeze,MaxSampleRate=192000,flc,pcm",
        );
        client
            .write_all(&encode_client_frame(b"HELO", &helo))
            .await
            .unwrap();

        let renderer = match tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap()
        {
            SlimProtoEvent::PlayerConnected { renderer, .. } => renderer,
            _ => panic!("expected PlayerConnected"),
        };
        let _ = read_server_frame(&mut client).await; // vers
        let _ = read_server_frame(&mut client).await; // audg

        let s1 = PlayableStream {
            track: sample_track(AudioCodec::Flac, 44_100, 16),
            raw_stream_url: "http://127.0.0.1:8765/stream/track/slim-1.flac".into(),
            lossless_wav_url: "http://127.0.0.1:8765/stream/track/slim-1/lossless.wav".into(),
            artwork_url: None,
        };
        let s2 = PlayableStream {
            track: sample_track(AudioCodec::Flac, 96_000, 24),
            raw_stream_url: "http://127.0.0.1:8765/stream/track/slim-2.flac".into(),
            lossless_wav_url: "http://127.0.0.1:8765/stream/track/slim-2/lossless.wav".into(),
            artwork_url: None,
        };
        let policy = BitPerfectPolicy::default();
        renderer.load_and_play(&s1, &policy).await.unwrap();
        let _ = read_server_frame(&mut client).await; // strm 'q'
        let _ = read_server_frame(&mut client).await; // strm 's' (Track 1)

        // preload_next must NOT send `strm 's'` until the player emits `STMd`.
        renderer.preload_next(&s2, &policy).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(60), read_server_frame(&mut client))
                .await
                .is_err(),
            "SlimProto preload_next must wait for STMd before sending strm 's'"
        );

        // Player finishes decoding Track 1 and signals `STMd` -> server sends `strm 's'` (autostart='3').
        let stmd = make_stat_payload(b"STMd", 175_000, 100);
        client
            .write_all(&encode_client_frame(b"STAT", &stmd))
            .await
            .unwrap();
        let (op_next, p_next) = read_server_frame(&mut client).await;
        assert_eq!(&op_next, b"strm");
        assert_eq!(p_next[0], b's');
        assert_eq!(p_next[1], b'3');
        let next_req = std::str::from_utf8(&p_next[24..]).unwrap();
        assert!(next_req.contains("/stream/track/slim-2.flac"));

        // Before `STMs` fires, poll_state must not report gapless_advanced.
        let snap_before = renderer.poll_state().await.unwrap();
        let _ = read_server_frame(&mut client).await; // strm 't'
        assert!(!snap_before.gapless_advanced);

        // Player starts outputting Track 2 gaplessly and sends `STMs`.
        let stms = make_stat_payload(b"STMs", 120, 200);
        client
            .write_all(&encode_client_frame(b"STAT", &stms))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        let snap_after = renderer.poll_state().await.unwrap();
        let _ = read_server_frame(&mut client).await; // strm 't'
        assert!(snap_after.gapless_advanced);
        assert!(!snap_after.track_finished);
        assert_eq!(snap_after.position_ms, 120);
        assert_eq!(renderer.current_signal_path().unwrap().output_format.sample_rate, 96_000);

        // One-shot: next poll does not re-emit gapless_advanced.
        let snap_repeat = renderer.poll_state().await.unwrap();
        assert!(!snap_repeat.gapless_advanced);
    }
}

