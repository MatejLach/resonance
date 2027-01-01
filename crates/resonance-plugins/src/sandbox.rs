//! Memory-safe, fuel-metered WebAssembly (`wasmi`) sandbox for isolated Resonance plugins.
//!
//! Security & crash-isolation guarantees:
//! - Plugins execute strictly inside WebAssembly linear memory bounded by `StoreLimits`.
//! - Every guest invocation has a deterministic instruction fuel ceiling (`consume_fuel(true)`),
//!   making infinite loops impossible.
//! - Out-of-bounds memory accesses, panics (`unreachable`), divide-by-zero, and stack overflows
//!   are trapped cleanly and returned as `ResonanceError::Plugin` — never crashing Resonance.
//! - Plugins receive zero ambient authority: no filesystem, no env vars, no raw sockets.
//!   Only capability-gated host imports under `"resonance"` are linked.

use resonance_audio::DspOutputFormat;
use resonance_core::{
    MAX_PLUGIN_BLOB_BYTES, MAX_PLUGIN_MEMORY_CEILING_MB, MIN_PLUGIN_MEMORY_MB, PLUGIN_ABI_VERSION,
    PluginCapability, PluginManifest, PluginPermissions, PluginUiCurveData, PluginsConfig,
    ResonanceError, Result,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use tracing::{debug, error, info, warn};
use wasmi::{Caller, Config, Engine, Linker, Memory, Module, Store, StoreLimits, StoreLimitsBuilder, TypedFunc};

use crate::dsp_intrinsics::{
    MAX_BIQUAD_SECTIONS, MAX_CONVOLVE_OUT_LEN, MAX_FFT_LEN, MAX_RESPONSE_FREQS,
    biquad_coeffs_f64, biquad_response_db_f64, biquad_response_fuel_cost, convolve_f64,
    convolve_fuel_cost, fft_f64_in_place, fft_fuel_cost,
};
use crate::net_bridge::{
    AudioPumpStartConfig, AudioPumpStatus, MdnsDiscoveryEntry, SsdpDiscoveryEntry, TcpReadOutcome,
};
use crate::security::{sanitize_url_for_log, validate_outbound_url};

/// Maximum JSON RPC response payload a plugin may return (4 MiB).
const MAX_RPC_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// Maximum binary blob slice a plugin may read in a single `resonance.blob_read` call (4 MiB).
const MAX_BLOB_READ_CHUNK: usize = 4 * 1024 * 1024;
/// Maximum log lines a plugin may emit per single host call (prevents log flooding).
const MAX_LOGS_PER_CALL: u32 = 32;
const HOST_KV_OR_BLOB_FUEL_COST: u64 = 25_000;
const HOST_HTTP_OR_CONNECT_FUEL_COST: u64 = 250_000;
const HOST_DISCOVERY_FUEL_COST: u64 = 500_000;
const HOST_SOCKET_IO_FUEL_COST: u64 = 50_000;

/// Resource limits enforced on every plugin sandbox instance.
#[derive(Debug, Clone, Copy)]
pub struct SandboxLimits {
    pub max_memory_bytes: usize,
    pub dsp_fuel_per_packet: u64,
    pub rpc_fuel_per_call: u64,
}

impl SandboxLimits {
    pub fn from_config_and_manifest(cfg: &PluginsConfig, manifest: &PluginManifest) -> Self {
        let host_mem_mb = cfg
            .max_plugin_memory_mb
            .clamp(MIN_PLUGIN_MEMORY_MB, MAX_PLUGIN_MEMORY_CEILING_MB);
        let eff_mem_mb = manifest
            .limits
            .max_memory_mb
            .map(|req| req.clamp(MIN_PLUGIN_MEMORY_MB, host_mem_mb))
            .unwrap_or(host_mem_mb);

        let dsp_fuel = manifest
            .limits
            .max_fuel_per_call
            .map(|req| req.min(cfg.max_dsp_fuel_per_packet))
            .unwrap_or(cfg.max_dsp_fuel_per_packet)
            .max(100_000);

        let rpc_fuel = manifest
            .limits
            .max_fuel_per_call
            .map(|req| req.min(cfg.max_rpc_fuel_per_call))
            .unwrap_or(cfg.max_rpc_fuel_per_call)
            .max(500_000);

        Self {
            max_memory_bytes: (eff_mem_mb as usize) * 1024 * 1024,
            dsp_fuel_per_packet: dsp_fuel,
            rpc_fuel_per_call: rpc_fuel,
        }
    }
}

/// Outbound HTTP request passed by a sandboxed plugin to `resonance.http_request`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginHttpRequest {
    pub method: String,
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: Option<String>,
}

/// Response returned from `resonance.http_request` back into plugin linear memory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginHttpResponse {
    pub status: u16,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub error: Option<String>,
}

/// Host capability bridge invoked from capability-gated WASM host imports.
pub trait HostBridge: Send + Sync {
    fn kv_get(&self, plugin_id: &str, key: &str) -> Option<Vec<u8>>;
    fn kv_set(&self, plugin_id: &str, key: &str, value: &[u8]) -> Result<()>;
    fn http_request(&self, req: &PluginHttpRequest) -> Result<PluginHttpResponse>;

    /// Total byte length of an uploaded binary blob for `scope_id` (instance ID or plugin ID).
    fn blob_len(&self, _scope_id: &str, _plugin_id: &str, _key: &str) -> Option<usize> {
        None
    }

    /// Read a slice of an uploaded binary blob at `offset` (up to `max_len` bytes).
    fn blob_read(
        &self,
        _scope_id: &str,
        _plugin_id: &str,
        _key: &str,
        _offset: usize,
        _max_len: usize,
    ) -> Option<Vec<u8>> {
        None
    }

    // --- Capability-gated LAN discovery, TCP/TLS, UDP & Audio Packet Pump ---

    fn ssdp_discover(
        &self,
        _st: &str,
        _timeout_ms: u64,
        _perms: &PluginPermissions,
    ) -> Result<Vec<SsdpDiscoveryEntry>> {
        Err(ResonanceError::Plugin(
            "SSDP discovery is unavailable in this plugin context".into(),
        ))
    }

