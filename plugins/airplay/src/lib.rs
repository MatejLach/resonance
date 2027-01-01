//! Official standalone AirPlay 1 (RAOP) Strict Lossless ALAC Output Plugin (`wasm32-unknown-unknown`).
//!
//! Runs completely inside Resonance's isolated WebAssembly sandbox using ABI v1:
//! - `_raop._tcp.local` mDNS discovery (`net_mdns_discover`)
//! - Full RTSP 1.0 signaling (`OPTIONS`, `ANNOUNCE`, `SETUP`, `RECORD`, `SET_PARAMETER`, `FLUSH`, `TEARDOWN`)
//!   over `net_tcp_*`
//! - Pure-Rust bit-exact `AppleLossless` (ALAC) verbatim stereo 16-bit/44.1 kHz encoder & 12-byte
//!   RAOP RTP packetizer exported as `res_renderer_encode_packet`, driven at exact sample-clock
//!   pacing by the host's generic `audio_pump_*` UDP transport.

use resonance_plugin_sdk::{
    HostAudioPumpConfig, LogLevel, RESONANCE_PLUGIN_ABI_VERSION, TcpReadResult, pack_ptr_len,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet};

#[cfg(target_arch = "wasm32")]
use resonance_plugin_sdk::host;

const DEFAULT_AIRPLAY_PORT: u16 = 5000;
const RAOP_SAMPLES_PER_PACKET: usize = 352;
const RAOP_SAMPLE_RATE: u32 = 44_100;
const RAOP_BIT_DEPTH: u8 = 16;
/// Standard AirPlay 1 (RAOP) receiver buffer latency (88,200 frames @ 44.1 kHz) used when the
/// receiver omits or zeroes the RTSP `Audio-Latency` header.
const DEFAULT_RAOP_AUDIO_LATENCY_MS: u64 = 2_000;
const MIN_RAOP_AUDIO_LATENCY_MS: u64 = 50;
const MAX_RAOP_AUDIO_LATENCY_MS: u64 = 10_000;

fn default_raop_audio_latency_ms() -> u64 {
    DEFAULT_RAOP_AUDIO_LATENCY_MS
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AirPlaySession {
    host: String,
    port: u16,
    rtsp_handle: i32,
    rtp_udp_handle: i32,
    ctrl_udp_handle: i32,
    timing_udp_handle: i32,
    pump_id: i32,
    cseq: u32,
    session_uri: String,
    session_id: Option<String>,
    dacp_id: String,
    active_remote: String,
    volume: u8,
    muted: bool,
    paused: bool,
    duration_ms: u64,
    #[serde(default = "default_raop_audio_latency_ms")]
    audio_latency_ms: u64,
    #[serde(default)]
    buffer_origin_ms: u64,
}

// -----------------------------------------------------------------------------
// WASM ABI v1 Exports
// -----------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub extern "C" fn res_api_version() -> i32 {
    RESONANCE_PLUGIN_ABI_VERSION
}

#[unsafe(no_mangle)]
pub extern "C" fn res_alloc(size: i32) -> i32 {
    if size <= 0 {
        return 0;
    }
    let mut buf = Vec::<u8>::with_capacity(size as usize);
    let ptr = buf.as_mut_ptr();
    std::mem::forget(buf);
    ptr as i32
}

#[unsafe(no_mangle)]
pub extern "C" fn res_dealloc(ptr: i32, size: i32) {
    if ptr != 0 && size > 0 {
        unsafe {
            let _ = Vec::from_raw_parts(ptr as *mut u8, 0, size as usize);
        }
    }
}

fn read_json_arg(ptr: i32, len: i32) -> Result<Value, String> {
    if ptr == 0 || len <= 0 {
        return Ok(json!({}));
    }
    let slice = unsafe { std::slice::from_raw_parts(ptr as *const u8, len as usize) };
    serde_json::from_slice(slice).map_err(|e| format!("invalid JSON payload: {e}"))
}

fn write_json_return(val: &Value) -> i64 {
    let bytes = serde_json::to_vec(val).unwrap_or_else(|_| b"{}".to_vec());
    let len = bytes.len() as i32;
    let ptr = res_alloc(len);
    if ptr == 0 {
        return 0;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
    }
    pack_ptr_len(ptr, len)
}

#[unsafe(no_mangle)]
pub extern "C" fn res_renderer_call(ptr: i32, len: i32) -> i64 {
    let req = match read_json_arg(ptr, len) {
        Ok(v) => v,
        Err(e) => return write_json_return(&json!({ "ok": false, "error": e })),
    };
    let resp = handle_renderer_call(&req);
    write_json_return(&resp)
}

/// real-time packet encoder called by the host's sample-clocked UDP audio pump.
///
/// Encodes interleaved stereo `i16` PCM (`pcm_ptr..pcm_ptr+pcm_len`) into a bit-exact
/// Apple Lossless (ALAC) verbatim frame wrapped in a 12-byte RAOP RTP header.
#[unsafe(no_mangle)]
pub extern "C" fn res_renderer_encode_packet(
    session_id: i32,
    seq: i32,
    rtp_ts: i32,
    pcm_ptr: i32,
    pcm_len: i32,
    out_ptr: i32,
    out_cap: i32,
) -> i32 {
    if pcm_ptr == 0 || out_ptr == 0 || pcm_len <= 0 || out_cap < 16 || (pcm_len % 4) != 0 {
        return -1;
    }
    let pcm_bytes = unsafe { std::slice::from_raw_parts(pcm_ptr as *const u8, pcm_len as usize) };
    let mut samples = Vec::with_capacity(pcm_bytes.len() / 2);
    for chunk in pcm_bytes.as_chunks::<2>().0 {
        samples.push(i16::from_le_bytes(*chunk));
    }

    let alac = encode_alac_verbatim_stereo_i16(&samples, RAOP_SAMPLES_PER_PACKET as u32);
    let first_packet = seq == 1;
    let pkt = build_raop_rtp_packet(
        first_packet,
        (seq as u32) as u16,
        rtp_ts as u32,
        session_id as u32,
        &alac,
    );

    if pkt.len() > out_cap as usize {
        return -2;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(pkt.as_ptr(), out_ptr as *mut u8, pkt.len());
    }
    pkt.len() as i32
}

// -----------------------------------------------------------------------------
// In-WASM Streaming CD-Quality (16-bit / 44.1 kHz) Anti-Aliased Downsampler
// + Decorrelated Stereo TPDF Ditherer (never below 44.1 kHz, never upsamples)
// -----------------------------------------------------------------------------

const KERNEL_TABLE_LEN: usize = 4096;
const KERNEL_NUM_LOBES: f64 = 16.0;

struct AirPlayStreamResampler {
    src_rate: u32,
    dst_rate: u32,
    frames_per_packet: usize,
    ratio: f64,
    half_width: usize,
    kernel_table: Vec<f64>,
    src_buf: Vec<f32>,
    buf_start_frame: usize,
    src_pos: f64,
    out_pcm: Vec<i16>,
    rng_l: u64,
    rng_r: u64,
}

