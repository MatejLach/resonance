//! Capability-gated LAN networking & real-time audio packet pump primitives.
//!
//! Provides strictly protocol-agnostic, sandbox-isolated transport services for `renderer_protocol`
//! plugins (such as Sonos, Google Cast, AirPlay, HEOS, BluOS, etc.) without embedding any
//! proprietary protocol logic inside Resonance Core:
//! - LAN SSDP (`M-SEARCH`) & mDNS/DNS-SD service discovery (gated by `permissions.allow_lan`)
//! - Per-plugin bounded TCP / TLS socket handles (strict SSRF firewall + max 32 handles/plugin)
//! - Per-plugin bounded UDP socket handles (strict SSRF firewall + max 32 handles/plugin)
//! - Generic real-time paced lossless PCM packet pump calling the plugin's own WASM export
//!   `res_renderer_encode_packet` inside a fuel-metered sandbox instance.

use reqwest::Client;
use resonance_core::{PluginPermissions, ResonanceError, Result};
use resonance_renderers::discover_mdns_services;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, Error as TlsError, SignatureScheme};
use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{Seek, SeekFrom};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use symphonia::core::audio::{SampleBuffer, SignalSpec};
use symphonia::core::codecs::{Decoder, DecoderOptions};
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::Mutex as AsyncMutex;
use tokio_rustls::TlsConnector;
use tracing::{debug, warn};

use crate::sandbox::CompiledWasmPlugin;
use crate::security::{
    is_cloud_metadata_ip, is_private_or_loopback_ip, resolve_and_validate_host,
    validate_outbound_url,
};

const MAX_SOCKETS_PER_PLUGIN: usize = 32;
const MAX_PUMPS_PER_PLUGIN: usize = 8;
const SSDP_ADDR: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
const SSDP_PORT: u16 = 1900;

/// Single LAN SSDP M-SEARCH response returned to a plugin.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SsdpDiscoveryEntry {
    pub location: String,
    pub usn: String,
    pub server: String,
    pub st: String,
}

/// Single LAN mDNS/DNS-SD record returned to a plugin.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MdnsDiscoveryEntry {
    pub instance: String,
    pub ip: String,
    pub port: u16,
    pub txt: BTreeMap<String, String>,
}

/// Configuration JSON passed by a renderer plugin to `resonance.audio_pump_start`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioPumpStartConfig {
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
    /// Optional container hint (e.g. "wav", "flac", "aiff").
    #[serde(default)]
    pub format_hint: Option<String>,
    /// When `true`, decode the source losslessly at its native rate into interleaved stereo `f32`
    /// PCM (zero resampling in host) and stream it to the plugin's `res_renderer_stream_*` exports.
    #[serde(default)]
    pub source_pcm_f32: bool,
    /// When `true`, arm the pump paused until an explicit resume control op is issued.
    #[serde(default)]
    pub start_paused: bool,
}

fn default_one() -> u32 {
    1
}

/// Live status JSON returned by `resonance.audio_pump_status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioPumpStatus {
    pub playing: bool,
    pub paused: bool,
    pub finished: bool,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub packets_sent: u64,
    #[serde(default)]
    pub last_error: Option<String>,
}

/// Outcome of a bounded `tcp_read` call.
pub enum TcpReadOutcome {
    Data(Vec<u8>),
    Eof,
    Timeout,
}

/// Validate a raw TCP/UDP `(host, port)` target against the plugin's capability firewall.
pub fn validate_lan_target(host: &str, port: u16, permissions: &PluginPermissions) -> Result<()> {
    let trimmed = host.trim();
    if trimmed.is_empty() || port == 0 {
        return Err(ResonanceError::Plugin(
            "network target host/port must be non-empty and non-zero".into(),
        ));
    }
    let formatted_host = if trimmed.contains(':') && !trimmed.starts_with('[') {
        format!("[{trimmed}]")
    } else {
        trimmed.to_string()
    };
    let synthetic_url = format!("http://{formatted_host}:{port}/");
    validate_outbound_url(&synthetic_url, permissions)?;
    Ok(())
}

fn normalize_target_host(host: &str) -> String {
    host.trim()
        .trim_matches(|c| c == '[' || c == ']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

fn extract_host_from_address(address: &str) -> Option<String> {
    let trimmed = address.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(url) = url::Url::parse(trimmed)
        && let Some(host) = url.host_str()
    {
        let norm = normalize_target_host(host);
        return (!norm.is_empty()).then_some(norm);
    }
    let host_only = if let Some(rest) = trimmed.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else if trimmed.matches(':').count() == 1 {
        trimmed.split(':').next().unwrap_or(trimmed)
    } else {
        trimmed
    };
    let norm = normalize_target_host(host_only);
    (!norm.is_empty()).then_some(norm)
}

/// TLS verifier used only for explicit LAN device TLS sessions (e.g. CastV2 port 8009),
/// where LAN devices present self-signed hardware certificates.
#[derive(Debug)]
struct LanSelfSignedCertVerifier;

impl ServerCertVerifier for LanSelfSignedCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::RSA_PKCS1_SHA512,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::ED25519,
        ]
    }
}

#[allow(deprecated)]
fn build_verified_tls_connector() -> TlsConnector {
    static VERIFIED: std::sync::OnceLock<TlsConnector> = std::sync::OnceLock::new();
    VERIFIED
        .get_or_init(|| {
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let roots =
                rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let cfg = ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("default TLS protocol versions")
                .with_root_certificates(roots)
                .with_no_client_auth();
            TlsConnector::from(Arc::new(cfg))
        })
        .clone()
}

#[allow(deprecated)]
fn build_lan_tls_connector() -> TlsConnector {
    static LAN: std::sync::OnceLock<TlsConnector> = std::sync::OnceLock::new();
    LAN.get_or_init(|| {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cfg = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("default TLS protocol versions")
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(LanSelfSignedCertVerifier))
            .with_no_client_auth();
        TlsConnector::from(Arc::new(cfg))
    })
    .clone()
}

enum TcpInnerStream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

struct ManagedTcpSocket {
    plugin_id: String,
    stream: Arc<AsyncMutex<TcpInnerStream>>,
}

struct ManagedUdpSocket {
    plugin_id: String,
    socket: Arc<UdpSocket>,
    local_port: u16,
}

struct ManagedAudioPump {
    plugin_id: String,
    target_host: String,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    position_ms: Arc<AtomicU64>,
    sample_rate: u32,
    duration_ms: u64,
    packets_sent: Arc<AtomicU64>,
    seek_target_frame: Arc<StdMutex<Option<usize>>>,
    last_error: Arc<StdMutex<Option<String>>>,
    used_float_decode: bool,
    upmixed_mono: bool,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for ManagedAudioPump {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.task.abort();
    }
}

/// Process-wide bounded registry of capability-gated plugin sockets & paced audio pumps.
#[derive(Default)]
pub struct PluginNetworkRegistry {
    next_id: AtomicI32,
    tcp_sockets: StdMutex<HashMap<i32, ManagedTcpSocket>>,
    udp_sockets: StdMutex<HashMap<i32, ManagedUdpSocket>>,
    audio_pumps: StdMutex<HashMap<i32, ManagedAudioPump>>,
}

impl PluginNetworkRegistry {
    pub fn new() -> Self {
        Self {
            next_id: AtomicI32::new(1),
            tcp_sockets: StdMutex::new(HashMap::new()),
            udp_sockets: StdMutex::new(HashMap::new()),
            audio_pumps: StdMutex::new(HashMap::new()),
        }
    }

    fn alloc_id(&self) -> i32 {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        if id <= 0 {
            self.next_id.store(2, Ordering::SeqCst);
            1
        } else {
            id
        }
    }

    /// Close all TCP/UDP handles and stop all background audio pumps owned by `plugin_id`.
    pub fn cleanup_plugin(&self, plugin_id: &str) {
        if let Ok(mut map) = self.tcp_sockets.lock() {
            map.retain(|_, v| v.plugin_id != plugin_id);
        }
        if let Ok(mut map) = self.udp_sockets.lock() {
            map.retain(|_, v| v.plugin_id != plugin_id);
        }
        if let Ok(mut map) = self.audio_pumps.lock() {
            let doomed: Vec<i32> = map
                .iter()
                .filter(|(_, p)| p.plugin_id == plugin_id)
                .map(|(k, _)| *k)
                .collect();
            for id in doomed {
                if let Some(pump) = map.remove(&id) {
                    pump.stop.store(true, Ordering::SeqCst);
                    pump.task.abort();
                }
            }
        }
    }

