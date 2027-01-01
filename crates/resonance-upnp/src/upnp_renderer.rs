//! UPnP AVTransport + RenderingControl renderer implementation for DLNA/UPnP streamers
//! (Volumio, Eversolo, WiiM, Yamaha, Denon, Marantz, Cambridge Audio, Naim, etc.).

use async_trait::async_trait;
use reqwest::Client;
use resonance_core::{
    BitPerfectPolicy, DeviceCapabilities, DiscoveredDevice, PlaybackStatus, RendererKind,
    ResonanceError, Result, SignalPath,
};
use resonance_protocol::{
    PlayableStream, Renderer, RendererTransportSnapshot, StreamTransportPlan,
    decide_bit_perfect_stream,
};
use tracing::{debug, info};

use crate::soap::{
    build_didl_lite, build_soap_client, format_upnp_duration, is_transient_soap_error,
    parse_upnp_duration, soap_action, soap_action_with_timeout,
};
use std::time::Duration;

const AV_TRANSPORT: &str = "urn:schemas-upnp-org:service:AVTransport:1";
const RENDERING_CONTROL: &str = "urn:schemas-upnp-org:service:RenderingControl:1";
const POLL_SOAP_TIMEOUT: Duration = Duration::from_millis(2_500);
const TRANSIENT_RETRY_DELAYS_MS: &[u64] = &[150, 350, 700];

pub struct UpnpAvRenderer {
    device: DiscoveredDevice,
    av_transport_url: String,
    rendering_control_url: Option<String>,
    client: Client,
    io_lock: tokio::sync::Mutex<()>,
    base_signal_path: tokio::sync::Mutex<Option<SignalPath>>,
    current_path: std::sync::RwLock<Option<SignalPath>>,
    current_uri: tokio::sync::Mutex<Option<String>>,
    preloaded_uri: tokio::sync::Mutex<Option<String>>,
    preloaded_base_signal_path: tokio::sync::Mutex<Option<SignalPath>>,
    last_status: tokio::sync::Mutex<PlaybackStatus>,
}

fn parse_upnp_transport_state(value: Option<&str>) -> PlaybackStatus {
    match value.map(str::trim) {
        Some("PLAYING") => PlaybackStatus::Playing,
        Some("PAUSED_PLAYBACK") => PlaybackStatus::Paused,
        Some("TRANSITIONING") => PlaybackStatus::Buffering,
        Some("STOPPED") | Some("NO_MEDIA_PRESENT") => PlaybackStatus::Stopped,
        _ => PlaybackStatus::Stopped,
    }
}

fn upnp_stream_uris_match(a: &str, b: &str) -> bool {
    let a = a.trim();
    let b = b.trim();
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    match (reqwest::Url::parse(a), reqwest::Url::parse(b)) {
        (Ok(ua), Ok(ub)) => ua.path() == ub.path() && ua.query() == ub.query(),
        _ => false,
    }
}

fn apply_upnp_volume_to_signal_path(
    base: &SignalPath,
    volume: Option<u8>,
    muted: bool,
) -> SignalPath {
    let mut path = base.clone();
    if muted || volume.is_some_and(|v| v < 100) {
        path.software_volume_bypassed = false;
        let detail = if muted {
            "UPnP RenderingControl muted".to_string()
        } else {
            format!(
                "UPnP RenderingControl volume attenuated to {}%",
                volume.unwrap_or(0)
            )
        };
        path.stages.push(resonance_core::SignalPathStage {
            name: "UPnP Renderer Volume".into(),
            detail,
            status: resonance_core::SignalStageStatus::NonBitPerfect,
        });
    }
    path.enforce_bit_perfect_invariants();
    path
}

impl UpnpAvRenderer {
    pub fn from_device(device: DiscoveredDevice) -> Result<Self> {
        let av_transport_url = device.control_url.clone().ok_or_else(|| {
            ResonanceError::Protocol {
                protocol: "UPnP".into(),
                message: format!("device '{}' is missing AVTransport controlURL", device.name),
            }
        })?;

        Ok(Self {
            rendering_control_url: device.rendering_control_url.clone(),
            av_transport_url,
            device,
            client: build_soap_client(),
            io_lock: tokio::sync::Mutex::new(()),
            base_signal_path: tokio::sync::Mutex::new(None),
            current_path: std::sync::RwLock::new(None),
            current_uri: tokio::sync::Mutex::new(None),
            preloaded_uri: tokio::sync::Mutex::new(None),
            preloaded_base_signal_path: tokio::sync::Mutex::new(None),
            last_status: tokio::sync::Mutex::new(PlaybackStatus::Stopped),
        })
    }

    async fn query_transport_state_quick(&self) -> Option<PlaybackStatus> {
        soap_action_with_timeout(
            &self.client,
            &self.av_transport_url,
            AV_TRANSPORT,
            "GetTransportInfo",
            &[("InstanceID", "0")],
            POLL_SOAP_TIMEOUT,
        )
        .await
        .ok()
        .and_then(|resp| {
            resp.get("CurrentTransportState")
                .map(|s| parse_upnp_transport_state(Some(s)))
        })
    }