impl AirPlayStreamResampler {
    fn new(src_rate: u32, dst_rate: u32, frames_per_packet: usize) -> Option<Self> {
        // Hard CD-quality floor invariant:
        // - Output must be strictly 44,100 Hz (AirPlay 1 ALAC limit, never lower)
        // - Source must be >= 44,100 Hz (never upsample sub-CD-quality audio)
        if dst_rate != RAOP_SAMPLE_RATE || !(RAOP_SAMPLE_RATE..=768_000).contains(&src_rate) {
            return None;
        }
        let ratio = (src_rate as f64) / (dst_rate as f64);
        let (half_width, kernel_table) = if src_rate > dst_rate {
            let hw = ((KERNEL_NUM_LOBES * ratio).ceil() as usize).clamp(16, 512);
            // Cutoff at 0.93 * Nyquist_dst = 0.465 * dst_rate / src_rate:
            // flat passband through ~20.0 kHz with >92 dB Blackman-Harris stopband rejection by 22.05 kHz.
            let fc = 0.465 / ratio;
            let mut table = Vec::with_capacity(KERNEL_TABLE_LEN + 1);
            for i in 0..=KERNEL_TABLE_LEN {
                let t = (i as f64) / (KERNEL_TABLE_LEN as f64);
                let d = t * (hw as f64);
                let x = 2.0 * fc * d;
                let sinc = if x.abs() < 1e-12 {
                    1.0
                } else {
                    let px = std::f64::consts::PI * x;
                    px.sin() / px
                };
                // 4-term symmetric Blackman-Harris window (sidelobe peak -92 dB)
                let pt = std::f64::consts::PI * t;
                let win = 0.35875
                    + 0.48829 * pt.cos()
                    + 0.14128 * (2.0 * pt).cos()
                    + 0.01168 * (3.0 * pt).cos();
                table.push(sinc * win);
            }
            (hw, table)
        } else {
            (0, Vec::new())
        };

        Some(Self {
            src_rate,
            dst_rate,
            frames_per_packet: frames_per_packet.max(1),
            ratio,
            half_width,
            kernel_table,
            src_buf: Vec::with_capacity(16_384),
            buf_start_frame: 0,
            src_pos: 0.0,
            out_pcm: Vec::with_capacity(frames_per_packet * 4),
            rng_l: 0x9E37_79B9_7F4A_7C15,
            rng_r: 0xBF58_476D_1CE4_E5B9,
        })
    }

    #[inline]
    fn eval_kernel(&self, abs_d: f64) -> f64 {
        let hw = self.half_width as f64;
        if abs_d >= hw {
            return 0.0;
        }
        let pos = (abs_d / hw) * (KERNEL_TABLE_LEN as f64);
        let idx = pos as usize;
        if idx >= KERNEL_TABLE_LEN {
            return self.kernel_table[KERNEL_TABLE_LEN];
        }
        let frac = pos - (idx as f64);
        let a = self.kernel_table[idx];
        let b = self.kernel_table[idx + 1];
        a + frac * (b - a)
    }

    #[inline]
    fn next_uniform(state: &mut u64) -> f64 {
        let mut x = *state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        *state = x;
        let bits = x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11;
        // Map [0, 2^53) -> [-0.5, +0.5)
        (bits as f64) * (1.0 / 9_007_199_254_740_992.0) - 0.5
    }

    /// Quantize a normalized `f64` sample in `[-1.0, +1.0]` to signed 16-bit PCM using
    /// triangular probability density function (TPDF) dithering (zero harmonic distortion).
    #[inline]
    fn quantize_tpdf_i16(sample: f64, rng: &mut u64) -> i16 {
        let u1 = Self::next_uniform(rng);
        let u2 = Self::next_uniform(rng);
        let dither = u1 + u2; // Triangular distribution in [-1.0, +1.0] LSB
        let scaled = sample.clamp(-1.0, 1.0) * 32_768.0 + dither;
        scaled.round().clamp(-32_768.0, 32_767.0) as i16
    }

    fn push_f32(&mut self, interleaved_lr: &[f32]) {
        self.src_buf.extend_from_slice(interleaved_lr);
    }

    fn synthesize_available(&mut self, flush: bool) {
        let total_avail = self.buf_start_frame + (self.src_buf.len() / 2);

        if self.src_rate == self.dst_rate {
            // 24/32-bit @ 44.1 kHz -> 16-bit @ 44.1 kHz: 1:1 sample transfer with TPDF dither only
            while (self.out_pcm.len() / 2) < self.frames_per_packet {
                let idx = self.src_pos as usize;
                if idx >= total_avail {
                    break;
                }
                let local = idx - self.buf_start_frame;
                let l = self.src_buf[local * 2] as f64;
                let r = self.src_buf[local * 2 + 1] as f64;
                let l16 = Self::quantize_tpdf_i16(l, &mut self.rng_l);
                let r16 = Self::quantize_tpdf_i16(r, &mut self.rng_r);
                self.out_pcm.push(l16);
                self.out_pcm.push(r16);
                self.src_pos += 1.0;
            }
        } else {
            let hw = self.half_width as isize;
            let start_isize = self.buf_start_frame as isize;
            let max_idx = (total_avail as isize) - 1;
            while (self.out_pcm.len() / 2) < self.frames_per_packet {
                let center = self.src_pos.floor() as isize;
                let rightmost = (center + hw + 1) as usize;
                if !flush && rightmost >= total_avail {
                    break;
                }
                if flush && self.src_pos >= (total_avail as f64) {
                    break;
                }
                if total_avail == 0 {
                    break;
                }

                let lo = (center - hw).max(start_isize);
                let hi = (center + hw).min(max_idx);
                let mut acc_l = 0.0f64;
                let mut acc_r = 0.0f64;
                let mut w_sum = 0.0f64;
                let mut k = lo;
                while k <= hi {
                    let d = ((k as f64) - self.src_pos).abs();
                    let w = self.eval_kernel(d);
                    let local = (k - start_isize) as usize;
                    acc_l += w * (self.src_buf[local * 2] as f64);
                    acc_r += w * (self.src_buf[local * 2 + 1] as f64);
                    w_sum += w;
                    k += 1;
                }

                let (l, r) = if w_sum.abs() > 1e-12 {
                    (acc_l / w_sum, acc_r / w_sum)
                } else {
                    (0.0, 0.0)
                };
                let l16 = Self::quantize_tpdf_i16(l, &mut self.rng_l);
                let r16 = Self::quantize_tpdf_i16(r, &mut self.rng_r);
                self.out_pcm.push(l16);
                self.out_pcm.push(r16);
                self.src_pos += self.ratio;
            }
        }

        // Keep memory usage strictly O(1) by trimming consumed source frames
        let keep_from = (self.src_pos.floor() as usize).saturating_sub(self.half_width + 4);
        if keep_from > self.buf_start_frame + 1024 {
            let drop_frames = (keep_from - self.buf_start_frame).min(self.src_buf.len() / 2);
            self.src_buf.drain(0..drop_frames * 2);
            self.buf_start_frame += drop_frames;
        }
    }

