//! Official standalone Sonos Lossless Output Protocol Plugin for Resonance (`wasm32-unknown-unknown`).
//!
//! Runs completely inside Resonance's isolated WebAssembly sandbox using ABI v1 LAN
//! networking (`net_ssdp_discover` + `http_request` + `kv_storage`).

use resonance_plugin_sdk::{HostHttpRequest, LogLevel, RESONANCE_PLUGIN_ABI_VERSION, pack_ptr_len};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet};

#[cfg(target_arch = "wasm32")]
use resonance_plugin_sdk::host;

const AV_TRANSPORT_SVC: &str = "urn:schemas-upnp-org:service:AVTransport:1";
const RENDERING_CONTROL_SVC: &str = "urn:schemas-upnp-org:service:RenderingControl:1";
const ZONE_GROUP_TOPOLOGY_SVC: &str = "urn:schemas-upnp-org:service:ZoneGroupTopology:1";
const SONOS_SSDP_ST: &str = "urn:schemas-upnp-org:device:ZonePlayer:1";
const KV_INDEX_KEY: &str = "sonos_device_index";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredSonosDevice {
    id: String,
    name: String,
    address: String,
    model: Option<String>,
    is_s2: bool,
    #[serde(default)]
    supports_hardware_volume: bool,
    av_transport_url: String,
    rendering_control_url: Option<String>,
    zone_group_topology_url: Option<String>,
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

#[unsafe(no_mangle)]
pub extern "C" fn res_ui_action(ptr: i32, len: i32) -> i64 {
    let req = match read_json_arg(ptr, len) {
        Ok(v) => v,
        Err(e) => return write_json_return(&json!({ "ok": false, "message": e })),
    };
    let resp = handle_ui_action(&req);
    write_json_return(&resp)
}

// -----------------------------------------------------------------------------
// Host bridge shims for non-wasm32 builds (unit tests / clippy)
// -----------------------------------------------------------------------------

#[cfg(not(target_arch = "wasm32"))]
mod host {
    use resonance_plugin_sdk::{HostHttpRequest, HostHttpResponse, HostSsdpEntry, LogLevel};
    pub fn log(_level: LogLevel, _msg: &str) {}
    pub fn kv_get(_key: &str) -> Option<Vec<u8>> {
        None
    }
    pub fn kv_set(_key: &str, _val: &[u8]) -> Result<(), i32> {
        Ok(())
    }
    pub fn http_request(_req: &HostHttpRequest) -> Result<HostHttpResponse, String> {
        Err("not running in wasm32".into())
    }
    pub fn net_ssdp_discover(_st: &str, _timeout_ms: u32) -> Result<Vec<HostSsdpEntry>, String> {
        Ok(Vec::new())
    }
}

// -----------------------------------------------------------------------------
// Persistent Speaker Registry in Plugin KV Storage
// -----------------------------------------------------------------------------

fn kv_device_key(id: &str) -> String {
    format!("sonos_dev:{id}")
}

fn save_device(dev: &StoredSonosDevice) {
    if let Ok(bytes) = serde_json::to_vec(dev) {
        let _ = host::kv_set(&kv_device_key(&dev.id), &bytes);
    }
    let mut ids: Vec<String> = host::kv_get(KV_INDEX_KEY)
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    if !ids.contains(&dev.id) {
        ids.push(dev.id.clone());
        if let Ok(bytes) = serde_json::to_vec(&ids) {
            let _ = host::kv_set(KV_INDEX_KEY, &bytes);
        }
    }
}

fn load_device(id: &str) -> Option<StoredSonosDevice> {
    host::kv_get(&kv_device_key(id)).and_then(|b| serde_json::from_slice(&b).ok())
}

fn load_all_devices() -> Vec<StoredSonosDevice> {
    let ids: Vec<String> = host::kv_get(KV_INDEX_KEY)
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    ids.into_iter().filter_map(|id| load_device(&id)).collect()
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
        "load_and_play" => handle_load_stream(req, true),
        "prepare" => handle_load_stream(req, false),
        "trigger_prepared" => handle_simple_av(req, "Play", &[("InstanceID", "0"), ("Speed", "1")]),
        "pause" => handle_simple_av(req, "Pause", &[("InstanceID", "0")]),
        "resume" => handle_simple_av(req, "Play", &[("InstanceID", "0"), ("Speed", "1")]),
        "stop" => handle_simple_av(req, "Stop", &[("InstanceID", "0")]),
        "seek" => {
            let pos_ms = req.get("position_ms").and_then(Value::as_u64).unwrap_or(0);
            let target = format_upnp_duration(pos_ms);
            handle_simple_av(
                req,
                "Seek",
                &[
                    ("InstanceID", "0"),
                    ("Unit", "REL_TIME"),
                    ("Target", &target),
                ],
            )
        }
        "set_volume" => handle_set_volume(req),
        "set_mute" => handle_set_mute(req),
        "join_group" => handle_join_group(req),
        "leave_group" => handle_leave_group(req),
        "poll_state" => handle_poll_state(req),
        "poll_clock" => handle_poll_clock(req),
        other => json!({ "ok": false, "error": format!("unsupported Sonos op '{other}'") }),
    }
}

