//! Resonance Audio Synchronization Protocol (RASP).
//!
//! Hardware-clocked, sample-indexed audio streaming and sub-millisecond multi-room
//! synchronization transport shared by local hardware DACs and `resonance-bridge` endpoints.
//!
//! ## Architecture
//! - **Raw monotonic clock**: Uses `CLOCK_MONOTONIC_RAW` on Linux (immune to NTP frequency
//!   slews) and hardware monotonic counters on macOS and Windows.
//! - **Binary UDP clock sync**: 48-byte 4-timestamp exchanges (`RCLK`) fed into a min-RTT-gated
//!   2-state Kalman filter tracking `[offset_ns, skew_ppm]` between server and endpoint.
//! - **Binary TCP audio & control stream**: Persistent `TCP_NODELAY` + DSCP EF connection
//!   carrying deferred `StreamReady` hardware negotiation, sample-indexed integer PCM frames,
//!   gapless track boundaries, elected Clock Master anchor broadcasts, and live acoustic
//!   telemetry (including VU/spectrum meters).

use resonance_core::{
    AudioMeterSnapshot, BitPerfectPcmFormat, PlaybackStatus, ResonanceError, Result, SignalPath,
};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Current RASP wire protocol version.
pub const RASP_PROTOCOL_VERSION: u8 = 1;

/// Default TCP port for RASP binary audio/control streaming on `resonance-bridge`.
/// Chosen to avoid conflicts with Server (8765), Bridge HTTP (8766), and Rooms (8767).
pub const DEFAULT_RASP_AUDIO_PORT: u16 = 8768;

/// Magic bytes identifying a binary RASP UDP clock sync packet.
pub const RASP_CLOCK_MAGIC: [u8; 4] = *b"RCLK";

/// Fixed wire size of a RASP UDP clock sync packet (bytes).
pub const RASP_CLOCK_PACKET_LEN: usize = 48;

/// Maximum permitted payload bytes for a single RASP TCP frame (4 MiB safety ceiling).
pub const RASP_MAX_FRAME_PAYLOAD: usize = 4 * 1024 * 1024;

/// DiffServ Expedited Forwarding (`DSCP EF = 46`, `TOS = 46 << 2 = 0xB8`) for audio QoS on Wi-Fi.
pub const RASP_DSCP_EF_TOS: u32 = 0xB8;

/// AudioChunk flag: this chunk begins a new gapless track in the continuous stream.
pub const CHUNK_FLAG_TRACK_BOUNDARY: u32 = 1 << 0;
/// AudioChunk flag: final audio chunk of the current stream (drain to EOF after playback).
pub const CHUNK_FLAG_END_OF_STREAM: u32 = 1 << 1;

/// Telemetry flag: current track reached end-of-stream cleanly at the DAC output.
pub const TELEMETRY_FLAG_TRACK_FINISHED: u8 = 1 << 0;
/// Telemetry flag: DAC hardware is actively clocking (silence pre-roll or audio).
pub const TELEMETRY_FLAG_DAC_CLOCKING: u8 = 1 << 1;
/// Telemetry flag: endpoint transitioned across a gapless track boundary at the DAC output.
pub const TELEMETRY_FLAG_GAPLESS_ADVANCED: u8 = 1 << 2;

// -----------------------------------------------------------------------------
// High-Resolution Raw Monotonic Clock (`CLOCK_MONOTONIC_RAW` on Linux)
// -----------------------------------------------------------------------------

/// Process-local 1-second offset so normalized timestamps are strictly positive and can safely
/// subtract small delays without underflow.
const RAW_CLOCK_ORIGIN_OFFSET_NS: u64 = 1_000_000_000;

#[cfg(target_os = "linux")]
#[repr(C)]
struct RawTimespec {
    tv_sec: i64,
    tv_nsec: i64,
}

#[cfg(target_os = "linux")]
unsafe extern "C" {
    fn clock_gettime(clk_id: i32, tp: *mut RawTimespec) -> i32;
}

#[cfg(target_os = "linux")]
fn read_os_monotonic_raw_ns() -> u128 {
    // Linux `CLOCK_MONOTONIC_RAW` = 4: hardware-backed oscillator unaffected by NTP slew.
    const CLOCK_MONOTONIC_RAW: i32 = 4;
    let mut ts = RawTimespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let rc = unsafe { clock_gettime(CLOCK_MONOTONIC_RAW, &mut ts) };
    if rc == 0 && ts.tv_sec >= 0 && ts.tv_nsec >= 0 {
        (ts.tv_sec as u128) * 1_000_000_000 + (ts.tv_nsec as u128)
    } else {
        static FALLBACK_EPOCH: OnceLock<Instant> = OnceLock::new();
        FALLBACK_EPOCH.get_or_init(Instant::now).elapsed().as_nanos()
    }
}

/// Return current monotonic raw nanoseconds normalized to process startup (+1 s offset).
///
/// On Linux this reads `CLOCK_MONOTONIC_RAW` directly so `systemd-timesyncd` or `chronyd`
/// frequency slews cannot perturb multi-room sync. On macOS (`mach_absolute_time`) and Windows
/// (`QueryPerformanceCounter`), `std::time::Instant` already uses a raw hardware monotonic counter.
pub fn raw_monotonic_ns() -> u64 {
    #[cfg(target_os = "linux")]
    {
        static BASE_NS: OnceLock<u128> = OnceLock::new();
        let now = read_os_monotonic_raw_ns();
        let base = *BASE_NS.get_or_init(|| now);
        now.saturating_sub(base)
            .saturating_add(RAW_CLOCK_ORIGIN_OFFSET_NS as u128) as u64
    }

    #[cfg(not(target_os = "linux"))]
    {
        static EPOCH: OnceLock<Instant> = OnceLock::new();
        let elapsed = EPOCH.get_or_init(Instant::now).elapsed().as_nanos();
        elapsed.saturating_add(RAW_CLOCK_ORIGIN_OFFSET_NS as u128) as u64
    }
}

/// Async sleep until [`raw_monotonic_ns`] reaches `target_ns` (coarse sleep then brief spin).
pub async fn sleep_until_raw_ns(target_ns: u64) {
    const SPIN_MARGIN_NS: u64 = 2_000_000;
    loop {
        let now = raw_monotonic_ns();
        if now >= target_ns {
            return;
        }
        let rem = target_ns - now;
        if rem > SPIN_MARGIN_NS {
            tokio::time::sleep(Duration::from_nanos(rem - SPIN_MARGIN_NS)).await;
        } else {
            while raw_monotonic_ns() < target_ns {
                std::hint::spin_loop();
            }
            return;
        }
    }
}