    fn mdns_discover(
        &self,
        _service_type: &str,
        _timeout_ms: u64,
        _perms: &PluginPermissions,
    ) -> Result<Vec<MdnsDiscoveryEntry>> {
        Err(ResonanceError::Plugin(
            "mDNS discovery is unavailable in this plugin context".into(),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn tcp_connect(
        &self,
        _plugin_id: &str,
        _host: &str,
        _port: u16,
        _use_tls: bool,
        _insecure_lan_tls: bool,
        _timeout_ms: u64,
        _perms: &PluginPermissions,
    ) -> Result<i32> {
        Err(ResonanceError::Plugin(
            "TCP sockets are unavailable in this plugin context".into(),
        ))
    }

    fn tcp_write(&self, _plugin_id: &str, _handle: i32, _data: &[u8]) -> Result<usize> {
        Err(ResonanceError::Plugin(
            "TCP sockets are unavailable in this plugin context".into(),
        ))
    }

    fn tcp_read(
        &self,
        _plugin_id: &str,
        _handle: i32,
        _max_len: usize,
        _timeout_ms: u64,
    ) -> Result<TcpReadOutcome> {
        Err(ResonanceError::Plugin(
            "TCP sockets are unavailable in this plugin context".into(),
        ))
    }

    fn tcp_close(&self, _plugin_id: &str, _handle: i32) -> Result<()> {
        Ok(())
    }

    fn udp_bind(
        &self,
        _plugin_id: &str,
        _local_port: u16,
        _perms: &PluginPermissions,
    ) -> Result<i32> {
        Err(ResonanceError::Plugin(
            "UDP sockets are unavailable in this plugin context".into(),
        ))
    }

    fn udp_local_port(&self, _plugin_id: &str, _handle: i32) -> Result<u16> {
        Err(ResonanceError::Plugin(
            "UDP sockets are unavailable in this plugin context".into(),
        ))
    }

    fn udp_send(
        &self,
        _plugin_id: &str,
        _handle: i32,
        _host: &str,
        _port: u16,
        _data: &[u8],
        _perms: &PluginPermissions,
    ) -> Result<usize> {
        Err(ResonanceError::Plugin(
            "UDP sockets are unavailable in this plugin context".into(),
        ))
    }

    fn udp_close(&self, _plugin_id: &str, _handle: i32) -> Result<()> {
        Ok(())
    }

    fn audio_pump_start(
        &self,
        _plugin_id: &str,
        _cfg: AudioPumpStartConfig,
        _perms: &PluginPermissions,
    ) -> Result<i32> {
        Err(ResonanceError::Plugin(
            "audio pump is unavailable in this plugin context".into(),
        ))
    }

    fn audio_pump_control(
        &self,
        _plugin_id: &str,
        _pump_id: i32,
        _op: i32,
        _arg: u64,
    ) -> Result<()> {
        Err(ResonanceError::Plugin(
            "audio pump is unavailable in this plugin context".into(),
        ))
    }

    fn audio_pump_status(&self, _plugin_id: &str, _pump_id: i32) -> Result<AudioPumpStatus> {
        Err(ResonanceError::Plugin(
            "audio pump is unavailable in this plugin context".into(),
        ))
    }
}

/// Offline zero-capability bridge used for pure DSP plugins and compile-time validation.
pub struct OfflineHostBridge;

impl HostBridge for OfflineHostBridge {
    fn kv_get(&self, _plugin_id: &str, _key: &str) -> Option<Vec<u8>> {
        None
    }

    fn kv_set(&self, _plugin_id: &str, _key: &str, _value: &[u8]) -> Result<()> {
        Err(ResonanceError::Plugin(
            "KV storage is unavailable in offline DSP context".into(),
        ))
    }

    fn http_request(&self, _req: &PluginHttpRequest) -> Result<PluginHttpResponse> {
        Err(ResonanceError::Plugin(
            "HTTP requests are forbidden in offline DSP context".into(),
        ))
    }
}

struct PluginStoreState {
    plugin_id: String,
    /// Scope ID for isolated binary blobs (equals `instance_id` for per-zone DSP instances,
    /// or `plugin_id` for global plugin instances).
    blob_scope_id: String,
    permissions: PluginPermissions,
    limits: StoreLimits,
    host: Arc<dyn HostBridge>,
    log_count: u32,
}

fn build_engine() -> Engine {
    let mut cfg = Config::default();
    cfg.consume_fuel(true);
    Engine::new(&cfg)
}

fn charge_host_fuel(caller: &mut Caller<'_, PluginStoreState>, cost: u64) -> bool {
    let Ok(remaining) = caller.get_fuel() else {
        return true;
    };
    if remaining < cost {
        let _ = caller.set_fuel(0);
        return false;
    }
    let _ = caller.set_fuel(remaining - cost);
    true
}

fn build_linker(engine: &Engine) -> Result<Linker<PluginStoreState>> {
    let mut linker = Linker::<PluginStoreState>::new(engine);

    // resonance.log(level: i32, ptr: i32, len: i32)
    linker
        .func_wrap(
            "resonance",
            "log",
            |mut caller: Caller<'_, PluginStoreState>, level: i32, ptr: i32, len: i32| {
                if caller.data().log_count >= MAX_LOGS_PER_CALL {
                    return;
                }
                caller.data_mut().log_count += 1;
                let Some(bytes) = read_guest_bytes(&mut caller, ptr, len, 4096) else {
                    return;
                };
                let msg = String::from_utf8_lossy(&bytes);
                let pid = caller.data().plugin_id.clone();
                match level {
                    1 => error!(plugin = %pid, "{msg}"),
                    2 => warn!(plugin = %pid, "{msg}"),
                    3 => info!(plugin = %pid, "{msg}"),
                    _ => debug!(plugin = %pid, "{msg}"),
                }
            },
        )
        .map_err(|e| ResonanceError::Plugin(format!("failed to link resonance.log: {e}")))?;

    // resonance.kv_get(key_ptr, key_len, out_ptr, out_cap) -> i32 (bytes written, -1 missing, -2 denied/err)
    linker
        .func_wrap(
            "resonance",
            "kv_get",
            |mut caller: Caller<'_, PluginStoreState>,
             key_ptr: i32,
             key_len: i32,
             out_ptr: i32,
             out_cap: i32|
             -> i32 {
                if !caller.data().permissions.kv_storage {
                    return -2;
                }
                if !charge_host_fuel(&mut caller, HOST_KV_OR_BLOB_FUEL_COST) {
                    return -2;
                }
                let Some(key_bytes) = read_guest_bytes(&mut caller, key_ptr, key_len, 256) else {
                    return -2;
                };
                let Ok(key) = std::str::from_utf8(&key_bytes) else {
                    return -2;
                };
                let pid = caller.data().plugin_id.clone();
                let host = Arc::clone(&caller.data().host);
                match host.kv_get(&pid, key) {
                    Some(val) => write_guest_bytes(&mut caller, out_ptr, out_cap, &val),
                    None => -1,
                }
            },
        )
        .map_err(|e| ResonanceError::Plugin(format!("failed to link resonance.kv_get: {e}")))?;

    // resonance.kv_set(key_ptr, key_len, val_ptr, val_len) -> i32 (0 ok, -2 denied/err)
    linker
        .func_wrap(
            "resonance",
            "kv_set",
            |mut caller: Caller<'_, PluginStoreState>,
             key_ptr: i32,
             key_len: i32,
             val_ptr: i32,
             val_len: i32|
             -> i32 {
                if !caller.data().permissions.kv_storage {
                    return -2;
                }
                if !charge_host_fuel(&mut caller, HOST_KV_OR_BLOB_FUEL_COST) {
                    return -2;
                }
                let Some(key_bytes) = read_guest_bytes(&mut caller, key_ptr, key_len, 256) else {
                    return -2;
                };
                let Ok(key) = std::str::from_utf8(&key_bytes) else {
                    return -2;
                };
                let Some(val_bytes) = read_guest_bytes(&mut caller, val_ptr, val_len, 64 * 1024)
                else {
                    return -2;
                };
                let pid = caller.data().plugin_id.clone();
                let host = Arc::clone(&caller.data().host);
                if host.kv_set(&pid, key, &val_bytes).is_ok() {
                    0
                } else {
                    -2
                }
            },
        )
        .map_err(|e| ResonanceError::Plugin(format!("failed to link resonance.kv_set: {e}")))?;

    // resonance.http_request(req_ptr, req_len, out_ptr, out_cap) -> i32 (bytes written, -2 denied/err)
    linker
        .func_wrap(
            "resonance",
            "http_request",
            |mut caller: Caller<'_, PluginStoreState>,
             req_ptr: i32,
             req_len: i32,
             out_ptr: i32,
             out_cap: i32|
             -> i32 {
                if !charge_host_fuel(&mut caller, HOST_HTTP_OR_CONNECT_FUEL_COST) {
                    return -2;
                }
                let Some(req_bytes) = read_guest_bytes(&mut caller, req_ptr, req_len, 256 * 1024)
                else {
                    return -2;
                };
                let Ok(req) = serde_json::from_slice::<PluginHttpRequest>(&req_bytes) else {
                    return -2;
                };
                // Enforce strict SSRF & host allowlist firewall
                let perms = caller.data().permissions.clone();
                if let Err(err) = validate_outbound_url(&req.url, &perms) {
                    warn!(
                        plugin = %caller.data().plugin_id,
                        url = %sanitize_url_for_log(&req.url),
                        reason = %err,
                        "blocked disallowed plugin HTTP request"
                    );
                    let denied = PluginHttpResponse {
                        status: 0,
                        headers: BTreeMap::new(),
                        body: String::new(),
                        error: Some(err.to_string()),
                    };
                    if let Ok(json) = serde_json::to_vec(&denied) {
                        let _ = write_guest_bytes(&mut caller, out_ptr, out_cap, &json);
                    }
                    return -2;
                }

                let host = Arc::clone(&caller.data().host);
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    host.http_request(&req)
                }))
                .unwrap_or_else(|_| {
                    Err(ResonanceError::Plugin(
                        "host HTTP request aborted during runtime shutdown".into(),
                    ))
                });
                match result {
                    Ok(resp) => match serde_json::to_vec(&resp) {
                        Ok(json) => write_guest_bytes(&mut caller, out_ptr, out_cap, &json),
                        Err(_) => -2,
                    },
                    Err(err) => {
                        let failed = PluginHttpResponse {
                            status: 0,
                            headers: BTreeMap::new(),
                            body: String::new(),
                            error: Some(err.to_string()),
                        };
                        if let Ok(json) = serde_json::to_vec(&failed) {
                            let _ = write_guest_bytes(&mut caller, out_ptr, out_cap, &json);
                        }
                        -2
                    }
                }
            },
        )
        .map_err(|e| {
            ResonanceError::Plugin(format!("failed to link resonance.http_request: {e}"))
        })?;

    // resonance.blob_len(key_ptr, key_len) -> i32 (byte length, -1 missing, -2 err)
    linker
        .func_wrap(
            "resonance",
            "blob_len",
            |mut caller: Caller<'_, PluginStoreState>, key_ptr: i32, key_len: i32| -> i32 {
                let Some(key_bytes) = read_guest_bytes(&mut caller, key_ptr, key_len, 256) else {
                    return -2;
                };
                let Ok(key) = std::str::from_utf8(&key_bytes) else {
                    return -2;
                };
                let scope_id = caller.data().blob_scope_id.clone();
                let plugin_id = caller.data().plugin_id.clone();
                let host = Arc::clone(&caller.data().host);
                match host.blob_len(&scope_id, &plugin_id, key) {
                    Some(n) if n <= MAX_PLUGIN_BLOB_BYTES => n as i32,
                    Some(_) => -2,
                    None => -1,
                }
            },
        )
        .map_err(|e| ResonanceError::Plugin(format!("failed to link resonance.blob_len: {e}")))?;

    // resonance.blob_read(key_ptr, key_len, offset, out_ptr, out_cap) -> i32
    linker
        .func_wrap(
            "resonance",
            "blob_read",
            |mut caller: Caller<'_, PluginStoreState>,
             key_ptr: i32,
             key_len: i32,
             offset: i32,
             out_ptr: i32,
             out_cap: i32|
             -> i32 {
                if offset < 0 || out_cap < 0 {
                    return -2;
                }
                if !charge_host_fuel(&mut caller, HOST_KV_OR_BLOB_FUEL_COST) {
                    return -2;
                }
                let Some(key_bytes) = read_guest_bytes(&mut caller, key_ptr, key_len, 256) else {
                    return -2;
                };
                let Ok(key) = std::str::from_utf8(&key_bytes) else {
                    return -2;
                };
                let req_len = (out_cap as usize).min(MAX_BLOB_READ_CHUNK);
                let scope_id = caller.data().blob_scope_id.clone();
                let plugin_id = caller.data().plugin_id.clone();
                let host = Arc::clone(&caller.data().host);
                match host.blob_read(&scope_id, &plugin_id, key, offset as usize, req_len) {
                    Some(chunk) => write_guest_bytes(&mut caller, out_ptr, out_cap, &chunk),
                    None => -1,
                }
            },
        )
        .map_err(|e| ResonanceError::Plugin(format!("failed to link resonance.blob_read: {e}")))?;

    // resonance.dsp_fft_f64(re_ptr, im_ptr, len, inverse) -> i32 (0 ok, -2 err)
    linker
        .func_wrap(
            "resonance",
            "dsp_fft_f64",
            |mut caller: Caller<'_, PluginStoreState>,
             re_ptr: i32,
             im_ptr: i32,
             len: i32,
             inverse: i32|
             -> i32 {
                if len <= 0 || (len as usize) > MAX_FFT_LEN {
                    return -2;
                }
                let n = len as usize;
                if !n.is_power_of_two() || !charge_host_fuel(&mut caller, fft_fuel_cost(n)) {
                    return -2;
                }
                let Some(mut re) = read_guest_f64_slice(&mut caller, re_ptr, n) else {
                    return -2;
                };
                let Some(mut im) = read_guest_f64_slice(&mut caller, im_ptr, n) else {
                    return -2;
                };
                if fft_f64_in_place(&mut re, &mut im, inverse != 0).is_err() {
                    return -2;
                }
                if !write_guest_f64_slice(&mut caller, re_ptr, &re)
                    || !write_guest_f64_slice(&mut caller, im_ptr, &im)
                {
                    return -2;
                }
                0
            },
        )
        .map_err(|e| {
            ResonanceError::Plugin(format!("failed to link resonance.dsp_fft_f64: {e}"))
        })?;

    // resonance.dsp_convolve_f64(in_ptr, in_len, ir_ptr, ir_len, out_ptr) -> i32 (out_len or -2)
    linker
        .func_wrap(
            "resonance",
            "dsp_convolve_f64",
            |mut caller: Caller<'_, PluginStoreState>,
             in_ptr: i32,
             in_len: i32,
             ir_ptr: i32,
             ir_len: i32,
             out_ptr: i32|
             -> i32 {
                if in_len <= 0 || ir_len <= 0 {
                    return -2;
                }
                let n_in = in_len as usize;
                let n_ir = ir_len as usize;
                let Some(out_len) = n_in.checked_add(n_ir).and_then(|v| v.checked_sub(1)) else {
                    return -2;
                };
                if out_len > MAX_CONVOLVE_OUT_LEN
                    || !charge_host_fuel(&mut caller, convolve_fuel_cost(n_in, n_ir))
                {
                    return -2;
                }
                let Some(input) = read_guest_f64_slice(&mut caller, in_ptr, n_in) else {
                    return -2;
                };
                let Some(ir) = read_guest_f64_slice(&mut caller, ir_ptr, n_ir) else {
                    return -2;
                };
                let mut out = vec![0.0_f64; out_len];
                if convolve_f64(&input, &ir, &mut out).is_err() {
                    return -2;
                }
                if !write_guest_f64_slice(&mut caller, out_ptr, &out) {
                    return -2;
                }
                out_len as i32
            },
        )
        .map_err(|e| {
            ResonanceError::Plugin(format!("failed to link resonance.dsp_convolve_f64: {e}"))
        })?;

    // resonance.dsp_biquad_coeffs(kind, sample_rate, freq_hz, gain_db, q, out_ptr) -> i32
    linker
        .func_wrap(
            "resonance",
            "dsp_biquad_coeffs",
            |mut caller: Caller<'_, PluginStoreState>,
             kind: i32,
             sample_rate: f64,
             freq_hz: f64,
             gain_db: f64,
             q: f64,
             out_ptr: i32|
             -> i32 {
                if !charge_host_fuel(&mut caller, 64) {
                    return -2;
                }
                let Ok(coeffs) = biquad_coeffs_f64(kind, sample_rate, freq_hz, gain_db, q) else {
                    return -2;
                };
                if !write_guest_f64_slice(&mut caller, out_ptr, &coeffs) {
                    return -2;
                }
                0
            },
        )
        .map_err(|e| {
            ResonanceError::Plugin(format!("failed to link resonance.dsp_biquad_coeffs: {e}"))
        })?;

    // resonance.dsp_biquad_response(coeffs_ptr, num_sections, sample_rate, freqs_ptr, out_db_ptr, num_freqs) -> i32
    linker
        .func_wrap(
            "resonance",
            "dsp_biquad_response",
            |mut caller: Caller<'_, PluginStoreState>,
             coeffs_ptr: i32,
             num_sections: i32,
             sample_rate: f64,
             freqs_ptr: i32,
             out_db_ptr: i32,
             num_freqs: i32|
             -> i32 {
                if num_sections < 0 || num_freqs <= 0 {
                    return -2;
                }
                let n_sec = num_sections as usize;
                let n_freq = num_freqs as usize;
                if n_sec > MAX_BIQUAD_SECTIONS
                    || n_freq > MAX_RESPONSE_FREQS
                    || !charge_host_fuel(&mut caller, biquad_response_fuel_cost(n_sec, n_freq))
                {
                    return -2;
                }
                let flat_coeffs = if n_sec == 0 {
                    Vec::new()
                } else {
                    let Some(c) = read_guest_f64_slice(&mut caller, coeffs_ptr, n_sec * 5) else {
                        return -2;
                    };
                    c
                };
                let mut sections = Vec::with_capacity(n_sec);
                for &chunk in flat_coeffs.as_chunks::<5>().0 {
                    sections.push(chunk);
                }
                let Some(freqs) = read_guest_f64_slice(&mut caller, freqs_ptr, n_freq) else {
                    return -2;
                };
                let mut out_db = vec![0.0_f64; n_freq];
                if biquad_response_db_f64(&sections, sample_rate, &freqs, &mut out_db).is_err() {
                    return -2;
                }
                if !write_guest_f64_slice(&mut caller, out_db_ptr, &out_db) {
                    return -2;
                }
                0
            },
        )
        .map_err(|e| {
            ResonanceError::Plugin(format!("failed to link resonance.dsp_biquad_response: {e}"))
        })?;

    // --- Capability-gated LAN discovery, TCP/TLS, UDP & Audio Packet Pump ---

    linker
        .func_wrap(
            "resonance",
            "net_ssdp_discover",
            |mut caller: Caller<'_, PluginStoreState>,
             st_ptr: i32,
             st_len: i32,
             timeout_ms: i32,
             out_ptr: i32,
             out_cap: i32|
             -> i32 {
                if !caller.data().permissions.allow_lan {
                    return -2;
                }
                if !charge_host_fuel(&mut caller, HOST_DISCOVERY_FUEL_COST) {
                    return -2;
                }
                let Some(st_bytes) = read_guest_bytes(&mut caller, st_ptr, st_len, 256) else {
                    return -2;
                };
                let Ok(st) = std::str::from_utf8(&st_bytes) else {
                    return -2;
                };
                let perms = caller.data().permissions.clone();
                let host = Arc::clone(&caller.data().host);
                match host.ssdp_discover(st, timeout_ms.max(200) as u64, &perms) {
                    Ok(entries) => match serde_json::to_vec(&entries) {
                        Ok(json_bytes) => write_guest_bytes(&mut caller, out_ptr, out_cap, &json_bytes),
                        Err(_) => -2,
                    },
                    Err(_) => -2,
                }
            },
        )
        .map_err(|e| ResonanceError::Plugin(format!("failed to link resonance.net_ssdp_discover: {e}")))?;

    linker
        .func_wrap(
            "resonance",
            "net_mdns_discover",
            |mut caller: Caller<'_, PluginStoreState>,
             svc_ptr: i32,
             svc_len: i32,
             timeout_ms: i32,
             out_ptr: i32,
             out_cap: i32|
             -> i32 {
                if !caller.data().permissions.allow_lan {
                    return -2;
                }
                if !charge_host_fuel(&mut caller, HOST_DISCOVERY_FUEL_COST) {
                    return -2;
                }
                let Some(svc_bytes) = read_guest_bytes(&mut caller, svc_ptr, svc_len, 256) else {
                    return -2;
                };
                let Ok(svc) = std::str::from_utf8(&svc_bytes) else {
                    return -2;
                };
                let perms = caller.data().permissions.clone();
                let host = Arc::clone(&caller.data().host);
                match host.mdns_discover(svc, timeout_ms.max(200) as u64, &perms) {
                    Ok(entries) => match serde_json::to_vec(&entries) {
                        Ok(json_bytes) => write_guest_bytes(&mut caller, out_ptr, out_cap, &json_bytes),
                        Err(_) => -2,
                    },
                    Err(_) => -2,
                }
            },
        )
        .map_err(|e| ResonanceError::Plugin(format!("failed to link resonance.net_mdns_discover: {e}")))?;

    linker
        .func_wrap(
            "resonance",
            "net_tcp_connect",
            |mut caller: Caller<'_, PluginStoreState>,
             host_ptr: i32,
             host_len: i32,
             port: i32,
             use_tls: i32,
             insecure_lan_tls: i32,
             timeout_ms: i32|
             -> i32 {
                if port <= 0 || port > 65535 {
                    return -2;
                }
                if !charge_host_fuel(&mut caller, HOST_HTTP_OR_CONNECT_FUEL_COST) {
                    return -2;
                }
                let Some(host_bytes) = read_guest_bytes(&mut caller, host_ptr, host_len, 256) else {
                    return -2;
                };
                let Ok(host_str) = std::str::from_utf8(&host_bytes) else {
                    return -2;
                };
                let pid = caller.data().plugin_id.clone();
                let perms = caller.data().permissions.clone();
                let host = Arc::clone(&caller.data().host);
                host.tcp_connect(
                    &pid,
                    host_str,
                    port as u16,
                    use_tls != 0,
                    insecure_lan_tls != 0,
                    timeout_ms.max(200) as u64,
                    &perms,
                )
                .unwrap_or(-2)
            },
        )
        .map_err(|e| ResonanceError::Plugin(format!("failed to link resonance.net_tcp_connect: {e}")))?;

    linker
        .func_wrap(
            "resonance",
            "net_tcp_write",
            |mut caller: Caller<'_, PluginStoreState>, handle: i32, ptr: i32, len: i32| -> i32 {
                if !charge_host_fuel(&mut caller, HOST_SOCKET_IO_FUEL_COST) {
                    return -2;
                }
                let Some(bytes) = read_guest_bytes(&mut caller, ptr, len, 512 * 1024) else {
                    return -2;
                };
                let pid = caller.data().plugin_id.clone();
                let host = Arc::clone(&caller.data().host);
                match host.tcp_write(&pid, handle, &bytes) {
                    Ok(n) => n as i32,
                    Err(_) => -2,
                }
            },
        )
        .map_err(|e| ResonanceError::Plugin(format!("failed to link resonance.net_tcp_write: {e}")))?;

    linker
        .func_wrap(
            "resonance",
            "net_tcp_read",
            |mut caller: Caller<'_, PluginStoreState>,
             handle: i32,
             out_ptr: i32,
             out_cap: i32,
             timeout_ms: i32|
             -> i32 {
                if out_cap <= 0 {
                    return -2;
                }
                if !charge_host_fuel(&mut caller, HOST_SOCKET_IO_FUEL_COST) {
                    return -2;
                }
                let pid = caller.data().plugin_id.clone();
                let host = Arc::clone(&caller.data().host);
                match host.tcp_read(&pid, handle, out_cap as usize, timeout_ms.max(20) as u64) {
                    Ok(TcpReadOutcome::Data(bytes)) => {
                        write_guest_bytes(&mut caller, out_ptr, out_cap, &bytes)
                    }
                    Ok(TcpReadOutcome::Eof) => 0,
                    Ok(TcpReadOutcome::Timeout) => -3,
                    Err(_) => -2,
                }
            },
        )
        .map_err(|e| ResonanceError::Plugin(format!("failed to link resonance.net_tcp_read: {e}")))?;

    linker
        .func_wrap(
            "resonance",
            "net_tcp_close",
            |caller: Caller<'_, PluginStoreState>, handle: i32| -> i32 {
                let pid = caller.data().plugin_id.clone();
                let host = Arc::clone(&caller.data().host);
                if host.tcp_close(&pid, handle).is_ok() {
                    0
                } else {
                    -2
                }
            },
        )
        .map_err(|e| ResonanceError::Plugin(format!("failed to link resonance.net_tcp_close: {e}")))?;

    linker
        .func_wrap(
            "resonance",
            "net_udp_bind",
            |caller: Caller<'_, PluginStoreState>, local_port: i32| -> i32 {
                if !(0..=65535).contains(&local_port) {
                    return -2;
                }
                let pid = caller.data().plugin_id.clone();
                let perms = caller.data().permissions.clone();
                let host = Arc::clone(&caller.data().host);
                host.udp_bind(&pid, local_port as u16, &perms).unwrap_or(-2)
            },
        )
        .map_err(|e| ResonanceError::Plugin(format!("failed to link resonance.net_udp_bind: {e}")))?;

    linker
        .func_wrap(
            "resonance",
            "net_udp_local_port",
            |caller: Caller<'_, PluginStoreState>, handle: i32| -> i32 {
                let pid = caller.data().plugin_id.clone();
                let host = Arc::clone(&caller.data().host);
                host.udp_local_port(&pid, handle).map(i32::from).unwrap_or(-2)
            },
        )
        .map_err(|e| ResonanceError::Plugin(format!("failed to link resonance.net_udp_local_port: {e}")))?;

    linker
        .func_wrap(
            "resonance",
            "net_udp_send",
            |mut caller: Caller<'_, PluginStoreState>,
             handle: i32,
             host_ptr: i32,
             host_len: i32,
             port: i32,
             data_ptr: i32,
             data_len: i32|
             -> i32 {
                if port <= 0 || port > 65535 {
                    return -2;
                }
                if !charge_host_fuel(&mut caller, HOST_SOCKET_IO_FUEL_COST) {
                    return -2;
                }
                let Some(host_bytes) = read_guest_bytes(&mut caller, host_ptr, host_len, 256) else {
                    return -2;
                };
                let Ok(host_str) = std::str::from_utf8(&host_bytes) else {
                    return -2;
                };
                let Some(data) = read_guest_bytes(&mut caller, data_ptr, data_len, 65_507) else {
                    return -2;
                };
                let pid = caller.data().plugin_id.clone();
                let perms = caller.data().permissions.clone();
                let host = Arc::clone(&caller.data().host);
                match host.udp_send(&pid, handle, host_str, port as u16, &data, &perms) {
                    Ok(n) => n as i32,
                    Err(_) => -2,
                }
            },
        )
        .map_err(|e| ResonanceError::Plugin(format!("failed to link resonance.net_udp_send: {e}")))?;

    linker
        .func_wrap(
            "resonance",
            "net_udp_close",
            |caller: Caller<'_, PluginStoreState>, handle: i32| -> i32 {
                let pid = caller.data().plugin_id.clone();
                let host = Arc::clone(&caller.data().host);
                if host.udp_close(&pid, handle).is_ok() {
                    0
                } else {
                    -2
                }
            },
        )
        .map_err(|e| ResonanceError::Plugin(format!("failed to link resonance.net_udp_close: {e}")))?;

    linker
        .func_wrap(
            "resonance",
            "audio_pump_start",
            |mut caller: Caller<'_, PluginStoreState>, cfg_ptr: i32, cfg_len: i32| -> i32 {
                let Some(cfg_bytes) = read_guest_bytes(&mut caller, cfg_ptr, cfg_len, 16 * 1024) else {
                    return -2;
                };
                let Ok(cfg) = serde_json::from_slice::<AudioPumpStartConfig>(&cfg_bytes) else {
                    return -2;
                };
                let pid = caller.data().plugin_id.clone();
                let perms = caller.data().permissions.clone();
                let host = Arc::clone(&caller.data().host);
                match host.audio_pump_start(&pid, cfg, &perms) {
                    Ok(id) => id,
                    Err(ResonanceError::BitPerfectBlocked(_)) => -422,
                    Err(_) => -2,
                }
            },
        )
        .map_err(|e| ResonanceError::Plugin(format!("failed to link resonance.audio_pump_start: {e}")))?;

    linker
        .func_wrap(
            "resonance",
            "audio_pump_control",
            |caller: Caller<'_, PluginStoreState>, pump_id: i32, op: i32, arg: i64| -> i32 {
                let pid = caller.data().plugin_id.clone();
                let host = Arc::clone(&caller.data().host);
                if host
                    .audio_pump_control(&pid, pump_id, op, arg.max(0) as u64)
                    .is_ok()
                {
                    0
                } else {
                    -2
                }
            },
        )
        .map_err(|e| ResonanceError::Plugin(format!("failed to link resonance.audio_pump_control: {e}")))?;

    linker
        .func_wrap(
            "resonance",
            "audio_pump_status",
            |mut caller: Caller<'_, PluginStoreState>,
             pump_id: i32,
             out_ptr: i32,
             out_cap: i32|
             -> i32 {
                let pid = caller.data().plugin_id.clone();
                let host = Arc::clone(&caller.data().host);
                match host.audio_pump_status(&pid, pump_id) {
                    Ok(st) => match serde_json::to_vec(&st) {
                        Ok(bytes) => write_guest_bytes(&mut caller, out_ptr, out_cap, &bytes),
                        Err(_) => -2,
                    },
                    Err(_) => -2,
                }
            },
        )
        .map_err(|e| ResonanceError::Plugin(format!("failed to link resonance.audio_pump_status: {e}")))?;

    Ok(linker)
}