    /// Perform a LAN UPnP SSDP `M-SEARCH` for a given Search Target (`ST`).
    pub async fn ssdp_discover(
        &self,
        search_target: &str,
        timeout_ms: u64,
        permissions: &PluginPermissions,
    ) -> Result<Vec<SsdpDiscoveryEntry>> {
        if !permissions.allow_lan {
            return Err(ResonanceError::Plugin(
                "plugin lacks `allow_lan = true` permission for SSDP discovery".into(),
            ));
        }
        let st = search_target.trim().to_string();
        if st.is_empty() || st.len() > 256 || st.contains('\r') || st.contains('\n') {
            return Err(ResonanceError::InvalidArgument(
                "invalid SSDP search target".into(),
            ));
        }
        let dur = Duration::from_millis(timeout_ms.clamp(200, 8_000));
        tokio::task::spawn_blocking(move || ssdp_msearch_single(&st, dur))
            .await
            .map_err(|e| ResonanceError::Network(format!("SSDP discovery worker failed: {e}")))
    }

    /// Perform a LAN mDNS/DNS-SD browse for a given service type (e.g. `_googlecast._tcp.local`).
    pub async fn mdns_discover(
        &self,
        service_type: &str,
        timeout_ms: u64,
        permissions: &PluginPermissions,
    ) -> Result<Vec<MdnsDiscoveryEntry>> {
        if !permissions.allow_lan {
            return Err(ResonanceError::Plugin(
                "plugin lacks `allow_lan = true` permission for mDNS discovery".into(),
            ));
        }
        let svc = service_type.trim().to_string();
        if svc.is_empty() || svc.len() > 256 {
            return Err(ResonanceError::InvalidArgument(
                "invalid mDNS service type".into(),
            ));
        }
        let dur = Duration::from_millis(timeout_ms.clamp(200, 8_000));
        let records = discover_mdns_services(&[svc.as_str()], dur).await;
        Ok(records
            .into_iter()
            .map(|r| MdnsDiscoveryEntry {
                instance: r.instance_name,
                ip: r.ip.to_string(),
                port: r.port,
                txt: r.txt.into_iter().collect(),
            })
            .collect())
    }

    /// Open a capability-gated TCP (or TLS-over-TCP) socket to a validated LAN/allowlisted host.
    #[allow(clippy::too_many_arguments)]
    pub async fn tcp_connect(
        &self,
        plugin_id: &str,
        host: &str,
        port: u16,
        use_tls: bool,
        insecure_lan_tls: bool,
        timeout_ms: u64,
        permissions: &PluginPermissions,
    ) -> Result<i32> {
        validate_lan_target(host, port, permissions)?;

        {
            let guard = self
                .tcp_sockets
                .lock()
                .map_err(|_| ResonanceError::Plugin("tcp socket lock poisoned".into()))?;
            let count = guard.values().filter(|s| s.plugin_id == plugin_id).count();
            if count >= MAX_SOCKETS_PER_PLUGIN {
                return Err(ResonanceError::Plugin(format!(
                    "plugin '{plugin_id}' reached maximum open TCP socket limit ({MAX_SOCKETS_PER_PLUGIN})"
                )));
            }
        }

        let dur = Duration::from_millis(timeout_ms.clamp(200, 15_000));
        let addrs = tokio::time::timeout(dur, resolve_and_validate_host(host, port, permissions))
            .await
            .map_err(|_| ResonanceError::Network(format!("DNS resolve timeout for {host}:{port}")))??;

        // Only permit insecure self-signed TLS certs on verified LAN/loopback targets
        if use_tls && insecure_lan_tls {
            let all_lan = addrs
                .iter()
                .all(|a| is_private_or_loopback_ip(a.ip()) && !is_cloud_metadata_ip(a.ip()));
            if !all_lan || !is_lan_host_string(host) {
                return Err(ResonanceError::Plugin(
                    "insecure self-signed TLS is permitted only for local LAN/loopback devices"
                        .into(),
                ));
            }
        }

        let addr_label = format!("{host}:{port}");
        let tcp = tokio::time::timeout(dur, TcpStream::connect(addrs.as_slice()))
            .await
            .map_err(|_| ResonanceError::Network(format!("TCP connect timeout to {addr_label}")))?
            .map_err(|e| {
                ResonanceError::Network(format!("TCP connect to {addr_label} failed: {e}"))
            })?;
        let _ = tcp.set_nodelay(true);

        let inner = if use_tls {
            let connector = if insecure_lan_tls {
                build_lan_tls_connector()
            } else {
                build_verified_tls_connector()
            };
            let sni = ServerName::try_from(host.to_string())
                .or_else(|_| ServerName::try_from("localhost"))
                .map_err(|e| ResonanceError::Network(format!("invalid TLS server name: {e}")))?;
            let tls = tokio::time::timeout(dur, connector.connect(sni, tcp))
                .await
                .map_err(|_| {
                    ResonanceError::Network(format!("TLS handshake timeout to {addr_label}"))
                })?
                .map_err(|e| {
                    ResonanceError::Network(format!("TLS handshake to {addr_label} failed: {e}"))
                })?;
            TcpInnerStream::Tls(Box::new(tls))
        } else {
            TcpInnerStream::Plain(tcp)
        };

        let id = self.alloc_id();
        let mut guard = self
            .tcp_sockets
            .lock()
            .map_err(|_| ResonanceError::Plugin("tcp socket lock poisoned".into()))?;
        let count = guard.values().filter(|s| s.plugin_id == plugin_id).count();
        if count >= MAX_SOCKETS_PER_PLUGIN {
            return Err(ResonanceError::Plugin(format!(
                "plugin '{plugin_id}' reached maximum open TCP socket limit ({MAX_SOCKETS_PER_PLUGIN})"
            )));
        }
        guard.insert(
            id,
            ManagedTcpSocket {
                plugin_id: plugin_id.to_string(),
                stream: Arc::new(AsyncMutex::new(inner)),
            },
        );
        Ok(id)
    }

    pub async fn tcp_write(&self, plugin_id: &str, handle: i32, data: &[u8]) -> Result<usize> {
        let stream = {
            let guard = self
                .tcp_sockets
                .lock()
                .map_err(|_| ResonanceError::Plugin("tcp socket lock poisoned".into()))?;
            let entry = guard
                .get(&handle)
                .filter(|s| s.plugin_id == plugin_id)
                .ok_or_else(|| ResonanceError::NotFound(format!("TCP handle {handle} not found")))?;
            Arc::clone(&entry.stream)
        };
        let mut s = stream.lock().await;
        match &mut *s {
            TcpInnerStream::Plain(tcp) => {
                tcp.write_all(data)
                    .await
                    .map_err(|e| ResonanceError::Network(format!("TCP write failed: {e}")))?;
                let _ = tcp.flush().await;
            }
            TcpInnerStream::Tls(tls) => {
                tls.write_all(data)
                    .await
                    .map_err(|e| ResonanceError::Network(format!("TLS write failed: {e}")))?;
                let _ = tls.flush().await;
            }
        }
        Ok(data.len())
    }

    pub async fn tcp_read(
        &self,
        plugin_id: &str,
        handle: i32,
        max_len: usize,
        timeout_ms: u64,
    ) -> Result<TcpReadOutcome> {
        let stream = {
            let guard = self
                .tcp_sockets
                .lock()
                .map_err(|_| ResonanceError::Plugin("tcp socket lock poisoned".into()))?;
            let entry = guard
                .get(&handle)
                .filter(|s| s.plugin_id == plugin_id)
                .ok_or_else(|| ResonanceError::NotFound(format!("TCP handle {handle} not found")))?;
            Arc::clone(&entry.stream)
        };
        let cap = max_len.clamp(1, 256 * 1024);
        let dur = Duration::from_millis(timeout_ms.clamp(20, 15_000));
        let mut buf = vec![0u8; cap];
        let mut s = stream.lock().await;
        let read_res = match &mut *s {
            TcpInnerStream::Plain(tcp) => tokio::time::timeout(dur, tcp.read(&mut buf)).await,
            TcpInnerStream::Tls(tls) => tokio::time::timeout(dur, tls.read(&mut buf)).await,
        };
        match read_res {
            Err(_) => Ok(TcpReadOutcome::Timeout),
            Ok(Err(e)) => Err(ResonanceError::Network(format!("TCP read failed: {e}"))),
            Ok(Ok(0)) => Ok(TcpReadOutcome::Eof),
            Ok(Ok(n)) => {
                buf.truncate(n);
                Ok(TcpReadOutcome::Data(buf))
            }
        }
    }

    pub fn tcp_close(&self, plugin_id: &str, handle: i32) -> Result<()> {
        let mut guard = self
            .tcp_sockets
            .lock()
            .map_err(|_| ResonanceError::Plugin("tcp socket lock poisoned".into()))?;
        if let Some(entry) = guard.get(&handle)
            && entry.plugin_id == plugin_id
        {
            guard.remove(&handle);
        }
        Ok(())
    }

