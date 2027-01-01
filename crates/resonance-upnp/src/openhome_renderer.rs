//! OpenHome Playlist, Volume, and Time renderer implementation.
//!
//! OpenHome is supported natively by audiophile streamers (Linn, Lumin, Eversolo, Volumio/upmpdcli)
//! and provides superior gapless queueing and renderer-side playlist reliability over plain UPnP AV.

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
use tracing::{info, warn};

use crate::soap::{
    build_didl_lite, build_soap_client, is_openhome_id_not_found_error, is_transient_soap_error,
    soap_action, soap_action_with_timeout,
};
use quick_xml::Reader;
use quick_xml::events::Event;
use std::time::Duration;

const OH_PLAYLIST: &str = "urn:av-openhome-org:service:Playlist:1";
const OH_PRODUCT: &str = "urn:av-openhome-org:service:Product:1";
const OH_VOLUME: &str = "urn:av-openhome-org:service:Volume:1";
const OH_TIME: &str = "urn:av-openhome-org:service:Time:1";

const POLL_SOAP_TIMEOUT: Duration = Duration::from_millis(2_500);
const PRODUCT_SOAP_TIMEOUT: Duration = Duration::from_secs(2);
const TRANSIENT_RETRY_DELAYS_MS: &[u64] = &[150, 350, 700];

pub struct OpenHomeRenderer {
    device: DiscoveredDevice,
    playlist_url: String,
    product_url: Option<String>,
    volume_url: Option<String>,
    time_url: Option<String>,
    client: Client,
    io_lock: tokio::sync::Mutex<()>,
    base_signal_path: tokio::sync::Mutex<Option<SignalPath>>,
    current_path: std::sync::RwLock<Option<SignalPath>>,
    current_playlist_id: tokio::sync::Mutex<Option<String>>,
    prepared_track: tokio::sync::Mutex<Option<(String, String)>>,
    preloaded_playlist_id: tokio::sync::Mutex<Option<String>>,
    preloaded_base_signal_path: tokio::sync::Mutex<Option<SignalPath>>,
    last_status: tokio::sync::Mutex<PlaybackStatus>,
    unity_volume: tokio::sync::Mutex<Option<u8>>,
}

fn apply_openhome_volume_to_signal_path(
    base: &SignalPath,
    volume: Option<u8>,
    muted: bool,
    unity: u8,
) -> SignalPath {
    let mut path = base.clone();
    if muted || volume.is_some_and(|v| v < unity) {
        path.software_volume_bypassed = false;
        let detail = if muted {
            "OpenHome Volume service muted".to_string()
        } else {
            format!(
                "OpenHome volume attenuated to {} (unity {unity})",
                volume.unwrap_or(0)
            )
        };
        path.stages.push(resonance_core::SignalPathStage {
            name: "OpenHome Volume".into(),
            detail,
            status: resonance_core::SignalStageStatus::NonBitPerfect,
        });
    }
    path.enforce_bit_perfect_invariants();
    path
}

fn parse_openhome_transport_state(value: Option<&str>) -> PlaybackStatus {
    match value.map(str::trim) {
        Some("Playing") => PlaybackStatus::Playing,
        Some("Paused") => PlaybackStatus::Paused,
        Some("Buffering") => PlaybackStatus::Buffering,
        _ => PlaybackStatus::Stopped,
    }
}

/// Derive a fallback OpenHome `Product:1` controlURL from a `Playlist:1` controlURL when
/// discovery did not cache an explicit Product service endpoint.
fn derive_sibling_product_url(playlist_url: &str) -> Option<String> {
    for (needle, replacement) in [
        ("service-Playlist-1", "service-Product-1"),
        ("service:Playlist:1", "service:Product:1"),
        ("ohplaylist", "ohproduct"),
        ("/Playlist/", "/Product/"),
        ("/playlist", "/product"),
    ] {
        if playlist_url.contains(needle) {
            let candidate = playlist_url.replacen(needle, replacement, 1);
            if candidate != playlist_url {
                return Some(candidate);
            }
        }
    }
    None
}

/// Parse OpenHome `Product:1` `SourceXml` and return the 0-based index of the `Playlist` source.
fn parse_openhome_playlist_source_index(source_xml: &str) -> Option<u32> {
    let mut reader = Reader::from_str(source_xml);
    reader.config_mut().trim_text(true);

    let mut in_source = false;
    let mut source_idx: u32 = 0;
    let mut current_tag = String::new();
    let mut cur_type: Option<String> = None;
    let mut cur_name: Option<String> = None;
    let mut name_fallback: Option<u32> = None;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let tag = String::from_utf8_lossy(e.local_name().as_ref()).to_string();
                if tag.eq_ignore_ascii_case("Source") {
                    in_source = true;
                    cur_type = None;
                    cur_name = None;
                }
                current_tag = tag;
            }
            Ok(Event::Text(e)) => {
                if in_source && let Ok(text) = e.unescape() {
                    let val = text.trim().to_string();
                    if current_tag.eq_ignore_ascii_case("Type") {
                        cur_type = Some(val);
                    } else if current_tag.eq_ignore_ascii_case("Name") {
                        cur_name = Some(val);
                    }
                }
            }
            Ok(Event::End(e)) => {
                let tag = String::from_utf8_lossy(e.local_name().as_ref()).to_string();
                if tag.eq_ignore_ascii_case("Source") && in_source {
                    if cur_type
                        .as_deref()
                        .is_some_and(|t| t.eq_ignore_ascii_case("Playlist"))
                    {
                        return Some(source_idx);
                    }
                    if name_fallback.is_none()
                        && cur_name
                            .as_deref()
                            .is_some_and(|n| n.eq_ignore_ascii_case("Playlist"))
                    {
                        name_fallback = Some(source_idx);
                    }
                    source_idx = source_idx.saturating_add(1);
                    in_source = false;
                }
                current_tag.clear();
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }

    name_fallback
}

impl OpenHomeRenderer {
    pub fn from_device(device: DiscoveredDevice) -> Result<Self> {
        let playlist_url = device.openhome_playlist_url.clone().ok_or_else(|| {
            ResonanceError::Protocol {
                protocol: "OpenHome".into(),
                message: format!(
                    "device '{}' is missing OpenHome Playlist controlURL",
                    device.name
                ),
            }
        })?;
        let product_url = crate::discovery::lookup_openhome_product_url(&playlist_url);

        Ok(Self {
            volume_url: device.openhome_volume_url.clone(),
            time_url: device.openhome_time_url.clone(),
            playlist_url,
            product_url,
            device,
            client: build_soap_client(),
            io_lock: tokio::sync::Mutex::new(()),
            base_signal_path: tokio::sync::Mutex::new(None),
            current_path: std::sync::RwLock::new(None),
            current_playlist_id: tokio::sync::Mutex::new(None),
            prepared_track: tokio::sync::Mutex::new(None),
            preloaded_playlist_id: tokio::sync::Mutex::new(None),
            preloaded_base_signal_path: tokio::sync::Mutex::new(None),
            last_status: tokio::sync::Mutex::new(PlaybackStatus::Stopped),
            unity_volume: tokio::sync::Mutex::new(None),
        })
    }

    #[cfg(test)]
    fn with_product_url(mut self, product_url: String) -> Self {
        self.product_url = Some(product_url);
        self
    }

    fn resolve_product_url(&self) -> Option<String> {
        self.product_url
            .clone()
            .or_else(|| crate::discovery::lookup_openhome_product_url(&self.playlist_url))
            .or_else(|| derive_sibling_product_url(&self.playlist_url))
    }