fn read_guest_bytes(
    caller: &mut Caller<'_, PluginStoreState>,
    ptr: i32,
    len: i32,
    max_len: usize,
) -> Option<Vec<u8>> {
    if ptr < 0 || len < 0 {
        return None;
    }
    let start = ptr as usize;
    let length = len as usize;
    if length > max_len {
        return None;
    }
    let end = start.checked_add(length)?;
    let mem = caller.get_export("memory")?.into_memory()?;
    let slice = mem.data(&*caller).get(start..end)?;
    Some(slice.to_vec())
}

/// Maximum audio frames passed into a single DSP plugin call (`res_dsp_process_f64` or
/// `res_dsp_transform_f64`). Oversized decoder buffers or post-upsampler packets are split into
/// sequential bounded sub-blocks so heavy DSP plugins (parametric EQ, convolution, FIR SRC) get
/// a deterministic fuel budget and bounded scratch memory per block.
pub const MAX_DSP_BLOCK_FRAMES: usize = 2048;

fn format_wasm_trap(
    export_name: &str,
    err: &wasmi::Error,
    fuel_budget: u64,
    max_memory_bytes: usize,
) -> ResonanceError {
    let raw = err.to_string();
    let lower = raw.to_ascii_lowercase();
    if lower.contains("all fuel consumed") || lower.contains("out of fuel") {
        return ResonanceError::Plugin(format!(
            "plugin '{export_name}' trapped: {raw} (fuel budget: {fuel_budget}; paginate large requests, avoid zero-filling large buffers, or raise [limits].max_fuel_per_call / plugins config)"
        ));
    }
    if lower.contains("out of bounds") || lower.contains("memory") {
        let mb = max_memory_bytes / (1024 * 1024);
        return ResonanceError::Plugin(format!(
            "plugin '{export_name}' trapped: {raw} (sandbox memory limit: {mb} MiB)"
        ));
    }
    ResonanceError::Plugin(format!("plugin '{export_name}' trapped: {raw}"))
}