    pub async fn udp_bind(
        &self,
        plugin_id: &str,
        local_port: u16,
        permissions: &PluginPermissions,
    ) -> Result<i32> {
        if !permissions.allow_lan {
            return Err(ResonanceError::Plugin(
                "plugin lacks `allow_lan = true` permission for UDP sockets".into(),
            ));
        }
        {
            let guard = self
                .udp_sockets
                .lock()
                .map_err(|_| ResonanceError::Plugin("udp socket lock poisoned".into()))?;
            let count = guard.values().filter(|s| s.plugin_id == plugin_id).count();
            if count >= MAX_SOCKETS_PER_PLUGIN {
                return Err(ResonanceError::Plugin(format!(
                    "plugin '{plugin_id}' reached maximum open UDP socket limit ({MAX_SOCKETS_PER_PLUGIN})"
                )));
            }
        }
        let sock = UdpSocket::bind(("0.0.0.0", local_port))
            .await
            .map_err(|e| ResonanceError::Network(format!("UDP bind failed: {e}")))?;
        let bound_port = sock
            .local_addr()
            .map_err(|e| ResonanceError::Network(e.to_string()))?
            .port();
        let id = self.alloc_id();
        let mut guard = self
            .udp_sockets
            .lock()
            .map_err(|_| ResonanceError::Plugin("udp socket lock poisoned".into()))?;
        let count = guard.values().filter(|s| s.plugin_id == plugin_id).count();
        if count >= MAX_SOCKETS_PER_PLUGIN {
            return Err(ResonanceError::Plugin(format!(
                "plugin '{plugin_id}' reached maximum open UDP socket limit ({MAX_SOCKETS_PER_PLUGIN})"
            )));
        }
        guard.insert(
            id,
            ManagedUdpSocket {
                plugin_id: plugin_id.to_string(),
                socket: Arc::new(sock),
                local_port: bound_port,
            },
        );
        Ok(id)
    }

    pub fn udp_local_port(&self, plugin_id: &str, handle: i32) -> Result<u16> {
        let guard = self
            .udp_sockets
            .lock()
            .map_err(|_| ResonanceError::Plugin("udp socket lock poisoned".into()))?;
        let entry = guard
            .get(&handle)
            .filter(|s| s.plugin_id == plugin_id)
            .ok_or_else(|| ResonanceError::NotFound(format!("UDP handle {handle} not found")))?;
        Ok(entry.local_port)
    }

    pub async fn udp_send(
        &self,
        plugin_id: &str,
        handle: i32,
        host: &str,
        port: u16,
        data: &[u8],
        permissions: &PluginPermissions,
    ) -> Result<usize> {
        validate_lan_target(host, port, permissions)?;
        let sock = {
            let guard = self
                .udp_sockets
                .lock()
                .map_err(|_| ResonanceError::Plugin("udp socket lock poisoned".into()))?;
            let entry = guard
                .get(&handle)
                .filter(|s| s.plugin_id == plugin_id)
                .ok_or_else(|| ResonanceError::NotFound(format!("UDP handle {handle} not found")))?;
            Arc::clone(&entry.socket)
        };
        let addrs = resolve_and_validate_host(host, port, permissions).await?;
        let target = addrs[0];
        sock.send_to(data, target)
            .await
            .map_err(|e| ResonanceError::Network(format!("UDP send to {host}:{port} failed: {e}")))
    }

    pub fn udp_close(&self, plugin_id: &str, handle: i32) -> Result<()> {
        let mut guard = self
            .udp_sockets
            .lock()
            .map_err(|_| ResonanceError::Plugin("udp socket lock poisoned".into()))?;
        if let Some(entry) = guard.get(&handle)
            && entry.plugin_id == plugin_id
        {
            guard.remove(&handle);
        }
        Ok(())
    }

    /// Start a real-time host-paced lossless PCM packet pump that decodes `cfg.stream_url`
    /// bit-exactly (refusing resampling or truncation), calls the plugin's own WASM export
    /// `res_renderer_encode_packet` for each frame chunk, and transmits each packet over UDP.
    pub async fn audio_pump_start(
        &self,
        plugin_id: &str,
        compiled: CompiledWasmPlugin,
        cfg: AudioPumpStartConfig,
        permissions: &PluginPermissions,
        http_client: &Client,
    ) -> Result<i32> {
        if !permissions.allow_lan {
            return Err(ResonanceError::Plugin(
                "plugin lacks `allow_lan = true` permission for audio streaming pump".into(),
            ));
        }
        validate_outbound_url(&cfg.stream_url, permissions)?;
        validate_lan_target(&cfg.target_host, cfg.target_port, permissions)?;
        let resolved_targets =
            resolve_and_validate_host(&cfg.target_host, cfg.target_port, permissions).await?;
        let target_addr = resolved_targets[0];
        let normalized_target_host = normalize_target_host(&cfg.target_host);

        if cfg.frames_per_packet == 0 || cfg.frames_per_packet > 4096 {
            return Err(ResonanceError::InvalidArgument(
                "frames_per_packet must be between 1 and 4096".into(),
            ));
        }
        if cfg.sample_rate < 8_000 || cfg.sample_rate > 768_000 || cfg.channels != 2 || cfg.bit_depth != 16 {
            return Err(ResonanceError::InvalidArgument(
                "audio pump currently supports 16-bit stereo integer PCM (e.g. 44.1 kHz)".into(),
            ));
        }

        let udp_sock = {
            let guard = self
                .udp_sockets
                .lock()
                .map_err(|_| ResonanceError::Plugin("udp socket lock poisoned".into()))?;
            let entry = guard
                .get(&cfg.udp_handle)
                .filter(|s| s.plugin_id == plugin_id)
                .ok_or_else(|| {
                    ResonanceError::NotFound(format!("UDP handle {} not found", cfg.udp_handle))
                })?;
            Arc::clone(&entry.socket)
        };

        {
            let mut guard = self
                .audio_pumps
                .lock()
                .map_err(|_| ResonanceError::Plugin("audio pump lock poisoned".into()))?;
            guard.retain(|_, p| !p.finished.load(Ordering::Relaxed) && !p.task.is_finished());
            let count = guard.values().filter(|p| p.plugin_id == plugin_id).count();
            if count >= MAX_PUMPS_PER_PLUGIN {
                return Err(ResonanceError::Plugin(format!(
                    "plugin '{plugin_id}' reached maximum concurrent audio pumps ({MAX_PUMPS_PER_PLUGIN})"
                )));
            }
        }

        // Stream lossless audio from the validated LAN URL directly into an anonymous temp file
        // so large hi-res tracks never sit as full-file buffers in RAM.
        let audio_file = fetch_pump_stream_to_tempfile(http_client, &cfg.stream_url).await?;

        let req_rate = cfg.sample_rate;
        let req_bits = cfg.bit_depth;
        let hint = cfg.format_hint.clone();
        let source_pcm_f32 = cfg.source_pcm_f32;

        // Instantiate a dedicated sandbox packet encoder instance for this pump
        let mut encoder = compiled.new_packet_encoder_instance()?;

        let mut pump_decoder = if source_pcm_f32 {
            let dec = tokio::task::spawn_blocking(move || {
                StreamingPumpDecoder::open_native_f32(Box::new(audio_file), hint.as_deref())
            })
            .await
            .map_err(|e| ResonanceError::Decode(format!("audio pump open task failed: {e}")))??;

            // Let the isolated plugin validate & initialize its own streaming converter/encoder
            encoder.stream_init(
                dec.src_rate,
                dec.src_bits,
                req_rate,
                req_bits,
                cfg.frames_per_packet as u32,
            )?;
            dec
        } else {
            // Strictly bit-exact decode: refuse any sample rate mismatch or bit-depth > requested
            tokio::task::spawn_blocking(move || {
                StreamingPumpDecoder::open_strict_i16(
                    Box::new(audio_file),
                    hint.as_deref(),
                    req_rate,
                    req_bits,
                )
            })
            .await
            .map_err(|e| ResonanceError::Decode(format!("audio pump open task failed: {e}")))??
        };

        let duration_ms = pump_decoder.duration_ms();
        let upmixed_mono = pump_decoder.upmixed_mono;

        let stop = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(cfg.start_paused));
        let finished = Arc::new(AtomicBool::new(false));
        let position_ms = Arc::new(AtomicU64::new(0));
        let packets_sent = Arc::new(AtomicU64::new(0));
        let seek_target_frame: Arc<StdMutex<Option<usize>>> = Arc::new(StdMutex::new(None));
        let last_error: Arc<StdMutex<Option<String>>> = Arc::new(StdMutex::new(None));

        let stop_bg = Arc::clone(&stop);
        let paused_bg = Arc::clone(&paused);
        let finished_bg = Arc::clone(&finished);
        let pos_bg = Arc::clone(&position_ms);
        let sent_bg = Arc::clone(&packets_sent);
        let seek_bg = Arc::clone(&seek_target_frame);
        let err_bg = Arc::clone(&last_error);
        let frames_per_pkt = cfg.frames_per_packet;
        let sample_rate = cfg.sample_rate;
        let bit_depth = cfg.bit_depth;
        let session_id = cfg.session_id;
        let init_seq = cfg.initial_seq;
        let init_ts = cfg.initial_rtp_ts;