    fn pull_packet(
        &mut self,
        session_id: u32,
        seq: u32,
        rtp_ts: u32,
        flush: bool,
    ) -> Option<Vec<u8>> {
        self.synthesize_available(flush);
        let avail_frames = self.out_pcm.len() / 2;
        if avail_frames < self.frames_per_packet && (!flush || avail_frames == 0) {
            return None;
        }
        let take_frames = avail_frames.min(self.frames_per_packet);
        let chunk: Vec<i16> = self.out_pcm.drain(0..take_frames * 2).collect();
        let alac = encode_alac_verbatim_stereo_i16(&chunk, self.frames_per_packet as u32);
        let first_packet = seq == 1;
        Some(build_raop_rtp_packet(
            first_packet,
            seq as u16,
            rtp_ts,
            session_id,
            &alac,
        ))
    }
}

static mut STREAM_RESAMPLER: Option<AirPlayStreamResampler> = None;

/// streaming converter init: strictly enforces `src_rate >= 44,100 Hz` and
/// `dst_rate == 44,100 Hz / 16-bit` (CD quality floor).
#[unsafe(no_mangle)]
pub extern "C" fn res_renderer_stream_init(
    src_rate: i32,
    _src_bits: i32,
    dst_rate: i32,
    dst_bits: i32,
    frames_per_packet: i32,
) -> i32 {
    if src_rate < RAOP_SAMPLE_RATE as i32 {
        return -44100;
    }
    if dst_rate != RAOP_SAMPLE_RATE as i32
        || dst_bits != RAOP_BIT_DEPTH as i32
        || frames_per_packet <= 0
    {
        return -1;
    }
    match AirPlayStreamResampler::new(
        src_rate as u32,
        dst_rate as u32,
        frames_per_packet as usize,
    ) {
        Some(resampler) => {
            unsafe {
                STREAM_RESAMPLER = Some(resampler);
            }
            0
        }
        None => -2,
    }
}

/// streaming converter input: pushes interleaved stereo `f32` source frames.
#[unsafe(no_mangle)]
pub extern "C" fn res_renderer_stream_push_f32(pcm_ptr: i32, frame_count: i32) -> i32 {
    if pcm_ptr == 0 || frame_count < 0 {
        return -1;
    }
    if frame_count == 0 {
        return 0;
    }
    let byte_len = (frame_count as usize) * 8;
    let bytes = unsafe { std::slice::from_raw_parts(pcm_ptr as *const u8, byte_len) };
    let mut samples = Vec::with_capacity((frame_count as usize) * 2);
    for chunk in bytes.as_chunks::<4>().0 {
        samples.push(f32::from_le_bytes(*chunk));
    }
    unsafe {
        let Some(resampler) = (&mut *std::ptr::addr_of_mut!(STREAM_RESAMPLER)).as_mut() else {
            return -2;
        };
        resampler.push_f32(&samples);
    }
    0
}

/// streaming converter output: synthesizes, TPDF-dithers, ALAC-encodes, and
/// packetizes the next RAOP RTP packet inside the WASM sandbox.
#[unsafe(no_mangle)]
pub extern "C" fn res_renderer_stream_pull_packet(
    session_id: i32,
    seq: i32,
    rtp_ts: i32,
    flush: i32,
    out_ptr: i32,
    out_cap: i32,
) -> i32 {
    if out_ptr == 0 || out_cap < 16 {
        return -1;
    }
    let pkt_opt = unsafe {
        let Some(resampler) = (&mut *std::ptr::addr_of_mut!(STREAM_RESAMPLER)).as_mut() else {
            return -2;
        };
        resampler.pull_packet(session_id as u32, seq as u32, rtp_ts as u32, flush != 0)
    };
    let Some(pkt) = pkt_opt else {
        return 0;
    };
    if pkt.len() > out_cap as usize {
        return -3;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(pkt.as_ptr(), out_ptr as *mut u8, pkt.len());
    }
    pkt.len() as i32
}

#[cfg(not(target_arch = "wasm32"))]
mod host {
    use resonance_plugin_sdk::{
        HostAudioPumpConfig, HostAudioPumpStatus, HostMdnsEntry, LogLevel, TcpReadResult,
    };
    pub fn log(_level: LogLevel, _msg: &str) {}
    pub fn kv_get(_key: &str) -> Option<Vec<u8>> {
        None
    }
    pub fn kv_set(_key: &str, _val: &[u8]) -> Result<(), i32> {
        Ok(())
    }
    pub fn net_mdns_discover(_svc: &str, _timeout_ms: u32) -> Result<Vec<HostMdnsEntry>, String> {
        Ok(Vec::new())
    }
    pub fn net_tcp_connect(
        _host: &str,
        _port: u16,
        _use_tls: bool,
        _insecure_lan_tls: bool,
        _timeout_ms: u32,
    ) -> Result<i32, String> {
        Err("not running in wasm32".into())
    }
    pub fn net_tcp_write(_handle: i32, _data: &[u8]) -> Result<usize, String> {
        Err("not running in wasm32".into())
    }
    pub fn net_tcp_read(_handle: i32, _max_len: usize, _timeout_ms: u32) -> Result<TcpReadResult, String> {
        Err("not running in wasm32".into())
    }
    pub fn net_tcp_close(_handle: i32) {}
    pub fn net_udp_bind(_local_port: u16) -> Result<i32, String> {
        Err("not running in wasm32".into())
    }
    pub fn net_udp_local_port(_handle: i32) -> Result<u16, String> {
        Err("not running in wasm32".into())
    }
    pub fn net_udp_close(_handle: i32) {}
    pub fn audio_pump_start(_cfg: &HostAudioPumpConfig) -> Result<i32, String> {
        Err("not running in wasm32".into())
    }
    pub fn audio_pump_control(_pump_id: i32, _op: i32, _arg: u64) -> Result<(), String> {
        Err("not running in wasm32".into())
    }
    pub fn audio_pump_status(_pump_id: i32) -> Result<HostAudioPumpStatus, String> {
        Err("not running in wasm32".into())
    }
}

// -----------------------------------------------------------------------------
// Pure-Rust Bit-Exact Apple Lossless (ALAC) Verbatim Frame Encoder + RAOP RTP
// -----------------------------------------------------------------------------

struct BitWriter {
    bytes: Vec<u8>,
    current: u8,
    bits_used: u8,
}

impl BitWriter {
    fn with_capacity(cap: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(cap),
            current: 0,
            bits_used: 0,
        }
    }

    fn write_bits(&mut self, value: u32, count: u8) {
        for shift in (0..count).rev() {
            let bit = ((value >> shift) & 1) as u8;
            self.current = (self.current << 1) | bit;
            self.bits_used += 1;
            if self.bits_used == 8 {
                self.bytes.push(self.current);
                self.current = 0;
                self.bits_used = 0;
            }
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bits_used > 0 {
            self.current <<= 8 - self.bits_used;
            self.bytes.push(self.current);
        }
        self.bytes
    }
}

/// Encode interleaved stereo `i16` samples into a spec-compliant ALAC verbatim packet
/// (`ID_CPE` + `isUncompressed=1` + big-endian 16-bit L/R PCM + `ID_END`).
fn encode_alac_verbatim_stereo_i16(interleaved_lr: &[i16], default_frame_length: u32) -> Vec<u8> {
    let num_frames = (interleaved_lr.len() / 2) as u32;
    let has_size = num_frames != default_frame_length;

    let mut bw = BitWriter::with_capacity(8 + interleaved_lr.len() * 2);
    bw.write_bits(1, 3); // ID_CPE (stereo Channel Pair Element)
    bw.write_bits(0, 4); // element instance tag
    bw.write_bits(0, 12); // unused header bits
    bw.write_bits(u32::from(has_size), 1); // hasSize
    bw.write_bits(0, 2); // unused shift bytes
    bw.write_bits(1, 1); // isUncompressed = 1 (verbatim bit-exact PCM)
    if has_size {
        bw.write_bits(num_frames, 32);
    }
    for &sample in &interleaved_lr[..(num_frames as usize) * 2] {
        bw.write_bits((sample as u16) as u32, 16);
    }
    bw.write_bits(7, 3); // ID_END
    bw.finish()
}

