//! Official standalone Google Cast (`CastV2`) Lossless Output Protocol Plugin (`wasm32-unknown-unknown`).
//!
//! Implements the complete CastV2 Protobuf framing, TLS channel management, `CC1AD845` Default Media
//! Receiver launch/load/transport/volume/status protocol, and `_googlecast._tcp.local` mDNS discovery
//! completely inside Resonance's isolated WebAssembly sandbox (ABI v1).

use resonance_plugin_sdk::{LogLevel, RESONANCE_PLUGIN_ABI_VERSION, TcpReadResult, pack_ptr_len};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::HashSet;

#[cfg(target_arch = "wasm32")]
use resonance_plugin_sdk::host;

const DEFAULT_CAST_PORT: u16 = 8009;
const CAST_DEFAULT_MEDIA_RECEIVER_APP_ID: &str = "CC1AD845";
const NS_CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
const NS_HEARTBEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
const NS_RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
const NS_MEDIA: &str = "urn:x-cast:com.google.cast.media";
const SENDER_ID: &str = "sender-resonance-0";
const RECEIVER_ID: &str = "receiver-0";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CastSession {
    host: String,
    port: u16,
    tcp_handle: i32,
    transport_id: Option<String>,
    media_session_id: Option<i64>,
    req_id: u64,
    last_status: String,
    last_position_ms: u64,
    last_duration_ms: u64,
    last_volume: Option<u8>,
    last_muted: bool,
    #[serde(default)]
    control_type: Option<String>,
    track_finished: bool,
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

#[cfg(not(target_arch = "wasm32"))]
mod host {
    use resonance_plugin_sdk::{HostMdnsEntry, LogLevel, TcpReadResult};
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
}

// -----------------------------------------------------------------------------
// Spec-Exact CastV2 Protobuf Wire Framing (`extensions.api.cast_channel.CastMessage`)
// -----------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct CastMessage {
    protocol_version: u32,
    source_id: String,
    destination_id: String,
    namespace: String,
    payload_utf8: Option<String>,
}

impl CastMessage {
    fn json(destination_id: &str, namespace: &str, body: &Value) -> Self {
        Self {
            protocol_version: 0,
            source_id: SENDER_ID.to_string(),
            destination_id: destination_id.to_string(),
            namespace: namespace.to_string(),
            payload_utf8: Some(body.to_string()),
        }
    }

    fn payload_json(&self) -> Option<Value> {
        self.payload_utf8
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
    }

    fn encode_framed(&self) -> Vec<u8> {
        let mut proto = Vec::with_capacity(128);
        encode_varint_field(1, self.protocol_version as u64, &mut proto);
        encode_bytes_field(2, self.source_id.as_bytes(), &mut proto);
        encode_bytes_field(3, self.destination_id.as_bytes(), &mut proto);
        encode_bytes_field(4, self.namespace.as_bytes(), &mut proto);
        encode_varint_field(5, 0, &mut proto); // STRING payload_type
        if let Some(ref text) = self.payload_utf8 {
            encode_bytes_field(6, text.as_bytes(), &mut proto);
        }
        let mut out = Vec::with_capacity(4 + proto.len());
        out.extend_from_slice(&(proto.len() as u32).to_be_bytes());
        out.extend_from_slice(&proto);
        out
    }

    fn decode_protobuf(mut input: &[u8]) -> Result<Self, String> {
        let mut msg = Self {
            protocol_version: 0,
            source_id: String::new(),
            destination_id: String::new(),
            namespace: String::new(),
            payload_utf8: None,
        };
        while !input.is_empty() {
            let tag = decode_varint(&mut input)?;
            let field_num = tag >> 3;
            let wire_type = tag & 0x07;
            match (field_num, wire_type) {
                (1, 0) => msg.protocol_version = decode_varint(&mut input)? as u32,
                (2, 2) => msg.source_id = String::from_utf8_lossy(decode_bytes(&mut input)?).into_owned(),
                (3, 2) => msg.destination_id = String::from_utf8_lossy(decode_bytes(&mut input)?).into_owned(),
                (4, 2) => msg.namespace = String::from_utf8_lossy(decode_bytes(&mut input)?).into_owned(),
                (5, 0) => {
                    let _ = decode_varint(&mut input)?;
                }
                (6, 2) => {
                    msg.payload_utf8 =
                        Some(String::from_utf8_lossy(decode_bytes(&mut input)?).into_owned())
                }
                (7, 2) => {
                    let _ = decode_bytes(&mut input)?;
                }
                (_, 0) => {
                    let _ = decode_varint(&mut input)?;
                }
                (_, 2) => {
                    let _ = decode_bytes(&mut input)?;
                }
                (_, 1) => {
                    if input.len() < 8 {
                        return Err("truncated fixed64".into());
                    }
                    input = &input[8..];
                }
                (_, 5) => {
                    if input.len() < 4 {
                        return Err("truncated fixed32".into());
                    }
                    input = &input[4..];
                }
                _ => return Err(format!("unsupported CastV2 protobuf wire type {wire_type}")),
            }
        }
        Ok(msg)
    }
}

fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

fn encode_varint_field(field: u64, v: u64, out: &mut Vec<u8>) {
    encode_varint(field << 3, out);
    encode_varint(v, out);
}

fn encode_bytes_field(field: u64, bytes: &[u8], out: &mut Vec<u8>) {
    encode_varint((field << 3) | 2, out);
    encode_varint(bytes.len() as u64, out);
    out.extend_from_slice(bytes);
}

fn decode_varint(input: &mut &[u8]) -> Result<u64, String> {
    let mut val = 0u64;
    let mut shift = 0u32;
    while !input.is_empty() {
        let b = input[0];
        *input = &input[1..];
        val |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Ok(val);
        }
        shift += 7;
        if shift >= 64 {
            return Err("varint overflow".into());
        }
    }
    Err("truncated varint".into())
}

fn decode_bytes<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], String> {
    let len = decode_varint(input)? as usize;
    if input.len() < len {
        return Err("truncated protobuf bytes field".into());
    }
    let (head, tail) = input.split_at(len);
    *input = tail;
    Ok(head)
}

// -----------------------------------------------------------------------------
// Persistent Cast Session Management
// -----------------------------------------------------------------------------

fn kv_sess_key(device_id: &str) -> String {
    format!("cast_sess:{device_id}")
}

fn load_session(device_id: &str) -> Option<CastSession> {
    host::kv_get(&kv_sess_key(device_id)).and_then(|b| serde_json::from_slice(&b).ok())
}

fn save_session(device_id: &str, sess: &CastSession) {
    if let Ok(bytes) = serde_json::to_vec(sess) {
        let _ = host::kv_set(&kv_sess_key(device_id), &bytes);
    }
}

fn parse_host_port(addr: &str, default_port: u16) -> (String, u16) {
    let clean = addr
        .trim()
        .strip_prefix("cast://")
        .or_else(|| addr.trim().strip_prefix("http://"))
        .or_else(|| addr.trim().strip_prefix("https://"))
        .unwrap_or(addr.trim())
        .trim_end_matches('/');
    if let Some((h, p)) = clean.rsplit_once(':')
        && let Ok(port) = p.parse::<u16>()
    {
        return (h.to_string(), port);
    }
    (clean.to_string(), default_port)
}

fn ensure_connected(device_id: &str, address: &str) -> Result<CastSession, String> {
    let (host, port) = parse_host_port(address, DEFAULT_CAST_PORT);
    if let Some(sess) = load_session(device_id)
        && sess.host == host
        && sess.port == port
        && sess.tcp_handle > 0
    {
        return Ok(sess);
    }
    reconnect_session(device_id, &host, port)
}

fn reconnect_session(device_id: &str, host: &str, port: u16) -> Result<CastSession, String> {
    if let Some(old) = load_session(device_id)
        && old.tcp_handle > 0
    {
        host::net_tcp_close(old.tcp_handle);
    }
    let handle = host::net_tcp_connect(host, port, true, true, 5000)?;
    let sess = CastSession {
        host: host.to_string(),
        port,
        tcp_handle: handle,
        transport_id: None,
        media_session_id: None,
        req_id: 1,
        last_status: "stopped".into(),
        last_position_ms: 0,
        last_duration_ms: 0,
        last_volume: None,
        last_muted: false,
        control_type: None,
        track_finished: false,
    };
    send_cast_msg(handle, &CastMessage::json(RECEIVER_ID, NS_CONNECTION, &json!({ "type": "CONNECT" })))?;
    save_session(device_id, &sess);
    Ok(sess)
}