fn write_guest_bytes(
    caller: &mut Caller<'_, PluginStoreState>,
    out_ptr: i32,
    out_cap: i32,
    data: &[u8],
) -> i32 {
    if out_ptr < 0 || out_cap < 0 {
        return -2;
    }
    if data.len() > out_cap as usize {
        return -4;
    }
    let start = out_ptr as usize;
    let Some(end) = start.checked_add(data.len()) else {
        return -2;
    };
    let Some(mem) = caller.get_export("memory").and_then(|e| e.into_memory()) else {
        return -2;
    };
    let Some(dst) = mem.data_mut(caller).get_mut(start..end) else {
        return -2;
    };
    dst.copy_from_slice(data);
    data.len() as i32
}

fn read_guest_f64_slice(
    caller: &mut Caller<'_, PluginStoreState>,
    ptr: i32,
    count: usize,
) -> Option<Vec<f64>> {
    if ptr < 0 {
        return None;
    }
    let byte_len = count.checked_mul(std::mem::size_of::<f64>())?;
    let start = ptr as usize;
    let end = start.checked_add(byte_len)?;
    let mem = caller.get_export("memory")?.into_memory()?;
    let slice = mem.data(&*caller).get(start..end)?;
    let mut out = Vec::with_capacity(count);
    for chunk in slice.as_chunks::<8>().0 {
        out.push(f64::from_le_bytes(*chunk));
    }
    Some(out)
}

fn write_guest_f64_slice(
    caller: &mut Caller<'_, PluginStoreState>,
    ptr: i32,
    values: &[f64],
) -> bool {
    if ptr < 0 {
        return false;
    }
    let Some(byte_len) = values.len().checked_mul(std::mem::size_of::<f64>()) else {
        return false;
    };
    let start = ptr as usize;
    let Some(end) = start.checked_add(byte_len) else {
        return false;
    };
    let Some(mem) = caller.get_export("memory").and_then(|e| e.into_memory()) else {
        return false;
    };
    let Some(dst) = mem.data_mut(caller).get_mut(start..end) else {
        return false;
    };
    for (i, &val) in values.iter().enumerate() {
        dst[i * 8..(i + 1) * 8].copy_from_slice(&val.to_le_bytes());
    }
    true
}

/// Pre-compiled and ABI-verified WebAssembly plugin module.
#[derive(Clone)]
pub struct CompiledWasmPlugin {
    engine: Engine,
    module: Module,
    pub manifest: PluginManifest,
    pub limits: SandboxLimits,
}

impl CompiledWasmPlugin {
    /// Compile, sandbox-instantiate, and verify ABI v1 compliance of raw `.wasm` bytecode.
    pub fn compile_and_validate(
        wasm_bytes: &[u8],
        manifest: PluginManifest,
        limits: SandboxLimits,
    ) -> Result<Self> {
        manifest.validate()?;
        let engine = build_engine();
        let module = Module::new(&engine, wasm_bytes)
            .map_err(|e| ResonanceError::Plugin(format!("WASM compilation/validation failed: {e}")))?;

        let compiled = Self {
            engine,
            module,
            manifest,
            limits,
        };

        // Dry-run instantiation to verify memory, allocator, ABI version, and capability exports
        let (mut store, instance) = compiled.instantiate_raw(
            compiled.manifest.id.clone(),
            Arc::new(OfflineHostBridge),
        )?;
        store
            .set_fuel(limits.rpc_fuel_per_call)
            .map_err(|e| ResonanceError::Plugin(format!("failed to set fuel: {e}")))?;

        let _mem = instance
            .get_memory(&store, "memory")
            .ok_or_else(|| ResonanceError::Plugin("plugin missing required export 'memory'".into()))?;
        let _alloc = instance
            .get_typed_func::<i32, i32>(&store, "res_alloc")
            .map_err(|_| {
                ResonanceError::Plugin(
                    "plugin missing required export 'res_alloc(i32) -> i32'".into(),
                )
            })?;
        let api_ver_fn = instance
            .get_typed_func::<(), i32>(&store, "res_api_version")
            .map_err(|_| {
                ResonanceError::Plugin(
                    "plugin missing required export 'res_api_version() -> i32'".into(),
                )
            })?;
        let reported_ver = api_ver_fn
            .call(&mut store, ())
            .map_err(|e| ResonanceError::Plugin(format!("res_api_version trapped: {e}")))?;
        if reported_ver != PLUGIN_ABI_VERSION as i32 {
            return Err(ResonanceError::Plugin(format!(
                "plugin reported ABI v{reported_ver}, expected v{PLUGIN_ABI_VERSION}"
            )));
        }

        // Verify capability-specific entry points
        for cap in &compiled.manifest.capabilities {
            match cap {
                PluginCapability::AudioDsp => {
                    let has_in_place = instance
                        .get_typed_func::<(i32, i32, i32, i32), i32>(&store, "res_dsp_process_f64")
                        .is_ok();
                    let has_transform = instance
                        .get_typed_func::<(i32, i32, i32, i32, i32, i32), i32>(
                            &store,
                            "res_dsp_transform_f64",
                        )
                        .is_ok();
                    if !has_in_place && !has_transform {
                        return Err(ResonanceError::Plugin(
                            "audio_dsp plugin missing export 'res_dsp_process_f64(ptr, frames, channels, rate) -> i32' or 'res_dsp_transform_f64(in_ptr, in_frames, in_ch, in_rate, out_ptr, out_cap_frames) -> i32'".into(),
                        ));
                    }
                }
                PluginCapability::MusicSource => {
                    instance
                        .get_typed_func::<(i32, i32), i64>(&store, "res_source_call")
                        .map_err(|_| {
                            ResonanceError::Plugin(
                                "music_source plugin missing export 'res_source_call(ptr, len) -> i64'".into(),
                            )
                        })?;
                }
                PluginCapability::RendererProtocol => {
                    instance
                        .get_typed_func::<(i32, i32), i64>(&store, "res_renderer_call")
                        .map_err(|_| {
                            ResonanceError::Plugin(
                                "renderer_protocol plugin missing export 'res_renderer_call(ptr, len) -> i64'".into(),
                            )
                        })?;
                }
                PluginCapability::MetadataProvider => {
                    instance
                        .get_typed_func::<(i32, i32), i64>(&store, "res_metadata_call")
                        .map_err(|_| {
                            ResonanceError::Plugin(
                                "metadata_provider plugin missing export 'res_metadata_call(ptr, len) -> i64'".into(),
                            )
                        })?;
                }
                PluginCapability::DiscoverProvider => {
                    instance
                        .get_typed_func::<(i32, i32), i64>(&store, "res_discover_call")
                        .map_err(|_| {
                            ResonanceError::Plugin(
                                "discover_provider plugin missing export 'res_discover_call(ptr, len) -> i64'".into(),
                            )
                        })?;
                }
                PluginCapability::PlaybackObserver => {
                    instance
                        .get_typed_func::<(i32, i32), i64>(&store, "res_event_call")
                        .map_err(|_| {
                            ResonanceError::Plugin(
                                "playback_observer plugin missing export 'res_event_call(ptr, len) -> i64'".into(),
                            )
                        })?;
                }
            }
        }

        Ok(compiled)
    }

    fn instantiate_raw(
        &self,
        blob_scope_id: String,
        host: Arc<dyn HostBridge>,
    ) -> Result<(Store<PluginStoreState>, wasmi::Instance)> {
        self.instantiate_raw_with_permissions(
            blob_scope_id,
            host,
            self.manifest.permissions.clone(),
        )
    }

    fn instantiate_raw_with_permissions(
        &self,
        blob_scope_id: String,
        host: Arc<dyn HostBridge>,
        permissions: PluginPermissions,
    ) -> Result<(Store<PluginStoreState>, wasmi::Instance)> {
        let store_limits = StoreLimitsBuilder::new()
            .memory_size(self.limits.max_memory_bytes)
            .tables(8)
            .table_elements(4096)
            .instances(1)
            .build();

        let state = PluginStoreState {
            plugin_id: self.manifest.id.clone(),
            blob_scope_id,
            permissions,
            limits: store_limits,
            host,
            log_count: 0,
        };
        let mut store = Store::new(&self.engine, state);
        store.limiter(|s| &mut s.limits);
        store
            .set_fuel(self.limits.rpc_fuel_per_call)
            .map_err(|e| ResonanceError::Plugin(format!("failed to arm fuel: {e}")))?;

        let linker = build_linker(&self.engine)?;
        let instance = linker
            .instantiate_and_start(&mut store, &self.module)
            .map_err(|e| ResonanceError::Plugin(format!("sandbox instantiation failed: {e}")))?;
        Ok((store, instance))
    }

    /// Instantiate a dedicated stateful real-time DSP sandbox (strictly offline).
    pub fn instantiate_dsp(&self) -> Result<WasmDspInstance> {
        self.instantiate_dsp_with_host(self.manifest.id.clone(), Arc::new(OfflineHostBridge))
    }

    /// Instantiate a dedicated stateful real-time DSP sandbox with read-only access to uploaded
    /// binary blobs for `blob_scope_id` (network/HTTP remains strictly forbidden for pure DSP).
    pub fn instantiate_dsp_with_host(
        &self,
        blob_scope_id: String,
        host: Arc<dyn HostBridge>,
    ) -> Result<WasmDspInstance> {
        let (store, instance) = self.instantiate_raw(blob_scope_id, host)?;
        let memory = instance
            .get_memory(&store, "memory")
            .ok_or_else(|| ResonanceError::Plugin("missing memory export".into()))?;
        let alloc = instance
            .get_typed_func::<i32, i32>(&store, "res_alloc")
            .map_err(|e| ResonanceError::Plugin(format!("missing res_alloc: {e}")))?;
        let dealloc = instance
            .get_typed_func::<(i32, i32), ()>(&store, "res_dealloc")
            .ok();
        let configure = instance
            .get_typed_func::<(i32, i32), i32>(&store, "res_dsp_configure")
            .ok();
        let reset = instance.get_typed_func::<(), ()>(&store, "res_dsp_reset").ok();
        let process_f64 = instance
            .get_typed_func::<(i32, i32, i32, i32), i32>(&store, "res_dsp_process_f64")
            .ok();
        let negotiate_output = instance
            .get_typed_func::<(i32, i32, i32, i32, i32), i32>(&store, "res_dsp_negotiate_output")
            .ok();
        let transform_f64 = instance
            .get_typed_func::<(i32, i32, i32, i32, i32, i32), i32>(&store, "res_dsp_transform_f64")
            .ok();
        if process_f64.is_none() && transform_f64.is_none() {
            return Err(ResonanceError::Plugin(
                "DSP plugin missing both res_dsp_process_f64 and res_dsp_transform_f64".into(),
            ));
        }
        let describe_stage = instance
            .get_typed_func::<(i32, i32), i32>(&store, "res_dsp_describe_stage")
            .ok();

        Ok(WasmDspInstance {
            plugin_id: self.manifest.id.clone(),
            plugin_name: self.manifest.name.clone(),
            store,
            memory,
            alloc,
            dealloc,
            configure,
            reset,
            process_f64,
            negotiate_output,
            transform_f64,
            describe_stage,
            fuel_per_packet: self.limits.dsp_fuel_per_packet,
            configure_fuel: self.limits.rpc_fuel_per_call.max(self.limits.dsp_fuel_per_packet),
            max_memory_bytes: self.limits.max_memory_bytes,
            pcm_buf_ptr: 0,
            pcm_buf_cap_bytes: 0,
            out_buf_ptr: 0,
            out_buf_cap_bytes: 0,
            cached_detail: self.manifest.description.clone(),
            cached_negotiated: None,
        })
    }

