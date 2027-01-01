//! # Resonance Plugin SDK (ABI v1)
//!
//! Lightweight, ergonomic Rust SDK for writing isolated, cross-platform WebAssembly
//! (`.rplugin`) plugins for **Resonance** (`wasm32-unknown-unknown`).
//!
//! Plugins run inside Resonance's memory-safe, fuel-metered WebAssembly sandbox with zero
//! ambient authority. A plugin can implement:
//! - **Audio DSP** (`audio_dsp`): software volume, headphone crossfeed, parametric EQ, room correction.
//! - **Music Source** (`music_source`): lossless streaming services (Qobuz, TIDAL, Apple Music, etc.).
//! - **Renderer Protocol** (`renderer_protocol`): custom network audio streamer / speaker protocols.
//! - **Metadata Provider** (`metadata_provider`): additional lyrics sources, editorial biographies, and image galleries.
//! - **Discover Provider** (`discover_provider`): external recommendation shelves matched against the local library.
//! - **Playback Observer** (`playback_observer`): passive async scrobblers and listening telemetry sinks.
//!
//! See `docs/PLUGINS.md` in the Resonance repository for the full ABI reference and walkthroughs.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// Current Resonance Plugin ABI version. Every plugin must return this from `res_api_version`.
pub const RESONANCE_PLUGIN_ABI_VERSION: i32 = 1;

/// Log severity levels accepted by `resonance.log`.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Error = 1,
    Warn = 2,
    Info = 3,
    Debug = 4,
}

/// Configuration payload passed by Resonance to `res_dsp_configure`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DspConfigurePayload {
    pub sample_rate: u32,
    pub channels: u8,
    pub bit_depth: u8,
    #[serde(default)]
    pub settings: Map<String, Value>,
}

/// Output audio format returned by optional `res_dsp_negotiate_output`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DspOutputFormat {
    pub sample_rate: u32,
    pub channels: u8,
    pub bit_depth: u8,
}

/// Biquad filter kinds accepted by `resonance.dsp_biquad_coeffs`.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BiquadKind {
    Peaking = 0,
    LowShelf = 1,
    HighShelf = 2,
    LowPass = 3,
    HighPass = 4,
    Notch = 5,
    BandPass = 6,
    AllPass = 7,
}

/// Request payload passed by Resonance to optional `res_ui_evaluate`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiEvaluatePayload {
    pub sample_rate: u32,
    #[serde(default)]
    pub settings: Map<String, Value>,
}

/// Request payload passed by Resonance to optional `res_ui_action`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiActionPayload {
    pub action_id: String,
    #[serde(default)]
    pub input_text: Option<String>,
    #[serde(default)]
    pub settings: Map<String, Value>,
}

/// Outbound HTTP request sent through the capability-gated `resonance.http_request` import.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostHttpRequest {
    pub method: String,
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: Option<String>,
}

/// Response returned by `resonance.http_request`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostHttpResponse {
    pub status: u16,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub error: Option<String>,
}

/// LAN SSDP discovery entry returned by `host::net_ssdp_discover`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostSsdpEntry {
    pub location: String,
    #[serde(default)]
    pub usn: String,
    #[serde(default)]
    pub server: String,
    #[serde(default)]
    pub st: String,
}

/// LAN mDNS/DNS-SD discovery entry returned by `host::net_mdns_discover`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostMdnsEntry {
    pub instance: String,
    pub ip: String,
    pub port: u16,
    #[serde(default)]
    pub txt: BTreeMap<String, String>,
}

/// Control op codes passed to `host::audio_pump_control`.
pub const AUDIO_PUMP_OP_PAUSE: i32 = 1;
pub const AUDIO_PUMP_OP_RESUME: i32 = 2;
pub const AUDIO_PUMP_OP_SEEK_FRAME: i32 = 3;
pub const AUDIO_PUMP_OP_STOP: i32 = 4;

fn default_one() -> u32 {
    1
}

/// Configuration for `host::audio_pump_start`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostAudioPumpConfig {
    pub stream_url: String,
    pub udp_handle: i32,
    pub target_host: String,
    pub target_port: u16,
    pub sample_rate: u32,
    pub bit_depth: u8,
    pub channels: u8,
    pub frames_per_packet: usize,
    #[serde(default)]
    pub session_id: u32,
    #[serde(default = "default_one")]
    pub initial_seq: u32,
    #[serde(default)]
    pub initial_rtp_ts: u32,
    #[serde(default)]
    pub format_hint: Option<String>,
    /// When `true`, the host decodes the source losslessly at its native sample rate into
    /// interleaved stereo `f32` PCM (zero host resampling) and streams it to the plugin's
    /// optional `res_renderer_stream_init` / `res_renderer_stream_push_f32` /
    /// `res_renderer_stream_pull_packet` exports. When `false` (default), strict bit-exact
    /// `i16` PCM at `sample_rate` is passed to `res_renderer_encode_packet`.
    #[serde(default)]
    pub source_pcm_f32: bool,
    /// When `true`, decode and arm the audio pump in a paused state without transmitting UDP
    /// packets until `audio_pump_control(id, AUDIO_PUMP_OP_RESUME, 0)` is issued.
    #[serde(default)]
    pub start_paused: bool,
}