        enum PumpMsg {
            Packet { bytes: Vec<u8>, pos_ms: u64 },
            Finished,
        }

        struct StopOnDrop(Arc<AtomicBool>);
        impl Drop for StopOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let task = tokio::spawn(async move {
            let _stop_guard = StopOnDrop(Arc::clone(&stop_bg));
            let (pkt_tx, mut pkt_rx) = tokio::sync::mpsc::channel::<PumpMsg>(2);

            let stop_enc = Arc::clone(&stop_bg);
            let paused_enc = Arc::clone(&paused_bg);
            let pos_enc = Arc::clone(&pos_bg);
            let seek_enc = Arc::clone(&seek_bg);
            let err_enc = Arc::clone(&err_bg);

            let encoder_task = tokio::task::spawn_blocking(move || {
                let safe_sr = sample_rate.max(1) as u64;
                let safe_fpp = frames_per_pkt.max(1);
                let pkt_interval =
                    Duration::from_secs_f64((safe_fpp as f64 / safe_sr as f64).clamp(1e-6, 10.0));
                let mut next_tick = Instant::now();
                let mut seq: u32 = init_seq;
                let mut rtp_ts: u32 = init_ts;

                if !source_pcm_f32 {
                    let mut frame_cursor: u64 = 0;
                    let mut pcm_bytes = Vec::with_capacity(safe_fpp * 4);
                    while !stop_enc.load(Ordering::SeqCst) {
                        if let Ok(mut guard) = seek_enc.lock()
                            && let Some(target) = guard.take()
                        {
                            match pump_decoder.seek_src_frame(target as u64) {
                                Ok(actual) => {
                                    frame_cursor = actual;
                                    pos_enc.store(
                                        frame_cursor.saturating_mul(1000) / safe_sr,
                                        Ordering::SeqCst,
                                    );
                                }
                                Err(e) => {
                                    warn!(error = %e, "streaming audio pump seek failed");
                                }
                            }
                            next_tick = Instant::now();
                        }

                        if paused_enc.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(15));
                            next_tick = Instant::now();
                            continue;
                        }

                        pcm_bytes.clear();
                        let sent_frames = match pump_decoder
                            .take_stereo_i16_le_bytes(safe_fpp, &mut pcm_bytes)
                        {
                            Ok(n) => n,
                            Err(e) => {
                                warn!(error = %e, "streaming audio pump decode failed; stopping");
                                if let Ok(mut g) = err_enc.lock() {
                                    *g = Some(e.to_string());
                                }
                                break;
                            }
                        };
                        if sent_frames == 0 {
                            let _ = pkt_tx.blocking_send(PumpMsg::Finished);
                            break;
                        }

                        frame_cursor = frame_cursor.saturating_add(sent_frames as u64);
                        let pos_ms = frame_cursor.saturating_mul(1000) / safe_sr;

                        match encoder.encode_packet(session_id, seq, rtp_ts, &pcm_bytes) {
                            Ok(pkt) => {
                                if pkt_tx
                                    .blocking_send(PumpMsg::Packet { bytes: pkt, pos_ms })
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Err(e) => {
                                warn!(error = %e, "isolated plugin packet encoder trapped; stopping pump safely");
                                if let Ok(mut g) = err_enc.lock() {
                                    *g = Some(e.to_string());
                                }
                                break;
                            }
                        }

                        seq = seq.wrapping_add(1);
                        rtp_ts = rtp_ts.wrapping_add(sent_frames as u32);

                        next_tick += pkt_interval;
                        let now = Instant::now();
                        if next_tick > now {
                            std::thread::sleep(next_tick - now);
                        }
                    }
                } else {
                    const PUSH_BATCH_FRAMES: usize = 2048;
                    let src_rate = pump_decoder.src_rate;
                    let src_bits = pump_decoder.src_bits;
                    let safe_src_rate = src_rate.max(1) as u128;
                    let max_out_frames = pump_decoder.total_src_frames.map(|total| {
                        ((total as u128).saturating_mul(safe_sr as u128) / safe_src_rate)
                            .min(u64::MAX as u128) as u64
                    });
                    let mut out_frames_sent: u64 = 0;
                    let mut push_buf = Vec::with_capacity(PUSH_BATCH_FRAMES * 2);

                    while !stop_enc.load(Ordering::SeqCst) {
                        if let Ok(mut guard) = seek_enc.lock()
                            && let Some(target_out_frame) = guard.take()
                        {
                            let clamped_out_frame = match max_out_frames {
                                Some(max_f) => (target_out_frame as u64).min(max_f),
                                None => target_out_frame as u64,
                            };
                            let mapped = ((clamped_out_frame as u128)
                                .saturating_mul(safe_src_rate))
                                / (safe_sr as u128);
                            let target_src_frame = mapped.min(u64::MAX as u128) as u64;
                            if let Err(e) = pump_decoder.seek_src_frame(target_src_frame) {
                                warn!(error = %e, "streaming f32 audio pump seek failed");
                            }
                            out_frames_sent = clamped_out_frame;
                            if let Err(e) = encoder.stream_init(
                                src_rate,
                                src_bits,
                                sample_rate,
                                bit_depth,
                                safe_fpp as u32,
                            ) {
                                warn!(error = %e, "plugin stream re-init on seek failed");
                                if let Ok(mut g) = err_enc.lock() {
                                    *g = Some(e.to_string());
                                }
                                break;
                            }
                            pos_enc.store(
                                out_frames_sent.saturating_mul(1000) / safe_sr,
                                Ordering::SeqCst,
                            );
                            next_tick = Instant::now();
                        }

                        if paused_enc.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(15));
                            next_tick = Instant::now();
                            continue;
                        }

                        let mut produced: Option<Vec<u8>> = None;
                        let mut fatal_err = false;
                        loop {
                            let at_eof = pump_decoder.is_exhausted();
                            match encoder.stream_pull_packet(session_id, seq, rtp_ts, at_eof) {
                                Ok(Some(pkt)) => {
                                    produced = Some(pkt);
                                    break;
                                }
                                Ok(None) => {
                                    if at_eof {
                                        break;
                                    }
                                    push_buf.clear();
                                    let got_frames = match pump_decoder
                                        .take_stereo_f32_samples(PUSH_BATCH_FRAMES, &mut push_buf)
                                    {
                                        Ok(n) => n,
                                        Err(e) => {
                                            warn!(error = %e, "streaming f32 audio pump decode failed");
                                            if let Ok(mut g) = err_enc.lock() {
                                                *g = Some(e.to_string());
                                            }
                                            fatal_err = true;
                                            break;
                                        }
                                    };
                                    if got_frames == 0 {
                                        continue;
                                    }
                                    if let Err(e) = encoder.stream_push_f32(&push_buf) {
                                        warn!(error = %e, "isolated plugin stream_push_f32 failed");
                                        if let Ok(mut g) = err_enc.lock() {
                                            *g = Some(e.to_string());
                                        }
                                        fatal_err = true;
                                        break;
                                    }
                                }
                                Err(e) => {
                                    warn!(error = %e, "isolated plugin stream_pull_packet trapped; stopping pump safely");
                                    if let Ok(mut g) = err_enc.lock() {
                                        *g = Some(e.to_string());
                                    }
                                    fatal_err = true;
                                    break;
                                }
                            }
                        }

                        if fatal_err {
                            break;
                        }
                        let Some(pkt) = produced else {
                            let _ = pkt_tx.blocking_send(PumpMsg::Finished);
                            break;
                        };

                        out_frames_sent = out_frames_sent.saturating_add(safe_fpp as u64);
                        seq = seq.wrapping_add(1);
                        rtp_ts = rtp_ts.wrapping_add(safe_fpp as u32);
                        let pos_ms = out_frames_sent.saturating_mul(1000) / safe_sr;

                        if pkt_tx
                            .blocking_send(PumpMsg::Packet { bytes: pkt, pos_ms })
                            .is_err()
                        {
                            break;
                        }

                        next_tick += pkt_interval;
                        let now = Instant::now();
                        if next_tick > now {
                            std::thread::sleep(next_tick - now);
                        }
                    }
                }
            });

            while let Some(msg) = pkt_rx.recv().await {
                if stop_bg.load(Ordering::SeqCst) {
                    break;
                }
                match msg {
                    PumpMsg::Packet { bytes, pos_ms } => {
                        if !bytes.is_empty() {
                            if let Err(e) = udp_sock.send_to(&bytes, target_addr).await {
                                warn!(error = %e, "audio pump UDP packet send failed");
                                if let Ok(mut g) = err_bg.lock() {
                                    *g = Some(format!("UDP send failed: {e}"));
                                }
                                stop_bg.store(true, Ordering::SeqCst);
                                break;
                            }
                            sent_bg.fetch_add(1, Ordering::SeqCst);
                        }
                        pos_bg.store(pos_ms, Ordering::SeqCst);
                    }
                    PumpMsg::Finished => {
                        finished_bg.store(true, Ordering::SeqCst);
                        break;
                    }
                }
            }
            drop(pkt_rx);
            let _ = encoder_task.await;
            debug!("plugin audio packet pump exited cleanly");
        });

        let id = self.alloc_id();
        let mut guard = self
            .audio_pumps
            .lock()
            .map_err(|_| ResonanceError::Plugin("audio pump lock poisoned".into()))?;
        guard.retain(|_, p| !p.finished.load(Ordering::Relaxed) && !p.task.is_finished());
        let count = guard.values().filter(|p| p.plugin_id == plugin_id).count();
        if count >= MAX_PUMPS_PER_PLUGIN {
            stop.store(true, Ordering::SeqCst);
            task.abort();
            return Err(ResonanceError::Plugin(format!(
                "plugin '{plugin_id}' reached maximum concurrent audio pumps ({MAX_PUMPS_PER_PLUGIN})"
            )));
        }
        guard.insert(
            id,
            ManagedAudioPump {
                plugin_id: plugin_id.to_string(),
                target_host: normalized_target_host,
                stop,
                paused,
                finished,
                position_ms,
                sample_rate,
                duration_ms,
                packets_sent,
                seek_target_frame,
                last_error,
                used_float_decode: source_pcm_f32,
                upmixed_mono,
                task,
            },
        );
        Ok(id)
    }

    /// Returns a reason if an active audio pump for `plugin_id` (scoped to `target_address` when
    /// provided so concurrent multi-zone streams do not cross-contaminate Signal Paths) decoded
    /// through floating-point PCM or upmixed mono audio to stereo.
    pub fn plugin_pump_signal_alteration(
        &self,
        plugin_id: &str,
        target_address: Option<&str>,
    ) -> Option<&'static str> {
        let wanted_host = target_address.and_then(extract_host_from_address);
        let guard = self.audio_pumps.lock().ok()?;
        let mut latest_id = i32::MIN;
        let mut latest_alteration = None;
        for (&id, pump) in guard.iter() {
            if pump.plugin_id != plugin_id || pump.stop.load(Ordering::Relaxed) {
                continue;
            }
            if let Some(ref host) = wanted_host
                && pump.target_host != *host
            {
                continue;
            }
            if id >= latest_id {
                latest_id = id;
                latest_alteration = if pump.used_float_decode {
                    Some("Audio pump converted PCM through floating-point path")
                } else if pump.upmixed_mono {
                    Some("Audio pump upmixed mono source to stereo")
                } else {
                    None
                };
            }
        }
        latest_alteration
    }

    /// Control a running audio pump (`op`: 1=pause, 2=resume, 3=seek_frame, 4=stop).
    pub fn audio_pump_control(
        &self,
        plugin_id: &str,
        pump_id: i32,
        op: i32,
        arg: u64,
    ) -> Result<()> {
        let mut guard = self
            .audio_pumps
            .lock()
            .map_err(|_| ResonanceError::Plugin("audio pump lock poisoned".into()))?;
        if op == 4 {
            if let Some(pump) = guard.get(&pump_id)
                && pump.plugin_id == plugin_id
                && let Some(removed) = guard.remove(&pump_id)
            {
                removed.stop.store(true, Ordering::SeqCst);
                removed.task.abort();
            }
            return Ok(());
        }
        let pump = guard
            .get(&pump_id)
            .filter(|p| p.plugin_id == plugin_id)
            .ok_or_else(|| ResonanceError::NotFound(format!("audio pump {pump_id} not found")))?;
        match op {
            1 => pump.paused.store(true, Ordering::SeqCst),
            2 => pump.paused.store(false, Ordering::SeqCst),
            3 => {
                if let Ok(mut g) = pump.seek_target_frame.lock() {
                    *g = Some(arg as usize);
                }
                let seek_pos_ms =
                    arg.saturating_mul(1_000) / (pump.sample_rate.max(1) as u64);
                pump.position_ms.store(seek_pos_ms, Ordering::SeqCst);
            }
            _ => {
                return Err(ResonanceError::InvalidArgument(format!(
                    "unknown audio_pump_control op {op}"
                )));
            }
        }
        Ok(())
    }

    pub fn audio_pump_status(&self, plugin_id: &str, pump_id: i32) -> Result<AudioPumpStatus> {
        let guard = self
            .audio_pumps
            .lock()
            .map_err(|_| ResonanceError::Plugin("audio pump lock poisoned".into()))?;
        let pump = guard
            .get(&pump_id)
            .filter(|p| p.plugin_id == plugin_id)
            .ok_or_else(|| ResonanceError::NotFound(format!("audio pump {pump_id} not found")))?;
        let paused = pump.paused.load(Ordering::SeqCst);
        let finished = pump.finished.load(Ordering::SeqCst);
        let stopped = pump.stop.load(Ordering::SeqCst);
        let last_error = pump.last_error.lock().ok().and_then(|g| g.clone());
        Ok(AudioPumpStatus {
            playing: !paused && !finished && !stopped && last_error.is_none(),
            paused,
            finished,
            position_ms: pump.position_ms.load(Ordering::SeqCst),
            duration_ms: pump.duration_ms,
            packets_sent: pump.packets_sent.load(Ordering::SeqCst),
            last_error,
        })
    }
}