    /// Invoke a JSON-RPC capability entry point (`res_source_call` or `res_renderer_call`)
    /// inside a fresh isolated sandbox instance with strict fuel, memory, and URL allowlist guards.
    pub fn invoke_rpc(
        &self,
        export_name: &str,
        request: &Value,
        host: Arc<dyn HostBridge>,
    ) -> Result<Value> {
        self.invoke_rpc_with_permissions(
            self.manifest.id.clone(),
            export_name,
            request,
            host,
            self.manifest.permissions.clone(),
        )
    }

    /// Invoke a JSON-RPC entry point with a custom `blob_scope_id` (e.g. a per-zone DSP instance).
    pub fn invoke_rpc_scoped(
        &self,
        blob_scope_id: String,
        export_name: &str,
        request: &Value,
        host: Arc<dyn HostBridge>,
    ) -> Result<Value> {
        self.invoke_rpc_with_permissions(
            blob_scope_id,
            export_name,
            request,
            host,
            self.manifest.permissions.clone(),
        )
    }

    /// Invoke a JSON-RPC entry point with explicit effective network permissions (e.g. including
    /// a user-configured self-hosted `server_url` host).
    pub fn invoke_rpc_with_permissions(
        &self,
        blob_scope_id: String,
        export_name: &str,
        request: &Value,
        host: Arc<dyn HostBridge>,
        permissions: PluginPermissions,
    ) -> Result<Value> {
        let (mut store, instance) =
            self.instantiate_raw_with_permissions(blob_scope_id, host, permissions)?;
        store
            .set_fuel(self.limits.rpc_fuel_per_call)
            .map_err(|e| ResonanceError::Plugin(format!("failed to arm RPC fuel: {e}")))?;

        let memory = instance
            .get_memory(&store, "memory")
            .ok_or_else(|| ResonanceError::Plugin("missing memory export".into()))?;
        let alloc = instance
            .get_typed_func::<i32, i32>(&store, "res_alloc")
            .map_err(|e| ResonanceError::Plugin(format!("missing res_alloc: {e}")))?;
        let dealloc = instance
            .get_typed_func::<(i32, i32), ()>(&store, "res_dealloc")
            .ok();
        let rpc_fn = instance
            .get_typed_func::<(i32, i32), i64>(&store, export_name)
            .map_err(|e| ResonanceError::Plugin(format!("missing export '{export_name}': {e}")))?;

        let req_bytes = serde_json::to_vec(request)
            .map_err(|e| ResonanceError::Plugin(format!("failed serializing RPC request: {e}")))?;
        let req_len = i32::try_from(req_bytes.len())
            .map_err(|_| ResonanceError::Plugin("RPC request too large".into()))?;

        let req_ptr = alloc.call(&mut store, req_len).map_err(|e| {
            format_wasm_trap(
                "res_alloc",
                &e,
                self.limits.rpc_fuel_per_call,
                self.limits.max_memory_bytes,
            )
        })?;
        write_memory_checked(&memory, &mut store, req_ptr, &req_bytes)?;

        let packed = rpc_fn.call(&mut store, (req_ptr, req_len)).map_err(|e| {
            format_wasm_trap(
                export_name,
                &e,
                self.limits.rpc_fuel_per_call,
                self.limits.max_memory_bytes,
            )
        })?;

        if let Some(df) = dealloc {
            let _ = df.call(&mut store, (req_ptr, req_len));
        }

        let raw_u64 = packed as u64;
        let resp_ptr = (raw_u64 >> 32) as usize;
        let resp_len = (raw_u64 & 0xFFFF_FFFF) as usize;
        if resp_len == 0 {
            return Err(ResonanceError::Plugin(format!(
                "plugin '{export_name}' returned empty response"
            )));
        }
        if resp_len > MAX_RPC_RESPONSE_BYTES {
            return Err(ResonanceError::Plugin(format!(
                "plugin '{export_name}' response exceeded 4 MiB safety limit"
            )));
        }
        let end = resp_ptr
            .checked_add(resp_len)
            .ok_or_else(|| ResonanceError::Plugin("plugin returned overflowed response slice".into()))?;
        let slice = memory
            .data(&store)
            .get(resp_ptr..end)
            .ok_or_else(|| {
                ResonanceError::Plugin("plugin returned out-of-bounds response pointer".into())
            })?;
        let parsed: Value = serde_json::from_slice(slice).map_err(|e| {
            ResonanceError::Plugin(format!("plugin '{export_name}' returned invalid JSON: {e}"))
        })?;

        if let Some(err_msg) = parsed.get("error").and_then(Value::as_str)
            && !err_msg.is_empty()
            && parsed.get("ok") == Some(&Value::Bool(false))
        {
            if parsed.get("bit_perfect_blocked") == Some(&Value::Bool(true)) {
                return Err(ResonanceError::BitPerfectBlocked(err_msg.to_string()));
            }
            return Err(ResonanceError::Plugin(err_msg.to_string()));
        }

        Ok(parsed)
    }

    /// Evaluate optional `res_ui_evaluate` inside a fresh fuel-metered sandbox instance
    /// and sanitize all returned curve points and handle positions for safe GPU rendering.
    pub fn evaluate_ui(
        &self,
        blob_scope_id: String,
        sample_rate: u32,
        settings: &Map<String, Value>,
        host: Arc<dyn HostBridge>,
    ) -> Result<Vec<PluginUiCurveData>> {
        let req = serde_json::json!({
            "sample_rate": sample_rate.clamp(8_000, 768_000),
            "settings": settings,
        });
        let raw = match self.invoke_rpc_scoped(blob_scope_id, "res_ui_evaluate", &req, host) {
            Ok(v) => v,
            Err(ResonanceError::Plugin(msg)) if msg.contains("missing export 'res_ui_evaluate'") => {
                return Ok(Vec::new());
            }
            Err(e) => return Err(e),
        };
        let plots_val = raw
            .get("plots")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()));
        let mut plots: Vec<PluginUiCurveData> = serde_json::from_value(plots_val).map_err(|e| {
            ResonanceError::Plugin(format!("invalid plots payload from res_ui_evaluate: {e}"))
        })?;

        // Sanitize all numbers & cap curve/point counts so a buggy plugin can never crash the GUI.
        plots.truncate(8);
        for plot in &mut plots {
            plot.curves.truncate(24);
            for curve in &mut plot.curves {
                curve.points.truncate(1024);
                curve
                    .points
                    .retain(|p| p[0].is_finite() && p[1].is_finite());
                curve.stroke_width = if curve.stroke_width.is_finite() {
                    curve.stroke_width.clamp(0.5, 8.0)
                } else {
                    2.0
                };
                curve.fill_opacity = if curve.fill_opacity.is_finite() {
                    curve.fill_opacity.clamp(0.0, 0.65)
                } else {
                    0.0
                };
            }
            plot.handles.truncate(32);
            plot.handles.retain(|h| h.x.is_finite() && h.y.is_finite());
            for h in &mut plot.handles {
                if let Some(z) = h.z
                    && !z.is_finite()
                {
                    h.z = None;
                }
            }
            plot.summary_badges.truncate(8);
        }
        Ok(plots)
    }

    /// Execute an optional `res_ui_action` callback inside a fresh isolated sandbox.
    ///
    /// Returns `(ok, message, updated_settings_patch)`.
    pub fn execute_ui_action(
        &self,
        blob_scope_id: String,
        action_id: &str,
        input_text: Option<&str>,
        settings: &Map<String, Value>,
        host: Arc<dyn HostBridge>,
    ) -> Result<(bool, String, Map<String, Value>)> {
        self.execute_ui_action_with_permissions(
            blob_scope_id,
            action_id,
            input_text,
            settings,
            host,
            self.manifest.permissions.clone(),
        )
    }

    /// Execute an optional `res_ui_action` callback with explicit effective permissions.
    pub fn execute_ui_action_with_permissions(
        &self,
        blob_scope_id: String,
        action_id: &str,
        input_text: Option<&str>,
        settings: &Map<String, Value>,
        host: Arc<dyn HostBridge>,
        permissions: PluginPermissions,
    ) -> Result<(bool, String, Map<String, Value>)> {
        let req = serde_json::json!({
            "action_id": action_id,
            "input_text": input_text,
            "settings": settings,
        });
        let raw = self.invoke_rpc_with_permissions(
            blob_scope_id,
            "res_ui_action",
            &req,
            host,
            permissions,
        )?;
        let ok = raw.get("ok").and_then(Value::as_bool).unwrap_or(true);
        let message = raw
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Action completed")
            .to_string();
        let updated_settings = raw
            .get("settings")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        Ok((ok, message, updated_settings))
    }
}

type WasmI32x5ToI32 = TypedFunc<(i32, i32, i32, i32, i32), i32>;
type WasmI32x6ToI32 = TypedFunc<(i32, i32, i32, i32, i32, i32), i32>;
type WasmI32x7ToI32 = TypedFunc<(i32, i32, i32, i32, i32, i32, i32), i32>;

/// Dedicated stateful WebAssembly sandbox instance for real-time audio DSP processing.
pub struct WasmDspInstance {
    pub plugin_id: String,
    pub plugin_name: String,
    store: Store<PluginStoreState>,
    memory: Memory,
    alloc: TypedFunc<i32, i32>,
    dealloc: Option<TypedFunc<(i32, i32), ()>>,
    configure: Option<TypedFunc<(i32, i32), i32>>,
    reset: Option<TypedFunc<(), ()>>,
    process_f64: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
    negotiate_output: Option<WasmI32x5ToI32>,
    transform_f64: Option<WasmI32x6ToI32>,
    describe_stage: Option<TypedFunc<(i32, i32), i32>>,
    fuel_per_packet: u64,
    configure_fuel: u64,
    max_memory_bytes: usize,
    pcm_buf_ptr: i32,
    pcm_buf_cap_bytes: usize,
    out_buf_ptr: i32,
    out_buf_cap_bytes: usize,
    cached_detail: String,
    cached_negotiated: Option<((u32, u8, u8), DspOutputFormat)>,
}

impl WasmDspInstance {
    pub fn detail(&self) -> &str {
        &self.cached_detail
    }

    pub fn supports_transform(&self) -> bool {
        self.transform_f64.is_some()
    }

