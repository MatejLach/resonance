//! Resonance Bridge HTTP discovery & inspection client (Bridge API v1).
//!
//! `resonance-bridge` exposes a minimal 4-route HTTP v1 surface for endpoint discovery,
//! capability inspection, read-only status/metering, and immediate DAC release (`stop`), while
//! all solo and grouped audio playback, clock synchronization, and acoustic telemetry flow
//! directly over **RASP (Resonance Audio Synchronization Protocol)** (`rasp_clock_port` UDP
//! and `rasp_audio_port` binary TCP).

use reqwest::Client;
use resonance_core::{
    AudioMeterSnapshot, DeviceCapabilities, DeviceStatus, DiscoveredDevice, PlaybackStatus,
    RendererKind, ResonanceError, Result, SignalPath,
};
use resonance_protocol::rasp::RaspRemoteDescriptor;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::Duration;

use crate::mdns::discover_mdns_services;

pub const DEFAULT_BRIDGE_PORT: u16 = 8766;
pub const BRIDGE_MDNS_SERVICE: &str = "_resonance-bridge._tcp.local";

// -----------------------------------------------------------------------------
// Bridge API v1 Wire DTOs (shared by `resonance-bridge` and `resonance-renderers`)
// -----------------------------------------------------------------------------

fn default_bridge_api_version() -> u32 {
    resonance_core::BRIDGE_API_VERSION
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeInfoResponse {
    pub bridge_id: String,
    pub name: String,
    pub version: String,
    #[serde(default = "default_bridge_api_version")]
    pub api_version: u32,
    pub platform: String,
    pub device_count: usize,
    /// Binary UDP port serving RASP 4-timestamp clock sync packets (`RCLK`).
    pub rasp_clock_port: u16,
    /// Binary TCP port serving RASP sample-indexed PCM audio and telemetry frames.
    pub rasp_audio_port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeDeviceInfo {
    pub id: String,
    pub name: String,
    pub hw_device_path: String,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub capabilities: DeviceCapabilities,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeStateResponse {
    pub status: PlaybackStatus,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub hw_delay_ms: u32,
    pub meters: AudioMeterSnapshot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_path: Option<SignalPath>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeErrorBody {
    pub error: String,
    #[serde(default)]
    pub bit_perfect_blocked: bool,
}

// -----------------------------------------------------------------------------
// HTTP Discovery & Inspection Client
// -----------------------------------------------------------------------------

/// Lightweight HTTP client for discovering, inspecting, and stopping `resonance-bridge` outputs.
#[derive(Clone)]
pub struct BridgeClient {
    base_url: String,
    auth_token: Option<String>,
    http: Client,
    rasp_ports: Arc<StdRwLock<Option<(u16, u16)>>>,
}

impl BridgeClient {
    pub fn new(base_url: impl Into<String>, auth_token: Option<String>) -> Self {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(8))
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            base_url,
            auth_token: auth_token.filter(|t| !t.trim().is_empty()),
            http,
            rasp_ports: Arc::new(StdRwLock::new(None)),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn auth_token(&self) -> Option<&str> {
        self.auth_token.as_deref()
    }

    /// Build a [`RaspRemoteDescriptor`] for opening a binary RASP session against `remote_device_id`.
    pub fn rasp_remote_descriptor(&self, remote_device_id: &str) -> Option<RaspRemoteDescriptor> {
        let (clock_port, audio_port) = self.rasp_ports.read().ok().and_then(|g| *g)?;
        let parsed = url::Url::parse(&self.base_url).ok()?;
        let host = parsed.host_str()?.trim_matches(['[', ']']).to_string();
        Some(RaspRemoteDescriptor {
            host,
            clock_port,
            audio_port,
            remote_device_id: remote_device_id.to_string(),
            auth_token: self.auth_token.clone(),
        })
    }

    fn apply_auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.auth_token {
            Some(tok) => req.bearer_auth(tok),
            None => req,
        }
    }

    async fn decode_response<T: serde::de::DeserializeOwned>(
        resp: reqwest::Response,
    ) -> Result<T> {
        let status = resp.status();
        if status.is_success() {
            return resp.json::<T>().await.map_err(|e| {
                ResonanceError::Protocol {
                    protocol: "ResonanceBridge".into(),
                    message: format!("invalid JSON response from bridge: {e}"),
                }
            });
        }

        let body_text = resp.text().await.unwrap_or_default();
        if let Ok(err) = serde_json::from_str::<BridgeErrorBody>(&body_text) {
            if err.bit_perfect_blocked || status == reqwest::StatusCode::UNPROCESSABLE_ENTITY {
                return Err(ResonanceError::BitPerfectBlocked(err.error));
            }
            return Err(ResonanceError::Protocol {
                protocol: "ResonanceBridge".into(),
                message: err.error,
            });
        }
        Err(ResonanceError::Protocol {
            protocol: "ResonanceBridge".into(),
            message: format!("bridge returned HTTP {status}: {body_text}"),
        })
    }

    pub async fn info(&self) -> Result<BridgeInfoResponse> {
        let url = format!("{}/api/v1/info", self.base_url);
        let resp = self
            .apply_auth(self.http.get(&url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(format!("GET {url} failed: {e}")))?;
        let info: BridgeInfoResponse = Self::decode_response(resp).await?;
        if let Ok(mut g) = self.rasp_ports.write() {
            *g = Some((info.rasp_clock_port, info.rasp_audio_port));
        }
        Ok(info)
    }

    pub async fn list_devices(&self) -> Result<Vec<BridgeDeviceInfo>> {
        let url = format!("{}/api/v1/devices", self.base_url);
        let resp = self
            .apply_auth(self.http.get(&url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(format!("GET {url} failed: {e}")))?;
        Self::decode_response(resp).await
    }

    pub async fn state(&self, remote_device_id: &str) -> Result<BridgeStateResponse> {
        let url = format!(
            "{}/api/v1/devices/{remote_device_id}/state",
            self.base_url
        );
        let resp = self
            .apply_auth(self.http.get(&url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(format!("GET {url} failed: {e}")))?;
        Self::decode_response(resp).await
    }

    pub async fn stop(&self, remote_device_id: &str) -> Result<()> {
        let url = format!("{}/api/v1/devices/{remote_device_id}/stop", self.base_url);
        let resp = self
            .apply_auth(self.http.post(&url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(format!("POST {url} failed: {e}")))?;
        let _: serde_json::Value = Self::decode_response(resp).await?;
        Ok(())
    }
}

/// Inspect a `resonance-bridge` endpoint (`http://host:8766`) and return all exposed remote DACs.
pub async fn inspect_bridge_endpoint(
    base_url: &str,
    auth_token: Option<String>,
    discovery_method: &str,
) -> Result<Vec<(DiscoveredDevice, String, BridgeClient)>> {
    let client = BridgeClient::new(base_url, auth_token);
    let info = client.info().await?;
    let devices = client.list_devices().await?;
    let mut out = Vec::with_capacity(devices.len());

    for mut d in devices {
        if !d
            .capabilities
            .protocol_info
            .iter()
            .any(|p| p.eq_ignore_ascii_case("rasp"))
        {
            d.capabilities.protocol_info.push("rasp".into());
        }
        let id = format!("bridge:{}:{}", info.bridge_id, d.id);
        let control_url = format!("{}/api/v1/devices/{}", client.base_url(), d.id);
        let discovered = DiscoveredDevice {
            id,
            name: format!("{} — {}", info.name, d.name),
            manufacturer: d.manufacturer.or_else(|| Some("Resonance Bridge".into())),
            model: d.model.or_else(|| Some(info.platform.clone())),
            address: format!("{} ({})", client.base_url(), d.hw_device_path),
            renderer_kind: RendererKind::ResonanceBridge,
            status: DeviceStatus::Online,
            capabilities: d.capabilities,
            discovery_method: discovery_method.to_string(),
            control_url: Some(control_url),
            rendering_control_url: None,
            connection_manager_url: None,
            openhome_playlist_url: None,
            openhome_volume_url: None,
            openhome_time_url: None,
            last_error: None,
        };
        out.push((discovered, d.id, client.clone()));
    }
    Ok(out)
}

/// Discover all `resonance-bridge` endpoints on the LAN via mDNS (`_resonance-bridge._tcp.local`).
pub async fn discover_bridge_devices(
    timeout: Duration,
) -> Vec<(DiscoveredDevice, String, BridgeClient)> {
    let records = discover_mdns_services(&[BRIDGE_MDNS_SERVICE], timeout).await;
    let sem = Arc::new(tokio::sync::Semaphore::new(6));
    let mut set = tokio::task::JoinSet::new();
    for rec in records {
        let permit_sem = Arc::clone(&sem);
        set.spawn(async move {
            let Ok(_permit) = permit_sem.acquire_owned().await else {
                return Vec::new();
            };
            let base_url = format!("http://{}:{}", rec.ip, rec.port);
            inspect_bridge_endpoint(&base_url, None, "mdns-bridge")
                .await
                .unwrap_or_default()
        });
    }
    let mut out = Vec::new();
    while let Some(res) = set.join_next().await {
        if let Ok(devs) = res {
            out.extend(devs);
        }
    }
    out
}