/// Apply low-latency socket options (`TCP_NODELAY` + best-effort DSCP EF QoS marking).
pub fn configure_rasp_tcp(stream: &tokio::net::TcpStream) {
    let _ = stream.set_nodelay(true);
    let sock = socket2::SockRef::from(stream);
    let _ = sock.set_tos(RASP_DSCP_EF_TOS);
}

/// Apply best-effort DSCP EF QoS marking on a RASP UDP clock socket.
pub fn configure_rasp_udp(socket: &tokio::net::UdpSocket) {
    let sock = socket2::SockRef::from(socket);
    let _ = sock.set_tos(RASP_DSCP_EF_TOS);
}

// -----------------------------------------------------------------------------
// Authentication Helpers (BLAKE3 Constant-Time Digest + Truncated UDP MAC)
// -----------------------------------------------------------------------------

/// Compute the 32-byte BLAKE3 auth digest sent in RASP `AuthHello`.
pub fn rasp_auth_digest(token: &str) -> [u8; 32] {
    *blake3::hash(token.trim().as_bytes()).as_bytes()
}

/// Constant-time verification of a client's 32-byte RASP auth digest against `expected_token`.
pub fn verify_rasp_auth_digest(expected_token: Option<&str>, provided: &[u8; 32]) -> bool {
    let Some(expected) = expected_token.map(str::trim).filter(|t| !t.is_empty()) else {
        return true;
    };
    let expected_hash = blake3::hash(expected.as_bytes());
    let provided_hash = blake3::Hash::from_bytes(*provided);
    expected_hash == provided_hash
}

/// Compute the 8-byte truncated keyed-BLAKE3 authentication tag for a 48-byte UDP clock packet.
pub fn rasp_clock_auth_tag(token: Option<&str>, prefix_40: &[u8; 40]) -> [u8; 8] {
    let Some(tok) = token.map(str::trim).filter(|t| !t.is_empty()) else {
        return [0u8; 8];
    };
    let key = *blake3::hash(tok.as_bytes()).as_bytes();
    let mac = blake3::keyed_hash(&key, prefix_40);
    let mut tag = [0u8; 8];
    tag.copy_from_slice(&mac.as_bytes()[..8]);
    tag
}

/// Constant-time verification of a UDP clock packet authentication tag.
pub fn verify_rasp_clock_auth_tag(
    expected_token: Option<&str>,
    prefix_40: &[u8; 40],
    provided_tag: &[u8; 8],
) -> bool {
    let Some(tok) = expected_token.map(str::trim).filter(|t| !t.is_empty()) else {
        return true;
    };
    let expected = rasp_clock_auth_tag(Some(tok), prefix_40);
    let mut diff = 0u8;
    for (a, b) in expected.iter().zip(provided_tag.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

// -----------------------------------------------------------------------------
// Binary UDP Clock Sync Packet (`RCLK`, 48 bytes fixed big-endian)
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RaspClockKind {
    Request = 1,
    Response = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RaspClockPacket {
    pub kind: RaspClockKind,
    pub seq: u32,
    pub flags: u32,
    pub t1_client_tx_ns: u64,
    pub t2_endpoint_rx_ns: u64,
    pub t3_endpoint_tx_ns: u64,
}

impl RaspClockPacket {
    pub fn request(seq: u32, t1_client_tx_ns: u64) -> Self {
        Self {
            kind: RaspClockKind::Request,
            seq,
            flags: 0,
            t1_client_tx_ns,
            t2_endpoint_rx_ns: 0,
            t3_endpoint_tx_ns: 0,
        }
    }

    pub fn encode(&self, auth_token: Option<&str>) -> [u8; RASP_CLOCK_PACKET_LEN] {
        let mut prefix = [0u8; 40];
        prefix[0..4].copy_from_slice(&RASP_CLOCK_MAGIC);
        prefix[4] = RASP_PROTOCOL_VERSION;
        prefix[5] = self.kind as u8;
        prefix[8..12].copy_from_slice(&self.seq.to_be_bytes());
        prefix[12..16].copy_from_slice(&self.flags.to_be_bytes());
        prefix[16..24].copy_from_slice(&self.t1_client_tx_ns.to_be_bytes());
        prefix[24..32].copy_from_slice(&self.t2_endpoint_rx_ns.to_be_bytes());
        prefix[32..40].copy_from_slice(&self.t3_endpoint_tx_ns.to_be_bytes());
        let tag = rasp_clock_auth_tag(auth_token, &prefix);

        let mut out = [0u8; RASP_CLOCK_PACKET_LEN];
        out[0..40].copy_from_slice(&prefix);
        out[40..48].copy_from_slice(&tag);
        out
    }

    pub fn decode(
        buf: &[u8],
        expected_auth_token: Option<&str>,
    ) -> std::result::Result<Self, &'static str> {
        if buf.len() < RASP_CLOCK_PACKET_LEN {
            return Err("truncated RASP clock packet");
        }
        if buf[0..4] != RASP_CLOCK_MAGIC {
            return Err("invalid RASP clock magic");
        }
        if buf[4] != RASP_PROTOCOL_VERSION {
            return Err("unsupported RASP clock version");
        }
        let kind = match buf[5] {
            1 => RaspClockKind::Request,
            2 => RaspClockKind::Response,
            _ => return Err("unknown RASP clock packet kind"),
        };
        let mut prefix = [0u8; 40];
        prefix.copy_from_slice(&buf[0..40]);
        let mut tag = [0u8; 8];
        tag.copy_from_slice(&buf[40..48]);
        if !verify_rasp_clock_auth_tag(expected_auth_token, &prefix, &tag) {
            return Err("invalid RASP clock authentication tag");
        }
        Ok(Self {
            kind,
            seq: u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]),
            flags: u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]),
            t1_client_tx_ns: u64::from_be_bytes([
                buf[16], buf[17], buf[18], buf[19], buf[20], buf[21], buf[22], buf[23],
            ]),
            t2_endpoint_rx_ns: u64::from_be_bytes([
                buf[24], buf[25], buf[26], buf[27], buf[28], buf[29], buf[30], buf[31],
            ]),
            t3_endpoint_tx_ns: u64::from_be_bytes([
                buf[32], buf[33], buf[34], buf[35], buf[36], buf[37], buf[38], buf[39],
            ]),
        })
    }
}

// -----------------------------------------------------------------------------
// Min-RTT-Gated 2-State Kalman Clock Discipline (`[offset_ns, skew_ppm]`)
// -----------------------------------------------------------------------------

const MAX_RASP_SKEW_PPM: f64 = 250.0;
const RTT_HISTORY_CAP: usize = 16;
const JUMP_RESET_THRESHOLD_NS: f64 = 50_000_000.0; // 50 ms