impl Default for HostAudioPumpConfig {
    fn default() -> Self {
        Self {
            stream_url: String::new(),
            udp_handle: 0,
            target_host: String::new(),
            target_port: 0,
            sample_rate: 0,
            bit_depth: 0,
            channels: 0,
            frames_per_packet: 0,
            session_id: 0,
            initial_seq: 1,
            initial_rtp_ts: 0,
            format_hint: None,
            source_pcm_f32: false,
            start_paused: false,
        }
    }
}

/// Live status returned by `host::audio_pump_status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostAudioPumpStatus {
    pub playing: bool,
    pub paused: bool,
    pub finished: bool,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub packets_sent: u64,
    #[serde(default)]
    pub last_error: Option<String>,
}

/// Result of `host::net_tcp_read`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TcpReadResult {
    Data(Vec<u8>),
    Eof,
    Timeout,
}

/// Pack a `(ptr, len)` pair into the `i64` ABI return value used by `res_source_call`,
/// `res_renderer_call`, `res_metadata_call`, `res_discover_call`, `res_event_call`,
/// `res_ui_evaluate`, and `res_ui_action`:
/// upper 32 bits = pointer, lower 32 bits = byte length.
#[inline]
pub fn pack_ptr_len(ptr: i32, len: i32) -> i64 {
    (((ptr as u32) as u64) << 32 | ((len as u32) as u64)) as i64
}

/// Unpack a `(ptr, len)` pair from an `i64` ABI return value.
#[inline]
pub fn unpack_ptr_len(packed: i64) -> (u32, u32) {
    let raw = packed as u64;
    ((raw >> 32) as u32, (raw & 0xFFFF_FFFF) as u32)
}

/// Capability-gated host imports provided by the Resonance sandbox under module `"resonance"`.
#[cfg(target_arch = "wasm32")]
pub mod host {
    use super::*;

    #[link(wasm_import_module = "resonance")]
    unsafe extern "C" {
        #[link_name = "log"]
        fn raw_log(level: i32, ptr: i32, len: i32);
        #[link_name = "kv_get"]
        fn raw_kv_get(key_ptr: i32, key_len: i32, out_ptr: i32, out_cap: i32) -> i32;
        #[link_name = "kv_set"]
        fn raw_kv_set(key_ptr: i32, key_len: i32, val_ptr: i32, val_len: i32) -> i32;
        #[link_name = "http_request"]
        fn raw_http_request(req_ptr: i32, req_len: i32, out_ptr: i32, out_cap: i32) -> i32;
        #[link_name = "blob_len"]
        fn raw_blob_len(key_ptr: i32, key_len: i32) -> i32;
        #[link_name = "blob_read"]
        fn raw_blob_read(
            key_ptr: i32,
            key_len: i32,
            offset: i32,
            out_ptr: i32,
            out_cap: i32,
        ) -> i32;
        #[link_name = "dsp_fft_f64"]
        fn raw_dsp_fft_f64(re_ptr: i32, im_ptr: i32, len: i32, inverse: i32) -> i32;
        #[link_name = "dsp_convolve_f64"]
        fn raw_dsp_convolve_f64(
            in_ptr: i32,
            in_len: i32,
            ir_ptr: i32,
            ir_len: i32,
            out_ptr: i32,
        ) -> i32;
        #[link_name = "dsp_biquad_coeffs"]
        fn raw_dsp_biquad_coeffs(
            kind: i32,
            sample_rate: f64,
            freq_hz: f64,
            gain_db: f64,
            q: f64,
            out_ptr: i32,
        ) -> i32;
        #[link_name = "dsp_biquad_response"]
        fn raw_dsp_biquad_response(
            coeffs_ptr: i32,
            num_sections: i32,
            sample_rate: f64,
            freqs_ptr: i32,
            out_db_ptr: i32,
            num_freqs: i32,
        ) -> i32;
        // LAN network & audio pump imports
        #[link_name = "net_ssdp_discover"]
        fn raw_net_ssdp_discover(
            st_ptr: i32,
            st_len: i32,
            timeout_ms: i32,
            out_ptr: i32,
            out_cap: i32,
        ) -> i32;
        #[link_name = "net_mdns_discover"]
        fn raw_net_mdns_discover(
            svc_ptr: i32,
            svc_len: i32,
            timeout_ms: i32,
            out_ptr: i32,
            out_cap: i32,
        ) -> i32;
        #[link_name = "net_tcp_connect"]
        fn raw_net_tcp_connect(
            host_ptr: i32,
            host_len: i32,
            port: i32,
            use_tls: i32,
            insecure_lan_tls: i32,
            timeout_ms: i32,
        ) -> i32;
        #[link_name = "net_tcp_write"]
        fn raw_net_tcp_write(handle: i32, ptr: i32, len: i32) -> i32;
        #[link_name = "net_tcp_read"]
        fn raw_net_tcp_read(handle: i32, out_ptr: i32, out_cap: i32, timeout_ms: i32) -> i32;
        #[link_name = "net_tcp_close"]
        fn raw_net_tcp_close(handle: i32) -> i32;
        #[link_name = "net_udp_bind"]
        fn raw_net_udp_bind(local_port: i32) -> i32;
        #[link_name = "net_udp_local_port"]
        fn raw_net_udp_local_port(handle: i32) -> i32;
        #[link_name = "net_udp_send"]
        fn raw_net_udp_send(
            handle: i32,
            host_ptr: i32,
            host_len: i32,
            port: i32,
            data_ptr: i32,
            data_len: i32,
        ) -> i32;
        #[link_name = "net_udp_close"]
        fn raw_net_udp_close(handle: i32) -> i32;
        #[link_name = "audio_pump_start"]
        fn raw_audio_pump_start(cfg_ptr: i32, cfg_len: i32) -> i32;
        #[link_name = "audio_pump_control"]
        fn raw_audio_pump_control(pump_id: i32, op: i32, arg: i64) -> i32;
        #[link_name = "audio_pump_status"]
        fn raw_audio_pump_status(pump_id: i32, out_ptr: i32, out_cap: i32) -> i32;
    }