    /// Wake the OpenHome device from standby and switch its active `Product:1` source back to
    /// `Playlist` when a playlist action rejects with a transient 501/701 fault.
    async fn ensure_playlist_source(&self) {
        let Some(prod_url) = self.resolve_product_url() else {
            return;
        };
        if let Ok(standby) = soap_action_with_timeout(
            &self.client,
            &prod_url,
            OH_PRODUCT,
            "Standby",
            &[],
            PRODUCT_SOAP_TIMEOUT,
        )
        .await
            && matches!(
                standby.get("Value").map(|s| s.trim()),
                Some("1" | "true" | "True")
            )
        {
            let _ = soap_action_with_timeout(
                &self.client,
                &prod_url,
                OH_PRODUCT,
                "SetStandby",
                &[("Value", "0")],
                PRODUCT_SOAP_TIMEOUT,
            )
            .await;
        }

        let Ok(src_xml_resp) = soap_action_with_timeout(
            &self.client,
            &prod_url,
            OH_PRODUCT,
            "SourceXml",
            &[],
            PRODUCT_SOAP_TIMEOUT,
        )
        .await
        else {
            return;
        };
        let Some(playlist_idx) = src_xml_resp
            .get("Value")
            .and_then(|xml| parse_openhome_playlist_source_index(xml))
        else {
            return;
        };
        let current_idx = soap_action_with_timeout(
            &self.client,
            &prod_url,
            OH_PRODUCT,
            "SourceIndex",
            &[],
            PRODUCT_SOAP_TIMEOUT,
        )
        .await
        .ok()
        .and_then(|m| m.get("Value").and_then(|v| v.trim().parse::<u32>().ok()));

        if current_idx != Some(playlist_idx) {
            let idx_str = playlist_idx.to_string();
            if soap_action_with_timeout(
                &self.client,
                &prod_url,
                OH_PRODUCT,
                "SetSourceIndex",
                &[("Value", &idx_str)],
                PRODUCT_SOAP_TIMEOUT,
            )
            .await
            .is_ok()
            {
                info!(
                    renderer = %self.device.name,
                    source_index = playlist_idx,
                    "switched OpenHome Product source back to Playlist"
                );
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        }
    }

    async fn query_transport_state_quick(&self) -> Option<PlaybackStatus> {
        soap_action_with_timeout(
            &self.client,
            &self.playlist_url,
            OH_PLAYLIST,
            "TransportState",
            &[],
            POLL_SOAP_TIMEOUT,
        )
        .await
        .ok()
        .and_then(|resp| resp.get("Value").map(|v| parse_openhome_transport_state(Some(v))))
    }

    async fn query_current_id_quick(&self) -> Option<String> {
        soap_action_with_timeout(
            &self.client,
            &self.playlist_url,
            OH_PLAYLIST,
            "Id",
            &[],
            POLL_SOAP_TIMEOUT,
        )
        .await
        .ok()
        .and_then(|resp| {
            resp.get("Value")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty() && s != "0")
        })
    }

    async fn resolve_unity_volume(&self) -> u8 {
        if let Some(cached) = *self.unity_volume.lock().await {
            return cached;
        }
        let mut unity = 100u8;
        if let Some(ref v_url) = self.volume_url
            && let Ok(ch) = soap_action_with_timeout(
                &self.client,
                v_url,
                OH_VOLUME,
                "Characteristics",
                &[],
                POLL_SOAP_TIMEOUT,
            )
            .await
        {
            if let Some(u) = ch
                .get("VolumeUnity")
                .and_then(|s| s.parse::<u8>().ok())
                .filter(|&v| v > 0)
            {
                unity = u;
            } else if let Some(m) = ch
                .get("VolumeMax")
                .and_then(|s| s.parse::<u8>().ok())
                .filter(|&v| v > 0)
            {
                unity = m;
            }
        }
        *self.unity_volume.lock().await = Some(unity);
        unity
    }

    async fn query_volume_and_mute(&self) -> (Option<u8>, bool) {
        let mut hardware_volume = None;
        let mut muted = false;
        if let Some(ref v_url) = self.volume_url {
            if let Ok(v_resp) = soap_action_with_timeout(
                &self.client,
                v_url,
                OH_VOLUME,
                "Volume",
                &[],
                POLL_SOAP_TIMEOUT,
            )
            .await
                && let Some(v) = v_resp.get("Value").and_then(|s| s.parse::<u8>().ok())
            {
                hardware_volume = Some(v);
            }
            if let Ok(m_resp) = soap_action_with_timeout(
                &self.client,
                v_url,
                OH_VOLUME,
                "Mute",
                &[],
                POLL_SOAP_TIMEOUT,
            )
            .await
            {
                muted = matches!(m_resp.get("Value").map(|s| s.as_str()), Some("1" | "true"));
            }
        }
        (hardware_volume, muted)
    }

