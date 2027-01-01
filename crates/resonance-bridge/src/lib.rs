//! `resonance-bridge` — Lightweight, headless bit-perfect network DAC endpoint for Resonance.
//!
//! Run `resonance-bridge` on a Raspberry Pi (Volumio 4, DietPi, Raspberry Pi OS), Linux host,
//! macOS, or Windows machine attached to a USB/I2S/S/PDIF DAC. It advertises itself on the LAN
//! via mDNS (`_resonance-bridge._tcp.local.`), exposes direct-hardware DACs (`hw:X,Y`, CoreAudio
//! Hog/Integer, WASAPI Exclusive), and streams sample-indexed integer PCM directly from
//! `resonance-server` over RASP (Resonance Audio Synchronization Protocol):
//!
//! - **HTTP API v1** (`--port`, default `8766`): 4 read/control routes for discovery, capability
//!   inspection, live status/metering, and immediate DAC release (`/api/v1/info`,
//!   `/api/v1/devices`, `/api/v1/devices/{id}/state`, `/api/v1/devices/{id}/stop`).
//! - **RASP UDP clock** (same port as HTTP by default): `CLOCK_MONOTONIC_RAW` ping-pong offset
//!   and drift estimation.
//! - **RASP TCP audio/control** (`--rasp-port`, default `8768`): authenticated binary PCM
//!   streaming, deferred hardware readiness, sample-exact scheduled starts, and live acoustic
//!   telemetry.

mod rasp_server;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use resonance_audio::{
    HardwareOutputDevice, RaspEndpointHandle, RaspSinkFactory, enumerate_local_hardware_devices,
};
use resonance_core::{
    DeviceCapabilities, PlaybackStatus, ResonanceError, Result,
};
use resonance_protocol::rasp::DEFAULT_RASP_AUDIO_PORT;
use resonance_renderers::bridge_client::{
    BRIDGE_MDNS_SERVICE, BridgeDeviceInfo, BridgeErrorBody, BridgeInfoResponse,
    BridgeStateResponse, DEFAULT_BRIDGE_PORT,
};
use resonance_renderers::mdns::{MdnsAdvertiser, MdnsServiceRecord};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use tokio::sync::{RwLock, broadcast, oneshot};
use tracing::{info, warn};

/// Optional hook invoked immediately before RASP opens a local hardware DAC (used by an embedded
/// GUI client to stop direct local playback and release the hardware handle cleanly).
pub type PreAcquireHook = Arc<dyn Fn() + Send + Sync>;

/// Runtime configuration for a `resonance-bridge` daemon.
#[derive(Debug, Clone)]
pub struct BridgeConfig {
    pub bridge_id: String,
    pub name: String,
    pub bind_address: String,
    pub port: u16,
    /// Optional TCP port for RASP binary audio/control streaming (defaults to 8768 when
    /// `port != 0`, or an ephemeral port when `port == 0`).
    pub rasp_port: Option<u16>,
    /// Optional hardware device filter (e.g. `"hw:1,0"` or card index `"1"`).
    pub device_filter: Option<String>,
    pub auth_token: Option<String>,
    pub enable_mdns: bool,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        let host = std::env::var("HOSTNAME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Resonance-Bridge".to_string());
        Self {
            bridge_id: format!("rb-{}", host.to_ascii_lowercase().replace(' ', "-")),
            name: format!("{host} DAC Bridge"),
            bind_address: "0.0.0.0".into(),
            port: DEFAULT_BRIDGE_PORT,
            rasp_port: None,
            device_filter: None,
            auth_token: None,
            enable_mdns: true,
        }
    }
}

/// Output backend exposed by `resonance-bridge`, backed by a dedicated [`RaspEndpointHandle`].
pub trait BridgeOutputBackend: Send + Sync {
    /// Static device identity and hardware capabilities reported by `GET /api/v1/devices`.
    fn info(&self) -> BridgeDeviceInfo;

    /// Dedicated RASP continuous-clock hardware audio engine for this DAC.
    fn rasp_endpoint(&self) -> RaspEndpointHandle;

    /// Optional synchronous hook run before RASP opens the hardware DAC.
    fn prepare_for_rasp_acquire(&self) {}

    /// Read-only live playback/metering snapshot served by `GET /api/v1/devices/{id}/state`.
    fn state_snapshot(&self) -> BridgeStateResponse {
        let rasp = self.rasp_endpoint();
        let tel = rasp.latest_telemetry();
        let mut sp = rasp.current_signal_path();
        if let Some(ref mut path) = sp {
            path.enforce_bit_perfect_invariants();
        }
        let sr = sp
            .as_ref()
            .map(|p| p.hardware_clock_rate_hz.max(1))
            .unwrap_or(44_100) as u64;
        let position_ms = if tel.status == PlaybackStatus::Stopped {
            0
        } else {
            (tel.played_sample_index.saturating_mul(1_000)) / sr
        };
        BridgeStateResponse {
            status: tel.status,
            position_ms,
            duration_ms: if tel.status == PlaybackStatus::Stopped {
                0
            } else {
                rasp.current_duration_ms()
            },
            hw_delay_ms: (tel.hw_delay_ns / 1_000_000) as u32,
            meters: tel.meters,
            signal_path: sp,
        }
    }

    /// Immediately halt playback and drop the OS hardware DAC handle.
    fn stop(&self) {
        self.rasp_endpoint().stop_and_release(0);
    }
}