fn is_lan_host_string(host: &str) -> bool {
    let lower = host.trim().trim_matches(['[', ']']).to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".local") || lower.ends_with(".lan") {
        return true;
    }
    if let Ok(ip) = lower.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => {
                (v4.is_loopback() || v4.is_private()) && v4 != Ipv4Addr::new(169, 254, 169, 254)
            }
            IpAddr::V6(v6) => v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00,
        };
    }
    false
}

fn ssdp_msearch_single(st: &str, timeout: Duration) -> Vec<SsdpDiscoveryEntry> {
    let mut by_loc: HashMap<String, SsdpDiscoveryEntry> = HashMap::new();
    let Ok(socket) = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)) else {
        return Vec::new();
    };
    let _ = socket.set_reuse_address(true);
    let _ = socket.set_read_timeout(Some(Duration::from_millis(200)));
    if socket
        .bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into())
        .is_err()
    {
        return Vec::new();
    }

    let std_sock: std::net::UdpSocket = socket.into();
    let dest = SocketAddr::V4(SocketAddrV4::new(SSDP_ADDR, SSDP_PORT));
    let packet = format!(
        "M-SEARCH * HTTP/1.1\r\n\
         HOST: 239.255.255.250:1900\r\n\
         MAN: \"ssdp:discover\"\r\n\
         MX: 2\r\n\
         ST: {st}\r\n\
         USER-AGENT: Resonance/0.1 UPnP/1.1\r\n\r\n"
    );
    let _ = std_sock.send_to(packet.as_bytes(), dest);

    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 4096];
    while Instant::now() < deadline {
        match std_sock.recv_from(&mut buf) {
            Ok((n, _src)) => {
                let text = String::from_utf8_lossy(&buf[..n]);
                let mut location = String::new();
                let mut usn = String::new();
                let mut server = String::new();
                let mut resp_st = String::new();
                for line in text.lines() {
                    if let Some((k, v)) = line.split_once(':') {
                        let key = k.trim();
                        let val = v.trim();
                        if key.eq_ignore_ascii_case("LOCATION") {
                            location = val.to_string();
                        } else if key.eq_ignore_ascii_case("USN") {
                            usn = val.to_string();
                        } else if key.eq_ignore_ascii_case("SERVER") {
                            server = val.to_string();
                        } else if key.eq_ignore_ascii_case("ST") {
                            resp_st = val.to_string();
                        }
                    }
                }
                if (location.starts_with("http://") || location.starts_with("https://"))
                    && !by_loc.contains_key(&location)
                {
                    by_loc.insert(
                        location.clone(),
                        SsdpDiscoveryEntry {
                            location,
                            usn,
                            server,
                            st: resp_st,
                        },
                    );
                }
            }
            Err(_) => continue,
        }
    }

    by_loc.into_values().collect()
}