fn handle_discover(settings: &Map<String, Value>) -> Value {
    let timeout_ms = settings
        .get("discovery_timeout_ms")
        .and_then(Value::as_f64)
        .unwrap_or(1800.0)
        .clamp(400.0, 6000.0) as u32;

    let mut locations: Vec<String> = Vec::new();
    let mut seen_locs: HashSet<String> = HashSet::new();

    // Manual speaker IP/URL entries from plugin settings (always inspected first)
    if let Some(manual) = settings.get("manual_speakers").and_then(Value::as_str) {
        for raw in manual.split([',', '\n', ';']) {
            if let Some(url) = normalize_manual_sonos_url(raw)
                && seen_locs.insert(url.clone())
            {
                locations.push(url);
            }
        }
    }

    // Automatic LAN SSDP discovery for Sonos ZonePlayer:1
    if let Ok(entries) = host::net_ssdp_discover(SONOS_SSDP_ST, timeout_ms) {
        for e in entries {
            if seen_locs.insert(e.location.clone()) {
                locations.push(e.location);
            }
        }
    }

    let mut devices_json = Vec::new();
    let mut seen_ids = HashSet::new();

    for loc in locations {
        match inspect_sonos_description(&loc) {
            Ok(Some(dev)) => {
                if seen_ids.insert(dev.id.clone()) {
                    save_device(&dev);
                    devices_json.push(sonos_device_to_json(&dev));
                }
            }
            Ok(None) => {}
            Err(e) => {
                host::log(LogLevel::Debug, &format!("Sonos inspect {loc} skipped: {e}"));
            }
        }
    }

    json!({ "devices": devices_json })
}

fn normalize_manual_sonos_url(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    if t.starts_with("http://") || t.starts_with("https://") {
        if t.contains("/xml/") || t.ends_with(".xml") {
            return Some(t.to_string());
        }
        return Some(format!(
            "{}/xml/device_description.xml",
            t.trim_end_matches('/')
        ));
    }
    let stripped = t.strip_prefix("sonos://").unwrap_or(t).trim_end_matches('/');
    if stripped.is_empty() {
        return None;
    }
    if stripped.contains(':') {
        Some(format!("http://{stripped}/xml/device_description.xml"))
    } else {
        Some(format!("http://{stripped}:1400/xml/device_description.xml"))
    }
}

fn inspect_sonos_description(location_url: &str) -> Result<Option<StoredSonosDevice>, String> {
    let resp = host::http_request(&HostHttpRequest {
        method: "GET".into(),
        url: location_url.to_string(),
        headers: BTreeMap::new(),
        body: None,
    })?;
    if !(200..300).contains(&resp.status) {
        return Err(format!("HTTP {} fetching {location_url}", resp.status));
    }
    let xml = &resp.body;
    let services = extract_upnp_services(xml);
    let base = extract_url_origin(location_url)?;

    let resolve = |svc: &str| -> Option<String> {
        services
            .get(svc)
            .map(|rel| resolve_relative_url(&base, rel))
    };

    let av_transport_url = resolve(AV_TRANSPORT_SVC);
    let rendering_control_url = resolve(RENDERING_CONTROL_SVC);
    let zone_group_topology_url = resolve(ZONE_GROUP_TOPOLOGY_SVC);

    let manufacturer = extract_xml_tag(xml, "manufacturer");
    let is_sonos = zone_group_topology_url.is_some()
        || manufacturer
            .as_deref()
            .is_some_and(|m| m.to_ascii_lowercase().contains("sonos"));

    let Some(av_url) = av_transport_url else {
        return Ok(None);
    };
    if !is_sonos {
        return Ok(None);
    }

    let udn = extract_xml_tag(xml, "UDN").unwrap_or_else(|| format!("sonos:{base}"));
    let room_name = extract_xml_tag(xml, "roomName");
    let friendly_name = extract_xml_tag(xml, "friendlyName");
    let model_name = extract_xml_tag(xml, "modelName");
    let software_version = extract_xml_tag(xml, "softwareVersion");

    let host_only = extract_host_port_from_origin(&base);
    let name = match (room_name.as_deref(), model_name.as_deref()) {
        (Some(room), Some(model)) if !room.is_empty() => format!("{room} ({model})"),
        (Some(room), _) if !room.is_empty() => room.to_string(),
        _ => friendly_name.unwrap_or_else(|| format!("Sonos ({host_only})")),
    };

    let is_s2 = is_sonos_s2(software_version.as_deref(), model_name.as_deref());
    let supports_hardware_volume = rendering_control_url
        .as_deref()
        .is_some_and(probe_sonos_hardware_volume);

    Ok(Some(StoredSonosDevice {
        id: udn,
        name,
        address: host_only,
        model: model_name,
        is_s2,
        supports_hardware_volume,
        av_transport_url: av_url,
        rendering_control_url,
        zone_group_topology_url,
    }))
}