/// Direct OS hardware DAC backend (`ALSA hw:X,Y`, CoreAudio Hog/Integer, WASAPI Exclusive).
struct HardwareBridgeOutput {
    info: BridgeDeviceInfo,
    rasp: RaspEndpointHandle,
    on_before_open: Option<PreAcquireHook>,
}

impl HardwareBridgeOutput {
    fn from_hardware(hw: HardwareOutputDevice, on_before_open: Option<PreAcquireHook>) -> Self {
        let rasp = RaspEndpointHandle::spawn(hw.hw_device_path.clone());
        let mut caps = hw.capabilities;
        if !caps
            .protocol_info
            .iter()
            .any(|p| p.eq_ignore_ascii_case("rasp"))
        {
            caps.protocol_info.push("rasp".into());
        }
        let info = BridgeDeviceInfo {
            id: sanitize_bridge_device_id(&hw.id),
            name: hw.name,
            hw_device_path: hw.hw_device_path,
            manufacturer: hw.manufacturer,
            model: hw.model,
            capabilities: caps,
        };
        Self {
            info,
            rasp,
            on_before_open,
        }
    }
}

impl Drop for HardwareBridgeOutput {
    fn drop(&mut self) {
        self.rasp.shutdown();
    }
}

impl BridgeOutputBackend for HardwareBridgeOutput {
    fn info(&self) -> BridgeDeviceInfo {
        self.info.clone()
    }

    fn rasp_endpoint(&self) -> RaspEndpointHandle {
        self.rasp.clone()
    }

    fn prepare_for_rasp_acquire(&self) {
        if let Some(ref hook) = self.on_before_open {
            hook();
        }
    }
}

/// RASP-enabled virtual hardware DAC backend backed by a [`RaspSinkFactory`] for automated
/// loopback sync and bit-perfect regression tests without physical soundcards.
pub struct RaspVirtualBridgeOutput {
    info: BridgeDeviceInfo,
    rasp: RaspEndpointHandle,
}

impl RaspVirtualBridgeOutput {
    /// Construct an exclusive virtual RASP DAC supporting standard PCM rates up to `max_rate`.
    pub fn new(id: &str, name: &str, max_rate: u32, factory: RaspSinkFactory) -> Self {
        let rates = [
            44_100u32, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000, 768_000,
        ]
        .into_iter()
        .filter(|&r| r <= max_rate)
        .collect();
        Self::with_capabilities(
            id,
            name,
            DeviceCapabilities {
                supported_codecs: vec![
                    resonance_core::AudioCodec::Flac,
                    resonance_core::AudioCodec::Alac,
                    resonance_core::AudioCodec::Wav,
                    resonance_core::AudioCodec::Aiff,
                ],
                native_sample_rates: rates,
                native_bit_depths: vec![16, 24, 32],
                max_sample_rate: Some(max_rate),
                max_bit_depth: Some(32),
                supports_gapless: true,
                supports_seek: true,
                supports_hardware_volume: false,
                exclusive_hardware_path: true,
                protocol_info: vec!["alsa-hw-exclusive".into(), "rasp".into()],
            },
            factory,
        )
    }

    /// Construct a virtual RASP DAC with explicit [`DeviceCapabilities`], enforcing sample-rate
    /// and bit-depth ceilings with `BitPerfectBlocked` before delegating to `factory`.
    pub fn with_capabilities(
        id: &str,
        name: &str,
        mut capabilities: DeviceCapabilities,
        factory: RaspSinkFactory,
    ) -> Self {
        if !capabilities
            .protocol_info
            .iter()
            .any(|p| p.eq_ignore_ascii_case("rasp"))
        {
            capabilities.protocol_info.push("rasp".into());
        }
        let guard_caps = capabilities.clone();
        let guard_name = name.to_string();
        let guarded_factory: RaspSinkFactory = Arc::new(move |spec, req_excl| {
            if !guard_caps.supports_sample_rate(spec.sample_rate) {
                return Err(ResonanceError::BitPerfectBlocked(format!(
                    "remote DAC '{}' does not natively support {} Hz — refusing resampling",
                    guard_name, spec.sample_rate
                )));
            }
            if !guard_caps.supports_bit_depth(spec.bit_depth) {
                return Err(ResonanceError::BitPerfectBlocked(format!(
                    "remote DAC '{}' does not natively support {}-bit audio — refusing bit-depth truncation",
                    guard_name, spec.bit_depth
                )));
            }
            factory(spec, req_excl)
        });
        let info = BridgeDeviceInfo {
            id: id.into(),
            name: name.into(),
            hw_device_path: format!("virtual-rasp:{id}"),
            manufacturer: Some("Resonance Virtual RASP".into()),
            model: Some("RASP Reference DAC".into()),
            capabilities,
        };
        let rasp = RaspEndpointHandle::spawn_with_factory(name.into(), guarded_factory);
        Self { info, rasp }
    }
}

impl Drop for RaspVirtualBridgeOutput {
    fn drop(&mut self) {
        self.rasp.shutdown();
    }
}

impl BridgeOutputBackend for RaspVirtualBridgeOutput {
    fn info(&self) -> BridgeDeviceInfo {
        self.info.clone()
    }

    fn rasp_endpoint(&self) -> RaspEndpointHandle {
        self.rasp.clone()
    }
}