fn is_strict_integer_lossless_codec(codec: symphonia::core::codecs::CodecType) -> bool {
    use symphonia::core::codecs::*;
    matches!(
        codec,
        CODEC_TYPE_FLAC
            | CODEC_TYPE_ALAC
            | CODEC_TYPE_PCM_S16LE
            | CODEC_TYPE_PCM_S16BE
            | CODEC_TYPE_PCM_S24LE
            | CODEC_TYPE_PCM_S24BE
            | CODEC_TYPE_PCM_S32LE
            | CODEC_TYPE_PCM_S32BE
            | CODEC_TYPE_PCM_U8
            | CODEC_TYPE_PCM_S8
            | CODEC_TYPE_PCM_S16LE_PLANAR
            | CODEC_TYPE_PCM_S16BE_PLANAR
            | CODEC_TYPE_PCM_S24LE_PLANAR
            | CODEC_TYPE_PCM_S24BE_PLANAR
            | CODEC_TYPE_PCM_S32LE_PLANAR
            | CODEC_TYPE_PCM_S32BE_PLANAR
    )
}

async fn fetch_pump_stream_to_tempfile(http_client: &Client, url: &str) -> Result<std::fs::File> {
    const MAX_PUMP_STREAM_BYTES: u64 = 256 * 1024 * 1024;
    let mut resp = http_client
        .get(url)
        .send()
        .await
        .map_err(|e| ResonanceError::Network(format!("audio pump stream fetch failed: {e}")))?
        .error_for_status()
        .map_err(|e| ResonanceError::Network(format!("audio pump HTTP status error: {e}")))?;

    if let Some(len) = resp.content_length()
        && len > MAX_PUMP_STREAM_BYTES
    {
        return Err(ResonanceError::Network(
            "audio pump stream exceeded 256 MiB safety limit".into(),
        ));
    }

    let std_tmp = tokio::task::spawn_blocking(tempfile::tempfile)
        .await
        .map_err(|e| ResonanceError::Network(format!("audio pump temp file task failed: {e}")))?
        .map_err(ResonanceError::from)?;
    let mut async_file = tokio::fs::File::from_std(std_tmp);

    let mut total_written: u64 = 0;
    let mut magic = [0u8; 4];
    let mut magic_len: usize = 0;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| ResonanceError::Network(format!("audio pump stream read failed: {e}")))?
    {
        let next_total = total_written.saturating_add(chunk.len() as u64);
        if next_total > MAX_PUMP_STREAM_BYTES {
            return Err(ResonanceError::Network(
                "audio pump stream exceeded 256 MiB safety limit".into(),
            ));
        }
        if magic_len < 4 {
            let take = (4 - magic_len).min(chunk.len());
            magic[magic_len..magic_len + take].copy_from_slice(&chunk[..take]);
            magic_len += take;
        }
        async_file
            .write_all(&chunk)
            .await
            .map_err(ResonanceError::from)?;
        total_written = next_total;
    }
    if total_written == 0 {
        return Err(ResonanceError::Decode(
            "audio pump stream returned an empty payload".into(),
        ));
    }
    async_file.flush().await.map_err(ResonanceError::from)?;
    let std_file = async_file.into_std().await;
    let is_riff = magic_len == 4 && &magic == b"RIFF";

    tokio::task::spawn_blocking(move || -> std::io::Result<std::fs::File> {
        let mut f = std_file;
        if is_riff {
            resonance_audio::finalize_wav_header_sizes_in_file(&mut f)?;
        }
        f.seek(SeekFrom::Start(0))?;
        Ok(f)
    })
    .await
    .map_err(|e| ResonanceError::Network(format!("audio pump temp file finalize failed: {e}")))?
    .map_err(ResonanceError::from)
}

enum PumpSampleQueue {
    StrictI16 {
        required_rate: u32,
        queue: VecDeque<i16>,
        sbuf: Option<(u64, SignalSpec, SampleBuffer<i16>)>,
    },
    NativeF32 {
        queue: VecDeque<f32>,
        sbuf: Option<(u64, SignalSpec, SampleBuffer<f32>)>,
    },
}

/// Incremental packet-by-packet Symphonia decoder for the UDP audio pump.
/// Keeps at most one decoded packet in memory instead of materializing an entire PCM track.
struct StreamingPumpDecoder {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    time_base: Option<symphonia::core::units::TimeBase>,
    src_rate: u32,
    src_bits: u8,
    total_src_frames: Option<u64>,
    upmixed_mono: bool,
    eof: bool,
    mode: PumpSampleQueue,
}