fn probe_sonos_hardware_volume(rc_url: &str) -> bool {
    if let Ok(fixed_xml) = soap_action(
        rc_url,
        RENDERING_CONTROL_SVC,
        "GetOutputFixed",
        &[("InstanceID", "0")],
    ) && let Some(fixed) = extract_xml_tag(&fixed_xml, "CurrentFixed")
        && (fixed.trim() == "1" || fixed.trim().eq_ignore_ascii_case("true"))
    {
        return false;
    }

    if let Ok(vol_xml) = soap_action(
        rc_url,
        RENDERING_CONTROL_SVC,
        "GetVolume",
        &[("InstanceID", "0"), ("Channel", "Master")],
    ) && let Some(vol) = extract_xml_tag(&vol_xml, "CurrentVolume")
        && vol.trim().parse::<i32>().is_ok_and(|v| v >= 0)
    {
        return true;
    }

    false
}

fn sonos_device_to_json(dev: &StoredSonosDevice) -> Value {
    let max_bits = if dev.is_s2 { 24 } else { 16 };
    let depths: Vec<u8> = if dev.is_s2 { vec![16, 24] } else { vec![16] };
    let proto_badge = if dev.is_s2 {
        "sonos-s2-lossless-24bit-48khz"
    } else {
        "sonos-s1-lossless-16bit-48khz"
    };

    json!({
        "id": dev.id,
        "name": dev.name,
        "manufacturer": "Sonos",
        "model": dev.model,
        "address": dev.address,
        "position_resolution_ms": 1_000,
        "seek_resolution_ms": 1_000,
        "position_reporting_lead_ms": 200,
        "supports_prepare": true,
        "native_group_sync": true,
        "capabilities": {
            "supported_codecs": ["flac", "alac", "wav", "aiff"],
            "native_sample_rates": [44100, 48000],
            "native_bit_depths": depths,
            "max_sample_rate": 48000,
            "max_bit_depth": max_bits,
            "supports_gapless": false,
            "supports_seek": true,
            "supports_hardware_volume": dev.supports_hardware_volume,
            "exclusive_hardware_path": true,
            "protocol_info": [proto_badge, "sonos-native-group"]
        }
    })
}

fn extract_rincon_id(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_uuid = trimmed
        .strip_prefix("uuid:")
        .or_else(|| trimmed.strip_prefix("UUID:"))
        .unwrap_or(trimmed);
    without_uuid
        .strip_prefix("x-rincon:")
        .unwrap_or(without_uuid)
        .trim()
        .to_string()
}