    async fn playlist_action_with_retry(
        &self,
        action: &str,
        args: &[(&str, &str)],
        delays_ms: &[u64],
    ) -> Result<std::collections::HashMap<String, String>> {
        let mut attempted_source_switch = false;
        let mut attempt = 0usize;
        loop {
            match soap_action(&self.client, &self.playlist_url, OH_PLAYLIST, action, args).await {
                Ok(resp) => return Ok(resp),
                Err(err) if is_transient_soap_error(&err) && attempt < delays_ms.len() => {
                    if !attempted_source_switch {
                        attempted_source_switch = true;
                        self.ensure_playlist_source().await;
                    }
                    let delay = delays_ms[attempt];
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                Err(err) => return Err(err),
            }
        }
    }

    async fn clear_playlist_resilient(&self) -> Result<()> {
        match soap_action(&self.client, &self.playlist_url, OH_PLAYLIST, "DeleteAll", &[]).await {
            Ok(_) => Ok(()),
            Err(first_err) if is_transient_soap_error(&first_err) => {
                self.ensure_playlist_source().await;
                let _ = soap_action(&self.client, &self.playlist_url, OH_PLAYLIST, "Stop", &[])
                    .await;
                for &delay in TRANSIENT_RETRY_DELAYS_MS {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    match soap_action(
                        &self.client,
                        &self.playlist_url,
                        OH_PLAYLIST,
                        "DeleteAll",
                        &[],
                    )
                    .await
                    {
                        Ok(_) => return Ok(()),
                        Err(retry_err) if is_transient_soap_error(&retry_err) => {
                            if delay == *TRANSIENT_RETRY_DELAYS_MS.last().unwrap_or(&delay) {
                                warn!(
                                    renderer = %self.device.name,
                                    error = %retry_err,
                                    "OpenHome DeleteAll returned transient error after retries; continuing with Insert and SeekId"
                                );
                                return Ok(());
                            }
                        }
                        Err(retry_err) => return Err(retry_err),
                    }
                }
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    async fn insert_track_with_retry(
        &self,
        after_id: &str,
        uri: &str,
        didl: &str,
    ) -> Result<Option<String>> {
        let resp = self
            .playlist_action_with_retry(
                "Insert",
                &[("AfterId", after_id), ("Uri", uri), ("Metadata", didl)],
                TRANSIENT_RETRY_DELAYS_MS,
            )
            .await?;
        let new_id = resp
            .get("NewId")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && s != "0");
        Ok(new_id)
    }

    async fn is_already_playing_track(&self, expected_id: Option<&str>) -> bool {
        let Some(status) = self.query_transport_state_quick().await else {
            return false;
        };
        if !matches!(status, PlaybackStatus::Playing | PlaybackStatus::Buffering) {
            return false;
        }
        let Some(exp) = expected_id else {
            return true;
        };
        match self.query_current_id_quick().await {
            Some(actual) => actual == exp,
            None => true,
        }
    }

    async fn seek_id_and_play_locked(&self, track_id: Option<String>) -> Result<()> {
        let mut active_id = track_id;

        if let Some(ref tid) = active_id {
            match self
                .playlist_action_with_retry("SeekId", &[("Value", tid)], TRANSIENT_RETRY_DELAYS_MS)
                .await
            {
                Ok(_) => {}
                Err(err) if is_openhome_id_not_found_error(&err) => {
                    // Track ID was evicted externally between prepare() and trigger_prepared_at();
                    // re-insert the prepared stream once and seek to the freshly assigned ID.
                    if let Some((uri, didl)) = self.prepared_track.lock().await.clone() {
                        warn!(
                            renderer = %self.device.name,
                            stale_id = %tid,
                            "OpenHome SeekId reported Id not found; re-inserting track"
                        );
                        self.clear_playlist_resilient().await?;
                        if let Some(fresh_id) =
                            self.insert_track_with_retry("0", &uri, &didl).await?
                        {
                            *self.current_playlist_id.lock().await = Some(fresh_id.clone());
                            self.playlist_action_with_retry(
                                "SeekId",
                                &[("Value", &fresh_id)],
                                TRANSIENT_RETRY_DELAYS_MS,
                            )
                            .await?;
                            active_id = Some(fresh_id);
                        } else {
                            return Err(err);
                        }
                    } else {
                        return Err(err);
                    }
                }
                Err(err) => return Err(err),
            }
        }

        let mut attempted_source_switch = false;
        let mut attempt = 0usize;
        loop {
            match soap_action(&self.client, &self.playlist_url, OH_PLAYLIST, "Play", &[]).await {
                Ok(_) => return Ok(()),
                Err(err) if is_transient_soap_error(&err) => {
                    // On upmpdcli/Volumio, `SeekId` already invokes `mpd_run_play_id`; if `Play`
                    // hits a transient 501 while MPD is already starting that exact track, treat
                    // playback start as succeeded instead of aborting with an error banner.
                    if active_id.is_some()
                        && self.is_already_playing_track(active_id.as_deref()).await
                    {
                        info!(
                            renderer = %self.device.name,
                            error = %err,
                            "OpenHome Play returned transient fault while SeekId already started track; continuing"
                        );
                        return Ok(());
                    }
                    if attempt >= TRANSIENT_RETRY_DELAYS_MS.len() {
                        return Err(err);
                    }
                    if !attempted_source_switch {
                        attempted_source_switch = true;
                        self.ensure_playlist_source().await;
                    }
                    let delay = TRANSIENT_RETRY_DELAYS_MS[attempt];
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    if let Some(ref tid) = active_id {
                        let _ = soap_action(
                            &self.client,
                            &self.playlist_url,
                            OH_PLAYLIST,
                            "SeekId",
                            &[("Value", tid)],
                        )
                        .await;
                    }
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
            "OpenHome",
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

        self.clear_playlist_resilient().await?;
        let new_id = self.insert_track_with_retry("0", uri, &didl).await?;

        // Keep `prepare()` silent: on upmpdcli/Linn renderers `SeekId` starts playback
        // immediately, so store `NewId` and invoke `SeekId` + `Play` only at `trigger_prepared_at`.
        *self.current_playlist_id.lock().await = new_id;
        *self.prepared_track.lock().await = Some((uri.to_string(), didl));
        *self.preloaded_playlist_id.lock().await = None;
        *self.preloaded_base_signal_path.lock().await = None;
        *self.last_status.lock().await = PlaybackStatus::Paused;

        let unity = self.resolve_unity_volume().await;
        let (vol, muted) = self.query_volume_and_mute().await;
        let verified_path = apply_openhome_volume_to_signal_path(&base_path, vol, muted, unity);
        *self.base_signal_path.lock().await = Some(base_path);
        *self.current_path.write().unwrap_or_else(|e| e.into_inner()) = Some(verified_path.clone());

        info!(
            renderer = %self.device.name,
            track = %stream.track.title,
            uri = %uri,
            verdict = ?verified_path.verdict,
            "prepared stream on OpenHome renderer"
        );

        Ok(verified_path)
    }

    async fn trigger_locked(&self) -> Result<()> {
        let track_id = self.current_playlist_id.lock().await.clone();
        self.seek_id_and_play_locked(track_id).await?;
        // Wait for `poll_state` to confirm `Playing` before arming the `Playing -> Stopped`
        // end-of-track edge so cold-start `Stopped` polls cannot burn the EOF detector.
        *self.last_status.lock().await = PlaybackStatus::Buffering;
        Ok(())
    }
}

#[async_trait]
impl Renderer for OpenHomeRenderer {
    fn id(&self) -> &str {
        &self.device.id
    }

    fn name(&self) -> &str {
        &self.device.name
    }

    fn kind(&self) -> RendererKind {
        RendererKind::OpenHome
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
        self.trigger_locked().await?;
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
        self.trigger_locked().await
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
            "OpenHome",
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
        let after_id = self
            .current_playlist_id
            .lock()
            .await
            .clone()
            .unwrap_or_else(|| "0".to_string());

        let resp = match self
            .playlist_action_with_retry(
                "Insert",
                &[("AfterId", after_id.as_str()), ("Uri", uri), ("Metadata", &didl)],
                &[150, 350],
            )
            .await
        {
            Ok(resp) => resp,
            Err(err) if is_openhome_id_not_found_error(&err) => {
                let refreshed_after = self
                    .query_current_id_quick()
                    .await
                    .unwrap_or_else(|| "0".to_string());
                if refreshed_after != "0" {
                    *self.current_playlist_id.lock().await = Some(refreshed_after.clone());
                }
                self.playlist_action_with_retry(
                    "Insert",
                    &[
                        ("AfterId", refreshed_after.as_str()),
                        ("Uri", uri),
                        ("Metadata", &didl),
                    ],
                    &[150],
                )
                .await?
            }
            Err(err) => return Err(err),
        };

        if let Some(new_id) = resp
            .get("NewId")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && s != "0")
        {
            *self.preloaded_playlist_id.lock().await = Some(new_id);
            *self.preloaded_base_signal_path.lock().await = Some(base_path);
            Ok(())
        } else {
            Err(ResonanceError::Protocol {
                protocol: "OpenHome".into(),
                message: "OpenHome preload Insert did not return a valid NewId".into(),
            })
        }
    }

    async fn pause(&self) -> Result<()> {
        let _io = self.io_lock.lock().await;
        match self
            .playlist_action_with_retry("Pause", &[], &[150, 350])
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
        match self
            .playlist_action_with_retry("Play", &[], &[150, 350])
            .await
        {
            Ok(_) => {
                *self.last_status.lock().await = PlaybackStatus::Buffering;
                Ok(())
            }
            Err(err) if is_transient_soap_error(&err) => {
                if let Some(track_id) = self.current_playlist_id.lock().await.clone() {
                    self.seek_id_and_play_locked(Some(track_id)).await?;
                    *self.last_status.lock().await = PlaybackStatus::Buffering;
                    return Ok(());
                }
                Err(err)
            }
            Err(err) => Err(err),
        }
    }

    async fn stop(&self) -> Result<()> {
        let _io = self.io_lock.lock().await;
        *self.last_status.lock().await = PlaybackStatus::Stopped;
        *self.preloaded_playlist_id.lock().await = None;
        *self.preloaded_base_signal_path.lock().await = None;
        match self
            .playlist_action_with_retry("Stop", &[], &[150, 350])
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
        let secs = ((position_ms.saturating_add(500)) / 1000).to_string();
        self.playlist_action_with_retry(
            "SeekSecondAbsolute",
            &[("Value", &secs)],
            &[150, 350, 600],
        )
        .await?;
        Ok(())
    }

    async fn set_volume(&self, volume: u8) -> Result<()> {
        let _io = self.io_lock.lock().await;
        let url = self.volume_url.as_deref().ok_or_else(|| {
            ResonanceError::Protocol {
                protocol: "OpenHome".into(),
                message: "OpenHome device does not expose hardware Volume service (fixed output)".into(),
            }
        })?;
        let clamped = volume.min(100);
        let v = clamped.to_string();
        if let Err(err) =
            soap_action(&self.client, url, OH_VOLUME, "SetVolume", &[("Value", &v)]).await
        {
            if is_transient_soap_error(&err) {
                tokio::time::sleep(Duration::from_millis(150)).await;
                soap_action(&self.client, url, OH_VOLUME, "SetVolume", &[("Value", &v)]).await?;
            } else {
                return Err(err);
            }
        }
        let unity = self.resolve_unity_volume().await;
        let (_, muted) = self.query_volume_and_mute().await;
        if let Some(base) = self.base_signal_path.lock().await.clone() {
            *self.current_path.write().unwrap_or_else(|e| e.into_inner()) = Some(
                apply_openhome_volume_to_signal_path(&base, Some(clamped), muted, unity),
            );
        }
        Ok(())
    }

    async fn set_mute(&self, muted: bool) -> Result<()> {
        let _io = self.io_lock.lock().await;
        let url = self.volume_url.as_deref().ok_or_else(|| {
            ResonanceError::Protocol {
                protocol: "OpenHome".into(),
                message: "OpenHome device does not expose Volume mute".into(),
            }
        })?;
        let val = if muted { "1" } else { "0" };
        if let Err(err) =
            soap_action(&self.client, url, OH_VOLUME, "SetMute", &[("Value", val)]).await
        {
            if is_transient_soap_error(&err) {
                tokio::time::sleep(Duration::from_millis(150)).await;
                soap_action(&self.client, url, OH_VOLUME, "SetMute", &[("Value", val)]).await?;
            } else {
                return Err(err);
            }
        }
        let unity = self.resolve_unity_volume().await;
        let (vol, _) = self.query_volume_and_mute().await;
        if let Some(base) = self.base_signal_path.lock().await.clone() {
            *self.current_path.write().unwrap_or_else(|e| e.into_inner()) =
                Some(apply_openhome_volume_to_signal_path(&base, vol, muted, unity));
        }
        Ok(())
    }

    fn position_reporting_lead_ms(&self) -> u32 {
        if is_mpd_backed_openhome(&self.device) {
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
        if let Some(ref t_url) = self.time_url {
            let t0 = std::time::Instant::now();
            if let Ok(t_resp) = soap_action_with_timeout(
                &self.client,
                t_url,
                OH_TIME,
                "Time",
                &[],
                POLL_SOAP_TIMEOUT,
            )
            .await
            {
                let elapsed = t0.elapsed();
                if let Some(secs) = t_resp.get("Seconds").and_then(|s| s.parse::<u64>().ok()) {
                    // Query TransportState after timing `OH_TIME:Time` so `sampled_at` brackets only
                    // the clock call while still distinguishing Playing from Paused/Buffering/Stopped.
                    let state_resp = soap_action_with_timeout(
                        &self.client,
                        &self.playlist_url,
                        OH_PLAYLIST,
                        "TransportState",
                        &[],
                        POLL_SOAP_TIMEOUT,
                    )
                    .await?;
                    let status =
                        parse_openhome_transport_state(state_resp.get("Value").map(String::as_str));
                    return Ok(resonance_protocol::RendererClockSample {
                        status,
                        position_ms: secs.saturating_mul(1_000),
                        output_buffer_delay_ms: lead_ms,
                        sampled_at: t0 + elapsed / 2,
                        rtt_ms: elapsed.as_millis().min(5_000) as u32,
                    });
                }
            }
        }

        let t0 = std::time::Instant::now();
        let state_resp = soap_action_with_timeout(
            &self.client,
            &self.playlist_url,
            OH_PLAYLIST,
            "TransportState",
            &[],
            POLL_SOAP_TIMEOUT,
        )
        .await?;
        let elapsed = t0.elapsed();
        let status = parse_openhome_transport_state(state_resp.get("Value").map(String::as_str));
        if status == PlaybackStatus::Playing {
            return Err(ResonanceError::Protocol {
                protocol: "OpenHome".into(),
                message: "OpenHome Time service unavailable while playing".into(),
            });
        }
        Ok(resonance_protocol::RendererClockSample {
            status,
            position_ms: 0,
            output_buffer_delay_ms: lead_ms,
            sampled_at: t0 + elapsed / 2,
            rtt_ms: elapsed.as_millis().min(5_000) as u32,
        })
    }

    async fn poll_state(&self) -> Result<RendererTransportSnapshot> {
        let _io = self.io_lock.lock().await;
        let state_resp = soap_action_with_timeout(
            &self.client,
            &self.playlist_url,
            OH_PLAYLIST,
            "TransportState",
            &[],
            POLL_SOAP_TIMEOUT,
        )
        .await?;

        let status = parse_openhome_transport_state(state_resp.get("Value").map(String::as_str));

        let mut gapless_advanced = false;
        let preloaded_id = self.preloaded_playlist_id.lock().await.clone();
        if status != PlaybackStatus::Stopped
            && let Some(expected_next_id) = preloaded_id
            && let Ok(id_resp) = soap_action_with_timeout(
                &self.client,
                &self.playlist_url,
                OH_PLAYLIST,
                "Id",
                &[],
                POLL_SOAP_TIMEOUT,
            )
            .await
            && id_resp
                .get("Value")
                .is_some_and(|v| v.trim() == expected_next_id)
        {
            let mut pre_guard = self.preloaded_playlist_id.lock().await;
            if pre_guard.as_deref() == Some(expected_next_id.as_str()) {
                *pre_guard = None;
                *self.current_playlist_id.lock().await = Some(expected_next_id);
                if let Some(next_base) = self.preloaded_base_signal_path.lock().await.take() {
                    *self.base_signal_path.lock().await = Some(next_base);
                }
                gapless_advanced = true;
            }
        }

        let mut position_ms = 0;
        let mut duration_ms = 0;
        let mut clock_sample = None;
        if let Some(ref t_url) = self.time_url {
            let t0 = std::time::Instant::now();
            if let Ok(t_resp) = soap_action_with_timeout(
                &self.client,
                t_url,
                OH_TIME,
                "Time",
                &[],
                POLL_SOAP_TIMEOUT,
            )
            .await
            {
                let elapsed = t0.elapsed();
                if let Some(secs) = t_resp.get("Seconds").and_then(|s| s.parse::<u64>().ok()) {
                    position_ms = secs.saturating_mul(1_000);
                    clock_sample = Some(resonance_protocol::RendererClockSample {
                        status,
                        position_ms,
                        output_buffer_delay_ms: self.position_reporting_lead_ms(),
                        sampled_at: t0 + elapsed / 2,
                        rtt_ms: elapsed.as_millis().min(5_000) as u32,
                    });
                }
                if let Some(dur) = t_resp.get("Duration").and_then(|s| s.parse::<u64>().ok()) {
                    duration_ms = dur.saturating_mul(1_000);
                }
            }
        }
        let position_unavailable =
            status == PlaybackStatus::Playing && self.time_url.is_some() && clock_sample.is_none();

        let unity = self.resolve_unity_volume().await;
        let (hardware_volume, muted) = self.query_volume_and_mute().await;
        if let Some(base) = self.base_signal_path.lock().await.clone() {
            *self.current_path.write().unwrap_or_else(|e| e.into_inner()) =
                Some(apply_openhome_volume_to_signal_path(
                    &base,
                    hardware_volume,
                    muted,
                    unity,
                ));
        }

        let mut prev = self.last_status.lock().await;
        let track_finished = !gapless_advanced
            && *prev == PlaybackStatus::Playing
            && status == PlaybackStatus::Stopped;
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

fn is_mpd_backed_openhome(device: &DiscoveredDevice) -> bool {
    let haystack = [
        Some(device.name.as_str()),
        device.manufacturer.as_deref(),
        device.model.as_deref(),
        Some(device.discovery_method.as_str()),
        device.openhome_playlist_url.as_deref(),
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
    use axum::{Router, extract::State, http::HeaderMap, routing::{get, post}};
    use resonance_core::{AudioCodec, Track};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct MockStreamerState {
        last_action: Mutex<Vec<String>>,
        last_uri: Mutex<Option<String>>,
        playing: Mutex<bool>,
    }

    #[tokio::test]
    async fn test_simulated_volumio_upnp_and_openhome_end_to_end() {
        let state = Arc::new(MockStreamerState::default());

        let app = Router::new()
            .route(
                "/description.xml",
                get(|| async {
                    r#"<?xml version="1.0"?>
                    <root xmlns="urn:schemas-upnp-org:device-1-0">
                      <device>
                        <UDN>uuid:eversolo-dmp-a6-test</UDN>
                        <friendlyName>Eversolo DMP-A6 Living Room</friendlyName>
                        <manufacturer>Eversolo</manufacturer>
                        <modelName>DMP-A6</modelName>
                        <serviceList>
                          <service>
                            <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
                            <controlURL>/upnp/avtransport</controlURL>
                          </service>
                          <service>
                            <serviceType>urn:schemas-upnp-org:service:ConnectionManager:1</serviceType>
                            <controlURL>/upnp/connmgr</controlURL>
                          </service>
                          <service>
                            <serviceType>urn:av-openhome-org:service:Playlist:1</serviceType>
                            <controlURL>/oh/playlist</controlURL>
                          </service>
                          <service>
                            <serviceType>urn:av-openhome-org:service:Volume:1</serviceType>
                            <controlURL>/oh/volume</controlURL>
                          </service>
                        </serviceList>
                      </device>
                    </root>"#
                }),
            )
            .route(
                "/upnp/connmgr",
                post(|| async {
                    r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>
                       <u:GetProtocolInfoResponse xmlns:u="urn:schemas-upnp-org:service:ConnectionManager:1">
                         <Source></Source>
                         <Sink>http-get:*:audio/flac:*,http-get:*:audio/wav:*,http-get:*:audio/aiff:*</Sink>
                       </u:GetProtocolInfoResponse></s:Body></s:Envelope>"#
                }),
            )
            .route(
                "/oh/playlist",
                post(|State(st): State<Arc<MockStreamerState>>, headers: HeaderMap, body: String| async move {
                    let action = headers
                        .get("soapaction")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    st.last_action.lock().unwrap().push(action.clone());
                    if action.contains("Insert") {
                        *st.last_uri.lock().unwrap() = Some(body);
                        return r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:InsertResponse xmlns:u="urn:av-openhome-org:service:Playlist:1"><NewId>1</NewId></u:InsertResponse></s:Body></s:Envelope>"#.to_string();
                    }
                    if action.contains("Play") {
                        *st.playing.lock().unwrap() = true;
                    }
                    if action.contains("TransportState") {
                        let ts = if *st.playing.lock().unwrap() { "Playing" } else { "Stopped" };
                        return format!(r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:TransportStateResponse xmlns:u="urn:av-openhome-org:service:Playlist:1"><Value>{ts}</Value></u:TransportStateResponse></s:Body></s:Envelope>"#);
                    }
                    r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><ok/></s:Body></s:Envelope>"#.to_string()
                }),
            )
            .with_state(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = Client::new();
        let desc_url = format!("http://{addr}/description.xml");
        let device = crate::discovery::inspect_device_description_url(&client, &desc_url, "manual")
            .await
            .unwrap()
            .expect("should parse OpenHome + UPnP renderer");

        assert_eq!(device.name, "Eversolo DMP-A6 Living Room");
        assert_eq!(device.renderer_kind, RendererKind::OpenHome);
        assert!(device.capabilities.supports_codec(AudioCodec::Flac));
        assert!(device.capabilities.supports_codec(AudioCodec::Wav));

        let renderer = OpenHomeRenderer::from_device(device).unwrap();
        let track = Track {
            id: "tr-1".into(),
            album_id: None,
            album_title: Some("Kind of Blue".into()),
            artist_id: None,
            artist_name: Some("Miles Davis".into()),
            title: "So What".into(),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 562_000,
            composer: None,
            genre: Some("Jazz".into()),
            year: Some(1959),
            codec: AudioCodec::Flac,
            sample_rate: 192_000,
            bit_depth: 24,
            channels: 2,
            file_path: "/music/01.flac".into(),
            file_size_bytes: 150_000_000,
            artwork_id: None,
            created_at: 0,
        };
        let stream = PlayableStream {
            track,
            raw_stream_url: "http://192.168.1.5:8765/stream/track/tr-1.flac".into(),
            lossless_wav_url: "http://192.168.1.5:8765/stream/track/tr-1/lossless.wav".into(),
            artwork_url: None,
        };

        let signal_path = renderer
            .load_and_play(&stream, &BitPerfectPolicy::default())
            .await
            .unwrap();
        assert!(signal_path.verdict.is_bit_perfect());

        let snap = renderer.poll_state().await.unwrap();
        assert_eq!(snap.status, PlaybackStatus::Playing);
        assert!(
            state
                .last_uri
                .lock()
                .unwrap()
                .as_deref()
                .unwrap()
                .contains("/stream/track/tr-1.flac")
        );
    }

    #[tokio::test]
    async fn test_openhome_recovers_from_volumio_deleteall_501_and_formats_soap_faults_cleanly() {
        use axum::http::StatusCode;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let delete_calls = Arc::new(AtomicUsize::new(0));
        let play_calls = Arc::new(AtomicUsize::new(0));
        let dc = Arc::clone(&delete_calls);
        let pc = Arc::clone(&play_calls);

        let soap_501 = r#"<?xml version="1.0"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
<s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail>
<UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode>501</errorCode><errorDescription>Action Failed</errorDescription></UPnPError>
</detail></s:Fault></s:Body></s:Envelope>"#;

        let soap_402 = r#"<?xml version="1.0"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
<s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail>
<UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode>402</errorCode><errorDescription>Invalid Args</errorDescription></UPnPError>
</detail></s:Fault></s:Body></s:Envelope>"#;

        let app = Router::new()
            .route(
                "/oh/playlist",
                post(move |headers: HeaderMap| {
                    let dc = Arc::clone(&dc);
                    let pc = Arc::clone(&pc);
                    async move {
                        let action = headers
                            .get("soapaction")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if action.contains("DeleteAll") {
                            let n = dc.fetch_add(1, Ordering::SeqCst);
                            // Simulate Volumio/upmpdcli rejecting cold DeleteAll with 501 Action Failed
                            if n < 2 {
                                return (StatusCode::INTERNAL_SERVER_ERROR, soap_501.to_string());
                            }
                        }
                        if action.contains("Insert") {
                            return (
                                StatusCode::OK,
                                r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:InsertResponse xmlns:u="urn:av-openhome-org:service:Playlist:1"><NewId>42</NewId></u:InsertResponse></s:Body></s:Envelope>"#.to_string(),
                            );
                        }
                        if action.contains("#Play\"") {
                            let n = pc.fetch_add(1, Ordering::SeqCst);
                            if n == 0 {
                                // First Play also returns transient 501 while waking input
                                return (StatusCode::INTERNAL_SERVER_ERROR, soap_501.to_string());
                            }
                        }
                        (
                            StatusCode::OK,
                            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><ok/></s:Body></s:Envelope>"#.to_string(),
                        )
                    }
                }),
            )
            .route(
                "/oh/permanent-err",
                post(move || async move { (StatusCode::INTERNAL_SERVER_ERROR, soap_402.to_string()) }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let device = DiscoveredDevice {
            id: "volumio-test".into(),
            name: "Volumio Living Room".into(),
            manufacturer: Some("Volumio".into()),
            model: Some("Volumio".into()),
            address: addr.ip().to_string(),
            renderer_kind: RendererKind::OpenHome,
            status: resonance_core::DeviceStatus::Online,
            capabilities: DeviceCapabilities {
                supported_codecs: vec![AudioCodec::Flac, AudioCodec::Wav],
                native_sample_rates: Vec::new(),
                native_bit_depths: vec![16, 24],
                max_sample_rate: Some(192_000),
                max_bit_depth: Some(24),
                supports_gapless: true,
                supports_seek: true,
                supports_hardware_volume: false,
                exclusive_hardware_path: true,
                protocol_info: Vec::new(),
            },
            discovery_method: "manual".into(),
            control_url: None,
            rendering_control_url: None,
            connection_manager_url: None,
            openhome_playlist_url: Some(format!("http://{addr}/oh/playlist")),
            openhome_volume_url: None,
            openhome_time_url: None,
            last_error: None,
        };

        let renderer = OpenHomeRenderer::from_device(device).unwrap();
        let track = Track {
            id: "tr-volumio".into(),
            album_id: None,
            album_title: Some("Test Album".into()),
            artist_id: None,
            artist_name: Some("Test Artist".into()),
            title: "First Press Track".into(),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 240_000,
            composer: None,
            genre: None,
            year: Some(2024),
            codec: AudioCodec::Flac,
            sample_rate: 44_100,
            bit_depth: 16,
            channels: 2,
            file_path: "/music/test.flac".into(),
            file_size_bytes: 20_000_000,
            artwork_id: None,
            created_at: 0,
        };
        let stream = PlayableStream {
            track,
            raw_stream_url: "http://127.0.0.1:8765/stream/track/tr-volumio.flac".into(),
            lossless_wav_url: "http://127.0.0.1:8765/stream/track/tr-volumio/lossless.wav".into(),
            artwork_url: None,
        };

        // First press must recover transparently without returning a 501 SOAP error
        let sig = renderer
            .load_and_play(&stream, &BitPerfectPolicy::default())
            .await
            .expect("first-press OpenHome playback should recover from cold 501 faults");
        assert!(sig.verdict.is_bit_perfect());
        assert_eq!(delete_calls.load(Ordering::SeqCst), 3);
        assert_eq!(play_calls.load(Ordering::SeqCst), 2);

        // Non-transient SOAP faults must return clean parsed errors with zero raw XML
        let err = soap_action(
            &Client::new(),
            &format!("http://{addr}/oh/permanent-err"),
            OH_PLAYLIST,
            "DeleteAll",
            &[],
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("DeleteAll failed (402: Invalid Args)"), "got: {msg}");
        assert!(!msg.contains("<?xml"));
        assert!(!msg.contains("<s:Envelope"));

        srv.abort();
    }

    #[tokio::test]
    async fn test_openhome_gapless_advance_detection_and_playing_to_stopped_eof() {
        use axum::http::StatusCode;
        use std::sync::atomic::{AtomicU32, Ordering};

        struct GaplessOhState {
            next_id: AtomicU32,
            active_id: Mutex<String>,
            transport_state: Mutex<String>,
            seconds: AtomicU32,
            after_ids: Mutex<Vec<String>>,
        }

        let st = Arc::new(GaplessOhState {
            next_id: AtomicU32::new(10),
            active_id: Mutex::new("0".into()),
            transport_state: Mutex::new("Stopped".into()),
            seconds: AtomicU32::new(0),
            after_ids: Mutex::new(Vec::new()),
        });

        let st_p = Arc::clone(&st);
        let st_t = Arc::clone(&st);
        let app = Router::new()
            .route(
                "/oh/playlist",
                post(move |headers: HeaderMap, body: String| {
                    let st = Arc::clone(&st_p);
                    async move {
                        let action = headers
                            .get("soapaction")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if action.contains("#Insert\"") {
                            let after = crate::soap::extract_xml_leaf_values(&body)
                                .get("AfterId")
                                .cloned()
                                .unwrap_or_default();
                            st.after_ids.lock().unwrap().push(after);
                            let id = st.next_id.fetch_add(1, Ordering::SeqCst);
                            return (
                                StatusCode::OK,
                                format!(
                                    r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:InsertResponse xmlns:u="{OH_PLAYLIST}"><NewId>{id}</NewId></u:InsertResponse></s:Body></s:Envelope>"#
                                ),
                            );
                        }
                        if action.contains("#SeekId\"")
                            && let Some(id) = crate::soap::extract_xml_leaf_values(&body)
                                .get("Value")
                                .cloned()
                        {
                            *st.active_id.lock().unwrap() = id;
                        }
                        if action.contains("#Play\"") {
                            *st.transport_state.lock().unwrap() = "Playing".into();
                        }
                        if action.contains("#Id\"") {
                            let id = st.active_id.lock().unwrap().clone();
                            return (
                                StatusCode::OK,
                                format!(
                                    r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:IdResponse xmlns:u="{OH_PLAYLIST}"><Value>{id}</Value></u:IdResponse></s:Body></s:Envelope>"#
                                ),
                            );
                        }
                        if action.contains("#TransportState\"") {
                            let ts = st.transport_state.lock().unwrap().clone();
                            return (
                                StatusCode::OK,
                                format!(
                                    r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:TransportStateResponse xmlns:u="{OH_PLAYLIST}"><Value>{ts}</Value></u:TransportStateResponse></s:Body></s:Envelope>"#
                                ),
                            );
                        }
                        (
                            StatusCode::OK,
                            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><ok/></s:Body></s:Envelope>"#.to_string(),
                        )
                    }
                }),
            )
            .route(
                "/oh/time",
                post(move || {
                    let st = Arc::clone(&st_t);
                    async move {
                        let secs = st.seconds.load(Ordering::SeqCst);
                        (
                            StatusCode::OK,
                            format!(
                                r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:TimeResponse xmlns:u="{OH_TIME}"><Duration>180</Duration><Seconds>{secs}</Seconds></u:TimeResponse></s:Body></s:Envelope>"#
                            ),
                        )
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let device = DiscoveredDevice {
            id: "oh-gapless-test".into(),
            name: "Volumio OpenHome".into(),
            manufacturer: Some("Volumio".into()),
            model: Some("Primo".into()),
            address: addr.ip().to_string(),
            renderer_kind: RendererKind::OpenHome,
            status: resonance_core::DeviceStatus::Online,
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
                protocol_info: Vec::new(),
            },
            discovery_method: "ssdp".into(),
            control_url: None,
            rendering_control_url: None,
            connection_manager_url: None,
            openhome_playlist_url: Some(format!("http://{addr}/oh/playlist")),
            openhome_volume_url: None,
            openhome_time_url: Some(format!("http://{addr}/oh/time")),
            last_error: None,
        };
        let renderer = OpenHomeRenderer::from_device(device).unwrap();
        let make_stream = |id: &str, title: &str, sr: u32, bits: u8| PlayableStream {
            track: Track {
                id: id.into(),
                album_id: Some("alb".into()),
                album_title: Some("Album".into()),
                artist_id: Some("art".into()),
                artist_name: Some("Artist".into()),
                title: title.into(),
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
                file_size_bytes: 10_000_000,
                artwork_id: None,
                created_at: 0,
            },
            raw_stream_url: format!("http://127.0.0.1:8765/stream/track/{id}.flac"),
            lossless_wav_url: format!("http://127.0.0.1:8765/stream/track/{id}/lossless.wav"),
            artwork_url: None,
        };

        let policy = BitPerfectPolicy::default();
        renderer
            .load_and_play(&make_stream("t1", "Track 1", 44_100, 16), &policy)
            .await
            .unwrap();
        renderer
            .preload_next(&make_stream("t2", "Track 2", 96_000, 24), &policy)
            .await
            .unwrap();
        assert_eq!(st.after_ids.lock().unwrap().as_slice(), &["0", "10"]);

        // Poll on Track 1 (ID 10).
        st.seconds.store(5, Ordering::SeqCst);
        let snap1 = renderer.poll_state().await.unwrap();
        assert!(!snap1.gapless_advanced);
        assert!(!snap1.track_finished);
        assert_eq!(renderer.current_signal_path().unwrap().output_format.sample_rate, 44_100);

        // A transient startup Stopped poll must NOT wipe the preloaded Track 2 ID.
        *st.transport_state.lock().unwrap() = "Stopped".into();
        let _ = renderer.poll_state().await.unwrap();
        *st.transport_state.lock().unwrap() = "Playing".into();
        let snap_resumed = renderer.poll_state().await.unwrap();
        assert!(!snap_resumed.gapless_advanced);

        // OpenHome advances gaplessly to ID 11 (Track 2, 96 kHz / 24-bit).
        *st.active_id.lock().unwrap() = "11".into();
        st.seconds.store(1, Ordering::SeqCst);
        let snap2 = renderer.poll_state().await.unwrap();
        assert!(snap2.gapless_advanced);
        assert!(!snap2.track_finished);
        assert_eq!(snap2.position_ms, 1_000);
        assert_eq!(renderer.current_signal_path().unwrap().output_format.sample_rate, 96_000);

        // One-shot: subsequent poll on ID 11 must not re-fire gapless_advanced.
        let snap2_repeat = renderer.poll_state().await.unwrap();
        assert!(!snap2_repeat.gapless_advanced);

        // End of Track 2 via Playing -> Buffering -> Stopped must emit track_finished = true.
        *st.transport_state.lock().unwrap() = "Buffering".into();
        let snap_buf = renderer.poll_state().await.unwrap();
        assert!(!snap_buf.track_finished);
        *st.transport_state.lock().unwrap() = "Stopped".into();
        let snap_eof = renderer.poll_state().await.unwrap();
        assert!(snap_eof.track_finished);
        assert!(!snap_eof.gapless_advanced);

        srv.abort();
    }

    #[tokio::test]
    async fn test_openhome_product_source_switch_seekid_retry_play_already_started_and_transport_recovery()
    {
        use axum::http::StatusCode;
        use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

        struct RecoveryState {
            standby: AtomicBool,
            source_index: AtomicU32,
            next_id: AtomicU32,
            active_id: Mutex<String>,
            transport_state: Mutex<String>,
            seek_id_501_remaining: AtomicUsize,
            seek_id_800_once: AtomicBool,
            fail_play_501_always: AtomicBool,
            pause_501_remaining: AtomicUsize,
            seek_sec_501_remaining: AtomicUsize,
            stop_501_always_while_stopped: AtomicBool,
            preload_800_once: AtomicBool,
            set_standby_calls: AtomicUsize,
            set_source_calls: AtomicUsize,
            seek_id_calls: AtomicUsize,
        }

        let st = Arc::new(RecoveryState {
            standby: AtomicBool::new(true),
            source_index: AtomicU32::new(0), // 0 = Receiver, 1 = Playlist
            next_id: AtomicU32::new(20),
            active_id: Mutex::new("0".into()),
            transport_state: Mutex::new("Stopped".into()),
            seek_id_501_remaining: AtomicUsize::new(2),
            seek_id_800_once: AtomicBool::new(false),
            fail_play_501_always: AtomicBool::new(true),
            pause_501_remaining: AtomicUsize::new(1),
            seek_sec_501_remaining: AtomicUsize::new(1),
            stop_501_always_while_stopped: AtomicBool::new(true),
            preload_800_once: AtomicBool::new(true),
            set_standby_calls: AtomicUsize::new(0),
            set_source_calls: AtomicUsize::new(0),
            seek_id_calls: AtomicUsize::new(0),
        });

        let soap_501 = r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail><UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode>501</errorCode><errorDescription>Action Failed</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>"#;
        let soap_800 = r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail><UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode>800</errorCode><errorDescription>Id not found</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>"#;

        let st_pl = Arc::clone(&st);
        let st_pr = Arc::clone(&st);
        let app = Router::new()
            .route(
                "/oh/product",
                post(move |headers: HeaderMap, body: String| {
                    let st = Arc::clone(&st_pr);
                    async move {
                        let action = headers
                            .get("soapaction")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if action.contains("#Standby\"") {
                            let v = if st.standby.load(Ordering::SeqCst) { "1" } else { "0" };
                            return (
                                StatusCode::OK,
                                format!(r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:StandbyResponse xmlns:u="{OH_PRODUCT}"><Value>{v}</Value></u:StandbyResponse></s:Body></s:Envelope>"#),
                            );
                        }
                        if action.contains("#SetStandby\"") {
                            st.standby.store(false, Ordering::SeqCst);
                            st.set_standby_calls.fetch_add(1, Ordering::SeqCst);
                        }
                        if action.contains("#SourceXml\"") {
                            let inner = crate::soap::xml_escape(
                                "<SourceList><Source><Name>AirPlay</Name><Type>Receiver</Type><Visible>true</Visible></Source><Source><Name>Playlist</Name><Type>Playlist</Type><Visible>true</Visible></Source></SourceList>",
                            );
                            return (
                                StatusCode::OK,
                                format!(r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:SourceXmlResponse xmlns:u="{OH_PRODUCT}"><Value>{inner}</Value></u:SourceXmlResponse></s:Body></s:Envelope>"#),
                            );
                        }
                        if action.contains("#SourceIndex\"") {
                            let idx = st.source_index.load(Ordering::SeqCst);
                            return (
                                StatusCode::OK,
                                format!(r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:SourceIndexResponse xmlns:u="{OH_PRODUCT}"><Value>{idx}</Value></u:SourceIndexResponse></s:Body></s:Envelope>"#),
                            );
                        }
                        if action.contains("#SetSourceIndex\"")
                            && let Some(val) = crate::soap::extract_xml_leaf_values(&body)
                                .get("Value")
                                .and_then(|s| s.parse::<u32>().ok())
                        {
                            st.source_index.store(val, Ordering::SeqCst);
                            st.set_source_calls.fetch_add(1, Ordering::SeqCst);
                        }
                        (
                            StatusCode::OK,
                            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><ok/></s:Body></s:Envelope>"#.to_string(),
                        )
                    }
                }),
            )
            .route(
                "/oh/playlist",
                post(move |headers: HeaderMap, body: String| {
                    let st = Arc::clone(&st_pl);
                    async move {
                        let action = headers
                            .get("soapaction")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if action.contains("#DeleteAll\"") {
                            // Reject until Product:1 wakes from Standby and switches to Playlist (index 1).
                            if st.standby.load(Ordering::SeqCst)
                                || st.source_index.load(Ordering::SeqCst) != 1
                            {
                                return (StatusCode::INTERNAL_SERVER_ERROR, soap_501.to_string());
                            }
                        }
                        if action.contains("#Insert\"") {
                            let after = crate::soap::extract_xml_leaf_values(&body)
                                .get("AfterId")
                                .cloned()
                                .unwrap_or_default();
                            if after != "0" && st.preload_800_once.swap(false, Ordering::SeqCst) {
                                return (StatusCode::INTERNAL_SERVER_ERROR, soap_800.to_string());
                            }
                            let id = st.next_id.fetch_add(1, Ordering::SeqCst);
                            return (
                                StatusCode::OK,
                                format!(r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:InsertResponse xmlns:u="{OH_PLAYLIST}"><NewId>{id}</NewId></u:InsertResponse></s:Body></s:Envelope>"#),
                            );
                        }
                        if action.contains("#SeekId\"") {
                            st.seek_id_calls.fetch_add(1, Ordering::SeqCst);
                            if st.seek_id_800_once.swap(false, Ordering::SeqCst) {
                                return (StatusCode::INTERNAL_SERVER_ERROR, soap_800.to_string());
                            }
                            let rem = st.seek_id_501_remaining.load(Ordering::SeqCst);
                            if rem > 0 {
                                st.seek_id_501_remaining.fetch_sub(1, Ordering::SeqCst);
                                return (StatusCode::INTERNAL_SERVER_ERROR, soap_501.to_string());
                            }
                            if let Some(id) = crate::soap::extract_xml_leaf_values(&body)
                                .get("Value")
                                .cloned()
                            {
                                *st.active_id.lock().unwrap() = id;
                                // Like upmpdcli/Volumio, SeekId starts playback immediately.
                                *st.transport_state.lock().unwrap() = "Playing".into();
                            }
                        }
                        if action.contains("#Play\"") {
                            if st.fail_play_501_always.load(Ordering::SeqCst) {
                                return (StatusCode::INTERNAL_SERVER_ERROR, soap_501.to_string());
                            }
                            *st.transport_state.lock().unwrap() = "Playing".into();
                        }
                        if action.contains("#Pause\"") {
                            let rem = st.pause_501_remaining.load(Ordering::SeqCst);
                            if rem > 0 {
                                st.pause_501_remaining.fetch_sub(1, Ordering::SeqCst);
                                return (StatusCode::INTERNAL_SERVER_ERROR, soap_501.to_string());
                            }
                            *st.transport_state.lock().unwrap() = "Paused".into();
                        }
                        if action.contains("#SeekSecondAbsolute\"") {
                            let rem = st.seek_sec_501_remaining.load(Ordering::SeqCst);
                            if rem > 0 {
                                st.seek_sec_501_remaining.fetch_sub(1, Ordering::SeqCst);
                                return (StatusCode::INTERNAL_SERVER_ERROR, soap_501.to_string());
                            }
                        }
                        if action.contains("#Stop\"") {
                            if st.stop_501_always_while_stopped.load(Ordering::SeqCst)
                                && *st.transport_state.lock().unwrap() == "Stopped"
                            {
                                return (StatusCode::INTERNAL_SERVER_ERROR, soap_501.to_string());
                            }
                            *st.transport_state.lock().unwrap() = "Stopped".into();
                        }
                        if action.contains("#TransportState\"") {
                            let ts = st.transport_state.lock().unwrap().clone();
                            return (
                                StatusCode::OK,
                                format!(r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:TransportStateResponse xmlns:u="{OH_PLAYLIST}"><Value>{ts}</Value></u:TransportStateResponse></s:Body></s:Envelope>"#),
                            );
                        }
                        if action.contains("#Id\"") {
                            let id = st.active_id.lock().unwrap().clone();
                            return (
                                StatusCode::OK,
                                format!(r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:IdResponse xmlns:u="{OH_PLAYLIST}"><Value>{id}</Value></u:IdResponse></s:Body></s:Envelope>"#),
                            );
                        }
                        (
                            StatusCode::OK,
                            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><ok/></s:Body></s:Envelope>"#.to_string(),
                        )
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let device = DiscoveredDevice {
            id: "primo-recovery".into(),
            name: "Office Primo".into(),
            manufacturer: Some("Volumio".into()),
            model: Some("Primo".into()),
            address: addr.ip().to_string(),
            renderer_kind: RendererKind::OpenHome,
            status: resonance_core::DeviceStatus::Online,
            capabilities: DeviceCapabilities {
                supported_codecs: vec![AudioCodec::Flac, AudioCodec::Wav],
                native_sample_rates: vec![44_100],
                native_bit_depths: vec![16, 24],
                max_sample_rate: Some(192_000),
                max_bit_depth: Some(24),
                supports_gapless: true,
                supports_seek: true,
                supports_hardware_volume: false,
                exclusive_hardware_path: true,
                protocol_info: Vec::new(),
            },
            discovery_method: "ssdp".into(),
            control_url: None,
            rendering_control_url: None,
            connection_manager_url: None,
            openhome_playlist_url: Some(format!("http://{addr}/oh/playlist")),
            openhome_volume_url: None,
            openhome_time_url: None,
            last_error: None,
        };
        let renderer = OpenHomeRenderer::from_device(device)
            .unwrap()
            .with_product_url(format!("http://{addr}/oh/product"));

        let stream = |id: &str| PlayableStream {
            track: Track {
                id: id.into(),
                album_id: Some("alb".into()),
                album_title: Some("For Eternity".into()),
                artist_id: Some("art".into()),
                artist_name: Some("Black Sites".into()),
                title: "Giving Up The Ghost".into(),
                track_number: Some(1),
                disc_number: Some(1),
                duration_ms: 291_000,
                composer: None,
                genre: None,
                year: Some(2025),
                codec: AudioCodec::Flac,
                sample_rate: 44_100,
                bit_depth: 24,
                channels: 2,
                file_path: format!("/music/{id}.flac"),
                file_size_bytes: 30_000_000,
                artwork_id: None,
                created_at: 0,
            },
            raw_stream_url: format!("http://127.0.0.1:8765/stream/track/{id}.flac"),
            lossless_wav_url: format!("http://127.0.0.1:8765/stream/track/{id}/lossless.wav"),
            artwork_url: None,
        };

        let policy = BitPerfectPolicy::default();
        // 1. DeleteAll hits 501 -> Product:1 wakes Standby + selects Playlist source -> Insert ->
        //    SeekId hits 501 twice then succeeds & enters Playing -> Play hits 501 while already
        //    Playing on NewId -> load_and_play succeeds cleanly!
        let sig = renderer
            .load_and_play(&stream("t1"), &policy)
            .await
            .expect("must recover via Product:1 source switch, SeekId retry, and Play-already-playing check");
        assert!(sig.verdict.is_bit_perfect());
        assert_eq!(st.set_standby_calls.load(Ordering::SeqCst), 1);
        assert_eq!(st.set_source_calls.load(Ordering::SeqCst), 1);
        assert_eq!(st.source_index.load(Ordering::SeqCst), 1);
        assert_eq!(st.seek_id_calls.load(Ordering::SeqCst), 3);

        // 2. preload_next hits 800 Id not found -> refreshes Id and inserts cleanly.
        renderer
            .preload_next(&stream("t2"), &policy)
            .await
            .expect("preload_next should recover from stale AfterId 800 fault");

        // 3. Mid-session pause and seek recover from transient 501.
        renderer.pause().await.expect("pause should retry transient 501");
        renderer.seek(45_000).await.expect("seek should retry transient 501");

        // 4. Resume hits Play 501 -> falls back to SeekId (which enters Playing) -> succeeds.
        renderer
            .resume()
            .await
            .expect("resume should recover via SeekId fallback when Play returns 501");

        // 5. trigger_prepared_at recovers from 800 Id not found by re-inserting prepared stream.
        renderer.prepare(&stream("t3"), &policy).await.unwrap();
        st.seek_id_800_once.store(true, Ordering::SeqCst);
        renderer
            .trigger_prepared_at(std::time::Instant::now())
            .await
            .expect("trigger_prepared_at should re-insert when SeekId returns 800");

        // 6. Stop when renderer is already Stopped and returns 501 succeeds cleanly.
        *st.transport_state.lock().unwrap() = "Stopped".into();
        renderer
            .stop()
            .await
            .expect("stop should succeed when renderer reports already Stopped despite 501");

        srv.abort();
    }

    #[test]
    fn test_openhome_mpd_backed_lead_and_renamed_upmpdcli_detection() {
        let base_dev = |name: &str, mfr: Option<&str>, model: Option<&str>, url: &str| {
            DiscoveredDevice {
                id: "oh:test".into(),
                name: name.into(),
                manufacturer: mfr.map(str::to_string),
                model: model.map(str::to_string),
                address: "192.168.1.50".into(),
                renderer_kind: RendererKind::OpenHome,
                status: resonance_core::DeviceStatus::Online,
                capabilities: resonance_core::DeviceCapabilities::default(),
                discovery_method: "ssdp".into(),
                control_url: None,
                rendering_control_url: None,
                connection_manager_url: None,
                openhome_playlist_url: Some(url.into()),
                openhome_volume_url: None,
                openhome_time_url: None,
                last_error: None,
            }
        };

        // Renamed Volumio/upmpdcli device with default UpMpd model or Dockes manufacturer.
        let upmpd = base_dev(
            "Living Room",
            Some("Jean-Francois Dockes"),
            Some("UpMpd"),
            "http://192.168.1.50:49155/ctl/OHPlaylist",
        );
        assert_eq!(
            OpenHomeRenderer::from_device(upmpd)
                .unwrap()
                .position_reporting_lead_ms(),
            900
        );

        let port_49495 = base_dev(
            "Studio",
            None,
            None,
            "http://192.168.1.50:49495/ctl/OHPlaylist",
        );
        assert_eq!(
            OpenHomeRenderer::from_device(port_49495)
                .unwrap()
                .position_reporting_lead_ms(),
            900
        );

        let non_mpd = base_dev(
            "Linn Majik DS",
            Some("Linn Products Ltd"),
            Some("Majik DS"),
            "http://192.168.1.60:55178/Playlist/control",
        );
        assert_eq!(
            OpenHomeRenderer::from_device(non_mpd)
                .unwrap()
                .position_reporting_lead_ms(),
            450
        );
    }
}