/// Build a 12-byte RAOP RTP audio packet header + ALAC verbatim payload.
fn build_raop_rtp_packet(
    first_packet: bool,
    seq: u16,
    rtp_timestamp: u32,
    ssrc: u32,
    alac_payload: &[u8],
) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(12 + alac_payload.len());
    pkt.push(0x80); // V=2, P=0, X=0, CC=0
    pkt.push(if first_packet { 0xE0 } else { 0x60 }); // Marker on first packet + PT=96 (0x60)
    pkt.extend_from_slice(&seq.to_be_bytes());
    pkt.extend_from_slice(&rtp_timestamp.to_be_bytes());
    pkt.extend_from_slice(&ssrc.to_be_bytes());
    pkt.extend_from_slice(alac_payload);
    pkt
}

/// Map `0..=100` UI volume to AirPlay RAOP dB (`-144.0` mute, `-30.0..=0.0` active).
fn volume_percent_to_raop_db(volume: u8, muted: bool) -> f32 {
    if muted || volume == 0 {
        -144.0
    } else {
        let frac = (volume.min(100) as f32) / 100.0;
        -30.0 * (1.0 - frac)
    }
}

// -----------------------------------------------------------------------------
// RTSP 1.0 Wire Helper over TCP Handle
// -----------------------------------------------------------------------------

fn rtsp_request(
    sess: &mut AirPlaySession,
    method: &str,
    uri: &str,
    extra_headers: &[(&str, String)],
    body: Option<(&str, &str)>,
) -> Result<BTreeMap<String, String>, String> {
    let cseq = sess.cseq;
    sess.cseq += 1;

    let mut raw = format!("{method} {uri} RTSP/1.0\r\n");
    raw.push_str(&format!("CSeq: {cseq}\r\n"));
    raw.push_str("User-Agent: Resonance/0.1 (Lossless ALAC)\r\n");
    raw.push_str(&format!("DACP-ID: {}\r\n", sess.dacp_id));
    raw.push_str(&format!("Active-Remote: {}\r\n", sess.active_remote));
    if let Some(ref sid) = sess.session_id {
        raw.push_str(&format!("Session: {sid}\r\n"));
    }
    for (k, v) in extra_headers {
        raw.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some((ct, payload)) = body {
        raw.push_str(&format!("Content-Type: {ct}\r\n"));
        raw.push_str(&format!("Content-Length: {}\r\n\r\n", payload.len()));
        raw.push_str(payload);
    } else {
        raw.push_str("\r\n");
    }

    host::net_tcp_write(sess.rtsp_handle, raw.as_bytes())?;

    // Read RTSP response headers up to `\r\n\r\n`
    let mut buf = Vec::<u8>::with_capacity(1024);
    let mut header_end = None;
    for _ in 0..32 {
        match host::net_tcp_read(sess.rtsp_handle, 4096, 3000)? {
            TcpReadResult::Data(chunk) => {
                buf.extend_from_slice(&chunk);
                if let Some(pos) = find_crlf_crlf(&buf) {
                    header_end = Some(pos);
                    break;
                }
            }
            TcpReadResult::Timeout => {
                return Err(format!("AirPlay RTSP {method} timed out waiting for response"));
            }
            TcpReadResult::Eof => {
                return Err(format!("AirPlay RTSP {method} closed by receiver"));
            }
        }
    }

    let Some(end_idx) = header_end else {
        return Err(format!("AirPlay RTSP {method} incomplete response headers"));
    };
    let head_str = String::from_utf8_lossy(&buf[..end_idx]);
    let mut lines = head_str.lines();
    let status_line = lines.next().unwrap_or("");
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    if let Some(sid) = headers.get("session") {
        let clean = sid.split(';').next().unwrap_or(sid).trim().to_string();
        if !clean.is_empty() {
            sess.session_id = Some(clean);
        }
    }

    // Drain any Content-Length body if not already read
    let content_len: usize = headers
        .get("content-length")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let mut body_have = buf.len().saturating_sub(end_idx + 4);
    while body_have < content_len {
        match host::net_tcp_read(sess.rtsp_handle, content_len - body_have, 1500)? {
            TcpReadResult::Data(chunk) => body_have += chunk.len(),
            _ => break,
        }
    }

    if !(200..300).contains(&status_code) {
        return Err(format!("AirPlay RTSP {method} returned HTTP/RTSP {status_code}"));
    }

    Ok(headers)
}

fn find_crlf_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_transport_server_port(transport_hdr: &str) -> Option<u16> {
    for part in transport_hdr.split(';') {
        if let Some((k, v)) = part.trim().split_once('=')
            && k.trim().eq_ignore_ascii_case("server_port")
        {
            return v.trim().parse::<u16>().ok();
        }
    }
    None
}

/// Parse the RAOP `Audio-Latency` header (reported in audio frames at 44,100 Hz) into milliseconds.
fn parse_audio_latency_ms(headers: &BTreeMap<String, String>) -> Option<u64> {
    let raw = headers.get("audio-latency")?.trim();
    let frames = raw.parse::<u64>().ok()?;
    if frames == 0 {
        return None;
    }
    let ms = frames
        .saturating_mul(1_000)
        .saturating_add(RAOP_SAMPLE_RATE as u64 / 2)
        / RAOP_SAMPLE_RATE as u64;
    Some(ms.clamp(MIN_RAOP_AUDIO_LATENCY_MS, MAX_RAOP_AUDIO_LATENCY_MS))
}

/// Convert sender-side audio pump position into true receiver acoustic playback status and position.
///
/// While the receiver is still filling its post-`FLUSH`/`RECORD` jitter buffer starting at
/// `buffer_origin_ms`, reports `("buffering", buffer_origin_ms)` so multi-zone sync waits until
/// audio actually begins exiting the speaker.
#[allow(clippy::too_many_arguments)]
fn compute_acoustic_playback_state(
    pump_pos_ms: u64,
    buffer_origin_ms: u64,
    audio_latency_ms: u64,
    playing: bool,
    paused: bool,
    finished: bool,
    has_error: bool,
    duration_ms: u64,
) -> (&'static str, u64) {
    if has_error {
        return ("error", buffer_origin_ms);
    }
    if finished {
        let end_pos = duration_ms.max(pump_pos_ms.saturating_sub(audio_latency_ms));
        return ("stopped", end_pos);
    }
    if paused {
        return ("paused", buffer_origin_ms);
    }
    if !playing {
        return ("stopped", 0);
    }
    let buffered_ms = pump_pos_ms.saturating_sub(buffer_origin_ms);
    if buffered_ms < audio_latency_ms {
        ("buffering", buffer_origin_ms)
    } else {
        let acoustic_ms = pump_pos_ms
            .saturating_sub(audio_latency_ms)
            .max(buffer_origin_ms);
        ("playing", acoustic_ms)
    }
}

// -----------------------------------------------------------------------------
// Persistent Session Storage
// -----------------------------------------------------------------------------

fn kv_sess_key(device_id: &str) -> String {
    format!("airplay_sess:{device_id}")
}

fn load_session(device_id: &str) -> Option<AirPlaySession> {
    host::kv_get(&kv_sess_key(device_id)).and_then(|b| serde_json::from_slice(&b).ok())
}

fn save_session(device_id: &str, sess: &AirPlaySession) {
    if let Ok(bytes) = serde_json::to_vec(sess) {
        let _ = host::kv_set(&kv_sess_key(device_id), &bytes);
    }
}

fn teardown_session(device_id: &str) {
    if let Some(mut sess) = load_session(device_id) {
        if sess.pump_id > 0 {
            let _ = host::audio_pump_control(sess.pump_id, 4, 0);
        }
        if sess.rtsp_handle > 0 {
            let uri = sess.session_uri.clone();
            let _ = rtsp_request(&mut sess, "TEARDOWN", &uri, &[], None);
            host::net_tcp_close(sess.rtsp_handle);
        }
        if sess.rtp_udp_handle > 0 {
            host::net_udp_close(sess.rtp_udp_handle);
        }
        if sess.ctrl_udp_handle > 0 {
            host::net_udp_close(sess.ctrl_udp_handle);
        }
        if sess.timing_udp_handle > 0 {
            host::net_udp_close(sess.timing_udp_handle);
        }
        let _ = host::kv_set(&kv_sess_key(device_id), b"");
    }
}

fn parse_host_port(addr: &str, default_port: u16) -> (String, u16) {
    let clean = addr
        .trim()
        .strip_prefix("airplay://")
        .or_else(|| addr.trim().strip_prefix("raop://"))
        .unwrap_or(addr.trim())
        .trim_end_matches('/');
    if let Some((h, p)) = clean.rsplit_once(':')
        && let Ok(port) = p.parse::<u16>()
    {
        return (h.to_string(), port);
    }
    (clean.to_string(), default_port)
}

// -----------------------------------------------------------------------------
// Renderer Call Dispatcher
// -----------------------------------------------------------------------------

fn handle_renderer_call(req: &Value) -> Value {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    let settings = req
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    match op {
        "discover" => handle_discover(&settings),
        "load_and_play" => handle_load_stream(req, false),
        "prepare" => handle_load_stream(req, true),
        "trigger_prepared" => handle_trigger_prepared(req),
        "pause" => handle_pause_resume(req, true),
        "resume" => handle_pause_resume(req, false),
        "stop" => {
            let dev_id = req.get("device_id").and_then(Value::as_str).unwrap_or("");
            teardown_session(dev_id);
            json!({ "ok": true })
        }
        "seek" => handle_seek(req),
        "set_volume" => handle_volume(req, false),
        "set_mute" => handle_volume(req, true),
        "poll_state" => handle_poll_state(req),
        "poll_clock" => handle_poll_clock(req),
        other => json!({ "ok": false, "error": format!("unsupported AirPlay op '{other}'") }),
    }
}

fn handle_discover(settings: &Map<String, Value>) -> Value {
    let timeout_ms = settings
        .get("discovery_timeout_ms")
        .and_then(Value::as_f64)
        .unwrap_or(1800.0)
        .clamp(400.0, 6000.0) as u32;
    let downsample_hires = settings
        .get("downsample_hires_to_cd")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let mut devices = Vec::new();
    let mut seen_ids = HashSet::new();

    if let Some(manual) = settings.get("manual_devices").and_then(Value::as_str) {
        for raw in manual.split([',', '\n', ';']) {
            let t = raw.trim();
            if t.is_empty() {
                continue;
            }
            let (host, port) = parse_host_port(t, DEFAULT_AIRPLAY_PORT);
            if host.is_empty() {
                continue;
            }
            let id = format!("airplay:{host}:{port}");
            if seen_ids.insert(id.clone()) {
                devices.push(build_airplay_device_json(
                    &id,
                    &format!("AirPlay ({host})"),
                    "AirPlay / RAOP",
                    &host,
                    port,
                    downsample_hires,
                ));
            }
        }
    }

    if let Ok(records) = host::net_mdns_discover("_raop._tcp.local", timeout_ms) {
        for rec in records {
            // RAOP instance names look like "AABBCCDDEEFF@Living Room HomePod"
            let (mac_opt, friendly) = match rec.instance.split_once('@') {
                Some((mac, name)) if !name.is_empty() => (Some(mac), name.to_string()),
                _ => (None, rec.instance.clone()),
            };
            let id = match mac_opt {
                Some(mac) => format!("airplay:{}", mac.to_ascii_lowercase()),
                None => format!("airplay:{}:{}", rec.ip, rec.port),
            };
            let model = rec
                .txt
                .get("am")
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| "AirPlay / RAOP".into());
            if seen_ids.insert(id.clone()) {
                devices.push(build_airplay_device_json(
                    &id,
                    &friendly,
                    &model,
                    &rec.ip,
                    rec.port,
                    downsample_hires,
                ));
            }
        }
    }

    json!({ "devices": devices })
}