fn handle_join_group(req: &Value) -> Value {
    let dev_id = req.get("device_id").and_then(Value::as_str).unwrap_or("");
    let Some(dev) = load_device(dev_id) else {
        return json!({ "ok": false, "error": format!("Sonos speaker '{dev_id}' not found; run Discover Devices") });
    };
    let coord_raw = req
        .get("coordinator_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let rincon = extract_rincon_id(coord_raw);
    if rincon.is_empty() {
        return json!({ "ok": false, "error": "missing coordinator_id for Sonos native group bonding" });
    }
    if extract_rincon_id(&dev.id) == rincon {
        return json!({ "ok": true, "bonded_to": rincon });
    }
    let rincon_uri = format!("x-rincon:{rincon}");
    match soap_action(
        &dev.av_transport_url,
        AV_TRANSPORT_SVC,
        "SetAVTransportURI",
        &[
            ("InstanceID", "0"),
            ("CurrentURI", &rincon_uri),
            ("CurrentURIMetaData", ""),
        ],
    ) {
        Ok(_) => json!({ "ok": true, "bonded_to": rincon }),
        Err(e) => json!({ "ok": false, "error": e }),
    }
}

fn handle_leave_group(req: &Value) -> Value {
    let dev_id = req.get("device_id").and_then(Value::as_str).unwrap_or("");
    let Some(dev) = load_device(dev_id) else {
        return json!({ "ok": false, "error": format!("Sonos speaker '{dev_id}' not found") });
    };
    match soap_action(
        &dev.av_transport_url,
        AV_TRANSPORT_SVC,
        "BecomeCoordinatorOfStandaloneGroup",
        &[("InstanceID", "0")],
    ) {
        Ok(_) => json!({ "ok": true }),
        // UPnP 701 ("Transition not available") is returned by some S1 firmware when the
        // speaker is already standalone.
        Err(e) if e.contains("UPnP error 701") => json!({ "ok": true }),
        Err(e) => json!({ "ok": false, "error": e }),
    }
}

fn query_sonos_volume_state(rc_url: &str) -> (Option<u8>, bool) {
    let mut vol = None;
    let mut muted = false;
    if let Ok(vxml) = soap_action(
        rc_url,
        RENDERING_CONTROL_SVC,
        "GetVolume",
        &[("InstanceID", "0"), ("Channel", "Master")],
    ) {
        vol = extract_xml_tag(&vxml, "CurrentVolume")
            .and_then(|s| s.parse::<u8>().ok())
            .map(|v| v.min(100));
    }
    if let Ok(mxml) = soap_action(
        rc_url,
        RENDERING_CONTROL_SVC,
        "GetMute",
        &[("InstanceID", "0"), ("Channel", "Master")],
    ) {
        muted = matches!(
            extract_xml_tag(&mxml, "CurrentMute").as_deref(),
            Some("1" | "true" | "TRUE")
        );
    }
    (vol, muted)
}

fn handle_load_stream(req: &Value, autoplay: bool) -> Value {
    let dev_id = req.get("device_id").and_then(Value::as_str).unwrap_or("");
    let Some(dev) = load_device(dev_id) else {
        return json!({ "ok": false, "error": format!("Sonos speaker '{dev_id}' not found; run Discover Devices") });
    };
    let Some(stream) = req.get("stream") else {
        return json!({ "ok": false, "error": "missing stream payload" });
    };
    let uri = stream.get("url").and_then(Value::as_str).unwrap_or("");
    let mime = stream
        .get("mime_type")
        .and_then(Value::as_str)
        .unwrap_or("audio/flac");
    let artwork_url = stream.get("artwork_url").and_then(Value::as_str);
    let track = stream.get("track");

    let sample_rate = stream
        .get("effective_sample_rate")
        .and_then(Value::as_u64)
        .or_else(|| track.and_then(|t| t.get("sample_rate")).and_then(Value::as_u64))
        .unwrap_or(0);
    let bit_depth = stream
        .get("effective_bit_depth")
        .and_then(Value::as_u64)
        .or_else(|| track.and_then(|t| t.get("bit_depth")).and_then(Value::as_u64))
        .unwrap_or(0);
    let max_bits = if dev.is_s2 { 24 } else { 16 };
    if sample_rate == 0 || sample_rate > 48_000 || (sample_rate != 44_100 && sample_rate != 48_000) {
        return json!({
            "ok": false,
            "bit_perfect_blocked": true,
            "error": format!("Sonos '{}' supports 44.1/48 kHz lossless — refusing to resample {} Hz track", dev.name, sample_rate)
        });
    }
    if bit_depth == 0 || bit_depth > max_bits {
        return json!({
            "ok": false,
            "bit_perfect_blocked": true,
            "error": format!("Sonos '{}' supports up to {max_bits}-bit — refusing to truncate {bit_depth}-bit track", dev.name)
        });
    }

    let didl = build_didl_lite(track, uri, mime, artwork_url);

    let _ = soap_action(&dev.av_transport_url, AV_TRANSPORT_SVC, "Stop", &[("InstanceID", "0")]);

    let set_uri_args = [
        ("InstanceID", "0"),
        ("CurrentURI", uri),
        ("CurrentURIMetaData", &didl),
    ];
    if let Err(e) = soap_action(
        &dev.av_transport_url,
        AV_TRANSPORT_SVC,
        "SetAVTransportURI",
        &set_uri_args,
    ) {
        // If this speaker was externally slaved to another Sonos room (UPnP 800 / 701),
        // promote it to a standalone coordinator once and retry loading the stream.
        if e.contains("UPnP error 800") || e.contains("UPnP error 701") {
            let _ = soap_action(
                &dev.av_transport_url,
                AV_TRANSPORT_SVC,
                "BecomeCoordinatorOfStandaloneGroup",
                &[("InstanceID", "0")],
            );
            if let Err(retry_err) = soap_action(
                &dev.av_transport_url,
                AV_TRANSPORT_SVC,
                "SetAVTransportURI",
                &set_uri_args,
            ) {
                return json!({ "ok": false, "error": retry_err });
            }
        } else {
            return json!({ "ok": false, "error": e });
        }
    }

    if autoplay
        && let Err(e) = soap_action(
            &dev.av_transport_url,
            AV_TRANSPORT_SVC,
            "Play",
            &[("InstanceID", "0"), ("Speed", "1")],
        )
    {
        return json!({ "ok": false, "error": e });
    }

    let (vol, muted) = if dev.supports_hardware_volume
        && let Some(ref rc_url) = dev.rendering_control_url
    {
        query_sonos_volume_state(rc_url)
    } else {
        (None, false)
    };
    let volume_attenuated =
        dev.supports_hardware_volume && (muted || vol.is_some_and(|v| v < 100));

    let gen_label = if dev.is_s2 { "Sonos S2" } else { "Sonos S1" };
    json!({
        "ok": true,
        "volume_attenuated": volume_attenuated,
        "volume": vol,
        "muted": muted,
        "position_reporting_lead_ms": 200,
        "signal_path_detail": format!("{gen_label} '{}' — direct lossless {} ({}-bit / {:.1} kHz, zero transcoding)", dev.name, mime, bit_depth, sample_rate as f64 / 1000.0)
    })
}

fn handle_simple_av(req: &Value, action: &str, args: &[(&str, &str)]) -> Value {
    let dev_id = req.get("device_id").and_then(Value::as_str).unwrap_or("");
    let Some(dev) = load_device(dev_id) else {
        return json!({ "ok": false, "error": format!("Sonos speaker '{dev_id}' not found") });
    };
    match soap_action(&dev.av_transport_url, AV_TRANSPORT_SVC, action, args) {
        Ok(_) => json!({ "ok": true }),
        Err(e) => json!({ "ok": false, "error": e }),
    }
}

fn handle_set_volume(req: &Value) -> Value {
    let dev_id = req.get("device_id").and_then(Value::as_str).unwrap_or("");
    let vol = req
        .get("volume")
        .and_then(Value::as_u64)
        .unwrap_or(50)
        .min(100);
    let Some(dev) = load_device(dev_id) else {
        return json!({ "ok": false, "error": format!("Sonos speaker '{dev_id}' not found") });
    };
    if !dev.supports_hardware_volume {
        return json!({
            "ok": false,
            "error": format!("Sonos '{}' is configured with fixed line-out volume", dev.name)
        });
    }
    let Some(rc_url) = dev.rendering_control_url else {
        return json!({ "ok": true });
    };
    let vol_s = vol.to_string();
    match soap_action(
        &rc_url,
        RENDERING_CONTROL_SVC,
        "SetVolume",
        &[
            ("InstanceID", "0"),
            ("Channel", "Master"),
            ("DesiredVolume", &vol_s),
        ],
    ) {
        Ok(_) => {
            let (_, muted) = query_sonos_volume_state(&rc_url);
            json!({
                "ok": true,
                "volume_attenuated": muted || vol < 100,
                "volume": vol,
                "muted": muted,
            })
        }
        Err(e) => json!({ "ok": false, "error": e }),
    }
}

fn handle_set_mute(req: &Value) -> Value {
    let dev_id = req.get("device_id").and_then(Value::as_str).unwrap_or("");
    let muted = req.get("muted").and_then(Value::as_bool).unwrap_or(false);
    let Some(dev) = load_device(dev_id) else {
        return json!({ "ok": false, "error": format!("Sonos speaker '{dev_id}' not found") });
    };
    if !dev.supports_hardware_volume {
        return json!({
            "ok": false,
            "error": format!("Sonos '{}' is configured with fixed line-out volume", dev.name)
        });
    }
    let Some(rc_url) = dev.rendering_control_url else {
        return json!({ "ok": true });
    };
    let val = if muted { "1" } else { "0" };
    match soap_action(
        &rc_url,
        RENDERING_CONTROL_SVC,
        "SetMute",
        &[
            ("InstanceID", "0"),
            ("Channel", "Master"),
            ("DesiredMute", val),
        ],
    ) {
        Ok(_) => {
            let (vol, _) = query_sonos_volume_state(&rc_url);
            json!({
                "ok": true,
                "volume_attenuated": muted || vol.is_some_and(|v| v < 100),
                "volume": vol,
                "muted": muted,
            })
        }
        Err(e) => json!({ "ok": false, "error": e }),
    }
}

fn handle_poll_state(req: &Value) -> Value {
    let dev_id = req.get("device_id").and_then(Value::as_str).unwrap_or("");
    let Some(dev) = load_device(dev_id) else {
        return json!({ "status": "stopped", "position_ms": 0, "duration_ms": 0, "muted": false, "track_finished": false });
    };

    let transport = soap_action(
        &dev.av_transport_url,
        AV_TRANSPORT_SVC,
        "GetTransportInfo",
        &[("InstanceID", "0")],
    )
    .unwrap_or_default();
    let state_str = extract_xml_tag(&transport, "CurrentTransportState").unwrap_or_default();
    let status = match state_str.as_str() {
        "PLAYING" => "playing",
        "PAUSED_PLAYBACK" => "paused",
        "TRANSITIONING" => "buffering",
        _ => "stopped",
    };

    let pos_xml = soap_action(
        &dev.av_transport_url,
        AV_TRANSPORT_SVC,
        "GetPositionInfo",
        &[("InstanceID", "0")],
    )
    .unwrap_or_default();
    let position_ms = extract_xml_tag(&pos_xml, "RelTime")
        .map(|s| parse_upnp_duration(&s))
        .unwrap_or(0);
    let duration_ms = extract_xml_tag(&pos_xml, "TrackDuration")
        .map(|s| parse_upnp_duration(&s))
        .unwrap_or(0);

    let (hardware_volume, muted) = if let Some(ref rc_url) = dev.rendering_control_url {
        query_sonos_volume_state(rc_url)
    } else {
        (None, false)
    };
    let volume_attenuated =
        dev.supports_hardware_volume && (muted || hardware_volume.is_some_and(|v| v < 100));

    let track_finished = status == "stopped" && duration_ms > 0 && position_ms + 1500 >= duration_ms;

    json!({
        "status": status,
        "position_ms": position_ms,
        "duration_ms": duration_ms,
        "hardware_volume": hardware_volume,
        "muted": muted,
        "volume_attenuated": volume_attenuated,
        "position_reporting_lead_ms": 200,
        "track_finished": track_finished
    })
}

fn handle_poll_clock(req: &Value) -> Value {
    let dev_id = req.get("device_id").and_then(Value::as_str).unwrap_or("");
    let Some(dev) = load_device(dev_id) else {
        return json!({
            "ok": false,
            "error": format!("Sonos speaker '{dev_id}' not found")
        });
    };

    // Query GetPositionInfo first and omit volume/mute SOAP round-trips so clock sampling stays
    // low-RTT and avoids biasing the RelTime timestamp.
    let pos_xml = match soap_action(
        &dev.av_transport_url,
        AV_TRANSPORT_SVC,
        "GetPositionInfo",
        &[("InstanceID", "0")],
    ) {
        Ok(xml) => xml,
        Err(e) => return json!({ "ok": false, "error": format!("Sonos GetPositionInfo failed: {e}") }),
    };

    let transport = match soap_action(
        &dev.av_transport_url,
        AV_TRANSPORT_SVC,
        "GetTransportInfo",
        &[("InstanceID", "0")],
    ) {
        Ok(xml) => xml,
        Err(e) => return json!({ "ok": false, "error": format!("Sonos GetTransportInfo failed: {e}") }),
    };
    let state_str = extract_xml_tag(&transport, "CurrentTransportState").unwrap_or_default();
    let status = match state_str.as_str() {
        "PLAYING" => "playing",
        "PAUSED_PLAYBACK" => "paused",
        "TRANSITIONING" => "buffering",
        _ => "stopped",
    };

    let raw_rel = extract_xml_tag(&pos_xml, "RelTime");
    let valid_rel = raw_rel.as_deref().and_then(|s| {
        let t = s.trim();
        if t.is_empty() || t.eq_ignore_ascii_case("NOT_IMPLEMENTED") {
            None
        } else {
            Some(parse_upnp_duration(t))
        }
    });
    let position_ms = match valid_rel {
        Some(ms) => ms,
        None if status == "playing" => {
            return json!({
                "ok": false,
                "error": "Sonos GetPositionInfo returned missing or NOT_IMPLEMENTED RelTime while playing"
            });
        }
        None => 0,
    };

    json!({
        "status": status,
        "position_ms": position_ms,
        "position_reporting_lead_ms": 200
    })
}

fn handle_ui_action(req: &Value) -> Value {
    let action_id = req.get("action_id").and_then(Value::as_str).unwrap_or("");
    match action_id {
        "list_groups" => {
            let devs = load_all_devices();
            let Some(dev) = devs.iter().find(|d| d.zone_group_topology_url.is_some()) else {
                return json!({
                    "ok": false,
                    "message": "No Sonos speakers discovered yet. Click Discover Devices first."
                });
            };
            let url = dev.zone_group_topology_url.as_deref().unwrap_or("");
            match soap_action(url, ZONE_GROUP_TOPOLOGY_SVC, "GetZoneGroupState", &[]) {
                Ok(xml) => {
                    let raw = unescape_xml(&extract_xml_tag(&xml, "ZoneGroupState").unwrap_or_default());
                    let summary = summarize_zone_groups(&raw);
                    json!({
                        "ok": true,
                        "message": if summary.is_empty() {
                            format!("Queried Sonos topology from '{}' (no multi-room groups reported).", dev.name)
                        } else {
                            format!("Sonos Groups: {summary}")
                        }
                    })
                }
                Err(e) => json!({ "ok": false, "message": format!("Failed querying Sonos groups: {e}") }),
            }
        }
        other => json!({ "ok": false, "message": format!("Unknown action '{other}'") }),
    }
}

// -----------------------------------------------------------------------------
// UPnP SOAP & XML Helpers (Zero External Dependencies)
// -----------------------------------------------------------------------------

fn soap_action(
    control_url: &str,
    service_type: &str,
    action: &str,
    args: &[(&str, &str)],
) -> Result<String, String> {
    let mut body_args = String::new();
    for (k, v) in args {
        body_args.push('<');
        body_args.push_str(k);
        body_args.push('>');
        body_args.push_str(&escape_xml(v));
        body_args.push_str("</");
        body_args.push_str(k);
        body_args.push('>');
    }
    let envelope = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body><u:{action} xmlns:u=\"{service_type}\">{body_args}</u:{action}></s:Body>\
         </s:Envelope>"
    );

    let mut headers = BTreeMap::new();
    headers.insert("Content-Type".into(), "text/xml; charset=\"utf-8\"".into());
    headers.insert("SOAPACTION".into(), format!("\"{service_type}#{action}\""));

    let resp = host::http_request(&HostHttpRequest {
        method: "POST".into(),
        url: control_url.to_string(),
        headers,
        body: Some(envelope),
    })?;

    if !(200..300).contains(&resp.status) {
        if let Some(code) = extract_xml_tag(&resp.body, "errorCode") {
            return Err(format!(
                "Sonos SOAP {action} returned HTTP {} (UPnP error {code})",
                resp.status
            ));
        }
        return Err(format!("Sonos SOAP {action} returned HTTP {}", resp.status));
    }
    Ok(resp.body)
}