    pub fn log(level: LogLevel, message: &str) {
        unsafe {
            raw_log(level as i32, message.as_ptr() as i32, message.len() as i32);
        }
    }

    pub fn kv_get(key: &str) -> Option<Vec<u8>> {
        let cap = 65_536usize;
        let mut buf: Vec<u8> = Vec::with_capacity(cap);
        let n = unsafe {
            raw_kv_get(
                key.as_ptr() as i32,
                key.len() as i32,
                buf.as_mut_ptr() as i32,
                cap as i32,
            )
        };
        if n < 0 {
            None
        } else {
            unsafe { buf.set_len((n as usize).min(cap)) };
            Some(buf)
        }
    }

    pub fn kv_set(key: &str, value: &[u8]) -> Result<(), i32> {
        let rc = unsafe {
            raw_kv_set(
                key.as_ptr() as i32,
                key.len() as i32,
                value.as_ptr() as i32,
                value.len() as i32,
            )
        };
        if rc == 0 { Ok(()) } else { Err(rc) }
    }

    pub fn http_request(req: &HostHttpRequest) -> Result<HostHttpResponse, String> {
        let payload = serde_json::to_vec(req).map_err(|e| e.to_string())?;
        // Match host MAX_PLUGIN_HTTP_BODY_BYTES (4 MiB) plus JSON response envelope overhead.
        let cap = 4 * 1024 * 1024 + 65_536usize;
        let mut buf: Vec<u8> = Vec::with_capacity(cap);
        let n = unsafe {
            raw_http_request(
                payload.as_ptr() as i32,
                payload.len() as i32,
                buf.as_mut_ptr() as i32,
                cap as i32,
            )
        };
        if n == -4 {
            return Err(
                "host http_request response exceeded 4 MiB guest buffer capacity (use smaller paginated requests)".into(),
            );
        }
        if n < 0 {
            return Err(format!("host http_request failed with code {n}"));
        }
        unsafe { buf.set_len((n as usize).min(cap)) };
        serde_json::from_slice(&buf).map_err(|e| e.to_string())
    }

    pub fn net_ssdp_discover(st: &str, timeout_ms: u32) -> Result<Vec<HostSsdpEntry>, String> {
        let cap = 256 * 1024usize;
        let mut buf: Vec<u8> = Vec::with_capacity(cap);
        let n = unsafe {
            raw_net_ssdp_discover(
                st.as_ptr() as i32,
                st.len() as i32,
                timeout_ms as i32,
                buf.as_mut_ptr() as i32,
                cap as i32,
            )
        };
        if n == -4 {
            return Err("SSDP discovery response exceeded 256 KiB guest buffer capacity".into());
        }
        if n < 0 {
            return Err(format!("SSDP discovery failed (code {n})"));
        }
        unsafe { buf.set_len((n as usize).min(cap)) };
        serde_json::from_slice(&buf).map_err(|e| e.to_string())
    }

    pub fn net_mdns_discover(service: &str, timeout_ms: u32) -> Result<Vec<HostMdnsEntry>, String> {
        let cap = 256 * 1024usize;
        let mut buf: Vec<u8> = Vec::with_capacity(cap);
        let n = unsafe {
            raw_net_mdns_discover(
                service.as_ptr() as i32,
                service.len() as i32,
                timeout_ms as i32,
                buf.as_mut_ptr() as i32,
                cap as i32,
            )
        };
        if n == -4 {
            return Err("mDNS discovery response exceeded 256 KiB guest buffer capacity".into());
        }
        if n < 0 {
            return Err(format!("mDNS discovery failed (code {n})"));
        }
        unsafe { buf.set_len((n as usize).min(cap)) };
        serde_json::from_slice(&buf).map_err(|e| e.to_string())
    }

    pub fn net_tcp_connect(
        host: &str,
        port: u16,
        use_tls: bool,
        insecure_lan_tls: bool,
        timeout_ms: u32,
    ) -> Result<i32, String> {
        let h = unsafe {
            raw_net_tcp_connect(
                host.as_ptr() as i32,
                host.len() as i32,
                port as i32,
                i32::from(use_tls),
                i32::from(insecure_lan_tls),
                timeout_ms as i32,
            )
        };
        if h <= 0 {
            Err(format!("TCP connect to {host}:{port} failed (code {h})"))
        } else {
            Ok(h)
        }
    }