fn send_cast_msg(handle: i32, msg: &CastMessage) -> Result<(), String> {
    let framed = msg.encode_framed();
    host::net_tcp_write(handle, &framed)?;
    Ok(())
}

fn invalidate_session_tcp(device_id: &str, sess: &mut CastSession) {
    if sess.tcp_handle > 0 {
        host::net_tcp_close(sess.tcp_handle);
        sess.tcp_handle = 0;
        sess.transport_id = None;
        sess.media_session_id = None;
    }
    save_session(device_id, sess);
}

fn read_exact_tcp(handle: i32, needed: usize, timeout_ms: u32) -> Result<Option<Vec<u8>>, String> {
    let mut out = Vec::with_capacity(needed);
    while out.len() < needed {
        match host::net_tcp_read(handle, needed - out.len(), timeout_ms)? {
            TcpReadResult::Data(chunk) => out.extend_from_slice(&chunk),
            TcpReadResult::Timeout => {
                if out.is_empty() {
                    return Ok(None);
                }
                return Err(format!(
                    "CastV2 TLS framing desync: timed out after {}/{needed} bytes",
                    out.len()
                ));
            }
            TcpReadResult::Eof => return Err("CastV2 TLS stream closed by receiver".into()),
        }
    }
    Ok(Some(out))
}

fn read_cast_msg(handle: i32, timeout_ms: u32) -> Result<Option<CastMessage>, String> {
    let Some(len_hdr) = read_exact_tcp(handle, 4, timeout_ms)? else {
        return Ok(None);
    };
    let len = u32::from_be_bytes([len_hdr[0], len_hdr[1], len_hdr[2], len_hdr[3]]) as usize;
    if len == 0 || len > 512 * 1024 {
        return Err(format!("invalid CastV2 frame length {len}"));
    }
    let Some(body) = read_exact_tcp(handle, len, timeout_ms)? else {
        return Err(format!(
            "CastV2 TLS framing desync: timed out reading {len}-byte frame body"
        ));
    };
    Ok(Some(CastMessage::decode_protobuf(&body)?))
}

fn wait_for_reply(
    device_id: &str,
    sess: &mut CastSession,
    expected_ns: &str,
    expected_type: &str,
    expected_req_id: Option<u64>,
    max_frames: usize,
) -> Result<Option<Value>, String> {
    for _ in 0..max_frames {
        let msg = match read_cast_msg(sess.tcp_handle, 2500) {
            Ok(Some(m)) => m,
            Ok(None) => return Ok(None),
            Err(e) => {
                invalidate_session_tcp(device_id, sess);
                return Err(e);
            }
        };
        if msg.namespace == NS_HEARTBEAT
            && msg
                .payload_json()
                .and_then(|v| v.get("type").and_then(Value::as_str).map(|s| s == "PING"))
                .unwrap_or(false)
        {
            let _ = send_cast_msg(
                sess.tcp_handle,
                &CastMessage::json(RECEIVER_ID, NS_HEARTBEAT, &json!({ "type": "PONG" })),
            );
            continue;
        }
        if let Some(payload) = msg.payload_json() {
            update_session_from_status(sess, &msg.namespace, &payload);
            if msg.namespace == expected_ns
                && payload.get("type").and_then(Value::as_str) == Some(expected_type)
            {
                let matches_req = match expected_req_id {
                    Some(req_id) => payload
                        .get("requestId")
                        .and_then(Value::as_u64)
                        .is_some_and(|got| got == req_id),
                    None => true,
                };
                if matches_req {
                    return Ok(Some(payload));
                }
            }
        }
    }
    Ok(None)
}