/// Outcome of feeding a 4-timestamp UDP clock sample into [`RaspClockDiscipline`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockSampleOutcome {
    Accepted,
    RejectedRttOutlier,
    RejectedInvalid,
}

/// Disciplines the bidirectional mapping between the server's `raw_monotonic_ns()` clock and
/// a remote `resonance-bridge` endpoint's `raw_monotonic_ns()` clock using 4-timestamp UDP
/// exchanges, a minimum-RTT spike gate, and a 2-state Kalman filter `[offset_ns, skew_ppm]`.
#[derive(Debug, Clone)]
pub struct RaspClockDiscipline {
    initialized: bool,
    last_server_ns: f64,
    /// Estimated `endpoint_raw_ns - server_raw_ns` at `last_server_ns` (nanoseconds).
    offset_ns: f64,
    /// Estimated relative frequency skew `(f_endpoint - f_server) / f_server` in ppm.
    skew_ppm: f64,
    /// 2x2 error covariance matrix for `[offset_ns, skew_ppm]`.
    p: [[f64; 2]; 2],
    recent_rtts_ns: VecDeque<u64>,
    accepted_samples: u64,
    pending_jump_count: u8,
    last_sync_ns: Option<u64>,
}

impl RaspClockDiscipline {
    pub fn new() -> Self {
        Self {
            initialized: false,
            last_server_ns: 0.0,
            offset_ns: 0.0,
            skew_ppm: 0.0,
            p: [[1e12, 0.0], [0.0, 2500.0]],
            recent_rtts_ns: VecDeque::with_capacity(RTT_HISTORY_CAP),
            accepted_samples: 0,
            pending_jump_count: 0,
            last_sync_ns: None,
        }
    }

    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    pub fn is_locked(&self) -> bool {
        self.initialized && self.accepted_samples >= 3
    }

    pub fn accepted_samples(&self) -> u64 {
        self.accepted_samples
    }

    pub fn skew_ppm(&self) -> f64 {
        self.skew_ppm
    }

    pub fn min_rtt_ns(&self) -> Option<u64> {
        self.recent_rtts_ns.iter().copied().min()
    }

    pub fn min_rtt_us(&self) -> Option<u64> {
        self.min_rtt_ns().map(|ns| ns / 1_000)
    }

    /// Estimated 1-sigma offset uncertainty in microseconds.
    pub fn uncertainty_us(&self) -> f64 {
        if !self.initialized {
            return f64::INFINITY;
        }
        self.p[0][0].max(0.0).sqrt() / 1_000.0
    }

    pub fn needs_refresh(&self, interval: Duration, now_server_ns: u64) -> bool {
        match self.last_sync_ns {
            None => true,
            Some(prev) => now_server_ns.saturating_sub(prev) >= interval.as_nanos() as u64,
        }
    }

    /// Observe a 4-timestamp NTP/PTP exchange:
    /// - `t1_ns`: server TX `raw_monotonic_ns()`
    /// - `t2_ns`: endpoint RX `raw_monotonic_ns()`
    /// - `t3_ns`: endpoint TX `raw_monotonic_ns()`
    /// - `t4_ns`: server RX `raw_monotonic_ns()`
    pub fn observe_exchange(
        &mut self,
        t1_ns: u64,
        t2_ns: u64,
        t3_ns: u64,
        t4_ns: u64,
    ) -> ClockSampleOutcome {
        if t4_ns < t1_ns || t3_ns < t2_ns {
            return ClockSampleOutcome::RejectedInvalid;
        }
        let server_span = t4_ns - t1_ns;
        let endpoint_proc = t3_ns - t2_ns;
        let rtt_ns = server_span.saturating_sub(endpoint_proc);
        if rtt_ns > 500_000_000 {
            return ClockSampleOutcome::RejectedRttOutlier;
        }

        // Min-RTT spike gate rejects asymmetric Wi-Fi queueing spikes before updating state.
        if let Some(min_rtt) = self.min_rtt_ns()
            && self.recent_rtts_ns.len() >= 3
        {
            let allowed = min_rtt
                .saturating_add((min_rtt / 2).max(1_500_000))
                .min(25_000_000 + min_rtt);
            if rtt_ns > allowed {
                return ClockSampleOutcome::RejectedRttOutlier;
            }
        }

        if self.recent_rtts_ns.len() >= RTT_HISTORY_CAP {
            self.recent_rtts_ns.pop_front();
        }
        self.recent_rtts_ns.push_back(rtt_ns);

        let mid_server_ns = (t1_ns as f64 + t4_ns as f64) * 0.5;
        let mid_endpoint_ns = (t2_ns as f64 + t3_ns as f64) * 0.5;
        let measured_offset_ns = mid_endpoint_ns - mid_server_ns;

        let half_rtt_ns = (rtt_ns as f64 * 0.5).max(50_000.0);
        let r_meas = half_rtt_ns * half_rtt_ns;

        if !self.initialized {
            self.initialized = true;
            self.last_server_ns = mid_server_ns;
            self.offset_ns = measured_offset_ns;
            self.skew_ppm = 0.0;
            self.p = [[r_meas.max(250_000.0 * 250_000.0), 0.0], [0.0, 2500.0]];
            self.accepted_samples = 1;
            self.pending_jump_count = 0;
            self.last_sync_ns = Some(t4_ns);
            return ClockSampleOutcome::Accepted;
        }

        let dt_s = ((mid_server_ns - self.last_server_ns) * 1e-9).max(0.0);
        // State transition: offset(k) = offset(k-1) + skew_ppm * 1_000 * dt_s
        // (1 ppm * 1 s = 1,000 ns)
        let f01 = dt_s * 1_000.0;
        let pred_offset = self.offset_ns + self.skew_ppm * f01;
        let pred_skew = self.skew_ppm;

        let innovation = measured_offset_ns - pred_offset;
        if innovation.abs() > JUMP_RESET_THRESHOLD_NS {
            self.pending_jump_count = self.pending_jump_count.saturating_add(1);
            if self.pending_jump_count >= 2 {
                self.last_server_ns = mid_server_ns;
                self.offset_ns = measured_offset_ns;
                self.skew_ppm = 0.0;
                self.p = [[r_meas.max(250_000.0 * 250_000.0), 0.0], [0.0, 2500.0]];
                self.pending_jump_count = 0;
                self.accepted_samples = 1;
                self.last_sync_ns = Some(t4_ns);
                return ClockSampleOutcome::Accepted;
            }
            return ClockSampleOutcome::RejectedRttOutlier;
        }
        self.pending_jump_count = 0;

        // Predict covariance P = F P F^T + Q
        let q_offset = (4_000.0 * 4_000.0) * dt_s.max(1e-3);
        let q_skew = (0.05 * 0.05) * dt_s.max(1e-3);

        let p00 = self.p[0][0] + 2.0 * f01 * self.p[0][1] + f01 * f01 * self.p[1][1] + q_offset;
        let p01 = self.p[0][1] + f01 * self.p[1][1];
        let p11 = self.p[1][1] + q_skew;

        let s = (p00 + r_meas).max(1.0);
        let k0 = p00 / s;
        let k1 = p01 / s;

        self.offset_ns = pred_offset + k0 * innovation;
        self.skew_ppm = (pred_skew + k1 * innovation).clamp(-MAX_RASP_SKEW_PPM, MAX_RASP_SKEW_PPM);

        self.p[0][0] = ((1.0 - k0) * p00).max(100.0);
        self.p[0][1] = (1.0 - k0) * p01;
        self.p[1][0] = self.p[0][1];
        self.p[1][1] = (p11 - k1 * p01).max(1e-4);

        self.last_server_ns = mid_server_ns;
        self.accepted_samples = self.accepted_samples.saturating_add(1);
        self.last_sync_ns = Some(t4_ns);
        ClockSampleOutcome::Accepted
    }