    /// Negotiate output format via optional `res_dsp_negotiate_output`.
    pub fn negotiate_output(
        &mut self,
        in_rate: u32,
        in_channels: u8,
        in_bits: u8,
    ) -> Result<DspOutputFormat> {
        let key = (in_rate, in_channels, in_bits);
        if let Some((cached_key, cached_fmt)) = self.cached_negotiated
            && cached_key == key
        {
            return Ok(cached_fmt);
        }
        let default_fmt = DspOutputFormat {
            sample_rate: in_rate,
            channels: in_channels,
            bit_depth: in_bits,
        };
        let Some(neg_fn) = self.negotiate_output else {
            self.cached_negotiated = Some((key, default_fmt));
            return Ok(default_fmt);
        };

        const CAP: i32 = 512;
        self.store.data_mut().log_count = 0;
        self.store
            .set_fuel(self.fuel_per_packet)
            .map_err(|e| ResonanceError::Plugin(format!("failed to arm DSP fuel: {e}")))?;

        let ptr = self.alloc.call(&mut self.store, CAP).map_err(|e| {
            format_wasm_trap("res_alloc", &e, self.fuel_per_packet, self.max_memory_bytes)
        })?;
        if ptr <= 0 {
            return Err(ResonanceError::Plugin(format!(
                "plugin res_alloc returned invalid pointer {ptr}"
            )));
        }
        let written = neg_fn
            .call(
                &mut self.store,
                (in_rate as i32, in_channels as i32, in_bits as i32, ptr, CAP),
            )
            .map_err(|e| {
                format_wasm_trap(
                    "res_dsp_negotiate_output",
                    &e,
                    self.fuel_per_packet,
                    self.max_memory_bytes,
                )
            })?;

        let result = if written > 0 && written <= CAP {
            let start = ptr as usize;
            let end = start
                .checked_add(written as usize)
                .ok_or_else(|| ResonanceError::Plugin("res_dsp_negotiate_output slice overflow".into()))?;
            let slice = self
                .memory
                .data(&self.store)
                .get(start..end)
                .ok_or_else(|| {
                    ResonanceError::Plugin("res_dsp_negotiate_output slice out of bounds".into())
                })?;
            let val: Value = serde_json::from_slice(slice).map_err(|e| {
                ResonanceError::Plugin(format!("res_dsp_negotiate_output invalid JSON: {e}"))
            })?;
            let out_rate = val
                .get("sample_rate")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&r| (8_000..=1_536_000).contains(&r))
                .unwrap_or(in_rate);
            let out_ch = val
                .get("channels")
                .and_then(Value::as_u64)
                .and_then(|v| u8::try_from(v).ok())
                .filter(|&c| (1..=16).contains(&c))
                .unwrap_or(in_channels);
            let out_bits = val
                .get("bit_depth")
                .and_then(Value::as_u64)
                .and_then(|v| u8::try_from(v).ok())
                .filter(|&b| matches!(b, 16 | 24 | 32))
                .unwrap_or(in_bits);
            Ok(DspOutputFormat {
                sample_rate: out_rate,
                channels: out_ch,
                bit_depth: out_bits,
            })
        } else if written == 0 {
            Ok(default_fmt)
        } else {
            Err(ResonanceError::Plugin(format!(
                "res_dsp_negotiate_output returned error code {written}"
            )))
        };

        if let Some(df) = self.dealloc {
            let _ = df.call(&mut self.store, (ptr, CAP));
        }
        if let Ok(fmt) = result {
            self.cached_negotiated = Some((key, fmt));
        }
        result
    }

    pub fn configure(
        &mut self,
        sample_rate: u32,
        channels: u8,
        bit_depth: u8,
        settings: &serde_json::Map<String, Value>,
    ) -> Result<()> {
        self.cached_negotiated = None;
        self.store.data_mut().log_count = 0;
        let cfg_fuel = self.configure_fuel.max(2_000_000);
        self.store
            .set_fuel(cfg_fuel)
            .map_err(|e| ResonanceError::Plugin(format!("failed to arm DSP fuel: {e}")))?;

        if let Some(cfg_fn) = self.configure {
            let payload = serde_json::json!({
                "sample_rate": sample_rate,
                "channels": channels,
                "bit_depth": bit_depth,
                "settings": settings,
            });
            let bytes = serde_json::to_vec(&payload)
                .map_err(|e| ResonanceError::Plugin(format!("serialize DSP config: {e}")))?;
            let len = bytes.len() as i32;
            let ptr = self.alloc.call(&mut self.store, len).map_err(|e| {
                format_wasm_trap("res_alloc", &e, cfg_fuel, self.max_memory_bytes)
            })?;
            write_memory_checked(&self.memory, &mut self.store, ptr, &bytes)?;

            let rc = cfg_fn.call(&mut self.store, (ptr, len)).map_err(|e| {
                format_wasm_trap("res_dsp_configure", &e, cfg_fuel, self.max_memory_bytes)
            })?;
            if let Some(df) = self.dealloc {
                let _ = df.call(&mut self.store, (ptr, len));
            }
            if rc != 0 {
                return Err(ResonanceError::Plugin(format!(
                    "res_dsp_configure returned error code {rc}"
                )));
            }
        }

        self.refresh_stage_detail();
        Ok(())
    }

    pub fn reset(&mut self) {
        if let Some(reset_fn) = self.reset {
            let _ = self.store.set_fuel(self.fuel_per_packet);
            let _ = reset_fn.call(&mut self.store, ());
        }
    }

    fn ensure_in_buf(&mut self, byte_len: usize) -> Result<i32> {
        if byte_len > self.pcm_buf_cap_bytes || self.pcm_buf_ptr <= 0 {
            if self.pcm_buf_ptr > 0
                && let Some(df) = self.dealloc
            {
                let _ = df.call(&mut self.store, (self.pcm_buf_ptr, self.pcm_buf_cap_bytes as i32));
            }
            self.pcm_buf_ptr = 0;
            self.pcm_buf_cap_bytes = 0;
            let alloc_len = i32::try_from(byte_len)
                .map_err(|_| ResonanceError::Plugin("DSP input buffer length overflow".into()))?;
            let new_ptr = self.alloc.call(&mut self.store, alloc_len).map_err(|e| {
                format_wasm_trap("res_alloc", &e, self.fuel_per_packet, self.max_memory_bytes)
            })?;
            if new_ptr <= 0 {
                return Err(ResonanceError::Plugin(format!(
                    "plugin res_alloc returned invalid pointer {new_ptr}"
                )));
            }
            self.pcm_buf_ptr = new_ptr;
            self.pcm_buf_cap_bytes = byte_len;
        }
        Ok(self.pcm_buf_ptr)
    }

    fn ensure_out_buf(&mut self, byte_len: usize) -> Result<i32> {
        if byte_len > self.out_buf_cap_bytes || self.out_buf_ptr <= 0 {
            if self.out_buf_ptr > 0
                && let Some(df) = self.dealloc
            {
                let _ = df.call(&mut self.store, (self.out_buf_ptr, self.out_buf_cap_bytes as i32));
            }
            self.out_buf_ptr = 0;
            self.out_buf_cap_bytes = 0;
            let alloc_len = i32::try_from(byte_len)
                .map_err(|_| ResonanceError::Plugin("DSP output buffer length overflow".into()))?;
            let new_ptr = self.alloc.call(&mut self.store, alloc_len).map_err(|e| {
                format_wasm_trap("res_alloc", &e, self.fuel_per_packet, self.max_memory_bytes)
            })?;
            if new_ptr <= 0 {
                return Err(ResonanceError::Plugin(format!(
                    "plugin res_alloc returned invalid pointer {new_ptr}"
                )));
            }
            self.out_buf_ptr = new_ptr;
            self.out_buf_cap_bytes = byte_len;
        }
        Ok(self.out_buf_ptr)
    }

    /// Process interleaved normalized `f64` samples in-place inside the isolated WASM sandbox.
    ///
    /// Packets larger than [`MAX_DSP_BLOCK_FRAMES`] are split into sequential bounded sub-blocks
    /// so heavy DSP plugins receive a predictable per-block fuel budget and scratch footprint.
    pub fn process_f64(
        &mut self,
        samples: &mut [f64],
        channels: u8,
        sample_rate: u32,
    ) -> Result<()> {
        if samples.is_empty() || channels == 0 {
            return Ok(());
        }
        let Some(process_fn) = self.process_f64 else {
            let mut out = Vec::with_capacity(samples.len());
            self.transform_f64(samples, channels, sample_rate, channels, sample_rate, &mut out)?;
            if out.len() == samples.len() {
                samples.copy_from_slice(&out);
            }
            return Ok(());
        };
        let max_samples = MAX_DSP_BLOCK_FRAMES.saturating_mul(channels as usize);
        if samples.len() > max_samples && max_samples > 0 {
            for chunk in samples.chunks_mut(max_samples) {
                self.process_f64_block(process_fn, chunk, channels, sample_rate)?;
            }
            return Ok(());
        }
        self.process_f64_block(process_fn, samples, channels, sample_rate)
    }

    fn process_f64_block(
        &mut self,
        process_fn: TypedFunc<(i32, i32, i32, i32), i32>,
        samples: &mut [f64],
        channels: u8,
        sample_rate: u32,
    ) -> Result<()> {
        let byte_len = samples
            .len()
            .checked_mul(std::mem::size_of::<f64>())
            .ok_or_else(|| ResonanceError::Plugin("PCM packet size overflow".into()))?;
        let frame_count = (samples.len() / channels as usize) as i32;

        self.store.data_mut().log_count = 0;
        self.store
            .set_fuel(self.fuel_per_packet)
            .map_err(|e| ResonanceError::Plugin(format!("failed to arm DSP fuel: {e}")))?;

        let ptr = self.ensure_in_buf(byte_len)?;

        // Copy f64 samples into guest linear memory (little-endian IEEE-754)
        let start = ptr as usize;
        let end = start
            .checked_add(byte_len)
            .ok_or_else(|| ResonanceError::Plugin("DSP buffer overflow".into()))?;
        {
            let mem_slice = self
                .memory
                .data_mut(&mut self.store)
                .get_mut(start..end)
                .ok_or_else(|| {
                    ResonanceError::Plugin("DSP guest PCM buffer out of bounds".into())
                })?;
            for (i, &sample) in samples.iter().enumerate() {
                let b = sample.to_le_bytes();
                mem_slice[i * 8..(i + 1) * 8].copy_from_slice(&b);
            }
        }

        let rc = process_fn
            .call(
                &mut self.store,
                (ptr, frame_count, channels as i32, sample_rate as i32),
            )
            .map_err(|e| {
                format_wasm_trap(
                    "res_dsp_process_f64",
                    &e,
                    self.fuel_per_packet,
                    self.max_memory_bytes,
                )
            })?;
        if rc != 0 {
            return Err(ResonanceError::Plugin(format!(
                "res_dsp_process_f64 returned error code {rc}"
            )));
        }

        // Read processed f64 samples back from guest linear memory
        let mem_slice = self
            .memory
            .data(&self.store)
            .get(start..end)
            .ok_or_else(|| ResonanceError::Plugin("DSP guest memory shrunk unexpectedly".into()))?;
        for (i, out_sample) in samples.iter_mut().enumerate() {
            let chunk = &mem_slice[i * 8..(i + 1) * 8];
            *out_sample = f64::from_le_bytes([
                chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
            ]);
        }
        Ok(())
    }

    /// Process or transform interleaved `f64` samples with variable output frames and/or channels.
    ///
    /// Uses `res_dsp_transform_f64` when exported; otherwise falls back to
    /// in-place `res_dsp_process_f64`. Packets larger than [`MAX_DSP_BLOCK_FRAMES`] are split into
    /// sequential bounded sub-blocks.
    pub fn transform_f64(
        &mut self,
        input: &[f64],
        in_channels: u8,
        in_rate: u32,
        out_channels: u8,
        out_rate: u32,
        output: &mut Vec<f64>,
    ) -> Result<()> {
        output.clear();
        if input.is_empty() || in_channels == 0 || out_channels == 0 {
            return Ok(());
        }

        let Some(transform_fn) = self.transform_f64 else {
            output.extend_from_slice(input);
            return self.process_f64(output, in_channels, in_rate);
        };

        let max_in_samples = MAX_DSP_BLOCK_FRAMES.saturating_mul(in_channels as usize);
        if input.len() > max_in_samples && max_in_samples > 0 {
            for chunk in input.chunks(max_in_samples) {
                self.transform_f64_block(
                    transform_fn,
                    chunk,
                    in_channels,
                    in_rate,
                    out_channels,
                    out_rate,
                    output,
                )?;
            }
            return Ok(());
        }

        self.transform_f64_block(
            transform_fn,
            input,
            in_channels,
            in_rate,
            out_channels,
            out_rate,
            output,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn transform_f64_block(
        &mut self,
        transform_fn: TypedFunc<(i32, i32, i32, i32, i32, i32), i32>,
        input: &[f64],
        in_channels: u8,
        in_rate: u32,
        out_channels: u8,
        out_rate: u32,
        output: &mut Vec<f64>,
    ) -> Result<()> {
        let in_frames = input.len() / in_channels as usize;
        let in_byte_len = input
            .len()
            .checked_mul(std::mem::size_of::<f64>())
            .ok_or_else(|| ResonanceError::Plugin("DSP transform input size overflow".into()))?;

        // Reserve generous output frame capacity (handles upsampling ratios up to 16x + tail)
        let ratio = ((out_rate as f64) / (in_rate.max(1) as f64)).clamp(0.125, 16.0);
        let out_cap_frames = ((in_frames as f64 * ratio).ceil() as usize + 64).max(in_frames);
        let out_cap_samples = out_cap_frames
            .checked_mul(out_channels as usize)
            .ok_or_else(|| ResonanceError::Plugin("DSP transform output capacity overflow".into()))?;
        let out_cap_bytes = out_cap_samples
            .checked_mul(std::mem::size_of::<f64>())
            .ok_or_else(|| ResonanceError::Plugin("DSP transform output byte overflow".into()))?;

        self.store.data_mut().log_count = 0;
        self.store
            .set_fuel(self.fuel_per_packet)
            .map_err(|e| ResonanceError::Plugin(format!("failed to arm DSP fuel: {e}")))?;

        let in_ptr = self.ensure_in_buf(in_byte_len)?;
        let out_ptr = self.ensure_out_buf(out_cap_bytes)?;

        // Copy input f64 samples into guest memory
        let in_start = in_ptr as usize;
        let in_end = in_start
            .checked_add(in_byte_len)
            .ok_or_else(|| ResonanceError::Plugin("DSP input buffer overflow".into()))?;
        {
            let mem_slice = self
                .memory
                .data_mut(&mut self.store)
                .get_mut(in_start..in_end)
                .ok_or_else(|| {
                    ResonanceError::Plugin("DSP guest input buffer out of bounds".into())
                })?;
            for (i, &sample) in input.iter().enumerate() {
                mem_slice[i * 8..(i + 1) * 8].copy_from_slice(&sample.to_le_bytes());
            }
        }

        let produced_frames = transform_fn
            .call(
                &mut self.store,
                (
                    in_ptr,
                    in_frames as i32,
                    in_channels as i32,
                    in_rate as i32,
                    out_ptr,
                    out_cap_frames as i32,
                ),
            )
            .map_err(|e| {
                format_wasm_trap(
                    "res_dsp_transform_f64",
                    &e,
                    self.fuel_per_packet,
                    self.max_memory_bytes,
                )
            })?;

        if produced_frames < 0 {
            return Err(ResonanceError::Plugin(format!(
                "res_dsp_transform_f64 returned error code {produced_frames}"
            )));
        }
        let produced_frames = produced_frames as usize;
        if produced_frames > out_cap_frames {
            return Err(ResonanceError::Plugin(format!(
                "res_dsp_transform_f64 returned frame count {produced_frames} exceeding capacity {out_cap_frames}"
            )));
        }

        let produced_samples = produced_frames * out_channels as usize;
        let produced_bytes = produced_samples * std::mem::size_of::<f64>();
        let out_start = out_ptr as usize;
        let out_end = out_start
            .checked_add(produced_bytes)
            .ok_or_else(|| ResonanceError::Plugin("DSP output buffer overflow".into()))?;
        let mem_slice = self
            .memory
            .data(&self.store)
            .get(out_start..out_end)
            .ok_or_else(|| ResonanceError::Plugin("DSP guest output slice out of bounds".into()))?;

        output.reserve(produced_samples);
        for chunk in mem_slice.as_chunks::<8>().0 {
            output.push(f64::from_le_bytes(*chunk));
        }
        Ok(())
    }

    fn refresh_stage_detail(&mut self) {
        let Some(desc_fn) = self.describe_stage else {
            return;
        };
        const CAP: i32 = 512;
        if self.store.set_fuel(self.fuel_per_packet).is_err() {
            return;
        }
        let Ok(ptr) = self.alloc.call(&mut self.store, CAP) else {
            return;
        };
        if ptr <= 0 {
            return;
        }
        if let Ok(written) = desc_fn.call(&mut self.store, (ptr, CAP))
            && written > 0
            && written <= CAP
        {
            let start = ptr as usize;
            if let Some(end) = start.checked_add(written as usize)
                && let Some(slice) = self.memory.data(&self.store).get(start..end)
                && let Ok(s) = std::str::from_utf8(slice)
            {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    self.cached_detail = trimmed.to_string();
                }
            }
        }
        if let Some(df) = self.dealloc {
            let _ = df.call(&mut self.store, (ptr, CAP));
        }
    }
}