fn update_session_from_status(sess: &mut CastSession, ns: &str, payload: &Value) {
    if ns == NS_RECEIVER && payload.get("type").and_then(Value::as_str) == Some("RECEIVER_STATUS") {
        if let Some(status) = payload.get("status") {
            if let Some(vol) = status.get("volume") {
                if let Some(lvl) = vol.get("level").and_then(Value::as_f64) {
                    sess.last_volume = Some((lvl.clamp(0.0, 1.0) * 100.0).round() as u8);
                }
                if let Some(muted) = vol.get("muted").and_then(Value::as_bool) {
                    sess.last_muted = muted;
                }
                if let Some(ct) = vol.get("controlType").and_then(Value::as_str) {
                    sess.control_type = Some(ct.to_string());
                }
            }
            if let Some(apps) = status.get("applications").and_then(Value::as_array) {
                for app in apps {
                    if app.get("appId").and_then(Value::as_str) == Some(CAST_DEFAULT_MEDIA_RECEIVER_APP_ID)
                        && let Some(tid) = app.get("transportId").and_then(Value::as_str)
                    {
                        sess.transport_id = Some(tid.to_string());
                    }
                }
            }
        }
    } else if ns == NS_MEDIA
        && payload.get("type").and_then(Value::as_str) == Some("MEDIA_STATUS")
        && let Some(first) = payload
            .get("status")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
    {
        if let Some(msid) = first.get("mediaSessionId").and_then(Value::as_i64) {
            sess.media_session_id = Some(msid);
        }
        if let Some(ps) = first.get("playerState").and_then(Value::as_str) {
            sess.last_status = match ps {
                "PLAYING" => "playing".into(),
                "PAUSED" => "paused".into(),
                "BUFFERING" => "buffering".into(),
                _ => "stopped".into(),
            };
            sess.track_finished = ps == "IDLE"
                && first.get("idleReason").and_then(Value::as_str) == Some("FINISHED");
        }
        if let Some(cur) = first.get("currentTime").and_then(Value::as_f64) {
            sess.last_position_ms = (cur.max(0.0) * 1000.0) as u64;
        }
        if let Some(dur) = first
            .get("media")
            .and_then(|m| m.get("duration"))
            .and_then(Value::as_f64)
        {
            sess.last_duration_ms = (dur.max(0.0) * 1000.0) as u64;
        }
    }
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
        "trigger_prepared" => handle_media_cmd(req, "PLAY", None),
        "pause" => handle_media_cmd(req, "PAUSE", None),
        "resume" => handle_media_cmd(req, "PLAY", None),
        "stop" => handle_media_cmd(req, "STOP", None),
        "seek" => {
            let pos_ms = req.get("position_ms").and_then(Value::as_u64).unwrap_or(0);
            handle_media_cmd(req, "SEEK", Some((pos_ms as f64) / 1000.0))
        }
        "set_volume" => handle_receiver_volume(req, false),
        "set_mute" => handle_receiver_volume(req, true),
        "poll_state" => handle_poll_state(req),
        "poll_clock" => handle_poll_clock(req),
        other => json!({ "ok": false, "error": format!("unsupported Chromecast op '{other}'") }),
    }
}

fn handle_discover(settings: &Map<String, Value>) -> Value {
    let timeout_ms = settings
        .get("discovery_timeout_ms")
        .and_then(Value::as_f64)
        .unwrap_or(1800.0)
        .clamp(400.0, 6000.0) as u32;

    let mut devices = Vec::new();
    let mut seen_ids = HashSet::new();

    // Manual Cast receiver entries from settings
    if let Some(manual) = settings.get("manual_devices").and_then(Value::as_str) {
        for raw in manual.split([',', '\n', ';']) {
            let t = raw.trim();
            if t.is_empty() {
                continue;
            }
            let (host, port) = parse_host_port(t, DEFAULT_CAST_PORT);
            if host.is_empty() {
                continue;
            }
            let id = format!("cast:{host}:{port}");
            if seen_ids.insert(id.clone()) {
                let supports_hw_vol = probe_cast_volume_support(&host, port);
                devices.push(build_cast_device_json(
                    &id,
                    &format!("Google Cast ({host})"),
                    "Google Cast",
                    &host,
                    port,
                    supports_hw_vol,
                ));
            }
        }
    }

    // Automatic LAN mDNS discovery (`_googlecast._tcp.local`)
    if let Ok(records) = host::net_mdns_discover("_googlecast._tcp.local", timeout_ms) {
        for rec in records {
            let name = rec
                .txt
                .get("fn")
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| rec.instance.clone());
            let model = rec
                .txt
                .get("md")
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| "Google Cast".into());
            let id = rec
                .txt
                .get("id")
                .filter(|s| !s.is_empty())
                .map(|v| format!("cast:{v}"))
                .unwrap_or_else(|| format!("cast:{}:{}", rec.ip, rec.port));
            if seen_ids.insert(id.clone()) {
                let supports_hw_vol = probe_cast_volume_support(&rec.ip, rec.port);
                devices.push(build_cast_device_json(
                    &id,
                    &name,
                    &model,
                    &rec.ip,
                    rec.port,
                    supports_hw_vol,
                ));
            }
        }
    }

    json!({ "devices": devices })
}