    pub fn net_tcp_write(handle: i32, data: &[u8]) -> Result<usize, String> {
        let n = unsafe { raw_net_tcp_write(handle, data.as_ptr() as i32, data.len() as i32) };
        if n < 0 {
            Err(format!("TCP write failed (code {n})"))
        } else {
            Ok(n as usize)
        }
    }

    pub fn net_tcp_read(handle: i32, max_len: usize, timeout_ms: u32) -> Result<TcpReadResult, String> {
        let cap = max_len.clamp(1, 256 * 1024);
        let mut buf: Vec<u8> = Vec::with_capacity(cap);
        let n = unsafe {
            raw_net_tcp_read(
                handle,
                buf.as_mut_ptr() as i32,
                cap as i32,
                timeout_ms as i32,
            )
        };
        if n == -3 {
            Ok(TcpReadResult::Timeout)
        } else if n == 0 {
            Ok(TcpReadResult::Eof)
        } else if n < 0 {
            Err(format!("TCP read failed (code {n})"))
        } else {
            unsafe { buf.set_len((n as usize).min(cap)) };
            Ok(TcpReadResult::Data(buf))
        }
    }

    pub fn net_tcp_close(handle: i32) {
        unsafe {
            let _ = raw_net_tcp_close(handle);
        }
    }

    pub fn net_udp_bind(local_port: u16) -> Result<i32, String> {
        let h = unsafe { raw_net_udp_bind(local_port as i32) };
        if h <= 0 {
            Err(format!("UDP bind failed (code {h})"))
        } else {
            Ok(h)
        }
    }

    pub fn net_udp_local_port(handle: i32) -> Result<u16, String> {
        let p = unsafe { raw_net_udp_local_port(handle) };
        if p <= 0 {
            Err(format!("UDP local_port failed (code {p})"))
        } else {
            Ok(p as u16)
        }
    }

    pub fn net_udp_send(handle: i32, host: &str, port: u16, data: &[u8]) -> Result<usize, String> {
        let n = unsafe {
            raw_net_udp_send(
                handle,
                host.as_ptr() as i32,
                host.len() as i32,
                port as i32,
                data.as_ptr() as i32,
                data.len() as i32,
            )
        };
        if n < 0 {
            Err(format!("UDP send failed (code {n})"))
        } else {
            Ok(n as usize)
        }
    }

    pub fn net_udp_close(handle: i32) {
        unsafe {
            let _ = raw_net_udp_close(handle);
        }
    }

    pub fn audio_pump_start(cfg: &HostAudioPumpConfig) -> Result<i32, String> {
        let bytes = serde_json::to_vec(cfg).map_err(|e| e.to_string())?;
        let id = unsafe { raw_audio_pump_start(bytes.as_ptr() as i32, bytes.len() as i32) };
        if id == -422 {
            Err("BitPerfectBlocked: source audio format rejected by strict CD-quality / bit-perfect floor".into())
        } else if id <= 0 {
            Err(format!("audio pump start failed (code {id})"))
        } else {
            Ok(id)
        }
    }

    /// Control a running audio pump: `op`: 1=pause, 2=resume, 3=seek_frame, 4=stop.
    pub fn audio_pump_control(pump_id: i32, op: i32, arg: u64) -> Result<(), String> {
        let rc = unsafe { raw_audio_pump_control(pump_id, op, arg as i64) };
        if rc == 0 {
            Ok(())
        } else {
            Err(format!("audio pump control failed (code {rc})"))
        }
    }

    pub fn audio_pump_status(pump_id: i32) -> Result<HostAudioPumpStatus, String> {
        let cap = 4096usize;
        let mut buf: Vec<u8> = Vec::with_capacity(cap);
        let n = unsafe { raw_audio_pump_status(pump_id, buf.as_mut_ptr() as i32, cap as i32) };
        if n < 0 {
            return Err(format!("audio pump status failed (code {n})"));
        }
        unsafe { buf.set_len((n as usize).min(cap)) };
        serde_json::from_slice(&buf).map_err(|e| e.to_string())
    }

    /// Return byte length of a user-uploaded binary file (e.g. `.wav` IR) for `key`, or `None`.
    pub fn blob_len(key: &str) -> Option<usize> {
        let n = unsafe { raw_blob_len(key.as_ptr() as i32, key.len() as i32) };
        if n < 0 { None } else { Some(n as usize) }
    }

    /// Read a chunk of a user-uploaded binary file at `offset` into `out`.
    pub fn blob_read(key: &str, offset: usize, out: &mut [u8]) -> Option<usize> {
        let n = unsafe {
            raw_blob_read(
                key.as_ptr() as i32,
                key.len() as i32,
                offset as i32,
                out.as_mut_ptr() as i32,
                out.len() as i32,
            )
        };
        if n < 0 { None } else { Some(n as usize) }
    }