fn write_memory_checked(
    memory: &Memory,
    store: &mut Store<PluginStoreState>,
    ptr: i32,
    bytes: &[u8],
) -> Result<()> {
    if ptr < 0 || (ptr == 0 && !bytes.is_empty()) {
        return Err(ResonanceError::Plugin(format!(
            "plugin res_alloc returned invalid pointer {ptr}"
        )));
    }
    let start = ptr as usize;
    let end = start
        .checked_add(bytes.len())
        .ok_or_else(|| ResonanceError::Plugin("guest memory address overflow".into()))?;
    let dst = memory
        .data_mut(store)
        .get_mut(start..end)
        .ok_or_else(|| {
            ResonanceError::Plugin("plugin res_alloc returned out-of-bounds memory slice".into())
        })?;
    dst.copy_from_slice(bytes);
    Ok(())
}

/// Reusable fuel-metered WASM sandbox instance for encoding real-time audio packets
/// (`res_renderer_encode_packet`) inside a background host-paced audio pump.
pub struct WasmPacketEncoderInstance {
    store: Store<PluginStoreState>,
    memory: Memory,
    alloc: TypedFunc<i32, i32>,
    encode_fn: WasmI32x7ToI32,
    stream_init_fn: Option<WasmI32x5ToI32>,
    stream_push_f32_fn: Option<TypedFunc<(i32, i32), i32>>,
    stream_pull_packet_fn: Option<WasmI32x6ToI32>,
    fuel_per_packet: u64,
    in_buf_ptr: i32,
    in_buf_cap: usize,
    out_buf_ptr: i32,
    out_buf_cap: usize,
}

impl CompiledWasmPlugin {
    /// Instantiate a dedicated offline, fuel-metered packet encoder sandbox for
    /// `res_renderer_encode_packet(session_id, seq, rtp_ts, pcm_ptr, pcm_len, out_ptr, out_cap) -> i32`,
    /// plus optional streaming source-PCM exports (`res_renderer_stream_init`,
    /// `res_renderer_stream_push_f32`, `res_renderer_stream_pull_packet`).
    pub fn new_packet_encoder_instance(&self) -> Result<WasmPacketEncoderInstance> {
        let host: Arc<dyn HostBridge> = Arc::new(OfflineHostBridge);
        let (mut store, instance) = self.instantiate_raw_with_permissions(
            self.manifest.id.clone(),
            host,
            PluginPermissions::default(),
        )?;
        let memory = instance
            .get_memory(&store, "memory")
            .ok_or_else(|| ResonanceError::Plugin("plugin missing linear `memory` export".into()))?;
        let alloc = instance
            .get_typed_func::<i32, i32>(&store, "res_alloc")
            .map_err(|_| ResonanceError::Plugin("plugin missing `res_alloc` export".into()))?;
        let encode_fn = instance
            .get_typed_func::<(i32, i32, i32, i32, i32, i32, i32), i32>(
                &store,
                "res_renderer_encode_packet",
            )
            .map_err(|_| {
                ResonanceError::Plugin(format!(
                    "plugin '{}' does not export `res_renderer_encode_packet`",
                    self.manifest.id
                ))
            })?;
        let stream_init_fn = instance
            .get_typed_func::<(i32, i32, i32, i32, i32), i32>(&store, "res_renderer_stream_init")
            .ok();
        let stream_push_f32_fn = instance
            .get_typed_func::<(i32, i32), i32>(&store, "res_renderer_stream_push_f32")
            .ok();
        let stream_pull_packet_fn = instance
            .get_typed_func::<(i32, i32, i32, i32, i32, i32), i32>(
                &store,
                "res_renderer_stream_pull_packet",
            )
            .ok();

        let in_buf_cap: usize = 64 * 1024;
        let out_buf_cap: usize = 32 * 1024;
        store
            .set_fuel(self.limits.rpc_fuel_per_call)
            .map_err(|e| ResonanceError::Plugin(format!("failed setting fuel: {e}")))?;
        let in_buf_ptr = alloc
            .call(&mut store, in_buf_cap as i32)
            .map_err(|e| ResonanceError::Plugin(format!("packet encoder res_alloc failed: {e}")))?;
        let out_buf_ptr = alloc
            .call(&mut store, out_buf_cap as i32)
            .map_err(|e| ResonanceError::Plugin(format!("packet encoder res_alloc failed: {e}")))?;
        if in_buf_ptr <= 0 || out_buf_ptr <= 0 {
            return Err(ResonanceError::Plugin(
                "packet encoder res_alloc returned invalid buffer pointer".into(),
            ));
        }
        let mem_len = memory.data(&store).len();
        let in_end = (in_buf_ptr as usize)
            .checked_add(in_buf_cap)
            .filter(|&end| end <= mem_len);
        let out_end = (out_buf_ptr as usize)
            .checked_add(out_buf_cap)
            .filter(|&end| end <= mem_len);
        if in_end.is_none() || out_end.is_none() {
            return Err(ResonanceError::Plugin(
                "packet encoder res_alloc returned out-of-bounds buffer pointer".into(),
            ));
        }

        Ok(WasmPacketEncoderInstance {
            store,
            memory,
            alloc,
            encode_fn,
            stream_init_fn,
            stream_push_f32_fn,
            stream_pull_packet_fn,
            fuel_per_packet: self.limits.dsp_fuel_per_packet.max(25_000_000),
            in_buf_ptr,
            in_buf_cap,
            out_buf_ptr,
            out_buf_cap,
        })
    }
}

impl WasmPacketEncoderInstance {
    fn ensure_in_buf(&mut self, needed: usize) -> Result<()> {
        if needed > self.in_buf_cap {
            self.store
                .set_fuel(self.fuel_per_packet)
                .map_err(|e| ResonanceError::Plugin(format!("failed setting fuel: {e}")))?;
            let new_cap = needed.next_power_of_two().min(512 * 1024);
            if new_cap < needed {
                return Err(ResonanceError::Plugin(format!(
                    "packet encoder input chunk {needed} exceeds max 512 KiB"
                )));
            }
            let ptr = self
                .alloc
                .call(&mut self.store, new_cap as i32)
                .map_err(|e| ResonanceError::Plugin(format!("res_alloc failed: {e}")))?;
            if ptr <= 0 {
                return Err(ResonanceError::Plugin(format!(
                    "packet encoder res_alloc returned invalid pointer {ptr}"
                )));
            }
            let mem_len = self.memory.data(&self.store).len();
            if (ptr as usize).checked_add(new_cap).is_none_or(|end| end > mem_len) {
                return Err(ResonanceError::Plugin(format!(
                    "packet encoder res_alloc returned out-of-bounds pointer {ptr}"
                )));
            }
            self.in_buf_ptr = ptr;
            self.in_buf_cap = new_cap;
        }
        Ok(())
    }

    /// Invoke `res_renderer_encode_packet` for one PCM chunk inside the isolated sandbox.
    pub fn encode_packet(
        &mut self,
        session_id: u32,
        seq: u32,
        rtp_ts: u32,
        pcm_bytes: &[u8],
    ) -> Result<Vec<u8>> {
        self.ensure_in_buf(pcm_bytes.len())?;

        write_memory_checked(&self.memory, &mut self.store, self.in_buf_ptr, pcm_bytes)?;
        self.store
            .set_fuel(self.fuel_per_packet)
            .map_err(|e| ResonanceError::Plugin(format!("failed setting fuel: {e}")))?;

        let written = self
            .encode_fn
            .call(
                &mut self.store,
                (
                    session_id as i32,
                    seq as i32,
                    rtp_ts as i32,
                    self.in_buf_ptr,
                    pcm_bytes.len() as i32,
                    self.out_buf_ptr,
                    self.out_buf_cap as i32,
                ),
            )
            .map_err(|e| {
                ResonanceError::Plugin(format!("res_renderer_encode_packet trapped: {e}"))
            })?;

        if written < 0 {
            return Err(ResonanceError::Plugin(format!(
                "res_renderer_encode_packet returned error code {written}"
            )));
        }
        let n = written as usize;
        if n > self.out_buf_cap {
            return Err(ResonanceError::Plugin(format!(
                "res_renderer_encode_packet returned {n} bytes exceeding buffer {}",
                self.out_buf_cap
            )));
        }
        if self.out_buf_ptr <= 0 {
            return Err(ResonanceError::Plugin(
                "packet encoder output pointer is invalid".into(),
            ));
        }
        let start = self.out_buf_ptr as usize;
        let end = start
            .checked_add(n)
            .ok_or_else(|| ResonanceError::Plugin("packet output slice overflow".into()))?;
        let slice = self
            .memory
            .data(&self.store)
            .get(start..end)
            .ok_or_else(|| ResonanceError::Plugin("packet output slice out of bounds".into()))?;
        Ok(slice.to_vec())
    }