fn parse_cast_receiver_volume_support(payload: &Value) -> bool {
    let Some(vol) = payload.get("status").and_then(|s| s.get("volume")) else {
        return false;
    };
    if let Some(ct) = vol.get("controlType").and_then(Value::as_str) {
        if ct.eq_ignore_ascii_case("fixed") {
            return false;
        }
        if ct.eq_ignore_ascii_case("attenuation") || ct.eq_ignore_ascii_case("master") {
            return true;
        }
    }
    vol.get("level")
        .and_then(Value::as_f64)
        .is_some_and(|lvl| lvl.is_finite())
}

fn probe_cast_volume_support(host: &str, port: u16) -> bool {
    let Ok(handle) = host::net_tcp_connect(host, port, true, true, 1200) else {
        return false;
    };
    let mut supports_vol = false;
    let connected = send_cast_msg(
        handle,
        &CastMessage::json(RECEIVER_ID, NS_CONNECTION, &json!({ "type": "CONNECT" })),
    )
    .is_ok();
    if connected
        && send_cast_msg(
            handle,
            &CastMessage::json(
                RECEIVER_ID,
                NS_RECEIVER,
                &json!({ "type": "GET_STATUS", "requestId": 1 }),
            ),
        )
        .is_ok()
    {
        for _ in 0..4 {
            let Ok(Some(msg)) = read_cast_msg(handle, 1200) else {
                break;
            };
            if msg.namespace == NS_HEARTBEAT
                && msg
                    .payload_json()
                    .and_then(|v| v.get("type").and_then(Value::as_str).map(|s| s == "PING"))
                    .unwrap_or(false)
            {
                let _ = send_cast_msg(
                    handle,
                    &CastMessage::json(RECEIVER_ID, NS_HEARTBEAT, &json!({ "type": "PONG" })),
                );
                continue;
            }
            if msg.namespace == NS_RECEIVER
                && let Some(payload) = msg.payload_json()
                && payload.get("type").and_then(Value::as_str) == Some("RECEIVER_STATUS")
            {
                supports_vol = parse_cast_receiver_volume_support(&payload);
                break;
            }
        }
    }
    host::net_tcp_close(handle);
    supports_vol
}

fn build_cast_device_json(
    id: &str,
    name: &str,
    model: &str,
    host: &str,
    port: u16,
    supports_hardware_volume: bool,
) -> Value {
    json!({
        "id": id,
        "name": name,
        "manufacturer": "Google Cast",
        "model": model,
        "address": format!("{host}:{port}"),
        "position_resolution_ms": 10,
        "seek_resolution_ms": 10,
        "position_reporting_lead_ms": 250,
        "supports_prepare": true,
        "capabilities": {
            "supported_codecs": ["flac", "wav"],
            "native_sample_rates": [44100, 48000, 88200, 96000],
            "native_bit_depths": [16, 24],
            "max_sample_rate": 96000,
            "max_bit_depth": 24,
            "supports_gapless": false,
            "supports_seek": true,
            "supports_hardware_volume": supports_hardware_volume,
            "exclusive_hardware_path": true,
            "protocol_info": ["castv2-lossless-flac-wav-24bit-96khz"]
        }
    })
}

fn is_cast_attenuated(sess: &CastSession) -> bool {
    let is_digital_attenuation = sess
        .control_type
        .as_deref()
        .is_some_and(|ct| ct.eq_ignore_ascii_case("attenuation"));
    is_digital_attenuation && (sess.last_muted || sess.last_volume.is_some_and(|v| v < 100))
}