    /// Read an entire uploaded binary blob into memory in chunks.
    pub fn blob_read_all(key: &str) -> Option<Vec<u8>> {
        let total = blob_len(key)?;
        let mut data: Vec<u8> = Vec::with_capacity(total);
        let mut offset = 0;
        while offset < total {
            let chunk = (total - offset).min(1024 * 1024);
            let n = unsafe {
                raw_blob_read(
                    key.as_ptr() as i32,
                    key.len() as i32,
                    offset as i32,
                    data.as_mut_ptr().add(offset) as i32,
                    chunk as i32,
                )
            };
            if n < 0 {
                return None;
            }
            let read = (n as usize).min(chunk);
            if read == 0 {
                break;
            }
            offset += read;
            unsafe { data.set_len(offset) };
        }
        Some(data)
    }

    /// Host-accelerated native 64-bit radix-2 in-place FFT.
    pub fn dsp_fft_f64(re: &mut [f64], im: &mut [f64], inverse: bool) -> Result<(), i32> {
        if re.len() != im.len() {
            return Err(-2);
        }
        let rc = unsafe {
            raw_dsp_fft_f64(
                re.as_mut_ptr() as i32,
                im.as_mut_ptr() as i32,
                re.len() as i32,
                if inverse { 1 } else { 0 },
            )
        };
        if rc == 0 { Ok(()) } else { Err(rc) }
    }

    /// Host-accelerated native 64-bit FFT linear convolution (`out.len() >= input.len() + ir.len() - 1`).
    pub fn dsp_convolve_f64(input: &[f64], ir: &[f64], out: &mut [f64]) -> Result<usize, i32> {
        let needed = input.len() + ir.len().saturating_sub(1);
        if out.len() < needed {
            return Err(-2);
        }
        let n = unsafe {
            raw_dsp_convolve_f64(
                input.as_ptr() as i32,
                input.len() as i32,
                ir.as_ptr() as i32,
                ir.len() as i32,
                out.as_mut_ptr() as i32,
            )
        };
        if n < 0 { Err(n) } else { Ok(n as usize) }
    }

    /// Host-accelerated 64-bit Audio EQ Cookbook biquad coefficient design (`[b0, b1, b2, a1, a2]`).
    pub fn dsp_biquad_coeffs(
        kind: BiquadKind,
        sample_rate: f64,
        freq_hz: f64,
        gain_db: f64,
        q: f64,
    ) -> Result<[f64; 5], i32> {
        let mut out = [0.0_f64; 5];
        let rc = unsafe {
            raw_dsp_biquad_coeffs(
                kind as i32,
                sample_rate,
                freq_hz,
                gain_db,
                q,
                out.as_mut_ptr() as i32,
            )
        };
        if rc == 0 { Ok(out) } else { Err(rc) }
    }

    /// Host-accelerated 64-bit cascaded biquad magnitude response (dB) over `freqs_hz`.
    pub fn dsp_biquad_response(
        sections: &[[f64; 5]],
        sample_rate: f64,
        freqs_hz: &[f64],
        out_db: &mut [f64],
    ) -> Result<(), i32> {
        if out_db.len() < freqs_hz.len() {
            return Err(-2);
        }
        let rc = unsafe {
            raw_dsp_biquad_response(
                sections.as_ptr() as i32,
                sections.len() as i32,
                sample_rate,
                freqs_hz.as_ptr() as i32,
                out_db.as_mut_ptr() as i32,
                freqs_hz.len() as i32,
            )
        };
        if rc == 0 { Ok(()) } else { Err(rc) }
    }
}

/// Native stub module so plugin crates can run `cargo test` on the host architecture.
#[cfg(not(target_arch = "wasm32"))]
pub mod host {
    use super::*;