impl StreamingPumpDecoder {
    fn probe_source(
        source: Box<dyn MediaSource>,
        ext_hint: Option<&str>,
    ) -> Result<Box<dyn FormatReader>> {
        let mss = MediaSourceStream::new(source, Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = ext_hint
            && !ext.is_empty()
        {
            hint.with_extension(ext);
        }
        let probed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            symphonia::default::get_probe().format(
                &hint,
                mss,
                &FormatOptions::default(),
                &MetadataOptions::default(),
            )
        }))
        .map_err(|_| {
            ResonanceError::Decode("audio pump probe rejected corrupt container metadata".into())
        })?
        .map_err(|e| ResonanceError::Decode(format!("audio pump probe failed: {e}")))?;
        Ok(probed.format)
    }

    /// Open a strictly bit-exact integer lossless stream (`i16` stereo output), refusing any
    /// lossy/float codec, unknown bit depth, sample-rate mismatch, or bit-depth > `required_bit_depth`.
    fn open_strict_i16(
        source: Box<dyn MediaSource>,
        ext_hint: Option<&str>,
        required_rate: u32,
        required_bit_depth: u8,
    ) -> Result<Self> {
        let format = Self::probe_source(source, ext_hint)?;
        let track = format
            .default_track()
            .ok_or_else(|| ResonanceError::Decode("audio stream contains no audio track".into()))?;
        let track_id = track.id;
        let params = track.codec_params.clone();

        if !is_strict_integer_lossless_codec(params.codec) {
            return Err(ResonanceError::BitPerfectBlocked(
                "Audio pump strict path requires an integer lossless codec (refusing lossy or floating-point input)".into(),
            ));
        }

        let Some(bits) = params.bits_per_sample else {
            return Err(ResonanceError::BitPerfectBlocked(
                "Audio stream bit depth could not be verified — refusing strict bit-exact pump"
                    .into(),
            ));
        };
        if bits == 0 || bits > u32::from(required_bit_depth) {
            return Err(ResonanceError::BitPerfectBlocked(format!(
                "Target strictly supports {required_bit_depth}-bit PCM — refusing to truncate {bits}-bit stream"
            )));
        }
        if let Some(rate) = params.sample_rate
            && rate != required_rate
        {
            return Err(ResonanceError::BitPerfectBlocked(format!(
                "Target strictly requires {required_rate} Hz — refusing to resample {rate} Hz stream"
            )));
        }

        let decoder = symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .map_err(|e| ResonanceError::Decode(format!("audio pump codec init failed: {e}")))?;

        let mut this = Self {
            format,
            decoder,
            track_id,
            time_base: params.time_base,
            src_rate: required_rate,
            src_bits: bits as u8,
            total_src_frames: params.n_frames,
            upmixed_mono: false,
            eof: false,
            mode: PumpSampleQueue::StrictI16 {
                required_rate,
                queue: VecDeque::new(),
                sbuf: None,
            },
        };
        // Prime and validate the first audio packet synchronously so rate/channel mismatches
        // fail before returning from audio_pump_start and mono-upmix is accurately detected.
        let _ = this.decode_next_packet()?;
        if this.total_src_frames.is_none()
            && this.eof
            && let PumpSampleQueue::StrictI16 { ref queue, .. } = this.mode
        {
            this.total_src_frames = Some((queue.len() / 2) as u64);
        }
        Ok(this)
    }

    /// Open a native-rate stream decoding incrementally into interleaved stereo `f32` PCM
    /// (zero resampling in the host).
    fn open_native_f32(source: Box<dyn MediaSource>, ext_hint: Option<&str>) -> Result<Self> {
        let format = Self::probe_source(source, ext_hint)?;
        let track = format
            .default_track()
            .ok_or_else(|| ResonanceError::Decode("audio stream contains no audio track".into()))?;
        let track_id = track.id;
        let params = track.codec_params.clone();
        let src_bits = params.bits_per_sample.unwrap_or(16).clamp(8, 32) as u8;
        let src_rate = params.sample_rate.unwrap_or(0);

        let decoder = symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .map_err(|e| ResonanceError::Decode(format!("audio pump codec init failed: {e}")))?;

        let mut this = Self {
            format,
            decoder,
            track_id,
            time_base: params.time_base,
            src_rate,
            src_bits,
            total_src_frames: params.n_frames,
            upmixed_mono: false,
            eof: false,
            mode: PumpSampleQueue::NativeF32 {
                queue: VecDeque::new(),
                sbuf: None,
            },
        };
        let _ = this.decode_next_packet()?;
        if this.src_rate == 0 {
            return Err(ResonanceError::Decode(
                "could not determine source sample rate".into(),
            ));
        }
        if this.total_src_frames.is_none()
            && this.eof
            && let PumpSampleQueue::NativeF32 { ref queue, .. } = this.mode
        {
            this.total_src_frames = Some((queue.len() / 2) as u64);
        }
        Ok(this)
    }

    fn duration_ms(&self) -> u64 {
        self.total_src_frames
            .map(|frames| frames.saturating_mul(1000) / self.src_rate.max(1) as u64)
            .unwrap_or(0)
    }

    fn is_exhausted(&self) -> bool {
        if !self.eof {
            return false;
        }
        match &self.mode {
            PumpSampleQueue::StrictI16 { queue, .. } => queue.is_empty(),
            PumpSampleQueue::NativeF32 { queue, .. } => queue.is_empty(),
        }
    }

    fn decode_next_packet(&mut self) -> Result<bool> {
        if self.eof {
            return Ok(false);
        }
        loop {
            let packet = match self.format.next_packet() {
                Ok(p) => p,
                Err(symphonia::core::errors::Error::IoError(e))
                    if e.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    self.eof = true;
                    return Ok(false);
                }
                Err(symphonia::core::errors::Error::ResetRequired) => continue,
                Err(e) => return Err(ResonanceError::Decode(format!("packet read failed: {e}"))),
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            let decoded = self
                .decoder
                .decode(&packet)
                .map_err(|e| ResonanceError::Decode(format!("audio decode failed: {e}")))?;
            let spec = *decoded.spec();
            let channels = spec.channels.count();
            if !matches!(channels, 1 | 2) {
                return Err(ResonanceError::BitPerfectBlocked(format!(
                    "Target requires mono or stereo audio (got {channels} channels)"
                )));
            }
            let cap = decoded.capacity() as u64;
            match &mut self.mode {
                PumpSampleQueue::StrictI16 {
                    required_rate,
                    queue,
                    sbuf,
                } => {
                    if spec.rate != *required_rate {
                        return Err(ResonanceError::BitPerfectBlocked(format!(
                            "Target strictly requires {required_rate} Hz — refusing to resample {} Hz stream",
                            spec.rate
                        )));
                    }
                    let buf = match sbuf {
                        Some((c, s, b)) if *c >= cap && *s == spec => b,
                        slot => {
                            *slot = Some((cap, spec, SampleBuffer::<i16>::new(cap, spec)));
                            &mut slot.as_mut().expect("just initialized").2
                        }
                    };
                    buf.copy_interleaved_ref(decoded);
                    let samples = buf.samples();
                    if channels == 2 {
                        queue.extend(samples.iter().copied());
                    } else {
                        self.upmixed_mono = true;
                        for &s in samples {
                            queue.push_back(s);
                            queue.push_back(s);
                        }
                    }
                }
                PumpSampleQueue::NativeF32 { queue, sbuf } => {
                    if self.src_rate == 0 {
                        self.src_rate = spec.rate;
                    }
                    let buf = match sbuf {
                        Some((c, s, b)) if *c >= cap && *s == spec => b,
                        slot => {
                            *slot = Some((cap, spec, SampleBuffer::<f32>::new(cap, spec)));
                            &mut slot.as_mut().expect("just initialized").2
                        }
                    };
                    buf.copy_interleaved_ref(decoded);
                    let samples = buf.samples();
                    if channels == 2 {
                        queue.extend(samples.iter().copied());
                    } else {
                        self.upmixed_mono = true;
                        for &s in samples {
                            queue.push_back(s);
                            queue.push_back(s);
                        }
                    }
                }
            }
            return Ok(true);
        }
    }

    fn take_stereo_i16_le_bytes(&mut self, max_frames: usize, out: &mut Vec<u8>) -> Result<usize> {
        let want_samples = max_frames.saturating_mul(2);
        loop {
            let have = match &self.mode {
                PumpSampleQueue::StrictI16 { queue, .. } => queue.len(),
                PumpSampleQueue::NativeF32 { .. } => return Ok(0),
            };
            if have >= want_samples || self.eof {
                break;
            }
            if !self.decode_next_packet()? {
                break;
            }
        }
        let PumpSampleQueue::StrictI16 { queue, .. } = &mut self.mode else {
            return Ok(0);
        };
        let take_frames = (queue.len() / 2).min(max_frames);
        out.reserve(take_frames * 4);
        for _ in 0..(take_frames * 2) {
            if let Some(s) = queue.pop_front() {
                out.extend_from_slice(&s.to_le_bytes());
            }
        }
        Ok(take_frames)
    }

    fn take_stereo_f32_samples(&mut self, max_frames: usize, out: &mut Vec<f32>) -> Result<usize> {
        let want_samples = max_frames.saturating_mul(2);
        loop {
            let have = match &self.mode {
                PumpSampleQueue::NativeF32 { queue, .. } => queue.len(),
                PumpSampleQueue::StrictI16 { .. } => return Ok(0),
            };
            if have >= want_samples || self.eof {
                break;
            }
            if !self.decode_next_packet()? {
                break;
            }
        }
        let PumpSampleQueue::NativeF32 { queue, .. } = &mut self.mode else {
            return Ok(0);
        };
        let take_frames = (queue.len() / 2).min(max_frames);
        out.reserve(take_frames * 2);
        for _ in 0..(take_frames * 2) {
            if let Some(s) = queue.pop_front() {
                out.push(s);
            }
        }
        Ok(take_frames)
    }

    fn ts_to_frames(&self, ts: u64) -> u64 {
        if let Some(tb) = self.time_base {
            let t = tb.calc_time(ts);
            let sr = self.src_rate.max(1) as f64;
            ((t.seconds as f64 + t.frac) * sr).round().max(0.0) as u64
        } else {
            ts
        }
    }

    fn seek_src_frame(&mut self, target_src_frame: u64) -> Result<u64> {
        let clamped = match self.total_src_frames {
            Some(total) => target_src_frame.min(total),
            None => target_src_frame,
        };
        let sr = self.src_rate.max(1) as u64;
        let secs = clamped / sr;
        let frac = (clamped % sr) as f64 / sr as f64;
        let seek_to = SeekTo::Time {
            time: Time::new(secs, frac),
            track_id: Some(self.track_id),
        };
        let seeked = match self.format.seek(SeekMode::Accurate, seek_to) {
            Ok(s) => s,
            Err(_) => self
                .format
                .seek(
                    SeekMode::Coarse,
                    SeekTo::Time {
                        time: Time::new(secs, frac),
                        track_id: Some(self.track_id),
                    },
                )
                .map_err(|e| ResonanceError::Decode(format!("audio pump seek failed: {e}")))?,
        };
        self.decoder.reset();
        self.eof = false;
        match &mut self.mode {
            PumpSampleQueue::StrictI16 { queue, .. } => queue.clear(),
            PumpSampleQueue::NativeF32 { queue, .. } => queue.clear(),
        }

        // Symphonia seeks to the packet boundary at or before `required_ts`; trim the pre-roll
        // frames so subsequent reads begin at the exact requested sample frame.
        let actual_frames = self.ts_to_frames(seeked.actual_ts);
        let required_frames = self.ts_to_frames(seeked.required_ts);
        let max_trim = sr.saturating_mul(5);
        let mut to_discard = required_frames.saturating_sub(actual_frames).min(max_trim) as usize;
        while to_discard > 0 {
            let avail_frames = match &self.mode {
                PumpSampleQueue::StrictI16 { queue, .. } => queue.len() / 2,
                PumpSampleQueue::NativeF32 { queue, .. } => queue.len() / 2,
            };
            if avail_frames == 0 {
                if self.eof || !self.decode_next_packet()? {
                    break;
                }
                continue;
            }
            let drop_frames = avail_frames.min(to_discard);
            match &mut self.mode {
                PumpSampleQueue::StrictI16 { queue, .. } => {
                    queue.drain(..drop_frames * 2);
                }
                PumpSampleQueue::NativeF32 { queue, .. } => {
                    queue.drain(..drop_frames * 2);
                }
            }
            to_discard -= drop_frames;
        }
        Ok(clamped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn test_lan_socket_ssrf_firewall() {
        let lan = PluginPermissions {
            allowed_hosts: vec![],
            allow_lan: true,
            kv_storage: false,
        };
        assert!(validate_lan_target("127.0.0.1", 8009, &lan).is_ok());
        assert!(validate_lan_target("192.168.1.42", 1400, &lan).is_ok());
        assert!(validate_lan_target("169.254.169.254", 80, &lan).is_err());
        assert!(validate_lan_target("metadata.google.internal", 80, &lan).is_err());
        assert!(validate_lan_target("8.8.8.8", 443, &lan).is_err());
        assert!(validate_lan_target("192.168.1.42", 0, &lan).is_err());

        let offline = PluginPermissions::default();
        assert!(validate_lan_target("127.0.0.1", 8009, &offline).is_err());
        assert!(validate_lan_target("192.168.1.42", 1400, &offline).is_err());
    }

    #[test]
    fn test_strict_audio_pump_rejects_float_and_streams_mono_upmix_with_seek() {
        // 32-bit IEEE float stereo WAV must be rejected on the strict integer path
        let frames = 16usize;
        let data_bytes = (frames * 2 * 4) as u32;
        let mut f32_wav = Vec::with_capacity(44 + data_bytes as usize);
        f32_wav.extend_from_slice(b"RIFF");
        f32_wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        f32_wav.extend_from_slice(b"WAVEfmt ");
        f32_wav.extend_from_slice(&16u32.to_le_bytes());
        f32_wav.extend_from_slice(&3u16.to_le_bytes()); // WAVE_FORMAT_IEEE_FLOAT
        f32_wav.extend_from_slice(&2u16.to_le_bytes());
        f32_wav.extend_from_slice(&44_100u32.to_le_bytes());
        f32_wav.extend_from_slice(&(44_100u32 * 8).to_le_bytes());
        f32_wav.extend_from_slice(&8u16.to_le_bytes());
        f32_wav.extend_from_slice(&32u16.to_le_bytes());
        f32_wav.extend_from_slice(b"data");
        f32_wav.extend_from_slice(&data_bytes.to_le_bytes());
        for _ in 0..(frames * 2) {
            f32_wav.extend_from_slice(&0.25f32.to_le_bytes());
        }
        assert!(matches!(
            StreamingPumpDecoder::open_strict_i16(
                Box::new(Cursor::new(f32_wav)),
                Some("wav"),
                44_100,
                16
            ),
            Err(ResonanceError::BitPerfectBlocked(_))
        ));

        // 16-bit mono WAV streams incrementally in chunks, flags upmixed_mono = true, and seeks cleanly.
        let mono_frames = 64usize;
        let mono_bytes = (mono_frames * 2) as u32;
        let mut mono_wav = Vec::with_capacity(44 + mono_bytes as usize);
        mono_wav.extend_from_slice(b"RIFF");
        mono_wav.extend_from_slice(&(36 + mono_bytes).to_le_bytes());
        mono_wav.extend_from_slice(b"WAVEfmt ");
        mono_wav.extend_from_slice(&16u32.to_le_bytes());
        mono_wav.extend_from_slice(&1u16.to_le_bytes());
        mono_wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        mono_wav.extend_from_slice(&44_100u32.to_le_bytes());
        mono_wav.extend_from_slice(&(44_100u32 * 2).to_le_bytes());
        mono_wav.extend_from_slice(&2u16.to_le_bytes());
        mono_wav.extend_from_slice(&16u16.to_le_bytes());
        mono_wav.extend_from_slice(b"data");
        mono_wav.extend_from_slice(&mono_bytes.to_le_bytes());
        for i in 0..mono_frames {
            mono_wav.extend_from_slice(&((i as i16) * 100).to_le_bytes());
        }
        let mut dec = StreamingPumpDecoder::open_strict_i16(
            Box::new(Cursor::new(mono_wav)),
            Some("wav"),
            44_100,
            16,
        )
        .unwrap();
        assert!(dec.upmixed_mono);
        let mut total = 0usize;
        let mut pcm = Vec::new();
        loop {
            pcm.clear();
            let got = dec.take_stereo_i16_le_bytes(10, &mut pcm).unwrap();
            if got == 0 {
                break;
            }
            assert_eq!(pcm.len(), got * 4);
            total += got;
        }
        assert_eq!(total, mono_frames);

        // Seek back to frame 20 and verify exact interleaved stereo sample value.
        dec.seek_src_frame(20).unwrap();
        pcm.clear();
        let got = dec.take_stereo_i16_le_bytes(4, &mut pcm).unwrap();
        assert_eq!(got, 4);
        let l0 = i16::from_le_bytes([pcm[0], pcm[1]]);
        let r0 = i16::from_le_bytes([pcm[2], pcm[3]]);
        assert_eq!(l0, 2000);
        assert_eq!(r0, 2000);
    }

    #[tokio::test]
    async fn test_audio_pump_ssrf_socket_cap_and_multi_zone_signal_isolation() {
        let reg = PluginNetworkRegistry::new();
        let lan = PluginPermissions {
            allowed_hosts: vec![],
            allow_lan: true,
            kv_storage: false,
        };

        // Enforce MAX_SOCKETS_PER_PLUGIN cap cleanly under concurrent binds.
        let mut handles = Vec::new();
        for _ in 0..MAX_SOCKETS_PER_PLUGIN {
            handles.push(reg.udp_bind("org.test.airplay", 0, &lan).await.unwrap());
        }
        assert!(
            reg.udp_bind("org.test.airplay", 0, &lan).await.is_err(),
            "exceeding MAX_SOCKETS_PER_PLUGIN must fail"
        );
        for h in handles {
            let _ = reg.udp_close("org.test.airplay", h);
        }

        // Verify audio_pump_start rejects metadata & public UDP targets before starting.
        let enc_wat = r#"
            (module
              (memory (export "memory") 1)
              (func (export "res_api_version") (result i32) (i32.const 1))
              (func (export "res_alloc") (param i32) (result i32) (i32.const 1024))
              (func (export "res_renderer_call") (param i32 i32) (result i64) (i64.const 0))
              (func (export "res_renderer_encode_packet") (param i32 i32 i32 i32 i32 i32 i32) (result i32) (i32.const 0))
            )
        "#;
        let manifest = resonance_core::PluginManifest {
            id: "org.test.airplay".into(),
            name: "AirPlay Test".into(),
            version: "1.0.0".into(),
            api_version: resonance_core::PLUGIN_ABI_VERSION,
            author: "Test".into(),
            description: "Test".into(),
            license: Some("MIT".into()),
            homepage: None,
            runtime: resonance_core::PluginRuntimeKind::Wasm,
            entry: "plugin.wasm".into(),
            capabilities: vec![resonance_core::PluginCapability::RendererProtocol],
            affects_bit_perfect: false,
            permissions: lan.clone(),
            limits: resonance_core::PluginResourceLimits::default(),
            settings: vec![],
            ui: None,
        };
        let limits = crate::sandbox::SandboxLimits::from_config_and_manifest(
            &resonance_core::PluginsConfig::default(),
            &manifest,
        );
        let compiled = CompiledWasmPlugin::compile_and_validate(
            &wat::parse_str(enc_wat).unwrap(),
            manifest,
            limits,
        )
        .unwrap();
        let udp_h = reg.udp_bind("org.test.airplay", 0, &lan).await.unwrap();
        let http = Client::new();
        for bad_target in ["169.254.169.254", "metadata.google.internal.", "8.8.8.8"] {
            let cfg = AudioPumpStartConfig {
                udp_handle: udp_h,
                target_host: bad_target.into(),
                target_port: 6000,
                stream_url: "http://127.0.0.1:8765/stream/track/1.wav".into(),
                session_id: 1,
                frames_per_packet: 352,
                sample_rate: 44_100,
                channels: 2,
                bit_depth: 16,
                initial_seq: 1,
                initial_rtp_ts: 0,
                format_hint: None,
                source_pcm_f32: false,
                start_paused: false,
            };
            assert!(
                reg.audio_pump_start("org.test.airplay", compiled.clone(), cfg, &lan, &http)
                    .await
                    .is_err(),
                "expected SSRF target '{bad_target}' to be rejected"
            );
        }
        let _ = reg.udp_close("org.test.airplay", udp_h);

        // Multi-zone Signal Path isolation: mono-upmix pump on 192.168.1.20 must NOT taint 192.168.1.21.
        {
            let mut guard = reg.audio_pumps.lock().unwrap();
            let idle_task = tokio::spawn(async {
                tokio::time::sleep(Duration::from_secs(60)).await;
            });
            guard.insert(
                1,
                ManagedAudioPump {
                    plugin_id: "org.test.airplay".into(),
                    target_host: "192.168.1.20".into(),
                    stop: Arc::new(AtomicBool::new(false)),
                    paused: Arc::new(AtomicBool::new(false)),
                    finished: Arc::new(AtomicBool::new(false)),
                    position_ms: Arc::new(AtomicU64::new(0)),
                    sample_rate: 44_100,
                    duration_ms: 10_000,
                    packets_sent: Arc::new(AtomicU64::new(0)),
                    seek_target_frame: Arc::new(StdMutex::new(None)),
                    last_error: Arc::new(StdMutex::new(None)),
                    used_float_decode: false,
                    upmixed_mono: true,
                    task: idle_task,
                },
            );
        }
        assert!(
            reg.plugin_pump_signal_alteration("org.test.airplay", Some("192.168.1.20:7000"))
                .is_some(),
            "matching target host must report mono upmix alteration"
        );
        assert!(
            reg.plugin_pump_signal_alteration("org.test.airplay", Some("192.168.1.21:7000"))
                .is_none(),
            "unrelated AirPlay zone must not inherit another zone's alteration"
        );
        reg.cleanup_plugin("org.test.airplay");
    }
}