fn handle_load_stream(req: &Value, autoplay: bool) -> Value {
    let device_id = req.get("device_id").and_then(Value::as_str).unwrap_or("");
    let address = req.get("address").and_then(Value::as_str).unwrap_or("");
    let Some(stream) = req.get("stream") else {
        return json!({ "ok": false, "error": "missing stream payload" });
    };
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
    if sample_rate == 0 || sample_rate > 96_000 {
        return json!({
            "ok": false,
            "bit_perfect_blocked": true,
            "error": format!("Google Cast supports up to 96 kHz lossless — refusing to resample {sample_rate} Hz track")
        });
    }
    if bit_depth == 0 || bit_depth > 24 {
        return json!({
            "ok": false,
            "bit_perfect_blocked": true,
            "error": format!("Google Cast supports up to 24-bit lossless — refusing to truncate {bit_depth}-bit track")
        });
    }

    let (host, port) = parse_host_port(address, DEFAULT_CAST_PORT);
    let mut sess = match reconnect_session(device_id, &host, port) {
        Ok(s) => s,
        Err(e) => return json!({ "ok": false, "error": e }),
    };

    // Launch Default Media Receiver (`CC1AD845`)
    let launch_req = sess.req_id;
    sess.req_id += 1;
    if let Err(e) = send_cast_msg(
        sess.tcp_handle,
        &CastMessage::json(
            RECEIVER_ID,
            NS_RECEIVER,
            &json!({
                "type": "LAUNCH",
                "appId": CAST_DEFAULT_MEDIA_RECEIVER_APP_ID,
                "requestId": launch_req,
            }),
        ),
    ) {
        return json!({ "ok": false, "error": e });
    }

    if let Err(e) = wait_for_reply(
        device_id,
        &mut sess,
        NS_RECEIVER,
        "RECEIVER_STATUS",
        Some(launch_req),
        8,
    ) {
        return json!({ "ok": false, "error": e });
    }

    let Some(transport_id) = sess.transport_id.clone() else {
        return json!({ "ok": false, "error": "Cast receiver did not return Default Media Receiver transportId" });
    };

    // Connect virtual transport to the launched app
    if let Err(e) = send_cast_msg(
        sess.tcp_handle,
        &CastMessage::json(&transport_id, NS_CONNECTION, &json!({ "type": "CONNECT" })),
    ) {
        return json!({ "ok": false, "error": e });
    }

    let url = stream.get("url").and_then(Value::as_str).unwrap_or("");
    let mime = stream
        .get("mime_type")
        .and_then(Value::as_str)
        .unwrap_or("audio/flac");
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
    let duration_secs = track
        .and_then(|t| t.get("duration_ms"))
        .and_then(Value::as_u64)
        .unwrap_or(0) as f64
        / 1000.0;
    let images = stream
        .get("artwork_url")
        .and_then(Value::as_str)
        .map(|u| vec![json!({ "url": u })])
        .unwrap_or_default();

    let load_req = sess.req_id;
    sess.req_id += 1;
    let load_body = json!({
        "type": "LOAD",
        "requestId": load_req,
        "autoplay": autoplay,
        "currentTime": 0.0,
        "media": {
            "contentId": url,
            "contentType": mime,
            "streamType": "BUFFERED",
            "duration": duration_secs,
            "metadata": {
                "metadataType": 3,
                "title": title,
                "artist": artist,
                "albumName": album,
                "images": images,
            }
        }
    });

    if let Err(e) = send_cast_msg(
        sess.tcp_handle,
        &CastMessage::json(&transport_id, NS_MEDIA, &load_body),
    ) {
        return json!({ "ok": false, "error": e });
    }

    let _ = wait_for_reply(
        device_id,
        &mut sess,
        NS_MEDIA,
        "MEDIA_STATUS",
        Some(load_req),
        8,
    );
    if sess.last_status == "stopped" {
        sess.last_status = if autoplay { "playing" } else { "paused" }.into();
    }
    sess.track_finished = false;
    save_session(device_id, &sess);

    json!({
        "ok": true,
        "volume_attenuated": is_cast_attenuated(&sess),
        "volume": sess.last_volume,
        "muted": sess.last_muted,
        "position_resolution_ms": 10,
        "seek_resolution_ms": 10,
        "position_reporting_lead_ms": 250,
        "signal_path_detail": format!("Google Cast (CastV2) — direct lossless {} ({}-bit / {:.1} kHz, zero transcoding)", mime, bit_depth, sample_rate as f64 / 1000.0)
    })
}