fn build_airplay_device_json(
    id: &str,
    name: &str,
    model: &str,
    host: &str,
    port: u16,
    downsample_hires: bool,
) -> Value {
    // Strictly never advertise sample rates below 44,100 Hz so AirPlay output is always
    // at least lossless CD quality (16-bit / 44.1 kHz ALAC).
    let (sample_rates, bit_depths, max_rate, max_bits, proto_info) = if downsample_hires {
        (
            json!([44100, 48000, 88200, 96000, 176400, 192000, 352800, 384000, 705600, 768000]),
            json!([16, 24, 32]),
            768_000u32,
            32u8,
            json!([
                "raop-alac-16bit-44100hz-lossless",
                "raop-alac-hires-downsample-to-44100hz"
            ]),
        )
    } else {
        (
            json!([44100]),
            json!([16]),
            44_100u32,
            16u8,
            json!(["raop-alac-16bit-44100hz-lossless"]),
        )
    };
    json!({
        "id": id,
        "name": name,
        "manufacturer": "AirPlay / RAOP",
        "model": model,
        "address": format!("{host}:{port}"),
        "audio_latency_ms": DEFAULT_RAOP_AUDIO_LATENCY_MS,
        "position_resolution_ms": 10,
        "seek_resolution_ms": 10,
        "position_reporting_lead_ms": 0,
        "supports_prepare": true,
        "capabilities": {
            "supported_codecs": ["flac", "alac", "wav", "aiff"],
            "native_sample_rates": sample_rates,
            "native_bit_depths": bit_depths,
            "max_sample_rate": max_rate,
            "max_bit_depth": max_bits,
            "supports_gapless": true,
            "supports_seek": true,
            "supports_hardware_volume": true,
            "exclusive_hardware_path": true,
            "protocol_info": proto_info
        }
    })
}