    async fn query_volume_and_mute(&self) -> (Option<u8>, bool) {
        let mut hardware_volume = None;
        let mut muted = false;
        if let Some(ref rc_url) = self.rendering_control_url {
            if let Ok(vol_resp) = soap_action_with_timeout(
                &self.client,
                rc_url,
                RENDERING_CONTROL,
                "GetVolume",
                &[("InstanceID", "0"), ("Channel", "Master")],
                POLL_SOAP_TIMEOUT,
            )
            .await
                && let Some(v) = vol_resp
                    .get("CurrentVolume")
                    .and_then(|s| s.parse::<u8>().ok())
            {
                hardware_volume = Some(v);
            }
            if let Ok(mute_resp) = soap_action_with_timeout(
                &self.client,
                rc_url,
                RENDERING_CONTROL,
                "GetMute",
                &[("InstanceID", "0"), ("Channel", "Master")],
                POLL_SOAP_TIMEOUT,
            )
            .await
            {
                muted = matches!(
                    mute_resp.get("CurrentMute").map(|s| s.as_str()),
                    Some("1" | "true")
                );
            }
        }
        (hardware_volume, muted)
    }

    async fn avt_action_with_retry(
        &self,
        action: &str,
        args: &[(&str, &str)],
        delays_ms: &[u64],
    ) -> Result<std::collections::HashMap<String, String>> {
        let mut attempt = 0usize;
        loop {
            match soap_action(
                &self.client,
                &self.av_transport_url,
                AV_TRANSPORT,
                action,
                args,
            )
            .await
            {
                Ok(resp) => return Ok(resp),
                Err(err) if is_transient_soap_error(&err) && attempt < delays_ms.len() => {
                    let delay = delays_ms[attempt];
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                Err(err) => return Err(err),
            }
        }
    }

    async fn play_with_retry(&self) -> Result<()> {
        let mut attempt = 0usize;
        loop {
            match soap_action(
                &self.client,
                &self.av_transport_url,
                AV_TRANSPORT,
                "Play",
                &[("InstanceID", "0"), ("Speed", "1")],
            )
            .await
            {
                Ok(_) => return Ok(()),
                Err(err) if is_transient_soap_error(&err) => {
                    if matches!(
                        self.query_transport_state_quick().await,
                        Some(PlaybackStatus::Playing | PlaybackStatus::Buffering)
                    ) {
                        return Ok(());
                    }
                    if attempt >= TRANSIENT_RETRY_DELAYS_MS.len() {
                        return Err(err);
                    }
                    let delay = TRANSIENT_RETRY_DELAYS_MS[attempt];
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                Err(err) => return Err(err),
            }
        }
    }

    async fn prepare_locked(
        &self,
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
    ) -> Result<SignalPath> {
        let (plan, base_path) = decide_bit_perfect_stream(
            stream,
            &self.device.capabilities,
            policy,
            &self.device.name,
            "UPnP/DLNA",
        )?;

        let (uri, mime) = match &plan {
            StreamTransportPlan::OriginalPassThrough { url, mime_type, .. } => {
                (url.as_str(), *mime_type)
            }
            StreamTransportPlan::BitExactLosslessWavUnpack { url, .. } => {
                (url.as_str(), "audio/wav")
            }
        };

        let didl = build_didl_lite(&stream.track, uri, mime, stream.artwork_url.as_deref());

        let args = [
            ("InstanceID", "0"),
            ("CurrentURI", uri),
            ("CurrentURIMetaData", didl.as_str()),
        ];
        if let Err(err) = soap_action(
            &self.client,
            &self.av_transport_url,
            AV_TRANSPORT,
            "SetAVTransportURI",
            &args,
        )
        .await
        {
            if is_transient_soap_error(&err) {
                let _ = soap_action(
                    &self.client,
                    &self.av_transport_url,
                    AV_TRANSPORT,
                    "Stop",
                    &[("InstanceID", "0")],
                )
                .await;
                let mut last_err = err;
                let mut ok = false;
                for &delay in TRANSIENT_RETRY_DELAYS_MS {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    match soap_action(
                        &self.client,
                        &self.av_transport_url,
                        AV_TRANSPORT,
                        "SetAVTransportURI",
                        &args,
                    )
                    .await
                    {
                        Ok(_) => {
                            ok = true;
                            break;
                        }
                        Err(e) if is_transient_soap_error(&e) => {
                            last_err = e;
                        }
                        Err(e) => return Err(e),
                    }
                }
                if !ok {
                    return Err(last_err);
                }
            } else {
                return Err(err);
            }
        }

        *self.current_uri.lock().await = Some(uri.to_string());
        *self.preloaded_uri.lock().await = None;
        *self.preloaded_base_signal_path.lock().await = None;
        *self.last_status.lock().await = PlaybackStatus::Paused;

        let (vol, muted) = self.query_volume_and_mute().await;
        let verified_path = apply_upnp_volume_to_signal_path(&base_path, vol, muted);
        *self.base_signal_path.lock().await = Some(base_path);
        *self.current_path.write().unwrap_or_else(|e| e.into_inner()) = Some(verified_path.clone());

        info!(
            renderer = %self.device.name,
            track = %stream.track.title,
            uri = %uri,
            verdict = ?verified_path.verdict,
            "prepared stream URI on UPnP renderer"
        );

        Ok(verified_path)
    }
}

#[async_trait]
impl Renderer for UpnpAvRenderer {
    fn id(&self) -> &str {
        &self.device.id
    }

    fn name(&self) -> &str {
        &self.device.name
    }

    fn kind(&self) -> RendererKind {
        RendererKind::UpnpAv
    }

    fn capabilities(&self) -> DeviceCapabilities {
        self.device.capabilities.clone()
    }

    async fn load_and_play(
        &self,
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
    ) -> Result<SignalPath> {
        let _io = self.io_lock.lock().await;
        let signal_path = self.prepare_locked(stream, policy).await?;
        self.play_with_retry().await?;
        *self.last_status.lock().await = PlaybackStatus::Buffering;
        Ok(signal_path)
    }

    async fn prepare(
        &self,
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
    ) -> Result<SignalPath> {
        let _io = self.io_lock.lock().await;
        self.prepare_locked(stream, policy).await
    }

    async fn trigger_prepared_at(&self, start_at: std::time::Instant) -> Result<()> {
        resonance_protocol::sleep_until_precise(start_at).await;
        let _io = self.io_lock.lock().await;
        self.play_with_retry().await?;
        *self.last_status.lock().await = PlaybackStatus::Buffering;
        Ok(())
    }

    async fn preload_next(
        &self,
        stream: &PlayableStream,
        policy: &BitPerfectPolicy,
    ) -> Result<()> {
        let _io = self.io_lock.lock().await;
        let (plan, base_path) = decide_bit_perfect_stream(
            stream,
            &self.device.capabilities,
            policy,
            &self.device.name,
            "UPnP/DLNA",
        )?;
        let (uri, mime) = match &plan {
            StreamTransportPlan::OriginalPassThrough { url, mime_type, .. } => {
                (url.as_str(), *mime_type)
            }
            StreamTransportPlan::BitExactLosslessWavUnpack { url, .. } => {
                (url.as_str(), "audio/wav")
            }
        };
        let didl = build_didl_lite(&stream.track, uri, mime, stream.artwork_url.as_deref());
        match self
            .avt_action_with_retry(
                "SetNextAVTransportURI",
                &[
                    ("InstanceID", "0"),
                    ("NextURI", uri),
                    ("NextURIMetaData", &didl),
                ],
                &[150],
            )
            .await
        {
            Ok(_) => {
                *self.preloaded_uri.lock().await = Some(uri.to_string());
                *self.preloaded_base_signal_path.lock().await = Some(base_path);
            }
            Err(e) => {
                debug!(renderer = %self.device.name, error = %e, "renderer does not support SetNextAVTransportURI");
            }
        }
        Ok(())
    }

    async fn pause(&self) -> Result<()> {
        let _io = self.io_lock.lock().await;
        match self
            .avt_action_with_retry("Pause", &[("InstanceID", "0")], &[150, 350])
            .await
        {
            Ok(_) => {
                *self.last_status.lock().await = PlaybackStatus::Paused;
                Ok(())
            }
            Err(err) if is_transient_soap_error(&err) => {
                if let Some(status @ (PlaybackStatus::Paused | PlaybackStatus::Stopped)) =
                    self.query_transport_state_quick().await
                {
                    *self.last_status.lock().await = status;
                    return Ok(());
                }
                Err(err)
            }
            Err(err) => Err(err),
        }
    }

    async fn resume(&self) -> Result<()> {
        let _io = self.io_lock.lock().await;
        self.play_with_retry().await?;
        *self.last_status.lock().await = PlaybackStatus::Buffering;
        Ok(())
    }

    async fn stop(&self) -> Result<()> {
        let _io = self.io_lock.lock().await;
        *self.last_status.lock().await = PlaybackStatus::Stopped;
        *self.preloaded_uri.lock().await = None;
        *self.preloaded_base_signal_path.lock().await = None;
        match self
            .avt_action_with_retry("Stop", &[("InstanceID", "0")], &[150, 350])
            .await
        {
            Ok(_) => Ok(()),
            Err(err) if is_transient_soap_error(&err) => {
                if self.query_transport_state_quick().await == Some(PlaybackStatus::Stopped) {
                    return Ok(());
                }
                Err(err)
            }
            Err(err) => Err(err),
        }
    }

    async fn seek(&self, position_ms: u64) -> Result<()> {
        let _io = self.io_lock.lock().await;
        let rounded_ms = ((position_ms.saturating_add(500)) / 1000) * 1000;
        let target = format_upnp_duration(rounded_ms);
        let target_sec = target.split('.').next().unwrap_or(&target);
        self.avt_action_with_retry(
            "Seek",
            &[
                ("InstanceID", "0"),
                ("Unit", "REL_TIME"),
                ("Target", target_sec),
            ],
            &[150, 350, 600],
        )
        .await?;
        Ok(())
    }

    async fn set_volume(&self, volume: u8) -> Result<()> {
        let _io = self.io_lock.lock().await;
        let url = self.rendering_control_url.as_deref().ok_or_else(|| {
            ResonanceError::Protocol {
                protocol: "UPnP".into(),
                message: "renderer does not expose hardware RenderingControl volume (fixed output)".into(),
            }
        })?;
        let clamped = volume.min(100);
        let vol = clamped.to_string();
        let args = [
            ("InstanceID", "0"),
            ("Channel", "Master"),
            ("DesiredVolume", vol.as_str()),
        ];
        if let Err(err) = soap_action(&self.client, url, RENDERING_CONTROL, "SetVolume", &args).await
        {
            if is_transient_soap_error(&err) {
                tokio::time::sleep(Duration::from_millis(150)).await;
                soap_action(&self.client, url, RENDERING_CONTROL, "SetVolume", &args).await?;
            } else {
                return Err(err);
            }
        }
        let (_, muted) = self.query_volume_and_mute().await;
        if let Some(base) = self.base_signal_path.lock().await.clone() {
            *self
                .current_path
                .write()
                .unwrap_or_else(|e| e.into_inner()) =
                Some(apply_upnp_volume_to_signal_path(&base, Some(clamped), muted));
        }
        Ok(())
    }

    async fn set_mute(&self, muted: bool) -> Result<()> {
        let _io = self.io_lock.lock().await;
        let url = self.rendering_control_url.as_deref().ok_or_else(|| {
            ResonanceError::Protocol {
                protocol: "UPnP".into(),
                message: "renderer does not expose RenderingControl mute".into(),
            }
        })?;
        let args = [
            ("InstanceID", "0"),
            ("Channel", "Master"),
            ("DesiredMute", if muted { "1" } else { "0" }),
        ];
        if let Err(err) = soap_action(&self.client, url, RENDERING_CONTROL, "SetMute", &args).await
        {
            if is_transient_soap_error(&err) {
                tokio::time::sleep(Duration::from_millis(150)).await;
                soap_action(&self.client, url, RENDERING_CONTROL, "SetMute", &args).await?;
            } else {
                return Err(err);
            }
        }
        let (vol, _) = self.query_volume_and_mute().await;
        if let Some(base) = self.base_signal_path.lock().await.clone() {
            *self.current_path.write().unwrap_or_else(|e| e.into_inner()) =
                Some(apply_upnp_volume_to_signal_path(&base, vol, muted));
        }
        Ok(())
    }

    fn position_reporting_lead_ms(&self) -> u32 {
        if is_mpd_backed_upnp(&self.device) {
            // upmpdcli / Volumio / moOde frontends report MPD's `elapsed`, which leads acoustic
            // output by ~900 ms on MPD >= 0.21 (500 ms ALSA DMA + 500 ms AlsaOutput ring buffer).
            900
        } else {
            450
        }
    }

    async fn poll_clock(&self) -> Result<resonance_protocol::RendererClockSample> {
        let _io = self.io_lock.lock().await;
        let lead_ms = self.position_reporting_lead_ms();
        let t0 = std::time::Instant::now();
        let pos_info = soap_action_with_timeout(
            &self.client,
            &self.av_transport_url,
            AV_TRANSPORT,
            "GetPositionInfo",
            &[("InstanceID", "0")],
            POLL_SOAP_TIMEOUT,
        )
        .await?;
        let elapsed = t0.elapsed();
        let parsed_pos = pos_info.get("RelTime").and_then(|s| parse_upnp_duration(s));

        let transport = soap_action_with_timeout(
            &self.client,
            &self.av_transport_url,
            AV_TRANSPORT,
            "GetTransportInfo",
            &[("InstanceID", "0")],
            POLL_SOAP_TIMEOUT,
        )
        .await?;
        let status = parse_upnp_transport_state(
            transport.get("CurrentTransportState").map(String::as_str),
        );

        let position_ms = match parsed_pos {
            Some(ms) => ms,
            None if status == PlaybackStatus::Playing => {
                return Err(ResonanceError::Protocol {
                    protocol: "UPnP".into(),
                    message:
                        "GetPositionInfo returned missing/NOT_IMPLEMENTED RelTime while playing"
                            .into(),
                });
            }
            None => 0,
        };

        Ok(resonance_protocol::RendererClockSample {
            status,
            position_ms,
            output_buffer_delay_ms: lead_ms,
            sampled_at: t0 + elapsed / 2,
            rtt_ms: elapsed.as_millis().min(5_000) as u32,
        })
    }

    async fn poll_state(&self) -> Result<RendererTransportSnapshot> {
        let _io = self.io_lock.lock().await;
        let transport = soap_action_with_timeout(
            &self.client,
            &self.av_transport_url,
            AV_TRANSPORT,
            "GetTransportInfo",
            &[("InstanceID", "0")],
            POLL_SOAP_TIMEOUT,
        )
        .await?;

        let status = parse_upnp_transport_state(
            transport.get("CurrentTransportState").map(String::as_str),
        );

        let pos_t0 = std::time::Instant::now();
        let pos_res = soap_action_with_timeout(
            &self.client,
            &self.av_transport_url,
            AV_TRANSPORT,
            "GetPositionInfo",
            &[("InstanceID", "0")],
            POLL_SOAP_TIMEOUT,
        )
        .await;
        let pos_elapsed = pos_t0.elapsed();
        let pos_info = pos_res.unwrap_or_default();

        let parsed_pos = pos_info.get("RelTime").and_then(|s| parse_upnp_duration(s));
        let position_ms = parsed_pos.unwrap_or(0);
        let clock_sample = parsed_pos.map(|ms| resonance_protocol::RendererClockSample {
            status,
            position_ms: ms,
            output_buffer_delay_ms: self.position_reporting_lead_ms(),
            sampled_at: pos_t0 + pos_elapsed / 2,
            rtt_ms: pos_elapsed.as_millis().min(5_000) as u32,
        });
        let position_unavailable = status == PlaybackStatus::Playing && parsed_pos.is_none();
        let duration_ms = pos_info
            .get("TrackDuration")
            .and_then(|s| parse_upnp_duration(s))
            .unwrap_or(0);

        let mut gapless_advanced = false;
        if status != PlaybackStatus::Stopped
            && let Some(reported_uri) = pos_info.get("TrackURI").map(String::as_str)
        {
            let mut pre_guard = self.preloaded_uri.lock().await;
            let cur_uri = self.current_uri.lock().await.clone();
            if let Some(ref next_uri) = *pre_guard
                && upnp_stream_uris_match(reported_uri, next_uri)
                && !cur_uri
                    .as_deref()
                    .is_some_and(|c| upnp_stream_uris_match(c, next_uri))
            {
                let promoted = pre_guard.take();
                drop(pre_guard);
                *self.current_uri.lock().await = promoted;
                if let Some(next_base) = self.preloaded_base_signal_path.lock().await.take() {
                    *self.base_signal_path.lock().await = Some(next_base);
                }
                gapless_advanced = true;
            }
        }

        let (hardware_volume, muted) = self.query_volume_and_mute().await;
        if let Some(base) = self.base_signal_path.lock().await.clone() {
            *self.current_path.write().unwrap_or_else(|e| e.into_inner()) =
                Some(apply_upnp_volume_to_signal_path(&base, hardware_volume, muted));
        }

        let mut prev = self.last_status.lock().await;
        let track_finished = !gapless_advanced
            && status == PlaybackStatus::Stopped
            && (*prev == PlaybackStatus::Playing
                || (duration_ms > 0 && position_ms >= duration_ms.saturating_sub(1500)));
        if status != PlaybackStatus::Buffering {
            *prev = status;
        }

        Ok(RendererTransportSnapshot {
            status,
            position_ms,
            duration_ms,
            hardware_volume,
            muted,
            track_finished,
            gapless_advanced,
            clock_sample,
            position_unavailable,
        })
    }

    fn current_signal_path(&self) -> Option<SignalPath> {
        self.current_path.read().ok().and_then(|g| g.clone())
    }
}

fn is_mpd_backed_upnp(device: &DiscoveredDevice) -> bool {
    let haystack = [
        Some(device.name.as_str()),
        device.manufacturer.as_deref(),
        device.model.as_deref(),
        Some(device.discovery_method.as_str()),
        device.control_url.as_deref(),
    ];
    haystack.into_iter().flatten().any(|s| {
        let low = s.to_ascii_lowercase();
        low.contains("volumio")
            || low.contains("upmpd")
            || low.contains("dockes")
            || low.contains("moode")
            || low.contains("rivo")
            || low.contains("primo")
            || low.contains("dietpi")
            || low.contains("gentooplayer")
            || low.contains("ropieee")
            || low.contains("archphile")
            || low.contains(":49152")
            || low.contains(":49153")
            || low.contains(":49154")
            || low.contains(":49494")
            || low.contains(":49495")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use resonance_core::{AudioCodec, DeviceStatus, Track};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn spawn_mock_upnp_soap_server(
        actions_log: Arc<Mutex<Vec<String>>>,
        fail_next_seek: Arc<std::sync::atomic::AtomicU8>,
    ) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut muted_state = false;
            let mut volume_state = 100u8;
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let soap_action = req
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("soapaction:"))
                    .map(|l| l.split_once(':').unwrap().1.trim().trim_matches('"').to_string())
                    .unwrap_or_default();
                let action_name = soap_action.rsplit('#').next().unwrap_or("").to_string();
                actions_log.lock().unwrap().push(action_name.clone());

                let (status, xml_body) = match action_name.as_str() {
                    "SetAVTransportURI" | "Play" | "Pause" | "Stop" => (
                        "200 OK",
                        format!(
                            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:{action_name}Response xmlns:u="{AV_TRANSPORT}"/></s:Body></s:Envelope>"#
                        ),
                    ),
                    "Seek" => {
                        let mode = fail_next_seek.load(std::sync::atomic::Ordering::SeqCst);
                        if mode == 1 {
                            fail_next_seek.store(0, std::sync::atomic::Ordering::SeqCst);
                            (
                                "500 Internal Server Error",
                                r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><s:Fault><faultstring>UPnPError</faultstring><detail><UPnPError><errorCode>701</errorCode><errorDescription>Transition not available</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>"#.to_string(),
                            )
                        } else if mode == 2 {
                            (
                                "500 Internal Server Error",
                                r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><s:Fault><faultstring>UPnPError</faultstring><detail><UPnPError><errorCode>711</errorCode><errorDescription>Illegal seek target</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>"#.to_string(),
                            )
                        } else {
                            (
                                "200 OK",
                                format!(
                                    r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:SeekResponse xmlns:u="{AV_TRANSPORT}"/></s:Body></s:Envelope>"#
                                ),
                            )
                        }
                    }
                    "SetVolume" => {
                        if let Some(s) = req.find("<DesiredVolume>") {
                            let rest = &req[s + "<DesiredVolume>".len()..];
                            if let Some(e) = rest.find("</DesiredVolume>")
                                && let Ok(v) = rest[..e].trim().parse::<u8>()
                            {
                                volume_state = v;
                            }
                        }
                        (
                            "200 OK",
                            format!(
                                r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:SetVolumeResponse xmlns:u="{RENDERING_CONTROL}"/></s:Body></s:Envelope>"#
                            ),
                        )
                    }
                    "GetVolume" => (
                        "200 OK",
                        format!(
                            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:GetVolumeResponse xmlns:u="{RENDERING_CONTROL}"><CurrentVolume>{volume_state}</CurrentVolume></u:GetVolumeResponse></s:Body></s:Envelope>"#
                        ),
                    ),
                    "SetMute" => {
                        muted_state = req.contains("<DesiredMute>1</DesiredMute>");
                        (
                            "200 OK",
                            format!(
                                r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:SetMuteResponse xmlns:u="{RENDERING_CONTROL}"/></s:Body></s:Envelope>"#
                            ),
                        )
                    }
                    "GetMute" => (
                        "200 OK",
                        format!(
                            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:GetMuteResponse xmlns:u="{RENDERING_CONTROL}"><CurrentMute>{}</CurrentMute></u:GetMuteResponse></s:Body></s:Envelope>"#,
                            if muted_state { "1" } else { "0" }
                        ),
                    ),
                    _ => (
                        "200 OK",
                        r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body/></s:Envelope>"#.to_string(),
                    ),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{xml_body}",
                    xml_body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn test_upnp_renderer_load_seek_volume_zero_mute_preservation_and_fault_handling() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let fail_seek = Arc::new(std::sync::atomic::AtomicU8::new(1));
        let base = spawn_mock_upnp_soap_server(Arc::clone(&log), Arc::clone(&fail_seek)).await;

        let dev = DiscoveredDevice {
            id: "upnp:mock-1".into(),
            name: "Mock UPnP Streamer".into(),
            manufacturer: Some("MockAudio".into()),
            model: Some("Streamer 1".into()),
            address: base.clone(),
            renderer_kind: RendererKind::UpnpAv,
            status: DeviceStatus::Online,
            capabilities: DeviceCapabilities {
                supported_codecs: vec![AudioCodec::Flac, AudioCodec::Wav],
                native_sample_rates: vec![44_100, 48_000, 96_000],
                native_bit_depths: vec![16, 24],
                max_sample_rate: Some(96_000),
                max_bit_depth: Some(24),
                supports_gapless: false,
                supports_seek: true,
                supports_hardware_volume: true,
                exclusive_hardware_path: true,
                protocol_info: vec!["http-get:*:audio/flac:*".into()],
            },
            discovery_method: "mock".into(),
            control_url: Some(format!("{base}/avt")),
            rendering_control_url: Some(format!("{base}/rc")),
            connection_manager_url: None,
            openhome_playlist_url: None,
            openhome_volume_url: None,
            openhome_time_url: None,
            last_error: None,
        };

        let renderer = UpnpAvRenderer::from_device(dev).unwrap();
        let stream = PlayableStream {
            track: Track {
                id: "t1".into(),
                album_id: Some("a1".into()),
                album_title: Some("Kind of Blue".into()),
                artist_id: Some("ar1".into()),
                artist_name: Some("Miles Davis".into()),
                title: "So What".into(),
                track_number: Some(1),
                disc_number: Some(1),
                duration_ms: 562_000,
                composer: None,
                genre: None,
                year: Some(1959),
                codec: AudioCodec::Flac,
                sample_rate: 96_000,
                bit_depth: 24,
                channels: 2,
                file_path: "/music/01.flac".into(),
                file_size_bytes: 100_000,
                artwork_id: None,
                created_at: 0,
            },
            raw_stream_url: "http://127.0.0.1:8765/stream/track/t1.flac".into(),
            lossless_wav_url: "http://127.0.0.1:8765/stream/track/t1/lossless.wav".into(),
            artwork_url: None,
        };

        let sp = renderer
            .load_and_play(&stream, &BitPerfectPolicy::default())
            .await
            .unwrap();
        assert!(sp.verdict.is_bit_perfect());

        // Setting volume to 0 while NOT muted must query real mute state (not assume muted=true).
        renderer.set_volume(0).await.unwrap();
        let after_vol_zero = renderer.current_signal_path().unwrap();
        assert!(
            after_vol_zero
                .stages
                .iter()
                .any(|s| s.detail.contains("volume attenuated to 0%")),
            "set_volume(0) while unmuted should report attenuation, not mute: {:?}",
            after_vol_zero.stages
        );

        // Explicit set_mute(true) must mark muted in Signal Path.
        renderer.set_mute(true).await.unwrap();
        let after_mute = renderer.current_signal_path().unwrap();
        assert!(
            after_mute
                .stages
                .iter()
                .any(|s| s.detail.contains("muted")),
            "set_mute(true) should record muted stage: {:?}",
            after_mute.stages
        );

        // Transient SOAP 701 on Seek must recover transparently on retry.
        renderer.seek(30_000).await.unwrap();
        let seek_attempts = log.lock().unwrap().iter().filter(|a| a.as_str() == "Seek").count();
        assert_eq!(seek_attempts, 2, "expected transient 701 Seek to retry and succeed");

        // Non-transient SOAP 711 fault must still fail cleanly without being swallowed.
        fail_seek.store(2, std::sync::atomic::Ordering::SeqCst);
        let perm_err = renderer.seek(30_000).await.unwrap_err().to_string();
        assert!(perm_err.contains("711"), "expected 711 fault, got: {perm_err}");

        let actions = log.lock().unwrap().clone();
        assert!(actions.contains(&"SetAVTransportURI".to_string()));
        assert!(actions.contains(&"Play".to_string()));
        assert!(actions.contains(&"SetVolume".to_string()));
        assert!(actions.contains(&"GetMute".to_string()));
        assert!(actions.contains(&"SetMute".to_string()));
    }

    #[tokio::test]
    async fn test_upnp_gapless_advance_on_track_uri_change_and_zero_reltime_eof() {
        struct MockUpnpTransportState {
            transport_state: String,
            track_uri: String,
            rel_time: String,
            duration: String,
            next_uri: Option<String>,
        }
        let state = Arc::new(Mutex::new(MockUpnpTransportState {
            transport_state: "STOPPED".into(),
            track_uri: String::new(),
            rel_time: "00:00:00".into(),
            duration: "00:03:00".into(),
            next_uri: None,
        }));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let st_srv = Arc::clone(&state);
        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let soap_action = req
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("soapaction:"))
                    .map(|l| l.split_once(':').unwrap().1.trim().trim_matches('"').to_string())
                    .unwrap_or_default();
                let action = soap_action.rsplit('#').next().unwrap_or("");
                let body = req.split("\r\n\r\n").nth(1).unwrap_or("");
                let fields = crate::soap::extract_xml_leaf_values(body);
                let xml_body = match action {
                    "SetAVTransportURI" => {
                        let mut g = st_srv.lock().unwrap();
                        if let Some(u) = fields.get("CurrentURI") {
                            g.track_uri = u.clone();
                        }
                        format!(
                            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:SetAVTransportURIResponse xmlns:u="{AV_TRANSPORT}"/></s:Body></s:Envelope>"#
                        )
                    }
                    "SetNextAVTransportURI" => {
                        let mut g = st_srv.lock().unwrap();
                        g.next_uri = fields.get("NextURI").cloned();
                        format!(
                            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:SetNextAVTransportURIResponse xmlns:u="{AV_TRANSPORT}"/></s:Body></s:Envelope>"#
                        )
                    }
                    "Play" => {
                        st_srv.lock().unwrap().transport_state = "PLAYING".into();
                        format!(
                            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:PlayResponse xmlns:u="{AV_TRANSPORT}"/></s:Body></s:Envelope>"#
                        )
                    }
                    "GetTransportInfo" => {
                        let ts = st_srv.lock().unwrap().transport_state.clone();
                        format!(
                            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:GetTransportInfoResponse xmlns:u="{AV_TRANSPORT}"><CurrentTransportState>{ts}</CurrentTransportState></u:GetTransportInfoResponse></s:Body></s:Envelope>"#
                        )
                    }
                    "GetPositionInfo" => {
                        let (uri, rel, dur) = {
                            let g = st_srv.lock().unwrap();
                            (g.track_uri.clone(), g.rel_time.clone(), g.duration.clone())
                        };
                        format!(
                            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:GetPositionInfoResponse xmlns:u="{AV_TRANSPORT}"><TrackURI>{uri}</TrackURI><RelTime>{rel}</RelTime><TrackDuration>{dur}</TrackDuration></u:GetPositionInfoResponse></s:Body></s:Envelope>"#
                        )
                    }
                    _ => r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body/></s:Envelope>"#.to_string(),
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{xml_body}",
                    xml_body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let dev = DiscoveredDevice {
            id: "upnp:gapless".into(),
            name: "Gapless UPnP".into(),
            manufacturer: Some("Test".into()),
            model: Some("Gapless".into()),
            address: format!("http://{addr}"),
            renderer_kind: RendererKind::UpnpAv,
            status: DeviceStatus::Online,
            capabilities: DeviceCapabilities {
                supported_codecs: vec![AudioCodec::Flac, AudioCodec::Wav],
                native_sample_rates: vec![44_100, 96_000],
                native_bit_depths: vec![16, 24],
                max_sample_rate: Some(192_000),
                max_bit_depth: Some(24),
                supports_gapless: true,
                supports_seek: true,
                supports_hardware_volume: false,
                exclusive_hardware_path: true,
                protocol_info: vec!["http-get:*:audio/flac:*".into()],
            },
            discovery_method: "mock".into(),
            control_url: Some(format!("http://{addr}/avt")),
            rendering_control_url: None,
            connection_manager_url: None,
            openhome_playlist_url: None,
            openhome_volume_url: None,
            openhome_time_url: None,
            last_error: None,
        };
        let renderer = UpnpAvRenderer::from_device(dev).unwrap();
        let make_stream = |id: &str, sr: u32, bits: u8| PlayableStream {
            track: Track {
                id: id.into(),
                album_id: Some("a1".into()),
                album_title: Some("Album".into()),
                artist_id: Some("ar1".into()),
                artist_name: Some("Artist".into()),
                title: id.into(),
                track_number: Some(1),
                disc_number: Some(1),
                duration_ms: 180_000,
                composer: None,
                genre: None,
                year: Some(2025),
                codec: AudioCodec::Flac,
                sample_rate: sr,
                bit_depth: bits,
                channels: 2,
                file_path: format!("/music/{id}.flac"),
                file_size_bytes: 100_000,
                artwork_id: None,
                created_at: 0,
            },
            raw_stream_url: format!("http://192.168.1.5:8765/stream/track/{id}.flac"),
            lossless_wav_url: format!("http://192.168.1.5:8765/stream/track/{id}/lossless.wav"),
            artwork_url: None,
        };

        let policy = BitPerfectPolicy::default();
        renderer
            .load_and_play(&make_stream("t1", 44_100, 16), &policy)
            .await
            .unwrap();
        renderer
            .preload_next(&make_stream("t2", 96_000, 24), &policy)
            .await
            .unwrap();
        assert!(
            state
                .lock()
                .unwrap()
                .next_uri
                .as_deref()
                .unwrap()
                .ends_with("/stream/track/t2.flac")
        );

        let snap1 = renderer.poll_state().await.unwrap();
        assert!(!snap1.gapless_advanced);
        assert!(!snap1.track_finished);

        // Hardware advances gaplessly to t2 (even if hostname differs while path matches).
        {
            let mut g = state.lock().unwrap();
            g.track_uri = "http://resonance.local:8765/stream/track/t2.flac".into();
            g.rel_time = "00:00:01".into();
        }
        let snap2 = renderer.poll_state().await.unwrap();
        assert!(snap2.gapless_advanced);
        assert!(!snap2.track_finished);
        assert_eq!(renderer.current_signal_path().unwrap().output_format.sample_rate, 96_000);

        // Subsequent poll on t2 must not re-fire gapless_advanced.
        assert!(!renderer.poll_state().await.unwrap().gapless_advanced);

        // Ending t2 via PLAYING -> TRANSITIONING -> STOPPED with RelTime reset to 00:00:00 must
        // still report track_finished = true.
        state.lock().unwrap().transport_state = "TRANSITIONING".into();
        assert!(!renderer.poll_state().await.unwrap().track_finished);
        {
            let mut g = state.lock().unwrap();
            g.transport_state = "STOPPED".into();
            g.rel_time = "00:00:00".into();
        }
        let snap_eof = renderer.poll_state().await.unwrap();
        assert!(snap_eof.track_finished);
        assert!(!snap_eof.gapless_advanced);

        srv.abort();
    }

    #[test]
    fn test_upnp_mpd_backed_lead_and_renamed_upmpdcli_detection() {
        let base_dev = |name: &str, mfr: Option<&str>, model: Option<&str>, url: &str| {
            DiscoveredDevice {
                id: "upnp:test".into(),
                name: name.into(),
                manufacturer: mfr.map(str::to_string),
                model: model.map(str::to_string),
                address: "192.168.1.50".into(),
                renderer_kind: RendererKind::UpnpAv,
                status: DeviceStatus::Online,
                capabilities: resonance_core::DeviceCapabilities::default(),
                discovery_method: "ssdp".into(),
                control_url: Some(url.into()),
                rendering_control_url: None,
                connection_manager_url: None,
                openhome_playlist_url: None,
                openhome_volume_url: None,
                openhome_time_url: None,
                last_error: None,
            }
        };

        let upmpd = base_dev(
            "Kitchen",
            Some("Jean-Francois Dockes"),
            Some("UpMpd"),
            "http://192.168.1.50:49153/ctl/AVTransport",
        );
        assert_eq!(
            UpnpAvRenderer::from_device(upmpd)
                .unwrap()
                .position_reporting_lead_ms(),
            900
        );

        let eversolo = base_dev(
            "Eversolo DMP-A6",
            Some("Eversolo"),
            Some("DMP-A6"),
            "http://192.168.1.61:58000/upnp/avtransport",
        );
        assert_eq!(
            UpnpAvRenderer::from_device(eversolo)
                .unwrap()
                .position_reporting_lead_ms(),
            450
        );
    }
}