fn handle_media_cmd(req: &Value, cmd_type: &str, seek_secs: Option<f64>) -> Value {
    let device_id = req.get("device_id").and_then(Value::as_str).unwrap_or("");
    let address = req.get("address").and_then(Value::as_str).unwrap_or("");
    let mut sess = match ensure_connected(device_id, address) {
        Ok(s) => s,
        Err(e) => return json!({ "ok": false, "error": e }),
    };
    let (Some(tid), Some(msid)) = (sess.transport_id.clone(), sess.media_session_id) else {
        if cmd_type == "STOP" {
            return json!({ "ok": true });
        }
        return json!({
            "ok": false,
            "error": format!("Chromecast '{device_id}' has no active media session for {cmd_type}")
        });
    };
    let req_id = sess.req_id;
    sess.req_id += 1;
    let mut body = json!({
        "type": cmd_type,
        "requestId": req_id,
        "mediaSessionId": msid,
    });
    if let Some(sec) = seek_secs {
        body["currentTime"] = json!(sec);
    }
    if let Err(e) = send_cast_msg(sess.tcp_handle, &CastMessage::json(&tid, NS_MEDIA, &body)) {
        invalidate_session_tcp(device_id, &mut sess);
        return json!({ "ok": false, "error": e });
    }
    if let Err(e) = wait_for_reply(
        device_id,
        &mut sess,
        NS_MEDIA,
        "MEDIA_STATUS",
        Some(req_id),
        6,
    ) {
        return json!({ "ok": false, "error": e });
    }
    save_session(device_id, &sess);
    json!({ "ok": true })
}

fn handle_receiver_volume(req: &Value, is_mute: bool) -> Value {
    let device_id = req.get("device_id").and_then(Value::as_str).unwrap_or("");
    let address = req.get("address").and_then(Value::as_str).unwrap_or("");
    let mut sess = match ensure_connected(device_id, address) {
        Ok(s) => s,
        Err(e) => return json!({ "ok": false, "error": e }),
    };
    if sess
        .control_type
        .as_deref()
        .is_some_and(|ct| ct.eq_ignore_ascii_case("fixed"))
    {
        return json!({
            "ok": false,
            "error": "Google Cast receiver output is fixed; volume control is unavailable"
        });
    }
    let req_id = sess.req_id;
    sess.req_id += 1;
    let vol_obj = if is_mute {
        let muted = req.get("muted").and_then(Value::as_bool).unwrap_or(false);
        sess.last_muted = muted;
        json!({ "muted": muted })
    } else {
        let vol = req.get("volume").and_then(Value::as_u64).unwrap_or(50).min(100);
        sess.last_volume = Some(vol as u8);
        json!({ "level": (vol as f64) / 100.0 })
    };
    let body = json!({
        "type": "SET_VOLUME",
        "requestId": req_id,
        "volume": vol_obj,
    });
    if let Err(e) = send_cast_msg(sess.tcp_handle, &CastMessage::json(RECEIVER_ID, NS_RECEIVER, &body)) {
        invalidate_session_tcp(device_id, &mut sess);
        return json!({ "ok": false, "error": e });
    }
    let _ = wait_for_reply(
        device_id,
        &mut sess,
        NS_RECEIVER,
        "RECEIVER_STATUS",
        Some(req_id),
        4,
    );
    save_session(device_id, &sess);
    json!({
        "ok": true,
        "volume_attenuated": is_cast_attenuated(&sess),
        "volume": sess.last_volume,
        "muted": sess.last_muted,
    })
}

fn handle_poll_state(req: &Value) -> Value {
    let device_id = req.get("device_id").and_then(Value::as_str).unwrap_or("");
    let address = req.get("address").and_then(Value::as_str).unwrap_or("");
    let Ok(mut sess) = ensure_connected(device_id, address) else {
        return json!({
            "status": "stopped",
            "position_ms": 0,
            "duration_ms": 0,
            "muted": false,
            "track_finished": false
        });
    };

    if let Some(tid) = sess.transport_id.clone() {
        let req_id = sess.req_id;
        sess.req_id += 1;
        let _ = send_cast_msg(
            sess.tcp_handle,
            &CastMessage::json(&tid, NS_MEDIA, &json!({ "type": "GET_STATUS", "requestId": req_id })),
        );
        let _ = wait_for_reply(
            device_id,
            &mut sess,
            NS_MEDIA,
            "MEDIA_STATUS",
            Some(req_id),
            6,
        );
    } else {
        let req_id = sess.req_id;
        sess.req_id += 1;
        let _ = send_cast_msg(
            sess.tcp_handle,
            &CastMessage::json(
                RECEIVER_ID,
                NS_RECEIVER,
                &json!({ "type": "GET_STATUS", "requestId": req_id }),
            ),
        );
        let _ = wait_for_reply(
            device_id,
            &mut sess,
            NS_RECEIVER,
            "RECEIVER_STATUS",
            Some(req_id),
            6,
        );
    }

    save_session(device_id, &sess);
    host::log(LogLevel::Debug, &format!("CastV2 poll_state: {}", sess.last_status));
    json!({
        "status": sess.last_status,
        "position_ms": sess.last_position_ms,
        "duration_ms": sess.last_duration_ms,
        "hardware_volume": sess.last_volume,
        "muted": sess.last_muted,
        "volume_attenuated": is_cast_attenuated(&sess),
        "track_finished": sess.track_finished,
    })
}