    /// Translate a server `raw_monotonic_ns()` timestamp to the endpoint's `raw_monotonic_ns()`.
    pub fn server_ns_to_endpoint_ns(&self, server_ns: u64) -> Option<u64> {
        if !self.initialized {
            return None;
        }
        let dt_s = (server_ns as f64 - self.last_server_ns) * 1e-9;
        let est = server_ns as f64 + self.offset_ns + self.skew_ppm * 1_000.0 * dt_s;
        if !est.is_finite() || est < 0.0 {
            return None;
        }
        Some(est.round() as u64)
    }

    /// Translate an endpoint `raw_monotonic_ns()` timestamp back to the server's `raw_monotonic_ns()`.
    pub fn endpoint_ns_to_server_ns(&self, endpoint_ns: u64) -> Option<u64> {
        if !self.initialized {
            return None;
        }
        let scale = 1.0 + self.skew_ppm * 1e-6;
        let last_endpoint_ns = self.last_server_ns + self.offset_ns;
        let dt_endpoint_ns = endpoint_ns as f64 - last_endpoint_ns;
        let est = self.last_server_ns + dt_endpoint_ns / scale;
        if !est.is_finite() || est < 0.0 {
            return None;
        }
        Some(est.round() as u64)
    }
}

impl Default for RaspClockDiscipline {
    fn default() -> Self {
        Self::new()
    }
}

// -----------------------------------------------------------------------------
// Binary TCP Audio & Control Stream Framing (`RaspFrame`)
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum RaspRole {
    /// Solo playback: DAC crystal is sole clock, zero drift modification, bit-perfect.
    SoloMaster = 0,
    /// Multi-room Clock Master: DAC crystal anchors the group, untouched bit-perfect.
    GroupMaster = 1,
    /// Multi-room Synced Follower: tracks Clock Master anchors via local continuous PLL.
    GroupFollower = 2,
}

impl RaspRole {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::SoloMaster),
            1 => Some(Self::GroupMaster),
            2 => Some(Self::GroupFollower),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum RaspDriftMode {
    /// No drift compensation (mandatory for SoloMaster and GroupMaster).
    None = 0,
    /// Smooth fractional cubic-Hermite variable-rate resampling (±300 ppm clamp, <0.2 ms lock).
    MicroAsrc = 1,
    /// Zero-crossing integer-frame slip when error exceeds ±0.5 ms (no resampling).
    SparseZeroCrossSlip = 2,
}

impl RaspDriftMode {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::None),
            1 => Some(Self::MicroAsrc),
            2 => Some(Self::SparseZeroCrossSlip),
            _ => None,
        }
    }
}

/// Wire encoding for [`BitPerfectPcmFormat`].
pub fn pcm_format_to_wire(fmt: BitPerfectPcmFormat) -> u8 {
    match fmt {
        BitPerfectPcmFormat::S16Le => 1,
        BitPerfectPcmFormat::S24_3Le => 2,
        BitPerfectPcmFormat::S24In32LowLe => 3,
        BitPerfectPcmFormat::S24In32HighLe => 4,
        BitPerfectPcmFormat::S32Le => 5,
    }
}

pub fn pcm_format_from_wire(v: u8) -> Option<BitPerfectPcmFormat> {
    match v {
        1 => Some(BitPerfectPcmFormat::S16Le),
        2 => Some(BitPerfectPcmFormat::S24_3Le),
        3 => Some(BitPerfectPcmFormat::S24In32LowLe),
        4 => Some(BitPerfectPcmFormat::S24In32HighLe),
        5 => Some(BitPerfectPcmFormat::S32Le),
        _ => None,
    }
}

fn playback_status_to_wire(s: PlaybackStatus) -> u8 {
    match s {
        PlaybackStatus::Stopped => 0,
        PlaybackStatus::Playing => 1,
        PlaybackStatus::Paused => 2,
        PlaybackStatus::Buffering => 3,
        PlaybackStatus::Error => 4,
    }
}