fn handle_load_stream(req: &Value, start_paused: bool) -> Value {
    let device_id = req.get("device_id").and_then(Value::as_str).unwrap_or("");
    let address = req.get("address").and_then(Value::as_str).unwrap_or("");
    let settings = req.get("settings");
    let downsample_hires = settings
        .and_then(|s| s.get("downsample_hires_to_cd"))
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let Some(stream) = req.get("stream") else {
        return json!({ "ok": false, "error": "missing stream payload" });
    };
    let track = stream.get("track");
    let sample_rate = stream
        .get("effective_sample_rate")
        .and_then(Value::as_u64)
        .or_else(|| track.and_then(|t| t.get("sample_rate")).and_then(Value::as_u64))
        .unwrap_or(44_100) as u32;
    let bit_depth = stream
        .get("effective_bit_depth")
        .and_then(Value::as_u64)
        .or_else(|| track.and_then(|t| t.get("bit_depth")).and_then(Value::as_u64))
        .unwrap_or(16) as u8;
    let duration_ms = track
        .and_then(|t| t.get("duration_ms"))
        .and_then(Value::as_u64)
        .unwrap_or(0);

    // Hard CD-quality floor: never accept/upsample sub-44.1 kHz audio and never go below 44.1 kHz
    if sample_rate < RAOP_SAMPLE_RATE {
        return json!({
            "ok": false,
            "bit_perfect_blocked": true,
            "error": format!(
                "AirPlay 1 (Lossless ALAC) requires at least CD quality (44,100 Hz) — refusing to upsample {sample_rate} Hz track"
            )
        });
    }

    let needs_rate_downsample = sample_rate > RAOP_SAMPLE_RATE;
    let needs_bit_dither = bit_depth > RAOP_BIT_DEPTH;
    let needs_conversion = needs_rate_downsample || needs_bit_dither;

    if needs_conversion && !downsample_hires {
        return json!({
            "ok": false,
            "bit_perfect_blocked": true,
            "error": format!(
                "AirPlay (Lossless ALAC) strict mode requires 16-bit / 44,100 Hz — refusing to convert {bit_depth}-bit / {sample_rate} Hz track (enable 'Downsample Hi-Res to CD Quality' in AirPlay plugin settings to play as 16-bit / 44.1 kHz ALAC)"
            )
        });
    }

    // Preserve previous volume/mute preference if any, then teardown old session
    let prev_vol = load_session(device_id).map(|s| (s.volume, s.muted)).unwrap_or((100, false));
    teardown_session(device_id);

    let (host, port) = parse_host_port(address, DEFAULT_AIRPLAY_PORT);
    let rtsp_handle = match host::net_tcp_connect(&host, port, false, false, 5000) {
        Ok(h) => h,
        Err(e) => return json!({ "ok": false, "error": e }),
    };

    let rtp_udp_handle = match host::net_udp_bind(0) {
        Ok(h) => h,
        Err(e) => {
            host::net_tcp_close(rtsp_handle);
            return json!({ "ok": false, "error": e });
        }
    };
    let ctrl_udp_handle = host::net_udp_bind(0).unwrap_or(0);
    let timing_udp_handle = host::net_udp_bind(0).unwrap_or(0);
    let ctrl_port = if ctrl_udp_handle > 0 {
        host::net_udp_local_port(ctrl_udp_handle).unwrap_or(6001)
    } else {
        6001
    };
    let timing_port = if timing_udp_handle > 0 {
        host::net_udp_local_port(timing_udp_handle).unwrap_or(6002)
    } else {
        6002
    };

    let session_num: u32 = 0x5245_5301;
    let ssrc: u32 = 0x5245_534F;
    let session_uri = format!("rtsp://127.0.0.1/{session_num}");

    let mut sess = AirPlaySession {
        host: host.clone(),
        port,
        rtsp_handle,
        rtp_udp_handle,
        ctrl_udp_handle,
        timing_udp_handle,
        pump_id: 0,
        cseq: 1,
        session_uri: session_uri.clone(),
        session_id: None,
        dacp_id: format!("{:016X}", (session_num as u64) ^ 0x5245_534F_4E41_4E43),
        active_remote: format!("{session_num}"),
        volume: prev_vol.0,
        muted: prev_vol.1,
        paused: false,
        duration_ms,
        audio_latency_ms: DEFAULT_RAOP_AUDIO_LATENCY_MS,
        buffer_origin_ms: 0,
    };

    // OPTIONS
    let _ = rtsp_request(&mut sess, "OPTIONS", "*", &[], None);

    // ANNOUNCE (Strict AppleLossless ALAC 16/44.1 SDP — never AAC, never < 44.1 kHz)
    let sdp = format!(
        "v=0\r\n\
         o=iTunes {session_num} 0 IN IP4 127.0.0.1\r\n\
         s=Resonance Lossless ALAC\r\n\
         c=IN IP4 {host}\r\n\
         t=0 0\r\n\
         m=audio 0 RTP/AVP 96\r\n\
         a=rtpmap:96 AppleLossless\r\n\
         a=fmtp:96 {RAOP_SAMPLES_PER_PACKET} 0 {RAOP_BIT_DEPTH} 40 10 14 2 255 0 0 {RAOP_SAMPLE_RATE}\r\n"
    );
    if let Err(e) = rtsp_request(
        &mut sess,
        "ANNOUNCE",
        &session_uri,
        &[],
        Some(("application/sdp", &sdp)),
    ) {
        save_session(device_id, &sess);
        teardown_session(device_id);
        return json!({ "ok": false, "error": e });
    }

    // SETUP
    let transport_val = format!(
        "RTP/AVP/UDP;unicast;interleaved=0-1;mode=record;control_port={ctrl_port};timing_port={timing_port}"
    );
    let setup_headers = match rtsp_request(
        &mut sess,
        "SETUP",
        &session_uri,
        &[("Transport", transport_val)],
        None,
    ) {
        Ok(h) => h,
        Err(e) => {
            save_session(device_id, &sess);
            teardown_session(device_id);
            return json!({ "ok": false, "error": e });
        }
    };

    let server_port = setup_headers
        .get("transport")
        .and_then(|t| parse_transport_server_port(t))
        .unwrap_or(6000);

    // RECORD
    let record_headers = match rtsp_request(
        &mut sess,
        "RECORD",
        &session_uri,
        &[
            ("Range", "npt=0-".into()),
            ("RTP-Info", "seq=1;rtptime=0".into()),
        ],
        None,
    ) {
        Ok(h) => h,
        Err(e) => {
            save_session(device_id, &sess);
            teardown_session(device_id);
            return json!({ "ok": false, "error": e });
        }
    };

    sess.audio_latency_ms = parse_audio_latency_ms(&record_headers)
        .or_else(|| parse_audio_latency_ms(&setup_headers))
        .unwrap_or(DEFAULT_RAOP_AUDIO_LATENCY_MS);
    sess.buffer_origin_ms = 0;

    // SET_PARAMETER volume
    let vol_db = volume_percent_to_raop_db(sess.volume, sess.muted);
    let vol_body = format!("volume: {vol_db:.6}\r\n");
    let _ = rtsp_request(
        &mut sess,
        "SET_PARAMETER",
        &session_uri,
        &[],
        Some(("text/parameters", &vol_body)),
    );

    // Start host-paced audio pump:
    //    - Native 16/44.1: `source_pcm_f32 = false` -> strict bit-exact i16 -> `res_renderer_encode_packet`
    //    - Hi-res (>44.1 kHz or >16-bit): `source_pcm_f32 = true` -> in-WASM windowed-sinc downsampler
    //      (locked to 44.1 kHz) + TPDF dither -> ALAC verbatim RTP packets
    let stream_url = stream
        .get("url")
        .or_else(|| stream.get("lossless_wav_url"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let mime_is_wav = stream
        .get("mime_type")
        .and_then(Value::as_str)
        .is_some_and(|m| m.eq_ignore_ascii_case("audio/wav") || m.eq_ignore_ascii_case("audio/x-wav"));
    let format_hint = if mime_is_wav {
        Some("wav".into())
    } else {
        track
            .and_then(|t| t.get("codec"))
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .or_else(|| Some("wav".into()))
    };

    let pump_cfg = HostAudioPumpConfig {
        stream_url: stream_url.to_string(),
        udp_handle: rtp_udp_handle,
        target_host: host,
        target_port: server_port,
        sample_rate: RAOP_SAMPLE_RATE,
        bit_depth: RAOP_BIT_DEPTH,
        channels: 2,
        frames_per_packet: RAOP_SAMPLES_PER_PACKET,
        session_id: ssrc,
        initial_seq: 1,
        initial_rtp_ts: 0,
        format_hint,
        source_pcm_f32: needs_conversion,
        start_paused,
    };

    let pump_id = match host::audio_pump_start(&pump_cfg) {
        Ok(id) => id,
        Err(e) => {
            save_session(device_id, &sess);
            teardown_session(device_id);
            let blocked = e.contains("CD quality") || e.contains("BitPerfect");
            return json!({ "ok": false, "bit_perfect_blocked": blocked, "error": e });
        }
    };

    sess.pump_id = pump_id;
    sess.paused = start_paused;
    save_session(device_id, &sess);
    let src_khz = (sample_rate as f64) / 1000.0;
    host::log(
        LogLevel::Info,
        &format!(
            "AirPlay ALAC stream {} (server_port={server_port}, audio_latency_ms={}, source={bit_depth}-bit/{src_khz:.1} kHz, converted={needs_conversion})",
            if start_paused { "prepared" } else { "started" },
            sess.audio_latency_ms
        ),
    );

    let vol_attenuated = sess.muted || sess.volume < 100;
    if needs_conversion {
        let conv_detail = if needs_rate_downsample {
            format!(
                "Downsampled {bit_depth}-bit / {src_khz:.1} kHz → 16-bit / 44.1 kHz ALAC (windowed-sinc filter + TPDF dither)"
            )
        } else {
            format!(
                "Converted {bit_depth}-bit / 44.1 kHz → 16-bit / 44.1 kHz ALAC (TPDF dither, zero sample-rate change)"
            )
        };
        json!({
            "ok": true,
            "signal_path_modified": true,
            "volume_attenuated": vol_attenuated,
            "volume": sess.volume,
            "muted": sess.muted,
            "audio_latency_ms": sess.audio_latency_ms,
            "position_resolution_ms": 10,
            "seek_resolution_ms": 10,
            "position_reporting_lead_ms": 0,
            "output_sample_rate": RAOP_SAMPLE_RATE,
            "output_bit_depth": RAOP_BIT_DEPTH,
            "output_codec": "alac",
            "conversion_stage_name": "AirPlay Downsampler",
            "conversion_stage_detail": conv_detail,
            "signal_path_detail": "AirPlay 1 (RAOP) — 16-bit / 44.1 kHz ALAC"
        })
    } else {
        json!({
            "ok": true,
            "volume_attenuated": vol_attenuated,
            "volume": sess.volume,
            "muted": sess.muted,
            "audio_latency_ms": sess.audio_latency_ms,
            "position_resolution_ms": 10,
            "seek_resolution_ms": 10,
            "position_reporting_lead_ms": 0,
            "signal_path_detail": "AirPlay 1 (RAOP) — 16-bit / 44.1 kHz ALAC"
        })
    }
}

fn handle_trigger_prepared(req: &Value) -> Value {
    let device_id = req.get("device_id").and_then(Value::as_str).unwrap_or("");
    let Some(mut sess) = load_session(device_id) else {
        return json!({ "ok": true });
    };
    if sess.pump_id > 0 {
        let _ = host::audio_pump_control(sess.pump_id, 2, 0);
    }
    sess.paused = false;
    save_session(device_id, &sess);
    json!({
        "ok": true,
        "audio_latency_ms": sess.audio_latency_ms,
        "position_resolution_ms": 10,
        "seek_resolution_ms": 10,
        "position_reporting_lead_ms": 0,
    })
}

fn handle_pause_resume(req: &Value, pause: bool) -> Value {
    let device_id = req.get("device_id").and_then(Value::as_str).unwrap_or("");
    let Some(mut sess) = load_session(device_id) else {
        return json!({ "ok": true });
    };
    let uri = sess.session_uri.clone();
    if pause {
        // Only capture and rewind to the acoustic position when transitioning from playing -> paused;
        // repeated pause calls (such as seek-then-pause during group sync) must preserve the seek target.
        if !sess.paused {
            let acoustic_pos_ms = if sess.pump_id > 0
                && let Ok(st) = host::audio_pump_status(sess.pump_id)
            {
                let (_, pos) = compute_acoustic_playback_state(
                    st.position_ms,
                    sess.buffer_origin_ms,
                    sess.audio_latency_ms,
                    st.playing,
                    st.paused,
                    st.finished,
                    st.last_error.is_some(),
                    if st.duration_ms > 0 {
                        st.duration_ms
                    } else {
                        sess.duration_ms
                    },
                );
                pos
            } else {
                sess.buffer_origin_ms
            };
            let _ = host::audio_pump_control(sess.pump_id, 1, 0);
            let _ = rtsp_request(
                &mut sess,
                "FLUSH",
                &uri,
                &[("RTP-Info", "seq=1;rtptime=0".into())],
                None,
            );
            let rewind_frame = (acoustic_pos_ms * RAOP_SAMPLE_RATE as u64) / 1000;
            let _ = host::audio_pump_control(sess.pump_id, 3, rewind_frame);
            sess.buffer_origin_ms = acoustic_pos_ms;
            sess.paused = true;
        } else {
            let _ = host::audio_pump_control(sess.pump_id, 1, 0);
        }
    } else {
        if let Ok(record_headers) = rtsp_request(
            &mut sess,
            "RECORD",
            &uri,
            &[("Range", "npt=0-".into())],
            None,
        ) && let Some(latency_ms) = parse_audio_latency_ms(&record_headers)
        {
            sess.audio_latency_ms = latency_ms;
        }
        let _ = host::audio_pump_control(sess.pump_id, 2, 0);
        sess.paused = false;
    }
    save_session(device_id, &sess);
    json!({ "ok": true, "audio_latency_ms": sess.audio_latency_ms })
}

fn handle_seek(req: &Value) -> Value {
    let device_id = req.get("device_id").and_then(Value::as_str).unwrap_or("");
    let pos_ms = req.get("position_ms").and_then(Value::as_u64).unwrap_or(0);
    let Some(mut sess) = load_session(device_id) else {
        return json!({ "ok": true });
    };
    let target_frame = (pos_ms * RAOP_SAMPLE_RATE as u64) / 1000;
    let uri = sess.session_uri.clone();
    let _ = rtsp_request(
        &mut sess,
        "FLUSH",
        &uri,
        &[("RTP-Info", "seq=1;rtptime=0".into())],
        None,
    );
    let _ = host::audio_pump_control(sess.pump_id, 3, target_frame);
    sess.buffer_origin_ms = pos_ms;
    save_session(device_id, &sess);
    json!({ "ok": true })
}

fn handle_volume(req: &Value, is_mute: bool) -> Value {
    let device_id = req.get("device_id").and_then(Value::as_str).unwrap_or("");
    let Some(mut sess) = load_session(device_id) else {
        return json!({ "ok": true });
    };
    if is_mute {
        sess.muted = req.get("muted").and_then(Value::as_bool).unwrap_or(false);
    } else {
        sess.volume = req
            .get("volume")
            .and_then(Value::as_u64)
            .unwrap_or(100)
            .min(100) as u8;
    }
    let db = volume_percent_to_raop_db(sess.volume, sess.muted);
    let body = format!("volume: {db:.6}\r\n");
    let uri = sess.session_uri.clone();
    let _ = rtsp_request(
        &mut sess,
        "SET_PARAMETER",
        &uri,
        &[],
        Some(("text/parameters", &body)),
    );
    save_session(device_id, &sess);
    json!({
        "ok": true,
        "volume_attenuated": sess.muted || sess.volume < 100,
        "volume": sess.volume,
        "muted": sess.muted,
    })
}

fn handle_poll_state(req: &Value) -> Value {
    let device_id = req.get("device_id").and_then(Value::as_str).unwrap_or("");
    let Some(sess) = load_session(device_id) else {
        return json!({
            "status": "stopped",
            "position_ms": 0,
            "duration_ms": 0,
            "muted": false,
            "track_finished": false
        });
    };
    let vol_attenuated = sess.muted || sess.volume < 100;

    if sess.pump_id > 0
        && let Ok(st) = host::audio_pump_status(sess.pump_id)
    {
        let duration_ms = if st.duration_ms > 0 {
            st.duration_ms
        } else {
            sess.duration_ms
        };
        let (status, acoustic_pos_ms) = compute_acoustic_playback_state(
            st.position_ms,
            sess.buffer_origin_ms,
            sess.audio_latency_ms,
            st.playing,
            st.paused,
            st.finished,
            st.last_error.is_some(),
            duration_ms,
        );
        return json!({
            "status": status,
            "position_ms": acoustic_pos_ms,
            "duration_ms": duration_ms,
            "hardware_volume": sess.volume,
            "muted": sess.muted,
            "volume_attenuated": vol_attenuated,
            "audio_latency_ms": sess.audio_latency_ms,
            "track_finished": st.finished,
        });
    }

    json!({
        "status": "stopped",
        "position_ms": 0,
        "duration_ms": sess.duration_ms,
        "hardware_volume": sess.volume,
        "muted": sess.muted,
        "volume_attenuated": vol_attenuated,
        "audio_latency_ms": sess.audio_latency_ms,
        "position_resolution_ms": 10,
        "seek_resolution_ms": 10,
        "position_reporting_lead_ms": 0,
        "track_finished": false,
    })
}

fn handle_poll_clock(req: &Value) -> Value {
    let device_id = req.get("device_id").and_then(Value::as_str).unwrap_or("");
    let Some(sess) = load_session(device_id) else {
        return json!({
            "status": "stopped",
            "position_ms": 0,
            "position_resolution_ms": 10,
            "seek_resolution_ms": 10,
            "position_reporting_lead_ms": 0,
        });
    };
    if sess.pump_id > 0
        && let Ok(st) = host::audio_pump_status(sess.pump_id)
    {
        let duration_ms = if st.duration_ms > 0 {
            st.duration_ms
        } else {
            sess.duration_ms
        };
        let (status, acoustic_pos_ms) = compute_acoustic_playback_state(
            st.position_ms,
            sess.buffer_origin_ms,
            sess.audio_latency_ms,
            st.playing,
            st.paused,
            st.finished,
            st.last_error.is_some(),
            duration_ms,
        );
        return json!({
            "status": status,
            "position_ms": acoustic_pos_ms,
            "audio_latency_ms": sess.audio_latency_ms,
            "position_resolution_ms": 10,
            "seek_resolution_ms": 10,
            "position_reporting_lead_ms": 0,
        });
    }
    json!({
        "status": "stopped",
        "position_ms": 0,
        "audio_latency_ms": sess.audio_latency_ms,
        "position_resolution_ms": 10,
        "seek_resolution_ms": 10,
        "position_reporting_lead_ms": 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_audio_latency_ms_converts_raop_frames_and_rejects_invalid_values() {
        let mut h = BTreeMap::new();
        assert_eq!(parse_audio_latency_ms(&h), None);

        h.insert("audio-latency".into(), "88200".into());
        assert_eq!(parse_audio_latency_ms(&h), Some(2_000));

        h.insert("audio-latency".into(), " 99225 ".into());
        assert_eq!(parse_audio_latency_ms(&h), Some(2_250));

        h.insert("audio-latency".into(), "11025".into());
        assert_eq!(parse_audio_latency_ms(&h), Some(250));

        h.insert("audio-latency".into(), "0".into());
        assert_eq!(parse_audio_latency_ms(&h), None);

        h.insert("audio-latency".into(), "not-a-number".into());
        assert_eq!(parse_audio_latency_ms(&h), None);

        h.insert("audio-latency".into(), "999999999".into());
        assert_eq!(parse_audio_latency_ms(&h), Some(MAX_RAOP_AUDIO_LATENCY_MS));
    }

    #[test]
    fn compute_acoustic_playback_state_tracks_cold_buffer_seek_and_pause() {
        // Cold start: pump fills 2,000 ms buffer before acoustic audio exits speaker
        assert_eq!(
            compute_acoustic_playback_state(0, 0, 2_000, true, false, false, false, 180_000),
            ("buffering", 0)
        );
        assert_eq!(
            compute_acoustic_playback_state(1_950, 0, 2_000, true, false, false, false, 180_000),
            ("buffering", 0)
        );
        assert_eq!(
            compute_acoustic_playback_state(2_000, 0, 2_000, true, false, false, false, 180_000),
            ("playing", 0)
        );
        assert_eq!(
            compute_acoustic_playback_state(5_400, 0, 2_000, true, false, false, false, 180_000),
            ("playing", 3_400)
        );

        // Post-seek at 30,000 ms: receiver flushed its buffer, so 30,000..31,999 is buffering at 30,000
        assert_eq!(
            compute_acoustic_playback_state(
                31_200, 30_000, 2_000, true, false, false, false, 180_000
            ),
            ("buffering", 30_000)
        );
        assert_eq!(
            compute_acoustic_playback_state(
                32_500, 30_000, 2_000, true, false, false, false, 180_000
            ),
            ("playing", 30_500)
        );

        // Paused preserves exact seek/pause acoustic origin
        assert_eq!(
            compute_acoustic_playback_state(
                30_000, 30_000, 2_000, false, true, false, false, 180_000
            ),
            ("paused", 30_000)
        );
    }
}