    pub fn log(_level: LogLevel, _message: &str) {}
    pub fn kv_get(_key: &str) -> Option<Vec<u8>> {
        None
    }
    pub fn kv_set(_key: &str, _value: &[u8]) -> Result<(), i32> {
        Ok(())
    }
    pub fn http_request(_req: &HostHttpRequest) -> Result<HostHttpResponse, String> {
        Err("host::http_request is only available inside the Resonance WASM sandbox".into())
    }
    pub fn net_ssdp_discover(_st: &str, _timeout_ms: u32) -> Result<Vec<HostSsdpEntry>, String> {
        Err("host::net_ssdp_discover is only available inside the Resonance WASM sandbox".into())
    }
    pub fn net_mdns_discover(
        _service: &str,
        _timeout_ms: u32,
    ) -> Result<Vec<HostMdnsEntry>, String> {
        Err("host::net_mdns_discover is only available inside the Resonance WASM sandbox".into())
    }
    pub fn net_tcp_connect(
        _host: &str,
        _port: u16,
        _use_tls: bool,
        _insecure_lan_tls: bool,
        _timeout_ms: u32,
    ) -> Result<i32, String> {
        Err("host::net_tcp_connect is only available inside the Resonance WASM sandbox".into())
    }
    pub fn net_tcp_write(_handle: i32, _data: &[u8]) -> Result<usize, String> {
        Err("host::net_tcp_write is only available inside the Resonance WASM sandbox".into())
    }
    pub fn net_tcp_read(
        _handle: i32,
        _max_len: usize,
        _timeout_ms: u32,
    ) -> Result<TcpReadResult, String> {
        Err("host::net_tcp_read is only available inside the Resonance WASM sandbox".into())
    }
    pub fn net_tcp_close(_handle: i32) {}
    pub fn net_udp_bind(_local_port: u16) -> Result<i32, String> {
        Err("host::net_udp_bind is only available inside the Resonance WASM sandbox".into())
    }
    pub fn net_udp_local_port(_handle: i32) -> Result<u16, String> {
        Err("host::net_udp_local_port is only available inside the Resonance WASM sandbox".into())
    }
    pub fn net_udp_send(
        _handle: i32,
        _host: &str,
        _port: u16,
        _data: &[u8],
    ) -> Result<usize, String> {
        Err("host::net_udp_send is only available inside the Resonance WASM sandbox".into())
    }
    pub fn net_udp_close(_handle: i32) {}
    pub fn audio_pump_start(_cfg: &HostAudioPumpConfig) -> Result<i32, String> {
        Err("host::audio_pump_start is only available inside the Resonance WASM sandbox".into())
    }
    pub fn audio_pump_control(_pump_id: i32, _op: i32, _arg: u64) -> Result<(), String> {
        Err("host::audio_pump_control is only available inside the Resonance WASM sandbox".into())
    }
    pub fn audio_pump_status(_pump_id: i32) -> Result<HostAudioPumpStatus, String> {
        Err("host::audio_pump_status is only available inside the Resonance WASM sandbox".into())
    }
    pub fn blob_len(_key: &str) -> Option<usize> {
        None
    }
    pub fn blob_read(_key: &str, _offset: usize, _out: &mut [u8]) -> Option<usize> {
        None
    }
    pub fn blob_read_all(_key: &str) -> Option<Vec<u8>> {
        None
    }
    pub fn dsp_fft_f64(_re: &mut [f64], _im: &mut [f64], _inverse: bool) -> Result<(), i32> {
        Err(-2)
    }
    pub fn dsp_convolve_f64(input: &[f64], ir: &[f64], out: &mut [f64]) -> Result<usize, i32> {
        let out_len = input.len() + ir.len().saturating_sub(1);
        if out.len() < out_len || input.is_empty() || ir.is_empty() {
            return Err(-2);
        }
        out[..out_len].fill(0.0);
        for (i, &x) in input.iter().enumerate() {
            for (k, &h) in ir.iter().enumerate() {
                out[i + k] += x * h;
            }
        }
        Ok(out_len)
    }
    pub fn dsp_biquad_coeffs(
        _kind: BiquadKind,
        _sample_rate: f64,
        _freq_hz: f64,
        _gain_db: f64,
        _q: f64,
    ) -> Result<[f64; 5], i32> {
        Ok([1.0, 0.0, 0.0, 0.0, 0.0])
    }
    pub fn dsp_biquad_response(
        _sections: &[[f64; 5]],
        _sample_rate: f64,
        freqs_hz: &[f64],
        out_db: &mut [f64],
    ) -> Result<(), i32> {
        if out_db.len() < freqs_hz.len() {
            return Err(-2);
        }
        out_db[..freqs_hz.len()].fill(0.0);
        Ok(())
    }
}

/// Trait implemented by third-party Rust Audio DSP plugins.
pub trait DspPlugin: Default {
    fn configure(&mut self, cfg: &DspConfigurePayload) -> Result<(), String>;
    fn reset(&mut self) {}
    fn negotiate_output(&self, input: DspOutputFormat) -> DspOutputFormat {
        input
    }
    fn process_f64(&mut self, samples: &mut [f64], channels: u8, sample_rate: u32);
    /// Optional out-of-place transform for rate- or channel-changing DSP plugins
    /// (`res_dsp_transform_f64`). Defaults to copying `input` into `output` and delegating
    /// to [`Self::process_f64`], returning the number of frames written.
    fn transform_f64(
        &mut self,
        input: &[f64],
        output: &mut [f64],
        in_channels: u8,
        out_channels: u8,
        in_rate: u32,
        out_rate: u32,
    ) -> usize {
        if in_channels == out_channels && in_rate == out_rate && in_channels > 0 {
            let n = input.len().min(output.len());
            output[..n].copy_from_slice(&input[..n]);
            self.process_f64(&mut output[..n], in_channels, in_rate);
            n / (in_channels as usize)
        } else {
            0
        }
    }
    fn describe_stage(&self) -> String;
}

/// Trait implemented by third-party Rust Music Source plugins.
pub trait SourcePlugin: Default {
    fn handle_request(&mut self, request: Value) -> Value;
}

/// Trait implemented by third-party Rust Renderer Protocol plugins.
pub trait RendererPlugin: Default {
    fn handle_request(&mut self, request: Value) -> Value;
}

/// Track descriptor passed to `res_metadata_call` for `op = "fetch_lyrics"`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MetadataTrackQuery {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub year: Option<i32>,
    #[serde(default)]
    pub track_number: Option<i32>,
    #[serde(default)]
    pub isrc: Option<String>,
    #[serde(default)]
    pub musicbrainz_recording_id: Option<String>,
}