#[derive(Clone)]
struct BridgeState {
    config: BridgeConfig,
    outputs: Arc<RwLock<HashMap<String, Arc<dyn BridgeOutputBackend>>>>,
    rasp_clock_port: u16,
    rasp_audio_port: u16,
}

/// Handle to a running `resonance-bridge` daemon.
pub struct RunningBridge {
    pub bound_addr: SocketAddr,
    pub base_url: String,
    pub rasp_clock_port: u16,
    pub rasp_audio_port: u16,
    outputs: Arc<RwLock<HashMap<String, Arc<dyn BridgeOutputBackend>>>>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    rasp_shutdown_tx: broadcast::Sender<()>,
    _mdns: Option<MdnsAdvertiser>,
}

impl RunningBridge {
    pub fn shutdown(mut self) {
        let _ = self.rasp_shutdown_tx.send(());
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }

    /// Reconcile exposed local hardware DACs (preserving live RASP sessions for unchanged IDs).
    pub async fn sync_devices(&self, devices: Vec<(HardwareOutputDevice, Option<PreAcquireHook>)>) {
        let mut guard = self.outputs.write().await;
        let next_ids: HashSet<String> = devices
            .iter()
            .map(|(hw, _)| sanitize_bridge_device_id(&hw.id))
            .collect();
        guard.retain(|id, _| next_ids.contains(id));

        for (hw, hook) in devices {
            let id = sanitize_bridge_device_id(&hw.id);
            if guard.contains_key(&id) {
                continue;
            }
            let backend = HardwareBridgeOutput::from_hardware(hw, hook);
            guard.insert(id, Arc::new(backend));
        }
    }

    /// Immediately stop and release the hardware DAC handle for `device_id`, if active.
    pub async fn stop_device(&self, device_id: &str) {
        if let Some(out) = self.outputs.read().await.get(device_id).cloned() {
            out.stop();
        }
    }
}

impl Drop for RunningBridge {
    fn drop(&mut self) {
        let _ = self.rasp_shutdown_tx.send(());
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// Normalize a local hardware device ID into the URL-safe ID exposed by `resonance-bridge`.
pub fn sanitize_bridge_device_id(raw_id: &str) -> String {
    raw_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ',') {
                c
            } else {
                '-'
            }
        })
        .collect()
}

fn matches_device_filter(hw: &HardwareOutputDevice, filter: &str) -> bool {
    let f = filter.trim();
    if f.is_empty() {
        return true;
    }
    if hw.hw_device_path.eq_ignore_ascii_case(f)
        || hw.id.eq_ignore_ascii_case(f)
        || sanitize_bridge_device_id(&hw.id).eq_ignore_ascii_case(f)
    {
        return true;
    }
    // Accept bare ALSA card index (e.g. "1" -> matches "hw:1,0" / "hw:1,*") used by Volumio config.
    if f.chars().all(|c| c.is_ascii_digit()) {
        let prefix = format!("hw:{f},");
        return hw.hw_device_path.starts_with(&prefix);
    }
    false
}

/// Start `resonance-bridge` enumerating all real local direct-hardware DACs on this host
/// (Linux ALSA `hw:X,Y`, macOS CoreAudio Hog/Integer, or Windows WASAPI Exclusive).
pub async fn start_bridge(config: BridgeConfig) -> Result<RunningBridge> {
    let mut hw_devices = tokio::task::spawn_blocking(enumerate_local_hardware_devices)
        .await
        .unwrap_or_default();

    if let Some(ref filter) = config.device_filter {
        let filtered: Vec<_> = hw_devices
            .iter()
            .filter(|hw| matches_device_filter(hw, filter))
            .cloned()
            .collect();
        if filtered.is_empty() {
            warn!(
                device_filter = %filter,
                available = hw_devices.len(),
                "bridge --device filter matched no hardware DACs; exposing all detected devices"
            );
        } else {
            hw_devices = filtered;
        }
    }

    let entries = hw_devices.into_iter().map(|hw| (hw, None)).collect();
    start_bridge_for_devices(config, entries).await
}

/// Start `resonance-bridge` for caller-supplied hardware devices and optional pre-acquire hooks
/// (used by an embedded GUI client sharing its local DACs with a remote server).
pub async fn start_bridge_for_devices(
    config: BridgeConfig,
    devices: Vec<(HardwareOutputDevice, Option<PreAcquireHook>)>,
) -> Result<RunningBridge> {
    let backends: Vec<Arc<dyn BridgeOutputBackend>> = devices
        .into_iter()
        .map(|(hw, hook)| Arc::new(HardwareBridgeOutput::from_hardware(hw, hook)) as _)
        .collect();
    start_bridge_with_backends(config, backends).await
}