    /// Initialize plugin-side streaming PCM conversion/encoding (`res_renderer_stream_init`).
    pub fn stream_init(
        &mut self,
        src_rate: u32,
        src_bits: u8,
        dst_rate: u32,
        dst_bits: u8,
        frames_per_packet: u32,
    ) -> Result<()> {
        let Some(init_fn) = self.stream_init_fn.as_ref() else {
            return Err(ResonanceError::Plugin(
                "plugin does not export `res_renderer_stream_init` for source PCM streaming".into(),
            ));
        };
        if self.stream_push_f32_fn.is_none() || self.stream_pull_packet_fn.is_none() {
            return Err(ResonanceError::Plugin(
                "plugin missing `res_renderer_stream_push_f32` or `res_renderer_stream_pull_packet`"
                    .into(),
            ));
        }
        self.store
            .set_fuel(self.fuel_per_packet)
            .map_err(|e| ResonanceError::Plugin(format!("failed setting fuel: {e}")))?;
        let rc = init_fn
            .call(
                &mut self.store,
                (
                    src_rate as i32,
                    i32::from(src_bits),
                    dst_rate as i32,
                    i32::from(dst_bits),
                    frames_per_packet as i32,
                ),
            )
            .map_err(|e| {
                ResonanceError::Plugin(format!("res_renderer_stream_init trapped: {e}"))
            })?;
        if rc == -44100 {
            return Err(ResonanceError::BitPerfectBlocked(format!(
                "Renderer plugin requires at least CD quality (44,100 Hz) — refusing {src_rate} Hz source"
            )));
        }
        if rc < 0 {
            return Err(ResonanceError::Plugin(format!(
                "res_renderer_stream_init rejected format {src_bits}-bit/{src_rate} Hz -> {dst_bits}-bit/{dst_rate} Hz (code {rc})"
            )));
        }
        Ok(())
    }

    /// Push interleaved stereo `f32` source frames into the isolated plugin's streaming encoder.
    pub fn stream_push_f32(&mut self, interleaved_lr: &[f32]) -> Result<()> {
        let Some(push_fn) = self.stream_push_f32_fn else {
            return Err(ResonanceError::Plugin(
                "plugin missing `res_renderer_stream_push_f32`".into(),
            ));
        };
        if interleaved_lr.is_empty() {
            return Ok(());
        }
        let mut bytes = Vec::with_capacity(interleaved_lr.len() * 4);
        for &s in interleaved_lr {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        self.ensure_in_buf(bytes.len())?;
        write_memory_checked(&self.memory, &mut self.store, self.in_buf_ptr, &bytes)?;
        self.store
            .set_fuel(self.fuel_per_packet)
            .map_err(|e| ResonanceError::Plugin(format!("failed setting fuel: {e}")))?;
        let frame_count = (interleaved_lr.len() / 2) as i32;
        let rc = push_fn
            .call(&mut self.store, (self.in_buf_ptr, frame_count))
            .map_err(|e| {
                ResonanceError::Plugin(format!("res_renderer_stream_push_f32 trapped: {e}"))
            })?;
        if rc < 0 {
            return Err(ResonanceError::Plugin(format!(
                "res_renderer_stream_push_f32 returned error code {rc}"
            )));
        }
        Ok(())
    }

    /// Pull the next encoded packet from the isolated plugin's streaming encoder.
    /// Returns `Ok(None)` when more input frames are needed (or stream is drained on `flush=true`).
    pub fn stream_pull_packet(
        &mut self,
        session_id: u32,
        seq: u32,
        rtp_ts: u32,
        flush: bool,
    ) -> Result<Option<Vec<u8>>> {
        let Some(pull_fn) = self.stream_pull_packet_fn else {
            return Err(ResonanceError::Plugin(
                "plugin missing `res_renderer_stream_pull_packet`".into(),
            ));
        };
        self.store
            .set_fuel(self.fuel_per_packet)
            .map_err(|e| ResonanceError::Plugin(format!("failed setting fuel: {e}")))?;
        let written = pull_fn
            .call(
                &mut self.store,
                (
                    session_id as i32,
                    seq as i32,
                    rtp_ts as i32,
                    i32::from(flush),
                    self.out_buf_ptr,
                    self.out_buf_cap as i32,
                ),
            )
            .map_err(|e| {
                ResonanceError::Plugin(format!("res_renderer_stream_pull_packet trapped: {e}"))
            })?;
        if written == 0 {
            return Ok(None);
        }
        if written < 0 {
            return Err(ResonanceError::Plugin(format!(
                "res_renderer_stream_pull_packet returned error code {written}"
            )));
        }
        let n = written as usize;
        if n > self.out_buf_cap {
            return Err(ResonanceError::Plugin(format!(
                "res_renderer_stream_pull_packet returned {n} bytes exceeding buffer {}",
                self.out_buf_cap
            )));
        }
        if self.out_buf_ptr <= 0 {
            return Err(ResonanceError::Plugin(
                "packet encoder output pointer is invalid".into(),
            ));
        }
        let start = self.out_buf_ptr as usize;
        let end = start
            .checked_add(n)
            .ok_or_else(|| ResonanceError::Plugin("packet output slice overflow".into()))?;
        let slice = self
            .memory
            .data(&self.store)
            .get(start..end)
            .ok_or_else(|| ResonanceError::Plugin("packet output slice out of bounds".into()))?;
        Ok(Some(slice.to_vec()))
    }
}

#[cfg(test)]
mod hostile_guest_tests {
    use super::*;
    use resonance_core::{
        PLUGIN_ABI_VERSION, PluginCapability, PluginManifest, PluginPermissions,
        PluginResourceLimits, PluginRuntimeKind,
    };

    fn test_manifest(id: &str, cap: PluginCapability) -> PluginManifest {
        PluginManifest {
            id: id.into(),
            name: "Hostile Test".into(),
            version: "1.0.0".into(),
            api_version: PLUGIN_ABI_VERSION,
            author: "Test".into(),
            description: "Hostile WAT test".into(),
            license: Some("MIT".into()),
            homepage: None,
            runtime: PluginRuntimeKind::Wasm,
            entry: "plugin.wasm".into(),
            capabilities: vec![cap],
            affects_bit_perfect: cap == PluginCapability::AudioDsp,
            permissions: PluginPermissions::default(),
            limits: PluginResourceLimits::default(),
            settings: vec![],
            ui: None,
        }
    }

    fn tight_limits() -> SandboxLimits {
        SandboxLimits {
            max_memory_bytes: 4 * 1024 * 1024,
            dsp_fuel_per_packet: 50_000,
            rpc_fuel_per_call: 50_000,
        }
    }

    #[test]
    fn test_hostile_dsp_null_negative_alloc_and_fuel_exhaustion_contained() {
        // Guest whose res_alloc returns 0 (null pointer)
        let null_alloc_wat = r#"
            (module
              (memory (export "memory") 1)
              (func (export "res_api_version") (result i32) (i32.const 1))
              (func (export "res_alloc") (param i32) (result i32) (i32.const 0))
              (func (export "res_dsp_process_f64") (param i32 i32 i32 i32) (result i32) (i32.const 0))
            )
        "#;
        let wasm = wat::parse_str(null_alloc_wat).unwrap();
        let compiled = CompiledWasmPlugin::compile_and_validate(
            &wasm,
            test_manifest("org.test.null_alloc", PluginCapability::AudioDsp),
            tight_limits(),
        )
        .unwrap();
        let mut dsp = compiled.instantiate_dsp().unwrap();
        let mut buf = vec![0.25f64; 16];
        let err = dsp.process_f64(&mut buf, 2, 48_000).unwrap_err();
        assert!(
            err.to_string().contains("invalid pointer"),
            "expected invalid pointer error, got: {err}"
        );

        // Guest whose res_alloc returns -1
        let neg_alloc_wat = r#"
            (module
              (memory (export "memory") 1)
              (func (export "res_api_version") (result i32) (i32.const 1))
              (func (export "res_alloc") (param i32) (result i32) (i32.const -1))
              (func (export "res_dsp_process_f64") (param i32 i32 i32 i32) (result i32) (i32.const 0))
            )
        "#;
        let wasm_neg = wat::parse_str(neg_alloc_wat).unwrap();
        let compiled_neg = CompiledWasmPlugin::compile_and_validate(
            &wasm_neg,
            test_manifest("org.test.neg_alloc", PluginCapability::AudioDsp),
            tight_limits(),
        )
        .unwrap();
        let mut dsp_neg = compiled_neg.instantiate_dsp().unwrap();
        assert!(dsp_neg.process_f64(&mut buf, 2, 48_000).is_err());

        // Infinite-loop DSP guest must trap on fuel exhaustion cleanly
        let spin_wat = r#"
            (module
              (memory (export "memory") 1)
              (func (export "res_api_version") (result i32) (i32.const 1))
              (func (export "res_alloc") (param i32) (result i32) (i32.const 1024))
              (func (export "res_dsp_process_f64") (param i32 i32 i32 i32) (result i32)
                (loop $l (br $l))
                (i32.const 0)
              )
            )
        "#;
        let wasm_spin = wat::parse_str(spin_wat).unwrap();
        let compiled_spin = CompiledWasmPlugin::compile_and_validate(
            &wasm_spin,
            test_manifest("org.test.spin", PluginCapability::AudioDsp),
            tight_limits(),
        )
        .unwrap();
        let mut dsp_spin = compiled_spin.instantiate_dsp().unwrap();
        let spin_err = dsp_spin.process_f64(&mut buf, 2, 48_000).unwrap_err();
        assert!(
            spin_err.to_string().to_ascii_lowercase().contains("fuel"),
            "expected fuel exhaustion error, got: {spin_err}"
        );
    }

    #[test]
    fn test_hostile_packet_encoder_and_rpc_invalid_json() {
        // Packet encoder returning out-of-bounds res_alloc pointer
        let oob_enc_wat = r#"
            (module
              (memory (export "memory") 1)
              (func (export "res_api_version") (result i32) (i32.const 1))
              (func (export "res_alloc") (param i32) (result i32) (i32.const 1048576))
              (func (export "res_renderer_call") (param i32 i32) (result i64) (i64.const 0))
              (func (export "res_renderer_encode_packet") (param i32 i32 i32 i32 i32 i32 i32) (result i32)
                (i32.const 16)
              )
            )
        "#;
        let wasm_enc = wat::parse_str(oob_enc_wat).unwrap();
        let compiled_enc = CompiledWasmPlugin::compile_and_validate(
            &wasm_enc,
            test_manifest("org.test.oob_enc", PluginCapability::RendererProtocol),
            tight_limits(),
        )
        .unwrap();
        assert!(compiled_enc.new_packet_encoder_instance().is_err());

        // RPC guest returning invalid JSON bytes
        let bad_json_wat = r#"
            (module
              (memory (export "memory") 1)
              (data (i32.const 2048) "not-valid-json{{{")
              (func (export "res_api_version") (result i32) (i32.const 1))
              (func (export "res_alloc") (param i32) (result i32) (i32.const 1024))
              (func (export "res_renderer_call") (param i32 i32) (result i64)
                (i64.or
                  (i64.shl (i64.const 2048) (i64.const 32))
                  (i64.const 17)
                )
              )
            )
        "#;
        let wasm_rpc = wat::parse_str(bad_json_wat).unwrap();
        let compiled_rpc = CompiledWasmPlugin::compile_and_validate(
            &wasm_rpc,
            test_manifest("org.test.bad_json", PluginCapability::RendererProtocol),
            tight_limits(),
        )
        .unwrap();
        let err = compiled_rpc
            .invoke_rpc(
                "res_renderer_call",
                &serde_json::json!({ "op": "discover" }),
                Arc::new(OfflineHostBridge),
            )
            .unwrap_err();
        assert!(
            err.to_string().to_ascii_lowercase().contains("json"),
            "expected invalid JSON error, got: {err}"
        );
    }
}