fn handle_poll_clock(req: &Value) -> Value {
    let device_id = req.get("device_id").and_then(Value::as_str).unwrap_or("");
    let address = req.get("address").and_then(Value::as_str).unwrap_or("");
    let mut sess = match ensure_connected(device_id, address) {
        Ok(s) => s,
        Err(e) => return json!({ "ok": false, "error": e }),
    };

    let Some(tid) = sess.transport_id.clone() else {
        return json!({
            "status": "stopped",
            "position_ms": 0,
            "position_resolution_ms": 10,
            "seek_resolution_ms": 10,
            "position_reporting_lead_ms": 250,
        });
    };

    let req_id = sess.req_id;
    sess.req_id += 1;
    if let Err(e) = send_cast_msg(
        sess.tcp_handle,
        &CastMessage::json(
            &tid,
            NS_MEDIA,
            &json!({ "type": "GET_STATUS", "requestId": req_id }),
        ),
    ) {
        invalidate_session_tcp(device_id, &mut sess);
        return json!({ "ok": false, "error": e });
    }

    match wait_for_reply(
        device_id,
        &mut sess,
        NS_MEDIA,
        "MEDIA_STATUS",
        Some(req_id),
        6,
    ) {
        Ok(Some(_)) => {
            save_session(device_id, &sess);
            json!({
                "status": sess.last_status,
                "position_ms": sess.last_position_ms,
                "position_resolution_ms": 10,
                "seek_resolution_ms": 10,
                "position_reporting_lead_ms": 250,
            })
        }
        Ok(None) => {
            save_session(device_id, &sess);
            json!({
                "ok": false,
                "error": "CastV2 GET_STATUS timed out without matching MEDIA_STATUS reply"
            })
        }
        Err(e) => json!({ "ok": false, "error": e }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_castv2_protobuf_roundtrip_and_malformed_rejection() {
        let payload = json!({ "type": "GET_STATUS", "requestId": 42 });
        let msg = CastMessage::json(RECEIVER_ID, NS_RECEIVER, &payload);
        let framed = msg.encode_framed();
        let body_len = u32::from_be_bytes([framed[0], framed[1], framed[2], framed[3]]) as usize;
        assert_eq!(body_len, framed.len() - 4);

        let decoded = CastMessage::decode_protobuf(&framed[4..]).unwrap();
        assert_eq!(decoded.protocol_version, 0);
        assert_eq!(decoded.source_id, SENDER_ID);
        assert_eq!(decoded.destination_id, RECEIVER_ID);
        assert_eq!(decoded.namespace, NS_RECEIVER);
        assert_eq!(decoded.payload_json().unwrap()["requestId"], 42);

        // Truncated varint / length-delimited field and invalid wire type must error cleanly.
        assert!(CastMessage::decode_protobuf(&[0x12, 0x7f, b'a']).is_err());
        assert!(CastMessage::decode_protobuf(&[0x0f]).is_err());
    }

    #[test]
    fn test_cast_receiver_volume_support_parsing() {
        let fixed = json!({ "status": { "volume": { "controlType": "fixed" } } });
        assert!(!parse_cast_receiver_volume_support(&fixed));

        let master = json!({ "status": { "volume": { "controlType": "master" } } });
        assert!(parse_cast_receiver_volume_support(&master));

        let attenuation = json!({ "status": { "volume": { "controlType": "attenuation" } } });
        assert!(parse_cast_receiver_volume_support(&attenuation));
    }
}