/// Artist descriptor passed to `res_metadata_call` for `op = "fetch_artist_info"`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MetadataArtistQuery {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub album_title: Option<String>,
    #[serde(default)]
    pub musicbrainz_artist_id: Option<String>,
}

/// Album descriptor passed to `res_metadata_call` for `op = "fetch_album_info"`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MetadataAlbumQuery {
    #[serde(default)]
    pub id: Option<String>,
    pub title: String,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub year: Option<i32>,
    #[serde(default)]
    pub musicbrainz_release_id: Option<String>,
}

/// Lyrics response returned by a `metadata_provider` plugin for `op = "fetch_lyrics"`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MetadataLyricsResult {
    #[serde(default)]
    pub found: bool,
    #[serde(default)]
    pub synced_lyrics: Option<String>,
    #[serde(default)]
    pub plain_lyrics: Option<String>,
    #[serde(default)]
    pub attribution: Option<String>,
    #[serde(default)]
    pub source_url: Option<String>,
    #[serde(default)]
    pub unsupported: bool,
    #[serde(default)]
    pub rate_limited: bool,
    #[serde(default)]
    pub retry_after_secs: Option<u64>,
    #[serde(default)]
    pub message: Option<String>,
}

/// Plain-text editorial section returned by a `metadata_provider` plugin.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MetadataSectionInput {
    pub title: String,
    pub body: String,
    #[serde(default)]
    pub source_url: Option<String>,
    #[serde(default)]
    pub attribution: Option<String>,
}

/// External raster image candidate returned by a `metadata_provider` plugin.
/// The host validates `url` against `permissions.allowed_hosts`, downloads, decodes,
/// strips metadata, re-encodes, and stores the image in an isolated plugin media cache.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MetadataImageInput {
    pub url: String,
    #[serde(default)]
    pub caption: Option<String>,
    #[serde(default)]
    pub attribution: Option<String>,
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default)]
    pub source_url: Option<String>,
}

/// Artist dossier response returned by a `metadata_provider` plugin for `op = "fetch_artist_info"`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MetadataArtistResult {
    #[serde(default)]
    pub found: bool,
    #[serde(default)]
    pub bio: Option<String>,
    #[serde(default)]
    pub similar_artists: Vec<String>,
    #[serde(default)]
    pub sections: Vec<MetadataSectionInput>,
    #[serde(default)]
    pub images: Vec<MetadataImageInput>,
    #[serde(default)]
    pub unsupported: bool,
    #[serde(default)]
    pub rate_limited: bool,
    #[serde(default)]
    pub retry_after_secs: Option<u64>,
    #[serde(default)]
    pub message: Option<String>,
}

/// Album dossier response returned by a `metadata_provider` plugin for `op = "fetch_album_info"`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MetadataAlbumResult {
    #[serde(default)]
    pub found: bool,
    #[serde(default)]
    pub album_notes: Option<String>,
    #[serde(default)]
    pub record_label: Option<String>,
    #[serde(default)]
    pub catalog_number: Option<String>,
    #[serde(default)]
    pub release_date: Option<String>,
    #[serde(default)]
    pub sections: Vec<MetadataSectionInput>,
    #[serde(default)]
    pub images: Vec<MetadataImageInput>,
    #[serde(default)]
    pub unsupported: bool,
    #[serde(default)]
    pub rate_limited: bool,
    #[serde(default)]
    pub retry_after_secs: Option<u64>,
    #[serde(default)]
    pub message: Option<String>,
}

/// Trait implemented by third-party Rust Metadata Provider plugins (`res_metadata_call`).
pub trait MetadataPlugin: Default {
    fn handle_request(&mut self, request: Value) -> Value;
}

/// Single recommendation card emitted by a `discover_provider` plugin inside a shelf.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiscoverItemInput {
    pub artist: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub source_url: Option<String>,
    #[serde(default)]
    pub image_url: Option<String>,
}

/// Discovery shelf returned by a `discover_provider` plugin for `op = "fetch_discover"`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiscoverShelfInput {
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub items: Vec<DiscoverItemInput>,
}

/// Response returned by a `discover_provider` plugin for `op = "fetch_discover"`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiscoverFetchResult {
    #[serde(default)]
    pub shelves: Vec<DiscoverShelfInput>,
}

/// Trait implemented by third-party Rust Discover Provider plugins (`res_discover_call`).
pub trait DiscoverProviderPlugin: Default {
    fn handle_request(&mut self, request: Value) -> Value;
}

/// Track snapshot delivered to a `playback_observer` plugin (`res_event_call`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlaybackEventTrack {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub track_number: Option<u32>,
    #[serde(default)]
    pub disc_number: Option<u32>,
    #[serde(default)]
    pub year: Option<i32>,
    #[serde(default)]
    pub genre: Option<String>,
    #[serde(default)]
    pub isrc: Option<String>,
    #[serde(default)]
    pub musicbrainz_recording_id: Option<String>,
}