fn playback_status_from_wire(v: u8) -> PlaybackStatus {
    match v {
        1 => PlaybackStatus::Playing,
        2 => PlaybackStatus::Paused,
        3 => PlaybackStatus::Buffering,
        4 => PlaybackStatus::Error,
        _ => PlaybackStatus::Stopped,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RaspRemoteDescriptor {
    pub host: String,
    pub clock_port: u16,
    pub audio_port: u16,
    pub remote_device_id: String,
    pub auth_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RaspAuthHello {
    pub protocol_version: u8,
    pub device_id: String,
    pub session_id: u64,
    pub auth_digest: [u8; 32],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RaspAuthAck {
    pub ok: bool,
    pub error: Option<String>,
    pub endpoint_raw_ns: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RaspStreamSetup {
    pub stream_id: u32,
    pub sample_rate: u32,
    pub bit_depth: u8,
    pub channels: u8,
    pub wire_pcm_format: BitPerfectPcmFormat,
    pub role: RaspRole,
    pub drift_mode: RaspDriftMode,
    pub require_exclusive: bool,
    pub forbid_software_volume: bool,
    pub source_codec: resonance_core::AudioCodec,
    pub track_title: String,
    pub duration_ms: u64,
    pub static_offset_ns: i64,
    #[serde(default)]
    pub upstream_stages: Vec<resonance_core::SignalPathStage>,
}

/// Deferred readiness acknowledgement sent only AFTER the endpoint opens the hardware DAC,
/// locks its sample rate, starts DMA clocking digital silence, and reads live hardware delay.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RaspStreamReady {
    pub stream_id: u32,
    pub ok: bool,
    pub bit_perfect_blocked: bool,
    pub error: Option<String>,
    pub negotiated_format: Option<BitPerfectPcmFormat>,
    pub exclusive: bool,
    pub unity_volume: bool,
    pub hw_delay_ns: u64,
    pub endpoint_raw_ns: u64,
    pub signal_path: Option<SignalPath>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum RaspControlCmd {
    Pause {
        stream_id: u32,
    },
    ResumeAt {
        stream_id: u32,
        sample_index: u64,
        start_endpoint_ns: u64,
        static_offset_ns: i64,
    },
    Flush {
        stream_id: u32,
        new_sample_index: u64,
    },
    UpdateOffset {
        stream_id: u32,
        static_offset_ns: i64,
    },
    TrackTransition {
        stream_id: u32,
        sample_index: u64,
        track_title: String,
        duration_ms: u64,
    },
    StopAndRelease {
        stream_id: u32,
    },
}

#[derive(Debug, Clone)]
pub struct RaspAudioChunk {
    pub stream_id: u32,
    pub sample_index: u64,
    pub frame_count: u32,
    pub flags: u32,
    pub pcm_bytes: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RaspStartAt {
    pub stream_id: u32,
    pub start_sample_index: u64,
    pub start_endpoint_ns: u64,
    pub static_offset_ns: i64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RaspClockAnchor {
    pub stream_id: u32,
    pub anchor_endpoint_ns: u64,
    pub anchor_sample_index: u64,
    pub master_skew_ppm: f64,
    pub static_offset_ns: i64,
}

#[derive(Debug, Clone)]
pub struct RaspEndpointTelemetry {
    pub stream_id: u32,
    pub endpoint_raw_ns: u64,
    pub played_sample_index: u64,
    pub written_sample_index: u64,
    pub hw_delay_ns: u64,
    pub buffered_frames: u32,
    pub drift_ms: f32,
    pub active_ppm: f32,
    pub status: PlaybackStatus,
    pub flags: u8,
    pub meters: AudioMeterSnapshot,
}

#[derive(Debug, Clone)]
pub enum RaspFrame {
    AuthHello(RaspAuthHello),
    AuthAck(RaspAuthAck),
    StreamSetup(RaspStreamSetup),
    StreamReady(RaspStreamReady),
    AudioChunk(RaspAudioChunk),
    StartAt(RaspStartAt),
    ClockAnchor(RaspClockAnchor),
    Telemetry(RaspEndpointTelemetry),
    Control(RaspControlCmd),
}

const KIND_AUTH_HELLO: u8 = 0x01;
const KIND_AUTH_ACK: u8 = 0x02;
const KIND_STREAM_SETUP: u8 = 0x03;
const KIND_STREAM_READY: u8 = 0x04;
const KIND_AUDIO_CHUNK: u8 = 0x05;
const KIND_START_AT: u8 = 0x06;
const KIND_CLOCK_ANCHOR: u8 = 0x07;
const KIND_TELEMETRY: u8 = 0x08;
const KIND_CONTROL: u8 = 0x09;

const AUDIO_CHUNK_HEADER_LEN: usize = 20;
const START_AT_PAYLOAD_LEN: usize = 28;
const CLOCK_ANCHOR_PAYLOAD_LEN: usize = 36;
const TELEMETRY_PAYLOAD_LEN: usize = 194;

fn quantize_unit_band(v: f32) -> u8 {
    let clamped = if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    };
    (clamped * 255.0).round() as u8
}

fn dequantize_unit_band(q: u8) -> f32 {
    q as f32 / 255.0
}

fn quantize_wave_sample(v: f32) -> u8 {
    let clamped = if v.is_finite() {
        v.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    ((clamped * 127.0).round() as i8) as u8
}

fn dequantize_wave_sample(b: u8) -> f32 {
    (b as i8) as f32 / 127.0
}

/// Write a length-prefixed RASP frame to an async writer.
pub async fn write_rasp_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &RaspFrame,
) -> Result<()> {
    match frame {
        RaspFrame::AudioChunk(c) => {
            let payload_len = AUDIO_CHUNK_HEADER_LEN + c.pcm_bytes.len();
            if payload_len > RASP_MAX_FRAME_PAYLOAD {
                return Err(ResonanceError::Protocol {
                    protocol: "RASP".into(),
                    message: format!("AudioChunk payload {payload_len} exceeds max frame size"),
                });
            }
            let mut hdr = [0u8; 8 + AUDIO_CHUNK_HEADER_LEN];
            hdr[0] = KIND_AUDIO_CHUNK;
            hdr[4..8].copy_from_slice(&(payload_len as u32).to_be_bytes());
            hdr[8..12].copy_from_slice(&c.stream_id.to_be_bytes());
            hdr[12..20].copy_from_slice(&c.sample_index.to_be_bytes());
            hdr[20..24].copy_from_slice(&c.frame_count.to_be_bytes());
            hdr[24..28].copy_from_slice(&c.flags.to_be_bytes());
            writer
                .write_all(&hdr)
                .await
                .map_err(|e| ResonanceError::Network(format!("RASP write header failed: {e}")))?;
            writer
                .write_all(&c.pcm_bytes)
                .await
                .map_err(|e| ResonanceError::Network(format!("RASP write pcm failed: {e}")))?;
            Ok(())
        }
        RaspFrame::StartAt(s) => {
            let mut buf = [0u8; 8 + START_AT_PAYLOAD_LEN];
            buf[0] = KIND_START_AT;
            buf[4..8].copy_from_slice(&(START_AT_PAYLOAD_LEN as u32).to_be_bytes());
            buf[8..12].copy_from_slice(&s.stream_id.to_be_bytes());
            buf[12..20].copy_from_slice(&s.start_sample_index.to_be_bytes());
            buf[20..28].copy_from_slice(&s.start_endpoint_ns.to_be_bytes());
            buf[28..36].copy_from_slice(&s.static_offset_ns.to_be_bytes());
            writer
                .write_all(&buf)
                .await
                .map_err(|e| ResonanceError::Network(format!("RASP write StartAt failed: {e}")))?;
            Ok(())
        }
        RaspFrame::ClockAnchor(a) => {
            let mut buf = [0u8; 8 + CLOCK_ANCHOR_PAYLOAD_LEN];
            buf[0] = KIND_CLOCK_ANCHOR;
            buf[4..8].copy_from_slice(&(CLOCK_ANCHOR_PAYLOAD_LEN as u32).to_be_bytes());
            buf[8..12].copy_from_slice(&a.stream_id.to_be_bytes());
            buf[12..20].copy_from_slice(&a.anchor_endpoint_ns.to_be_bytes());
            buf[20..28].copy_from_slice(&a.anchor_sample_index.to_be_bytes());
            buf[28..36].copy_from_slice(&a.master_skew_ppm.to_bits().to_be_bytes());
            buf[36..44].copy_from_slice(&a.static_offset_ns.to_be_bytes());
            writer
                .write_all(&buf)
                .await
                .map_err(|e| ResonanceError::Network(format!("RASP write ClockAnchor failed: {e}")))?;
            Ok(())
        }
        RaspFrame::Telemetry(t) => {
            let mut buf = [0u8; 8 + TELEMETRY_PAYLOAD_LEN];
            buf[0] = KIND_TELEMETRY;
            buf[4..8].copy_from_slice(&(TELEMETRY_PAYLOAD_LEN as u32).to_be_bytes());
            buf[8..12].copy_from_slice(&t.stream_id.to_be_bytes());
            buf[12..20].copy_from_slice(&t.endpoint_raw_ns.to_be_bytes());
            buf[20..28].copy_from_slice(&t.played_sample_index.to_be_bytes());
            buf[28..36].copy_from_slice(&t.written_sample_index.to_be_bytes());
            buf[36..44].copy_from_slice(&t.hw_delay_ns.to_be_bytes());
            buf[44..48].copy_from_slice(&t.buffered_frames.to_be_bytes());
            buf[48..52].copy_from_slice(&t.drift_ms.to_bits().to_be_bytes());
            buf[52..56].copy_from_slice(&t.active_ppm.to_bits().to_be_bytes());
            buf[56] = playback_status_to_wire(t.status);
            buf[57] = t.flags;
            buf[58..62].copy_from_slice(&t.meters.left_rms_db.to_bits().to_be_bytes());
            buf[62..66].copy_from_slice(&t.meters.right_rms_db.to_bits().to_be_bytes());
            buf[66..70].copy_from_slice(&t.meters.left_peak_db.to_bits().to_be_bytes());
            buf[70..74].copy_from_slice(&t.meters.right_peak_db.to_bits().to_be_bytes());
            buf[74..78].copy_from_slice(&t.meters.left_peak_hold_db.to_bits().to_be_bytes());
            buf[78..82].copy_from_slice(&t.meters.right_peak_hold_db.to_bits().to_be_bytes());
            for (i, slot) in buf[82..106].iter_mut().enumerate() {
                let v = t.meters.spectrum_bands.get(i).copied().unwrap_or(0.0);
                *slot = quantize_unit_band(v);
            }
            for (i, slot) in buf[106..154].iter_mut().enumerate() {
                let v = t.meters.waveform_left.get(i).copied().unwrap_or(0.0);
                *slot = quantize_wave_sample(v);
            }
            for (i, slot) in buf[154..202].iter_mut().enumerate() {
                let v = t.meters.waveform_right.get(i).copied().unwrap_or(0.0);
                *slot = quantize_wave_sample(v);
            }
            writer
                .write_all(&buf)
                .await
                .map_err(|e| ResonanceError::Network(format!("RASP write Telemetry failed: {e}")))?;
            Ok(())
        }
        RaspFrame::AuthHello(v) => write_json_frame(writer, KIND_AUTH_HELLO, v).await,
        RaspFrame::AuthAck(v) => write_json_frame(writer, KIND_AUTH_ACK, v).await,
        RaspFrame::StreamSetup(v) => write_json_frame(writer, KIND_STREAM_SETUP, v).await,
        RaspFrame::StreamReady(v) => write_json_frame(writer, KIND_STREAM_READY, v).await,
        RaspFrame::Control(v) => write_json_frame(writer, KIND_CONTROL, v).await,
    }
}

async fn write_json_frame<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    kind: u8,
    val: &T,
) -> Result<()> {
    let body = serde_json::to_vec(val).map_err(|e| ResonanceError::Protocol {
        protocol: "RASP".into(),
        message: format!("serialize frame 0x{kind:02x}: {e}"),
    })?;
    if body.len() > RASP_MAX_FRAME_PAYLOAD {
        return Err(ResonanceError::Protocol {
            protocol: "RASP".into(),
            message: format!("frame 0x{kind:02x} exceeds max size"),
        });
    }
    let mut hdr = [0u8; 8];
    hdr[0] = kind;
    hdr[4..8].copy_from_slice(&(body.len() as u32).to_be_bytes());
    writer
        .write_all(&hdr)
        .await
        .map_err(|e| ResonanceError::Network(format!("RASP write header failed: {e}")))?;
    writer
        .write_all(&body)
        .await
        .map_err(|e| ResonanceError::Network(format!("RASP write body failed: {e}")))?;
    writer
        .flush()
        .await
        .map_err(|e| ResonanceError::Network(format!("RASP flush failed: {e}")))?;
    Ok(())
}

/// Read the next RASP frame from an async reader, returning `Ok(None)` on clean EOF.
pub async fn read_rasp_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Option<RaspFrame>> {
    let mut hdr = [0u8; 8];
    match reader.read_exact(&mut hdr).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => {
            return Err(ResonanceError::Network(format!(
                "RASP read header failed: {e}"
            )));
        }
    }
    let kind = hdr[0];
    let payload_len = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
    if payload_len > RASP_MAX_FRAME_PAYLOAD {
        return Err(ResonanceError::Protocol {
            protocol: "RASP".into(),
            message: format!("RASP frame payload {payload_len} exceeds limit"),
        });
    }
    let mut body = vec![0u8; payload_len];
    reader
        .read_exact(&mut body)
        .await
        .map_err(|e| ResonanceError::Network(format!("RASP read body failed: {e}")))?;

    let frame = match kind {
        KIND_AUTH_HELLO => RaspFrame::AuthHello(decode_json_frame(&body, "AuthHello")?),
        KIND_AUTH_ACK => RaspFrame::AuthAck(decode_json_frame(&body, "AuthAck")?),
        KIND_STREAM_SETUP => RaspFrame::StreamSetup(decode_json_frame(&body, "StreamSetup")?),
        KIND_STREAM_READY => RaspFrame::StreamReady(decode_json_frame(&body, "StreamReady")?),
        KIND_CONTROL => RaspFrame::Control(decode_json_frame(&body, "Control")?),
        KIND_AUDIO_CHUNK => {
            if body.len() < AUDIO_CHUNK_HEADER_LEN {
                return Err(ResonanceError::Protocol {
                    protocol: "RASP".into(),
                    message: "truncated AudioChunk frame".into(),
                });
            }
            let stream_id = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
            let sample_index = u64::from_be_bytes([
                body[4], body[5], body[6], body[7], body[8], body[9], body[10], body[11],
            ]);
            let frame_count = u32::from_be_bytes([body[12], body[13], body[14], body[15]]);
            let flags = u32::from_be_bytes([body[16], body[17], body[18], body[19]]);
            let pcm_bytes = body[AUDIO_CHUNK_HEADER_LEN..].to_vec();
            RaspFrame::AudioChunk(RaspAudioChunk {
                stream_id,
                sample_index,
                frame_count,
                flags,
                pcm_bytes,
            })
        }
        KIND_START_AT => {
            if body.len() != START_AT_PAYLOAD_LEN {
                return Err(ResonanceError::Protocol {
                    protocol: "RASP".into(),
                    message: "invalid StartAt frame length".into(),
                });
            }
            RaspFrame::StartAt(RaspStartAt {
                stream_id: u32::from_be_bytes([body[0], body[1], body[2], body[3]]),
                start_sample_index: u64::from_be_bytes([
                    body[4], body[5], body[6], body[7], body[8], body[9], body[10], body[11],
                ]),
                start_endpoint_ns: u64::from_be_bytes([
                    body[12], body[13], body[14], body[15], body[16], body[17], body[18], body[19],
                ]),
                static_offset_ns: i64::from_be_bytes([
                    body[20], body[21], body[22], body[23], body[24], body[25], body[26], body[27],
                ]),
            })
        }
        KIND_CLOCK_ANCHOR => {
            if body.len() != CLOCK_ANCHOR_PAYLOAD_LEN {
                return Err(ResonanceError::Protocol {
                    protocol: "RASP".into(),
                    message: "invalid ClockAnchor frame length".into(),
                });
            }
            RaspFrame::ClockAnchor(RaspClockAnchor {
                stream_id: u32::from_be_bytes([body[0], body[1], body[2], body[3]]),
                anchor_endpoint_ns: u64::from_be_bytes([
                    body[4], body[5], body[6], body[7], body[8], body[9], body[10], body[11],
                ]),
                anchor_sample_index: u64::from_be_bytes([
                    body[12], body[13], body[14], body[15], body[16], body[17], body[18], body[19],
                ]),
                master_skew_ppm: f64::from_bits(u64::from_be_bytes([
                    body[20], body[21], body[22], body[23], body[24], body[25], body[26], body[27],
                ])),
                static_offset_ns: i64::from_be_bytes([
                    body[28], body[29], body[30], body[31], body[32], body[33], body[34], body[35],
                ]),
            })
        }
        KIND_TELEMETRY => {
            if body.len() != TELEMETRY_PAYLOAD_LEN {
                return Err(ResonanceError::Protocol {
                    protocol: "RASP".into(),
                    message: "invalid Telemetry frame length".into(),
                });
            }
            let stream_id = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
            let endpoint_raw_ns = u64::from_be_bytes([
                body[4], body[5], body[6], body[7], body[8], body[9], body[10], body[11],
            ]);
            let played_sample_index = u64::from_be_bytes([
                body[12], body[13], body[14], body[15], body[16], body[17], body[18], body[19],
            ]);
            let written_sample_index = u64::from_be_bytes([
                body[20], body[21], body[22], body[23], body[24], body[25], body[26], body[27],
            ]);
            let hw_delay_ns = u64::from_be_bytes([
                body[28], body[29], body[30], body[31], body[32], body[33], body[34], body[35],
            ]);
            let buffered_frames = u32::from_be_bytes([body[36], body[37], body[38], body[39]]);
            let drift_ms = f32::from_bits(u32::from_be_bytes([body[40], body[41], body[42], body[43]]));
            let active_ppm = f32::from_bits(u32::from_be_bytes([body[44], body[45], body[46], body[47]]));
            let status = playback_status_from_wire(body[48]);
            let flags = body[49];
            let left_rms_db = f32::from_bits(u32::from_be_bytes([body[50], body[51], body[52], body[53]]));
            let right_rms_db = f32::from_bits(u32::from_be_bytes([body[54], body[55], body[56], body[57]]));
            let left_peak_db = f32::from_bits(u32::from_be_bytes([body[58], body[59], body[60], body[61]]));
            let right_peak_db = f32::from_bits(u32::from_be_bytes([body[62], body[63], body[64], body[65]]));
            let left_peak_hold_db =
                f32::from_bits(u32::from_be_bytes([body[66], body[67], body[68], body[69]]));
            let right_peak_hold_db =
                f32::from_bits(u32::from_be_bytes([body[70], body[71], body[72], body[73]]));
            let spectrum_bands: Vec<f32> = body[74..98]
                .iter()
                .map(|&b| dequantize_unit_band(b))
                .collect();
            let waveform_left: Vec<f32> = body[98..146]
                .iter()
                .map(|&b| dequantize_wave_sample(b))
                .collect();
            let waveform_right: Vec<f32> = body[146..194]
                .iter()
                .map(|&b| dequantize_wave_sample(b))
                .collect();
            let meters = AudioMeterSnapshot {
                left_rms_db,
                right_rms_db,
                left_peak_db,
                right_peak_db,
                left_peak_hold_db,
                right_peak_hold_db,
                spectrum_bands,
                waveform_left,
                waveform_right,
                live_hardware_tap: true,
            };
            RaspFrame::Telemetry(RaspEndpointTelemetry {
                stream_id,
                endpoint_raw_ns,
                played_sample_index,
                written_sample_index,
                hw_delay_ns,
                buffered_frames,
                drift_ms,
                active_ppm,
                status,
                flags,
                meters,
            })
        }
        other => {
            return Err(ResonanceError::Protocol {
                protocol: "RASP".into(),
                message: format!("unknown RASP frame kind 0x{other:02x}"),
            });
        }
    };
    Ok(Some(frame))
}

fn decode_json_frame<T: for<'de> Deserialize<'de>>(body: &[u8], label: &str) -> Result<T> {
    serde_json::from_slice(body).map_err(|e| ResonanceError::Protocol {
        protocol: "RASP".into(),
        message: format!("decode {label}: {e}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_raw_monotonic_ns_is_monotonic_and_positive() {
        let a = raw_monotonic_ns();
        std::thread::sleep(Duration::from_millis(2));
        let b = raw_monotonic_ns();
        assert!(a >= RAW_CLOCK_ORIGIN_OFFSET_NS);
        assert!(b > a);
        assert!(b - a >= 1_500_000);
    }

    #[test]
    fn test_rasp_clock_packet_roundtrip_and_auth() {
        let pkt = RaspClockPacket {
            kind: RaspClockKind::Response,
            seq: 42,
            flags: 3,
            t1_client_tx_ns: 1_000_000_000,
            t2_endpoint_rx_ns: 5_000_250_000,
            t3_endpoint_tx_ns: 5_000_275_000,
        };
        let wire = pkt.encode(Some("super-secret"));
        assert_eq!(wire.len(), RASP_CLOCK_PACKET_LEN);
        assert_eq!(
            RaspClockPacket::decode(&wire, Some("super-secret")).unwrap(),
            pkt
        );
        assert!(RaspClockPacket::decode(&wire, Some("wrong-secret")).is_err());
        let mut tampered = wire;
        tampered[20] ^= 0x01;
        assert!(RaspClockPacket::decode(&tampered, Some("super-secret")).is_err());
    }

    #[test]
    fn test_rasp_clock_discipline_converges_offset_skew_and_rejects_wifi_spikes() {
        let mut disc = RaspClockDiscipline::new();
        let true_offset_ns: f64 = 12_345_678_900.0;
        let true_skew_ppm: f64 = -42.5;
        let base_t = 10_000_000_000u64;

        for i in 0..40u64 {
            let t1 = base_t + i * 500_000_000; // 0.5 s spacing over 20 s
            let rtt = if i == 12 || i == 25 {
                45_000_000 // 45 ms asymmetric Wi-Fi bufferbloat spike
            } else {
                400_000 // 0.4 ms LAN RTT
            };
            let forward_delay = if i == 12 || i == 25 { 44_000_000 } else { 200_000 };
            let t4 = t1 + rtt;
            let ep_at_t1 =
                t1 as f64 + true_offset_ns + true_skew_ppm * 1_000.0 * ((t1 - base_t) as f64 * 1e-9);
            let t2 = (ep_at_t1 + forward_delay as f64).round() as u64;
            let t3 = t2 + 20_000;
            let outcome = disc.observe_exchange(t1, t2, t3, t4);
            if i == 12 || i == 25 {
                assert_eq!(outcome, ClockSampleOutcome::RejectedRttOutlier);
            } else {
                assert_eq!(outcome, ClockSampleOutcome::Accepted);
            }
        }

        assert!(disc.is_locked());
        assert!(
            (disc.skew_ppm() - true_skew_ppm).abs() < 2.0,
            "expected skew near {true_skew_ppm} ppm, got {:.2} ppm",
            disc.skew_ppm()
        );
        let probe_server = base_t + 30_000_000_000;
        let expected_ep = probe_server as f64
            + true_offset_ns
            + true_skew_ppm * 1_000.0 * 30.0;
        let mapped = disc.server_ns_to_endpoint_ns(probe_server).unwrap() as f64;
        assert!(
            (mapped - expected_ep).abs() < 150_000.0,
            "mapped endpoint timestamp error {:.1} us exceeds 150 us",
            (mapped - expected_ep).abs() / 1_000.0
        );
        let roundtrip_server = disc
            .endpoint_ns_to_server_ns(mapped.round() as u64)
            .unwrap();
        assert!(roundtrip_server.abs_diff(probe_server) < 5_000);
    }

    #[tokio::test]
    async fn test_rasp_binary_frames_roundtrip() {
        let mut buf = Vec::new();
        let frames = vec![
            RaspFrame::AuthHello(RaspAuthHello {
                protocol_version: RASP_PROTOCOL_VERSION,
                device_id: "alsa-hw-1,0".into(),
                session_id: 99,
                auth_digest: rasp_auth_digest("tok"),
            }),
            RaspFrame::AudioChunk(RaspAudioChunk {
                stream_id: 7,
                sample_index: 44_100,
                frame_count: 512,
                flags: CHUNK_FLAG_TRACK_BOUNDARY,
                pcm_bytes: vec![1, 2, 3, 4, 5, 6, 7, 8],
            }),
            RaspFrame::StartAt(RaspStartAt {
                stream_id: 7,
                start_sample_index: 0,
                start_endpoint_ns: 9_876_543_210,
                static_offset_ns: -12_000_000,
            }),
            RaspFrame::ClockAnchor(RaspClockAnchor {
                stream_id: 7,
                anchor_endpoint_ns: 9_999_999_999,
                anchor_sample_index: 88_200,
                master_skew_ppm: 18.75,
                static_offset_ns: 5_000_000,
            }),
            RaspFrame::Telemetry(RaspEndpointTelemetry {
                stream_id: 7,
                endpoint_raw_ns: 10_000_000_000,
                played_sample_index: 88_000,
                written_sample_index: 88_512,
                hw_delay_ns: 11_609_977,
                buffered_frames: 4096,
                drift_ms: -0.12,
                active_ppm: 14.5,
                status: PlaybackStatus::Playing,
                flags: TELEMETRY_FLAG_DAC_CLOCKING,
                meters: AudioMeterSnapshot {
                    left_rms_db: -18.5,
                    right_rms_db: -19.0,
                    left_peak_db: -6.0,
                    right_peak_db: -6.5,
                    left_peak_hold_db: -3.0,
                    right_peak_hold_db: -3.5,
                    spectrum_bands: vec![0.6; 24],
                    waveform_left: vec![0.25; 48],
                    waveform_right: vec![-0.25; 48],
                    live_hardware_tap: true,
                },
            }),
        ];

        for f in &frames {
            write_rasp_frame(&mut buf, f).await.unwrap();
        }

        let mut cursor = std::io::Cursor::new(buf);
        let mut decoded = Vec::new();
        while let Some(f) = read_rasp_frame(&mut cursor).await.unwrap() {
            decoded.push(f);
        }
        assert_eq!(decoded.len(), frames.len());
        match &decoded[1] {
            RaspFrame::AudioChunk(c) => {
                assert_eq!(c.stream_id, 7);
                assert_eq!(c.sample_index, 44_100);
                assert_eq!(c.flags, CHUNK_FLAG_TRACK_BOUNDARY);
                assert_eq!(c.pcm_bytes, vec![1, 2, 3, 4, 5, 6, 7, 8]);
            }
            other => panic!("unexpected frame: {other:?}"),
        }
        match &decoded[3] {
            RaspFrame::ClockAnchor(a) => {
                assert!((a.master_skew_ppm - 18.75).abs() < 1e-9);
                assert_eq!(a.static_offset_ns, 5_000_000);
            }
            other => panic!("unexpected frame: {other:?}"),
        }
        match &decoded[4] {
            RaspFrame::Telemetry(t) => {
                assert_eq!(t.played_sample_index, 88_000);
                assert_eq!(t.status, PlaybackStatus::Playing);
                assert!(t.meters.live_hardware_tap);
                assert_eq!(t.meters.spectrum_bands.len(), 24);
                assert!((t.meters.spectrum_bands[0] - 0.6).abs() < 0.02);
                assert!((t.meters.waveform_left[0] - 0.25).abs() < 0.02);
                assert!((t.meters.waveform_right[0] - (-0.25)).abs() < 0.02);
            }
            other => panic!("unexpected frame: {other:?}"),
        }
    }
}