fn build_didl_lite(track: Option<&Value>, uri: &str, mime: &str, artwork_url: Option<&str>) -> String {
    let title = track
        .and_then(|t| t.get("title"))
        .and_then(Value::as_str)
        .unwrap_or("Unknown Track");
    let artist = track
        .and_then(|t| t.get("artist_name"))
        .and_then(Value::as_str)
        .unwrap_or("Unknown Artist");
    let album = track
        .and_then(|t| t.get("album_title"))
        .and_then(Value::as_str)
        .unwrap_or("Unknown Album");
    let duration_ms = track
        .and_then(|t| t.get("duration_ms"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let dur_str = format_upnp_duration(duration_ms);
    let art_tag = artwork_url
        .map(|u| format!("<upnp:albumArtURI>{}</upnp:albumArtURI>", escape_xml(u)))
        .unwrap_or_default();

    format!(
        "<DIDL-Lite xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\" \
         xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\">\
         <item id=\"1\" parentID=\"0\" restricted=\"1\">\
         <dc:title>{}</dc:title>\
         <upnp:artist>{}</upnp:artist>\
         <upnp:album>{}</upnp:album>\
         {art_tag}\
         <upnp:class>object.item.audioItem.musicTrack</upnp:class>\
         <res protocolInfo=\"http-get:*:{mime}:*\" duration=\"{dur_str}\">{}</res>\
         </item></DIDL-Lite>",
        escape_xml(title),
        escape_xml(artist),
        escape_xml(album),
        escape_xml(uri)
    )
}

fn is_sonos_s2(software_version: Option<&str>, model_name: Option<&str>) -> bool {
    if let Some(ver) = software_version
        && let Some(major) = ver.split('.').next().and_then(|s| s.parse::<u32>().ok())
    {
        return major >= 57;
    }
    if let Some(model) = model_name {
        let m = model.to_ascii_lowercase();
        if m.contains("era")
            || m.contains("five")
            || m.contains("move")
            || m.contains("roam")
            || m.contains("arc")
            || m.contains("beam")
            || m.contains("port")
            || m.contains("amp")
            || m.contains("one")
        {
            return true;
        }
    }
    false
}

fn extract_upnp_services(xml: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut rest = xml;
    while let Some(s_idx) = rest.find("<service>") {
        let after = &rest[s_idx + 9..];
        let Some(e_idx) = after.find("</service>") else {
            break;
        };
        let block = &after[..e_idx];
        if let (Some(st), Some(cu)) = (
            extract_xml_tag(block, "serviceType"),
            extract_xml_tag(block, "controlURL"),
        ) {
            out.insert(st, cu);
        }
        rest = &after[e_idx + 10..];
    }
    out
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let start_pos = xml.find(&open)?;
    let after_open = &xml[start_pos + open.len()..];
    let gt = after_open.find('>')?;
    let content_start = &after_open[gt + 1..];
    let end_pos = content_start.find(&close)?;
    Some(unescape_xml(content_start[..end_pos].trim()))
}

fn summarize_zone_groups(raw_xml: &str) -> String {
    let mut groups = Vec::new();
    let mut rest = raw_xml;
    while let Some(idx) = rest.find("<ZoneGroup ") {
        let after = &rest[idx..];
        let Some(end) = after.find("</ZoneGroup>") else {
            break;
        };
        let block = &after[..end];
        let mut names = Vec::new();
        let mut mrest = block;
        while let Some(midx) = mrest.find("ZoneName=\"") {
            let ma = &mrest[midx + 10..];
            if let Some(q) = ma.find('"') {
                names.push(ma[..q].to_string());
                mrest = &ma[q + 1..];
            } else {
                break;
            }
        }
        if !names.is_empty() {
            groups.push(format!("[{}]", names.join(" + ")));
        }
        rest = &after[end + 12..];
    }
    groups.join(", ")
}

fn extract_url_origin(url: &str) -> Result<String, String> {
    let scheme_end = url
        .find("://")
        .ok_or_else(|| format!("URL missing scheme: {url}"))?;
    let after = &url[scheme_end + 3..];
    let path_start = after.find('/').unwrap_or(after.len());
    Ok(url[..scheme_end + 3 + path_start].to_string())
}

fn extract_host_port_from_origin(origin: &str) -> String {
    origin
        .split_once("://")
        .map(|(_, hp)| hp.to_string())
        .unwrap_or_else(|| origin.to_string())
}

fn resolve_relative_url(origin: &str, rel: &str) -> String {
    if rel.starts_with("http://") || rel.starts_with("https://") {
        rel.to_string()
    } else if rel.starts_with('/') {
        format!("{origin}{rel}")
    } else {
        format!("{origin}/{rel}")
    }
}

fn format_upnp_duration(ms: u64) -> String {
    let total_secs = ms.saturating_add(500) / 1000;
    let h = total_secs / 3600;
    let m = (total_secs % 3600) / 60;
    let s = total_secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

fn parse_upnp_duration(raw: &str) -> u64 {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("NOT_IMPLEMENTED") {
        return 0;
    }
    let (main, frac_ms) = if let Some((left, right)) = trimmed.split_once('.') {
        let ms = if let Some((num_s, den_s)) = right.split_once('/') {
            match (num_s.trim().parse::<u64>(), den_s.trim().parse::<u64>()) {
                (Ok(num), Ok(den)) if den > 0 => (num.saturating_mul(1000) / den).min(999),
                _ => 0,
            }
        } else {
            let digits: String = right.chars().take_while(|c| c.is_ascii_digit()).collect();
            match digits.len() {
                0 => 0,
                1 => digits.parse::<u64>().unwrap_or(0) * 100,
                2 => digits.parse::<u64>().unwrap_or(0) * 10,
                _ => digits[..3].parse::<u64>().unwrap_or(0),
            }
        };
        (left.trim(), ms)
    } else {
        (trimmed, 0)
    };
    let parts: Vec<u64> = main
        .split(':')
        .filter_map(|p| p.trim().parse::<u64>().ok())
        .collect();
    let base_ms = match parts.as_slice() {
        [h, m, s] => h
            .saturating_mul(3600)
            .saturating_add(m.saturating_mul(60))
            .saturating_add(*s)
            .saturating_mul(1000),
        [m, s] => m
            .saturating_mul(60)
            .saturating_add(*s)
            .saturating_mul(1000),
        [s] => s.saturating_mul(1000),
        _ => return 0,
    };
    base_ms.saturating_add(frac_ms)
}

fn escape_xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn unescape_xml(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sonos_duration_rounding_and_fractional_parsing() {
        assert_eq!(format_upnp_duration(95_400), "00:01:35");
        assert_eq!(format_upnp_duration(95_500), "00:01:36");
        assert_eq!(format_upnp_duration(95_999), "00:01:36");

        assert_eq!(parse_upnp_duration("00:01:35.5"), 95_500);
        assert_eq!(parse_upnp_duration("00:01:35.05"), 95_050);
        assert_eq!(parse_upnp_duration("00:01:35.125"), 95_125);
        assert_eq!(parse_upnp_duration("00:01:35.15/30"), 95_500);
        assert_eq!(parse_upnp_duration("NOT_IMPLEMENTED"), 0);
    }
}