/// Event payload delivered to a `playback_observer` plugin via `res_event_call`
/// (`op`: `"now_playing"`, `"scrobble"`, `"feedback"`, or `"test_connection"`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlaybackEventPayload {
    pub op: String,
    #[serde(default)]
    pub settings: Map<String, Value>,
    #[serde(default)]
    pub zone_id: Option<String>,
    #[serde(default)]
    pub started_at: Option<i64>,
    #[serde(default)]
    pub ended_at: Option<i64>,
    #[serde(default)]
    pub listened_ms: Option<u64>,
    #[serde(default)]
    pub track_duration_ms: Option<u64>,
    #[serde(default)]
    pub completed: Option<bool>,
    #[serde(default)]
    pub skipped_early: Option<bool>,
    #[serde(default)]
    pub explicit_start: Option<bool>,
    #[serde(default)]
    pub action: Option<String>,
    #[serde(default)]
    pub track: Option<PlaybackEventTrack>,
}

/// Trait implemented by third-party Rust Playback Observer plugins (`res_event_call`).
pub trait PlaybackObserverPlugin: Default {
    fn handle_request(&mut self, request: Value) -> Value;
}

/// Helper to export standard ABI v1 byte allocator (`res_alloc`, `res_dealloc`) and `res_api_version`.
///
/// Allocates `Vec<u8>` buffers matching JSON RPC plugins that return leaked `Vec<u8>` payloads.
/// DSP plugins casting `res_alloc` pointers to `f64` should either read/write little-endian bytes
/// (`f64::from_le_bytes` / `to_le_bytes`) or provide an 8-byte-aligned allocator.
#[macro_export]
macro_rules! export_plugin_core {
    () => {
        #[unsafe(no_mangle)]
        pub extern "C" fn res_api_version() -> i32 {
            $crate::RESONANCE_PLUGIN_ABI_VERSION
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn res_alloc(len: i32) -> i32 {
            if len <= 0 {
                return 0;
            }
            let mut buf = Vec::<u8>::with_capacity(len as usize);
            let ptr = buf.as_mut_ptr();
            std::mem::forget(buf);
            ptr as i32
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn res_dealloc(ptr: i32, len: i32) {
            if ptr == 0 || len <= 0 {
                return;
            }
            unsafe {
                let _ = Vec::<u8>::from_raw_parts(ptr as *mut u8, 0, len as usize);
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pack_unpack_ptr_len_roundtrip() {
        let packed = pack_ptr_len(65536, 4096);
        assert_eq!(unpack_ptr_len(packed), (65536, 4096));
    }

    #[test]
    fn test_discover_and_observer_dtos_roundtrip() {
        let discover = DiscoverFetchResult {
            shelves: vec![DiscoverShelfInput {
                title: "Federated Picks".into(),
                subtitle: Some("#NowPlaying".into()),
                items: vec![DiscoverItemInput {
                    artist: "Miles Davis".into(),
                    title: Some("So What".into()),
                    album: Some("Kind of Blue".into()),
                    reason: Some("Shared on Mastodon".into()),
                    author: Some("@jazz@example.social".into()),
                    source_url: Some("https://example.social/@jazz/1".into()),
                    image_url: None,
                }],
            }],
        };
        let encoded = serde_json::to_string(&discover).unwrap();
        let decoded: DiscoverFetchResult = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.shelves.len(), 1);
        assert_eq!(decoded.shelves[0].items[0].artist, "Miles Davis");

        let event_json = serde_json::json!({
            "op": "scrobble",
            "zone_id": "local-dac",
            "started_at": 1700000000,
            "ended_at": 1700000240,
            "listened_ms": 240000,
            "track_duration_ms": 240000,
            "completed": true,
            "skipped_early": false,
            "explicit_start": true,
            "track": {
                "id": "trk-1",
                "title": "So What",
                "artist": "Miles Davis",
                "album": "Kind of Blue",
                "track_number": 1,
                "disc_number": 1,
                "duration_ms": 240000,
                "year": 1959,
                "genre": "Jazz"
            }
        });
        let parsed: PlaybackEventPayload = serde_json::from_value(event_json).unwrap();
        assert_eq!(parsed.op, "scrobble");
        assert_eq!(parsed.completed, Some(true));
        let track = parsed.track.expect("track present");
        assert_eq!(track.disc_number, Some(1));
        assert_eq!(track.genre.as_deref(), Some("Jazz"));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn test_native_host_stubs_compile_and_return_unavailable() {
        assert!(host::net_ssdp_discover("ssdp:all", 500).is_err());
        assert!(host::net_mdns_discover("_raop._tcp.local.", 500).is_err());
        assert!(host::net_tcp_connect("127.0.0.1", 80, false, false, 500).is_err());
        assert!(host::net_tcp_write(1, b"hi").is_err());
        assert!(host::net_tcp_read(1, 64, 100).is_err());
        host::net_tcp_close(1);
        assert!(host::net_udp_bind(0).is_err());
        assert!(host::net_udp_local_port(1).is_err());
        assert!(host::net_udp_send(1, "127.0.0.1", 9, b"x").is_err());
        host::net_udp_close(1);
        assert!(host::audio_pump_start(&HostAudioPumpConfig::default()).is_err());
        assert!(host::audio_pump_control(1, 4, 0).is_err());
        assert!(host::audio_pump_status(1).is_err());
    }
}