/// Start `resonance-bridge` with explicit output backends (used by tests & custom hardware drivers).
pub async fn start_bridge_with_backends(
    config: BridgeConfig,
    backends: Vec<Arc<dyn BridgeOutputBackend>>,
) -> Result<RunningBridge> {
    let mut map = HashMap::new();
    for b in backends {
        map.insert(b.info().id, b);
    }

    let bind_str = format!("{}:{}", config.bind_address, config.port);
    let listener = tokio::net::TcpListener::bind(&bind_str).await.map_err(|e| {
        ResonanceError::Network(format!("failed to bind resonance-bridge on {bind_str}: {e}"))
    })?;
    let bound_addr = listener.local_addr()?;

    let outputs = Arc::new(RwLock::new(map));
    let (rasp_shutdown_tx, _) = broadcast::channel::<()>(4);

    // RASP binary UDP clock responder shares the HTTP port number by default (zero conflict
    // with TCP) and falls back to an ephemeral UDP port when `--port 0` or busy.
    let requested_clock_port = if config.port == 0 { 0 } else { bound_addr.port() };
    let rasp_clock_port = rasp_server::spawn_rasp_udp_clock_server(
        bound_addr.ip(),
        requested_clock_port,
        config.auth_token.clone(),
        rasp_shutdown_tx.subscribe(),
    )
    .await?;

    // RASP binary TCP audio stream server defaults to 8768 (or ephemeral when `--port 0`).
    let requested_audio_port = config.rasp_port.unwrap_or(if config.port == 0 {
        0
    } else {
        DEFAULT_RASP_AUDIO_PORT
    });
    let rasp_audio_port = rasp_server::spawn_rasp_tcp_audio_server(
        bound_addr.ip(),
        requested_audio_port,
        config.auth_token.clone(),
        Arc::clone(&outputs),
        rasp_shutdown_tx.subscribe(),
        rasp_shutdown_tx.clone(),
    )
    .await?;

    let adv_ip = if bound_addr.ip().is_unspecified() {
        local_ip_address::local_ip().unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
    } else {
        bound_addr.ip()
    };
    let base_url = match adv_ip {
        IpAddr::V4(v4) => format!("http://{v4}:{}", bound_addr.port()),
        IpAddr::V6(v6) => format!("http://[{v6}]:{}", bound_addr.port()),
    };

    let mdns = if config.enable_mdns {
        let mut txt = HashMap::new();
        txt.insert("id".into(), config.bridge_id.clone());
        txt.insert("name".into(), config.name.clone());
        txt.insert("ver".into(), env!("CARGO_PKG_VERSION").into());
        txt.insert("rasp_clock".into(), rasp_clock_port.to_string());
        txt.insert("rasp_audio".into(), rasp_audio_port.to_string());
        Some(MdnsAdvertiser::spawn(MdnsServiceRecord {
            service_type: BRIDGE_MDNS_SERVICE.into(),
            instance_name: config.name.clone(),
            host_name: format!("{}.local", config.bridge_id),
            ip: adv_ip,
            port: bound_addr.port(),
            txt,
        }))
    } else {
        None
    };

    let state = BridgeState {
        config: config.clone(),
        outputs: Arc::clone(&outputs),
        rasp_clock_port,
        rasp_audio_port,
    };

    let router = build_bridge_router(state);

    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    info!(
        name = %config.name,
        bound = %bound_addr,
        rasp_clock_port,
        rasp_audio_port,
        mdns = config.enable_mdns,
        "resonance-bridge DAC endpoint listening (HTTP discovery + RASP audio/clock)"
    );

    tokio::spawn(async move {
        let server = axum::serve(listener, router).with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
        });
        if let Err(e) = server.await {
            warn!(error = %e, "resonance-bridge HTTP server exited with error");
        }
    });

    Ok(RunningBridge {
        bound_addr,
        base_url,
        rasp_clock_port,
        rasp_audio_port,
        outputs,
        shutdown_tx: Some(shutdown_tx),
        rasp_shutdown_tx,
        _mdns: mdns,
    })
}

fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    let host_only = if let Some(rest) = trimmed.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        trimmed.split(':').next().unwrap_or(trimmed)
    };
    matches!(
        host_only.to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1"
    )
}

fn is_loopback_origin(origin: &str) -> bool {
    let Ok(url) = url::Url::parse(origin.trim()) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https") && url.host_str().is_some_and(is_loopback_host)
}

fn is_same_host_origin(origin: &str, host_header: Option<&str>) -> bool {
    let Some(host_hdr) = host_header.map(str::trim).filter(|h| !h.is_empty()) else {
        return false;
    };
    let Ok(url) = url::Url::parse(origin.trim()) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let Some(origin_host) = url.host_str() else {
        return false;
    };
    let origin_port = url.port_or_known_default();
    let default_port = if url.scheme() == "https" { 443 } else { 80 };
    let (hdr_host, hdr_port) = if let Some(rest) = host_hdr.strip_prefix('[') {
        let Some((h, tail)) = rest.split_once(']') else {
            return false;
        };
        let p = if tail.is_empty() {
            Some(default_port)
        } else {
            tail.strip_prefix(':').and_then(|s| s.parse::<u16>().ok())
        };
        (format!("[{h}]"), p)
    } else if let Some((h, p_str)) = host_hdr.rsplit_once(':') {
        let Ok(p) = p_str.parse::<u16>() else {
            return false;
        };
        (h.to_string(), Some(p))
    } else {
        (host_hdr.to_string(), Some(default_port))
    };
    origin_host.eq_ignore_ascii_case(&hdr_host) && origin_port == hdr_port
}

async fn reject_cross_origin_bridge_requests(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if let Some(raw_origin) = req.headers().get(axum::http::header::ORIGIN) {
        let host_hdr = req
            .headers()
            .get(axum::http::header::HOST)
            .and_then(|v| v.to_str().ok());
        let allowed = raw_origin.to_str().ok().is_some_and(|origin| {
            is_same_host_origin(origin, host_hdr)
                || (is_loopback_origin(origin) && host_hdr.is_none_or(is_loopback_host))
        });
        if !allowed {
            return (
                StatusCode::FORBIDDEN,
                Json(BridgeErrorBody {
                    error: "cross-origin requests are not permitted".into(),
                    bit_perfect_blocked: false,
                }),
            )
                .into_response();
        }
    }
    next.run(req).await
}

macro_rules! define_bridge_routes {
    ( $( $method:ident $path:literal => $handler:expr ),* $(,)? ) => {
        /// Exact `(HTTP_METHOD, path)` inventory of every route mounted by `resonance-bridge`.
        /// Generated from the exact same table as `build_bridge_router` so routes and OpenAPI
        /// specs can never drift out of sync.
        pub fn bridge_route_inventory() -> &'static [(&'static str, &'static str)] {
            &[
                $( (stringify!($method), $path), )*
            ]
        }

        fn build_bridge_router(state: BridgeState) -> Router {
            let mut router = Router::new();
            $(
                router = router.route($path, define_bridge_routes!(@method $method, $handler));
            )*
            router
                .layer(axum::middleware::from_fn(reject_cross_origin_bridge_requests))
                .with_state(state)
        }
    };
    (@method GET, $h:expr) => { get($h) };
    (@method POST, $h:expr) => { post($h) };
}

define_bridge_routes! {
    GET  "/api/v1/info" => api_info,
    GET  "/api/v1/devices" => api_devices,
    GET  "/api/v1/devices/{id}/state" => api_state,
    POST "/api/v1/devices/{id}/stop" => api_stop,
}

fn check_auth(state: &BridgeState, headers: &HeaderMap) -> std::result::Result<(), Response> {
    if let Some(expected) = state
        .config
        .auth_token
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        let provided = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let ok = provided
            .is_some_and(|p| blake3::hash(p.as_bytes()) == blake3::hash(expected.as_bytes()));
        if !ok {
            return Err((
                StatusCode::UNAUTHORIZED,
                [(axum::http::header::WWW_AUTHENTICATE, "Bearer")],
                Json(BridgeErrorBody {
                    error: "missing or invalid bridge bearer token".into(),
                    bit_perfect_blocked: false,
                }),
            )
                .into_response());
        }
    }
    Ok(())
}

fn err_response(err: ResonanceError) -> Response {
    match err {
        ResonanceError::BitPerfectBlocked(msg) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(BridgeErrorBody {
                error: msg,
                bit_perfect_blocked: true,
            }),
        )
            .into_response(),
        ResonanceError::DeviceNotFound(msg) => (
            StatusCode::NOT_FOUND,
            Json(BridgeErrorBody {
                error: msg,
                bit_perfect_blocked: false,
            }),
        )
            .into_response(),
        other => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(BridgeErrorBody {
                error: other.to_string(),
                bit_perfect_blocked: false,
            }),
        )
            .into_response(),
    }
}

async fn get_output(
    st: &BridgeState,
    id: &str,
) -> std::result::Result<Arc<dyn BridgeOutputBackend>, Response> {
    st.outputs
        .read()
        .await
        .get(id)
        .cloned()
        .ok_or_else(|| err_response(ResonanceError::DeviceNotFound(id.to_string())))
}

async fn api_info(State(st): State<BridgeState>, headers: HeaderMap) -> Response {
    if let Err(r) = check_auth(&st, &headers) {
        return r;
    }
    let count = st.outputs.read().await.len();
    Json(BridgeInfoResponse {
        bridge_id: st.config.bridge_id.clone(),
        name: st.config.name.clone(),
        version: env!("CARGO_PKG_VERSION").into(),
        api_version: resonance_core::BRIDGE_API_VERSION,
        platform: format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH),
        device_count: count,
        rasp_clock_port: st.rasp_clock_port,
        rasp_audio_port: st.rasp_audio_port,
    })
    .into_response()
}

async fn api_devices(State(st): State<BridgeState>, headers: HeaderMap) -> Response {
    if let Err(r) = check_auth(&st, &headers) {
        return r;
    }
    let list: Vec<BridgeDeviceInfo> = st
        .outputs
        .read()
        .await
        .values()
        .map(|b| b.info())
        .collect();
    Json(list).into_response()
}

async fn api_state(
    State(st): State<BridgeState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = check_auth(&st, &headers) {
        return r;
    }
    let out = match get_output(&st, &id).await {
        Ok(o) => o,
        Err(r) => return r,
    };
    Json(out.state_snapshot()).into_response()
}

async fn api_stop(
    State(st): State<BridgeState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = check_auth(&st, &headers) {
        return r;
    }
    let out = match get_output(&st, &id).await {
        Ok(o) => o,
        Err(r) => return r,
    };
    out.stop();
    Json(json!({ "ok": true })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::Client;
    use resonance_audio::{VirtualAcousticLog, VirtualClockSink};
    use resonance_core::{AudioCodec, BitPerfectPcmFormat, BitPerfectVerdict, RendererKind};
    use resonance_protocol::rasp::{
        RaspAudioChunk, RaspClockAnchor, RaspDriftMode, RaspRole, RaspStartAt, RaspStreamSetup,
        raw_monotonic_ns,
    };
    use resonance_renderers::bridge_client::inspect_bridge_endpoint;
    use resonance_renderers::{RaspEndpointInfo, RaspRemoteConnection};
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;

    #[tokio::test]
    async fn test_bridge_rejects_cross_origin_and_non_utf8_origin() {
        let bridge = start_bridge_with_backends(
            BridgeConfig {
                bind_address: "127.0.0.1".into(),
                port: 0,
                enable_mdns: false,
                ..Default::default()
            },
            Vec::new(),
        )
        .await
        .unwrap();

        let http = Client::new();
        let ok_resp = http
            .get(format!("{}/api/v1/info", bridge.base_url))
            .send()
            .await
            .unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);

        let evil_resp = http
            .get(format!("{}/api/v1/info", bridge.base_url))
            .header("Origin", "https://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(evil_resp.status(), StatusCode::FORBIDDEN);
        let body: serde_json::Value = evil_resp.json().await.unwrap();
        assert_eq!(body["bit_perfect_blocked"], false);

        let bad_utf8_resp = http
            .get(format!("{}/api/v1/info", bridge.base_url))
            .header(
                axum::http::header::ORIGIN,
                axum::http::HeaderValue::from_bytes(b"http://127.0.0.1/\xff").unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(bad_utf8_resp.status(), StatusCode::FORBIDDEN);

        bridge.shutdown();
    }

    #[tokio::test]
    async fn test_bridge_auth_whitespace_cors_host_and_http_stop_releases_dac() {
        // Whitespace-only auth token disables auth cleanly.
        let bridge_open = start_bridge_with_backends(
            BridgeConfig {
                bind_address: "127.0.0.1".into(),
                port: 0,
                auth_token: Some("   \t ".into()),
                enable_mdns: false,
                ..Default::default()
            },
            Vec::new(),
        )
        .await
        .unwrap();
        let http = Client::new();
        let open_resp = http
            .get(format!("{}/api/v1/info", bridge_open.base_url))
            .send()
            .await
            .unwrap();
        assert_eq!(open_resp.status(), StatusCode::OK);
        bridge_open.shutdown();

        // Configured token enforces Bearer + WWW-Authenticate and Host-vs-Origin CORS.
        let log = Arc::new(StdMutex::new(VirtualAcousticLog::default()));
        let log_clone = Arc::clone(&log);
        let dac: Arc<dyn BridgeOutputBackend> = Arc::new(RaspVirtualBridgeOutput::new(
            "dac-auth",
            "Auth Reference DAC",
            96_000,
            Arc::new(move |spec, _| {
                Ok(Box::new(VirtualClockSink::new(
                    spec.clone(),
                    &[BitPerfectPcmFormat::S16Le, BitPerfectPcmFormat::S32Le],
                    0.0,
                    20,
                    true,
                    Arc::clone(&log_clone),
                )?))
            }),
        ));
        let bridge = start_bridge_with_backends(
            BridgeConfig {
                bridge_id: "bridge-auth".into(),
                name: "Auth Bridge".into(),
                bind_address: "127.0.0.1".into(),
                port: 0,
                auth_token: Some("  bridge-secret  ".into()),
                enable_mdns: false,
                ..Default::default()
            },
            vec![dac],
        )
        .await
        .unwrap();

        let unauth = http
            .get(format!("{}/api/v1/info", bridge.base_url))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            unauth
                .headers()
                .get(axum::http::header::WWW_AUTHENTICATE)
                .and_then(|v| v.to_str().ok()),
            Some("Bearer")
        );

        let authed = http
            .get(format!("{}/api/v1/info", bridge.base_url))
            .bearer_auth("bridge-secret")
            .send()
            .await
            .unwrap();
        assert_eq!(authed.status(), StatusCode::OK);

        // Loopback Origin against a LAN Host header must be rejected (403).
        let loopback_to_lan = http
            .get(format!("{}/api/v1/info", bridge.base_url))
            .bearer_auth("bridge-secret")
            .header("Host", "192.168.1.50:8766")
            .header("Origin", "http://localhost:3000")
            .send()
            .await
            .unwrap();
        assert_eq!(loopback_to_lan.status(), StatusCode::FORBIDDEN);

        // Discover via BridgeClient, establish RASP stream, inspect /state, and verify HTTP /stop
        // immediately releases the hardware DAC (used by Volumio volatile handoff).
        let found = inspect_bridge_endpoint(
            &bridge.base_url,
            Some("bridge-secret".into()),
            "test",
        )
        .await
        .unwrap();
        assert_eq!(found.len(), 1);
        let (dev, remote_id, client) = found.into_iter().next().unwrap();
        assert_eq!(dev.renderer_kind, RendererKind::ResonanceBridge);
        let desc = client.rasp_remote_descriptor(&remote_id).unwrap();

        let conn = RaspRemoteConnection::connect(&RaspEndpointInfo {
            host: desc.host,
            clock_port: desc.clock_port,
            audio_port: desc.audio_port,
            remote_device_id: desc.remote_device_id,
            auth_token: desc.auth_token,
        })
        .await
        .unwrap();

        // 192 kHz must be blocked on a 96 kHz DAC with bit_perfect_blocked = true.
        let blocked = conn
            .setup_stream(RaspStreamSetup {
                stream_id: 1,
                sample_rate: 192_000,
                bit_depth: 16,
                channels: 2,
                wire_pcm_format: BitPerfectPcmFormat::S16Le,
                role: RaspRole::SoloMaster,
                drift_mode: RaspDriftMode::None,
                require_exclusive: true,
                forbid_software_volume: true,
                source_codec: AudioCodec::Flac,
                track_title: "Too Fast".into(),
                duration_ms: 10_000,
                static_offset_ns: 0,
                upstream_stages: vec![],
            })
            .await
            .unwrap();
        assert!(!blocked.ok);
        assert!(blocked.bit_perfect_blocked);

        // 48 kHz opens bit-perfectly and reports live state over HTTP /api/v1/devices/{id}/state.
        let ready = conn
            .setup_stream(RaspStreamSetup {
                stream_id: 2,
                sample_rate: 48_000,
                bit_depth: 16,
                channels: 2,
                wire_pcm_format: BitPerfectPcmFormat::S16Le,
                role: RaspRole::SoloMaster,
                drift_mode: RaspDriftMode::None,
                require_exclusive: true,
                forbid_software_volume: true,
                source_codec: AudioCodec::Flac,
                track_title: "Native 48k".into(),
                duration_ms: 180_000,
                static_offset_ns: 0,
                upstream_stages: vec![],
            })
            .await
            .unwrap();
        assert!(ready.ok);
        assert_eq!(
            ready.signal_path.as_ref().map(|p| &p.verdict),
            Some(&BitPerfectVerdict::VerifiedBitPerfect)
        );

        let st_before = client.state(&remote_id).await.unwrap();
        assert_eq!(st_before.duration_ms, 180_000);
        assert_eq!(st_before.status, PlaybackStatus::Buffering);

        // HTTP POST /api/v1/devices/{id}/stop immediately releases the DAC.
        client.stop(&remote_id).await.unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        let st_after = client.state(&remote_id).await.unwrap();
        assert_eq!(st_after.status, PlaybackStatus::Stopped);
        assert!(
            log.lock().unwrap().drop_count >= 1,
            "HTTP /stop must immediately drop the underlying hardware sink"
        );

        conn.close();
        bridge.shutdown();
    }

    #[tokio::test]
    async fn test_rasp_two_bridges_end_to_end_udp_clock_and_tcp_sub_ms_sync() {
        let log_a = Arc::new(StdMutex::new(VirtualAcousticLog::default()));
        let log_b = Arc::new(StdMutex::new(VirtualAcousticLog::default()));
        let la = Arc::clone(&log_a);
        let lb = Arc::clone(&log_b);

        let out_a: Arc<dyn BridgeOutputBackend> = Arc::new(RaspVirtualBridgeOutput::new(
            "dac-volumio-a",
            "Volumio Living Room DAC",
            384_000,
            Arc::new(move |spec, _| {
                Ok(Box::new(VirtualClockSink::new(
                    spec.clone(),
                    &[BitPerfectPcmFormat::S16Le, BitPerfectPcmFormat::S32Le],
                    30.0,
                    18,
                    true,
                    Arc::clone(&la),
                )?))
            }),
        ));
        let out_b: Arc<dyn BridgeOutputBackend> = Arc::new(RaspVirtualBridgeOutput::new(
            "dac-volumio-b",
            "Volumio Studio DAC",
            384_000,
            Arc::new(move |spec, _| {
                Ok(Box::new(VirtualClockSink::new(
                    spec.clone(),
                    &[BitPerfectPcmFormat::S16Le, BitPerfectPcmFormat::S32Le],
                    -40.0,
                    42,
                    true,
                    Arc::clone(&lb),
                )?))
            }),
        ));

        let bridge_a = start_bridge_with_backends(
            BridgeConfig {
                bridge_id: "volumio-a".into(),
                name: "Volumio A".into(),
                bind_address: "127.0.0.1".into(),
                port: 0,
                auth_token: Some("rasp-secret".into()),
                enable_mdns: false,
                ..BridgeConfig::default()
            },
            vec![out_a],
        )
        .await
        .unwrap();

        let bridge_b = start_bridge_with_backends(
            BridgeConfig {
                bridge_id: "volumio-b".into(),
                name: "Volumio B".into(),
                bind_address: "127.0.0.1".into(),
                port: 0,
                auth_token: Some("rasp-secret".into()),
                enable_mdns: false,
                ..BridgeConfig::default()
            },
            vec![out_b],
        )
        .await
        .unwrap();

        let disc_a = inspect_bridge_endpoint(
            &format!("http://{}", bridge_a.bound_addr),
            Some("rasp-secret".into()),
            "test",
        )
        .await
        .unwrap();
        let disc_b = inspect_bridge_endpoint(
            &format!("http://{}", bridge_b.bound_addr),
            Some("rasp-secret".into()),
            "test",
        )
        .await
        .unwrap();
        assert_eq!(disc_a.len(), 1);
        assert_eq!(disc_b.len(), 1);
        let (_dev_a, rid_a, cli_a) = disc_a.into_iter().next().unwrap();
        let (_dev_b, rid_b, cli_b) = disc_b.into_iter().next().unwrap();
        let desc_a = cli_a
            .rasp_remote_descriptor(&rid_a)
            .expect("bridge A must advertise RASP");
        let desc_b = cli_b
            .rasp_remote_descriptor(&rid_b)
            .expect("bridge B must advertise RASP");

        // Wrong token must be rejected by RASP TCP handshake.
        let bad_conn = RaspRemoteConnection::connect(&RaspEndpointInfo {
            host: desc_a.host.clone(),
            clock_port: desc_a.clock_port,
            audio_port: desc_a.audio_port,
            remote_device_id: desc_a.remote_device_id.clone(),
            auth_token: Some("wrong-token".into()),
        })
        .await;
        assert!(bad_conn.is_err());

        let conn_a = RaspRemoteConnection::connect(&RaspEndpointInfo {
            host: desc_a.host,
            clock_port: desc_a.clock_port,
            audio_port: desc_a.audio_port,
            remote_device_id: desc_a.remote_device_id,
            auth_token: desc_a.auth_token,
        })
        .await
        .unwrap();
        let conn_b = RaspRemoteConnection::connect(&RaspEndpointInfo {
            host: desc_b.host,
            clock_port: desc_b.clock_port,
            audio_port: desc_b.audio_port,
            remote_device_id: desc_b.remote_device_id,
            auth_token: desc_b.auth_token,
        })
        .await
        .unwrap();
        assert!(conn_a.clock().is_locked());
        assert!(conn_b.clock().is_locked());

        let sr = 48_000u32;
        let setup_a = RaspStreamSetup {
            stream_id: 1,
            sample_rate: sr,
            bit_depth: 16,
            channels: 2,
            wire_pcm_format: BitPerfectPcmFormat::S16Le,
            role: RaspRole::GroupMaster,
            drift_mode: RaspDriftMode::None,
            require_exclusive: true,
            forbid_software_volume: true,
            source_codec: AudioCodec::Flac,
            track_title: "Loopback RASP".into(),
            duration_ms: 4_000,
            static_offset_ns: 0,
            upstream_stages: vec![],
        };
        let mut setup_b = setup_a.clone();
        setup_b.role = RaspRole::GroupFollower;
        setup_b.drift_mode = RaspDriftMode::MicroAsrc;

        let (ready_a, ready_b) =
            tokio::try_join!(conn_a.setup_stream(setup_a), conn_b.setup_stream(setup_b)).unwrap();
        assert!(ready_a.ok && ready_b.ok);

        let chunk_frames = 960usize;
        let mut pcm = Vec::with_capacity(chunk_frames * 4);
        for i in 0..chunk_frames {
            let s = ((2.0 * std::f64::consts::PI * 440.0 * i as f64 / sr as f64).sin() * 14_000.0)
                as i16;
            pcm.extend_from_slice(&s.to_le_bytes());
            pcm.extend_from_slice(&s.to_le_bytes());
        }
        for i in 0..60u64 {
            let chunk = RaspAudioChunk {
                stream_id: 1,
                sample_index: i * chunk_frames as u64,
                frame_count: chunk_frames as u32,
                flags: 0,
                pcm_bytes: pcm.clone(),
            };
            conn_a.push_chunk(chunk.clone()).await.unwrap();
            conn_b.push_chunk(chunk).await.unwrap();
        }

        let max_hw_ns = ready_a.hw_delay_ns.max(ready_b.hw_delay_ns);
        let server_start_ns = raw_monotonic_ns() + max_hw_ns + 150_000_000;
        let start_a = RaspStartAt {
            stream_id: 1,
            start_sample_index: 0,
            start_endpoint_ns: conn_a
                .clock()
                .server_ns_to_endpoint_ns(server_start_ns)
                .unwrap_or(server_start_ns),
            static_offset_ns: 0,
        };
        let start_b = RaspStartAt {
            stream_id: 1,
            start_sample_index: 0,
            start_endpoint_ns: conn_b
                .clock()
                .server_ns_to_endpoint_ns(server_start_ns)
                .unwrap_or(server_start_ns),
            static_offset_ns: 0,
        };
        tokio::try_join!(conn_a.start_at(start_a), conn_b.start_at(start_b)).unwrap();

        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(60)).await;
            let tel_a = conn_a.latest_telemetry();
            if tel_a.status == PlaybackStatus::Playing
                && let Some(server_ns_a) = conn_a
                    .clock()
                    .endpoint_ns_to_server_ns(tel_a.endpoint_raw_ns)
                && let Some(ep_ns_b) = conn_b.clock().server_ns_to_endpoint_ns(server_ns_a)
            {
                let _ = conn_b
                    .update_anchor(RaspClockAnchor {
                        stream_id: 1,
                        anchor_sample_index: tel_a.played_sample_index,
                        anchor_endpoint_ns: ep_ns_b,
                        master_skew_ppm: conn_a.clock().skew_ppm(),
                        static_offset_ns: 0,
                    })
                    .await;
            }
        }

        let emerge_a = log_a
            .lock()
            .unwrap()
            .first_audio_emerge_ns
            .expect("Bridge A must have played audio");
        let emerge_b = log_b
            .lock()
            .unwrap()
            .first_audio_emerge_ns
            .expect("Bridge B must have played audio");
        let skew_ms = (emerge_a as i128 - emerge_b as i128).abs() as f64 / 1_000_000.0;
        let max_skew_ms = if std::env::var_os("CI").is_some() {
            15.0
        } else {
            2.0
        };
        assert!(
            skew_ms < max_skew_ms,
            "two RASP bridges over real UDP clock + TCP audio must start within {max_skew_ms:.1} ms, got {skew_ms:.3} ms"
        );

        conn_a.stop_and_release().await;
        conn_b.stop_and_release().await;
        let release_deadline = std::time::Instant::now() + Duration::from_millis(1_500);
        while std::time::Instant::now() < release_deadline {
            if log_a.lock().unwrap().drop_count >= 1 && log_b.lock().unwrap().drop_count >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(log_a.lock().unwrap().drop_count >= 1);
        assert!(log_b.lock().unwrap().drop_count >= 1);

        conn_a.close();
        conn_b.close();
        bridge_a.shutdown();
        bridge_b.shutdown();
    }
}
