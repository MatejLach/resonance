//! Official standalone Last.fm Scrobbler (`playback_observer`) `.rplugin` for Resonance.
//!
//! Implements Last.fm API 2.0 (`auth.getToken`, `auth.getSession`, `user.getInfo`,
//! `track.updateNowPlaying`, `track.scrobble`, `track.love`) with RFC 1321 MD5 request signing
//! and a persistent KV offline retry queue.

use resonance_plugin_sdk::host;
use resonance_plugin_sdk::{HostHttpRequest, HostHttpResponse, export_plugin_core, pack_ptr_len};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

export_plugin_core!();

const LASTFM_ENDPOINT: &str = "https://ws.audioscrobbler.com/2.0/";
const USER_AGENT: &str = "Resonance-Lastfm-Plugin/1.0.0 (https://resonance-player.org)";
const PENDING_TOKEN_KV_KEY: &str = "pending_auth_token";
const PENDING_SCROBBLES_KV_KEY: &str = "pending_scrobbles";
const MAX_QUEUED_SCROBBLES: usize = 50;
const MIN_SCROBBLE_DURATION_MS: u64 = 30_000;
const MAX_SCROBBLE_LISTEN_MS: u64 = 240_000;
const DEFAULT_RETRY_AFTER_SECS: u64 = 90;

#[derive(Debug, Clone)]
struct LastfmConfig {
    api_key: String,
    api_secret: String,
    session_key: String,
    username: String,
    scrobble_threshold_pct: u64,
    send_now_playing: bool,
    sync_loved_tracks: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PendingScrobble {
    artist: String,
    track: String,
    #[serde(default)]
    album: Option<String>,
    #[serde(default)]
    track_number: Option<u64>,
    #[serde(default)]
    duration_secs: Option<u64>,
    #[serde(default)]
    mbid: Option<String>,
    timestamp: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ApiError {
    RateLimited { retry_after_secs: u64, message: String },
    Transient { message: String },
    Permanent { message: String },
}

trait HttpTransport {
    fn request(&self, req: &HostHttpRequest) -> Result<HostHttpResponse, ApiError>;
}

trait KvStore {
    fn get(&self, key: &str) -> Option<Vec<u8>>;
    fn set(&self, key: &str, value: &[u8]);
}

struct WasmHostHttp;

impl HttpTransport for WasmHostHttp {
    fn request(&self, req: &HostHttpRequest) -> Result<HostHttpResponse, ApiError> {
        host::http_request(req).map_err(|_| ApiError::Transient {
            message: "Could not reach Last.fm. Check your internet connection and try again."
                .into(),
        })
    }
}

struct WasmHostKv;

impl KvStore for WasmHostKv {
    fn get(&self, key: &str) -> Option<Vec<u8>> {
        host::kv_get(key)
    }

    fn set(&self, key: &str, value: &[u8]) {
        let _ = host::kv_set(key, value);
    }
}

fn leak_json(val: &Value) -> i64 {
    let bytes = serde_json::to_vec(val).unwrap_or_else(|_| b"{}".to_vec());
    let len = bytes.len() as i32;
    let ptr = bytes.as_ptr() as i32;
    std::mem::forget(bytes);
    pack_ptr_len(ptr, len)
}

fn read_input_json(ptr: i32, len: i32) -> Result<Value, String> {
    if ptr == 0 || len <= 0 {
        return Err("empty input payload".into());
    }
    let slice = unsafe { std::slice::from_raw_parts(ptr as *const u8, len as usize) };
    serde_json::from_slice(slice).map_err(|e| format!("invalid JSON payload: {e}"))
}

#[unsafe(no_mangle)]
pub extern "C" fn res_event_call(ptr: i32, len: i32) -> i64 {
    let resp = match read_input_json(ptr, len) {
        Ok(req) => handle_event_call(&req, &WasmHostHttp, &WasmHostKv),
        Err(e) => json!({ "ok": false, "message": e }),
    };
    leak_json(&resp)
}

#[unsafe(no_mangle)]
pub extern "C" fn res_ui_action(ptr: i32, len: i32) -> i64 {
    let resp = match read_input_json(ptr, len) {
        Ok(req) => handle_ui_action(&req, &WasmHostHttp, &WasmHostKv),
        Err(e) => json!({ "ok": false, "message": e }),
    };
    leak_json(&resp)
}

fn parse_config(settings: &Map<String, Value>) -> LastfmConfig {
    let str_setting = |key: &str| -> String {
        settings
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let scrobble_threshold_pct = settings
        .get("scrobble_threshold_pct")
        .and_then(Value::as_u64)
        .or_else(|| {
            settings
                .get("scrobble_threshold_pct")
                .and_then(Value::as_f64)
                .map(|v| v.round() as u64)
        })
        .unwrap_or(50)
        .clamp(25, 95);
    let send_now_playing = settings
        .get("send_now_playing")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let sync_loved_tracks = settings
        .get("sync_loved_tracks")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    LastfmConfig {
        api_key: str_setting("api_key"),
        api_secret: str_setting("api_secret"),
        session_key: str_setting("session_key"),
        username: str_setting("username"),
        scrobble_threshold_pct,
        send_now_playing,
        sync_loved_tracks,
    }
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push('%');
                out.push(hex_digit(b >> 4));
                out.push(hex_digit(b & 0x0F));
            }
        }
    }
    out
}

fn hex_digit(n: u8) -> char {
    match n {
        0..=9 => (b'0' + n) as char,
        10..=15 => (b'A' + (n - 10)) as char,
        _ => '0',
    }
}

fn encode_form(params: &BTreeMap<String, String>) -> String {
    let mut out = String::new();
    for (idx, (k, v)) in params.iter().enumerate() {
        if idx > 0 {
            out.push('&');
        }
        out.push_str(&percent_encode(k));
        out.push('=');
        out.push_str(&percent_encode(v));
    }
    out
}

/// Last.fm API 2.0 signature: concatenate sorted `key + value` pairs (excluding `format` and `callback`),
/// append `api_secret`, and return the lowercase 32-char MD5 hex digest.
fn sign_params(params: &BTreeMap<String, String>, api_secret: &str) -> String {
    let mut raw = String::new();
    for (k, v) in params {
        if k == "format" || k == "callback" {
            continue;
        }
        raw.push_str(k);
        raw.push_str(v);
    }
    raw.push_str(api_secret);
    md5_hex(raw.as_bytes())
}

fn parse_lastfm_response(resp: &HostHttpResponse) -> Result<Value, ApiError> {
    if resp.status == 429 || resp.status == 503 {
        let retry_after_secs = resp
            .headers
            .get("retry-after")
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_RETRY_AFTER_SECS)
            .clamp(15, 600);
        return Err(ApiError::RateLimited {
            retry_after_secs,
            message: format!(
                "Last.fm is temporarily rate-limiting requests. Try again in about {retry_after_secs}s."
            ),
        });
    }
    if resp.status == 0 || resp.status >= 500 {
        return Err(ApiError::Transient {
            message: "Last.fm is temporarily unavailable. Pending scrobbles will retry automatically."
                .into(),
        });
    }

    let val: Value = serde_json::from_str(&resp.body).map_err(|_| ApiError::Transient {
        message: "Received an unexpected response from Last.fm.".into(),
    })?;

    if let Some(code) = val.get("error").and_then(Value::as_u64) {
        let msg = match code {
            4 | 9 => "Last.fm session is invalid or expired. Re-authorize your account in plugin settings.",
            10 => "Invalid Last.fm API key. Check your credentials in plugin settings.",
            11 | 16 => {
                return Err(ApiError::Transient {
                    message: "Last.fm service is temporarily unavailable. Will retry automatically."
                        .into(),
                });
            }
            13 => "Invalid Last.fm request signature. Check your API shared secret in plugin settings.",
            14 => "Authorization token has not been approved yet. Open the link in your browser and approve access first.",
            15 => "Authorization token has expired. Request a new authorization link and try again.",
            26 => "This Last.fm API key has been suspended.",
            29 => {
                return Err(ApiError::RateLimited {
                    retry_after_secs: DEFAULT_RETRY_AFTER_SECS,
                    message: "Last.fm rate limit exceeded. Will retry automatically shortly.".into(),
                });
            }
            _ => val
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Last.fm declined the request."),
        };
        return Err(ApiError::Permanent {
            message: msg.to_string(),
        });
    }

    if resp.status < 200 || resp.status >= 300 {
        return Err(ApiError::Permanent {
            message: format!("Last.fm returned HTTP {}.", resp.status),
        });
    }

    Ok(val)
}

fn call_lastfm_get(
    http: &dyn HttpTransport,
    mut params: BTreeMap<String, String>,
    api_secret: Option<&str>,
) -> Result<Value, ApiError> {
    if let Some(secret) = api_secret {
        let sig = sign_params(&params, secret);
        params.insert("api_sig".into(), sig);
    }
    params.insert("format".into(), "json".into());

    let url = format!("{LASTFM_ENDPOINT}?{}", encode_form(&params));
    let mut headers = BTreeMap::new();
    headers.insert("User-Agent".into(), USER_AGENT.into());
    headers.insert("Accept".into(), "application/json".into());

    let resp = http.request(&HostHttpRequest {
        method: "GET".into(),
        url,
        headers,
        body: None,
    })?;
    parse_lastfm_response(&resp)
}

fn call_lastfm_post(
    http: &dyn HttpTransport,
    mut params: BTreeMap<String, String>,
    api_secret: &str,
) -> Result<Value, ApiError> {
    let sig = sign_params(&params, api_secret);
    params.insert("api_sig".into(), sig);
    params.insert("format".into(), "json".into());

    let body = encode_form(&params);
    let mut headers = BTreeMap::new();
    headers.insert("User-Agent".into(), USER_AGENT.into());
    headers.insert("Accept".into(), "application/json".into());
    headers.insert(
        "Content-Type".into(),
        "application/x-www-form-urlencoded".into(),
    );

    let resp = http.request(&HostHttpRequest {
        method: "POST".into(),
        url: LASTFM_ENDPOINT.into(),
        headers,
        body: Some(body),
    })?;
    parse_lastfm_response(&resp)
}

fn api_error_json(err: ApiError) -> Value {
    match err {
        ApiError::RateLimited {
            retry_after_secs,
            message,
        } => json!({
            "ok": false,
            "rate_limited": true,
            "retry_after_secs": retry_after_secs,
            "message": message,
        }),
        ApiError::Transient { message } | ApiError::Permanent { message } => json!({
            "ok": false,
            "message": message,
        }),
    }
}

fn load_pending_scrobbles(kv: &dyn KvStore) -> Vec<PendingScrobble> {
    kv.get(PENDING_SCROBBLES_KV_KEY)
        .and_then(|bytes| serde_json::from_slice::<Vec<PendingScrobble>>(&bytes).ok())
        .unwrap_or_default()
}

fn save_pending_scrobbles(kv: &dyn KvStore, queue: &[PendingScrobble]) {
    if let Ok(bytes) = serde_json::to_vec(queue) {
        kv.set(PENDING_SCROBBLES_KV_KEY, &bytes);
    }
}

fn submit_scrobble_batch(
    http: &dyn HttpTransport,
    cfg: &LastfmConfig,
    batch: &[PendingScrobble],
) -> Result<Value, ApiError> {
    let mut params = BTreeMap::new();
    params.insert("method".into(), "track.scrobble".into());
    params.insert("api_key".into(), cfg.api_key.clone());
    params.insert("sk".into(), cfg.session_key.clone());

    for (idx, item) in batch.iter().take(MAX_QUEUED_SCROBBLES).enumerate() {
        params.insert(format!("artist[{idx}]"), item.artist.clone());
        params.insert(format!("track[{idx}]"), item.track.clone());
        params.insert(format!("timestamp[{idx}]"), item.timestamp.to_string());
        if let Some(ref album) = item.album
            && !album.is_empty()
        {
            params.insert(format!("album[{idx}]"), album.clone());
        }
        if let Some(num) = item.track_number
            && num > 0
        {
            params.insert(format!("trackNumber[{idx}]"), num.to_string());
        }
        if let Some(dur) = item.duration_secs
            && dur > 0
        {
            params.insert(format!("duration[{idx}]"), dur.to_string());
        }
        if let Some(ref mbid) = item.mbid
            && !mbid.is_empty()
        {
            params.insert(format!("mbid[{idx}]"), mbid.clone());
        }
    }
    call_lastfm_post(http, params, &cfg.api_secret)
}

fn verify_connection(http: &dyn HttpTransport, cfg: &LastfmConfig) -> Value {
    if cfg.api_key.is_empty() || cfg.api_secret.is_empty() {
        return json!({
            "ok": false,
            "message": "Enter your Last.fm API key and shared secret in plugin settings first.",
        });
    }
    if cfg.session_key.is_empty() {
        return json!({
            "ok": false,
            "message": "Not authorized yet. Click Get Authorization Link, approve Resonance in your browser, then click Complete Authorization.",
        });
    }
    let mut params = BTreeMap::new();
    params.insert("method".into(), "user.getInfo".into());
    params.insert("api_key".into(), cfg.api_key.clone());
    params.insert("sk".into(), cfg.session_key.clone());
    if !cfg.username.is_empty() {
        params.insert("user".into(), cfg.username.clone());
    }

    match call_lastfm_get(http, params, Some(&cfg.api_secret)) {
        Ok(val) => {
            let name = val
                .pointer("/user/name")
                .and_then(Value::as_str)
                .unwrap_or(&cfg.username);
            let playcount = val
                .pointer("/user/playcount")
                .and_then(Value::as_str)
                .unwrap_or("0");
            let message = if name.is_empty() {
                "Connected to Last.fm.".to_string()
            } else {
                format!("Connected to Last.fm as {name} ({playcount} scrobbles).")
            };
            json!({
                "ok": true,
                "message": message,
                "account": if name.is_empty() { Value::Null } else { Value::String(name.to_string()) },
            })
        }
        Err(e) => api_error_json(e),
    }
}

fn handle_ui_action(req: &Value, http: &dyn HttpTransport, kv: &dyn KvStore) -> Value {
    let action_id = req.get("action_id").and_then(Value::as_str).unwrap_or("");
    let settings = req
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let cfg = parse_config(&settings);

    match action_id {
        "get_auth_url" => {
            if cfg.api_key.is_empty() || cfg.api_secret.is_empty() {
                return json!({
                    "ok": false,
                    "message": "Enter and save your Last.fm API key and shared secret first.",
                });
            }
            let mut params = BTreeMap::new();
            params.insert("method".into(), "auth.getToken".into());
            params.insert("api_key".into(), cfg.api_key.clone());
            match call_lastfm_get(http, params, Some(&cfg.api_secret)) {
                Ok(val) => {
                    let Some(token) = val.get("token").and_then(Value::as_str) else {
                        return json!({
                            "ok": false,
                            "message": "Last.fm did not return an authorization token.",
                        });
                    };
                    kv.set(PENDING_TOKEN_KV_KEY, token.as_bytes());
                    let auth_url = format!(
                        "https://www.last.fm/api/auth/?api_key={}&token={}",
                        percent_encode(&cfg.api_key),
                        percent_encode(token),
                    );
                    json!({
                        "ok": true,
                        "message": format!("Open this link in your browser to approve Resonance, then click Complete Authorization:\n{auth_url}"),
                    })
                }
                Err(e) => api_error_json(e),
            }
        }
        "complete_auth" => {
            if cfg.api_key.is_empty() || cfg.api_secret.is_empty() {
                return json!({
                    "ok": false,
                    "message": "Enter your Last.fm API key and shared secret first.",
                });
            }
            let Some(token_bytes) = kv.get(PENDING_TOKEN_KV_KEY) else {
                return json!({
                    "ok": false,
                    "message": "No pending authorization token. Click Get Authorization Link first.",
                });
            };
            let token = String::from_utf8(token_bytes).unwrap_or_default();
            if token.trim().is_empty() {
                return json!({
                    "ok": false,
                    "message": "No pending authorization token. Click Get Authorization Link first.",
                });
            }

            let mut params = BTreeMap::new();
            params.insert("method".into(), "auth.getSession".into());
            params.insert("api_key".into(), cfg.api_key.clone());
            params.insert("token".into(), token.trim().to_string());
            match call_lastfm_get(http, params, Some(&cfg.api_secret)) {
                Ok(val) => {
                    let sk = val
                        .pointer("/session/key")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let name = val
                        .pointer("/session/name")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if sk.is_empty() {
                        return json!({
                            "ok": false,
                            "message": "Last.fm did not return a session key.",
                        });
                    }
                    kv.set(PENDING_TOKEN_KV_KEY, b"");
                    json!({
                        "ok": true,
                        "message": format!("Authorized Last.fm account '{name}'. Session key saved."),
                        "settings_patch": {
                            "session_key": sk,
                            "username": name,
                        },
                    })
                }
                Err(e) => api_error_json(e),
            }
        }
        "verify_connection" => verify_connection(http, &cfg),
        _ => json!({ "ok": false, "message": format!("Unknown action '{action_id}'.") }),
    }
}

fn handle_event_call(req: &Value, http: &dyn HttpTransport, kv: &dyn KvStore) -> Value {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    let settings = req
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let cfg = parse_config(&settings);

    match op {
        "test_connection" => verify_connection(http, &cfg),
        "now_playing" => {
            if !cfg.send_now_playing {
                return json!({ "ok": true, "skipped": true });
            }
            if cfg.api_key.is_empty() || cfg.api_secret.is_empty() || cfg.session_key.is_empty() {
                return json!({ "ok": false, "message": "Last.fm credentials not configured." });
            }

            // Flush any previously queued offline scrobbles Opportunistically.
            let pending = load_pending_scrobbles(kv);
            if !pending.is_empty() && submit_scrobble_batch(http, &cfg, &pending).is_ok() {
                save_pending_scrobbles(kv, &[]);
            }

            let Some(track) = req.get("track").and_then(Value::as_object) else {
                return json!({ "ok": false, "message": "Missing track metadata." });
            };
            let artist = track
                .get("artist")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let title = track
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if artist.is_empty() || title.is_empty() {
                return json!({ "ok": true, "skipped": true });
            }

            let mut params = BTreeMap::new();
            params.insert("method".into(), "track.updateNowPlaying".into());
            params.insert("api_key".into(), cfg.api_key.clone());
            params.insert("sk".into(), cfg.session_key.clone());
            params.insert("artist".into(), artist.to_string());
            params.insert("track".into(), title.to_string());
            if let Some(album) = track.get("album").and_then(Value::as_str).map(str::trim)
                && !album.is_empty()
            {
                params.insert("album".into(), album.to_string());
            }
            if let Some(num) = track.get("track_number").and_then(Value::as_u64)
                && num > 0
            {
                params.insert("trackNumber".into(), num.to_string());
            }
            if let Some(dur_ms) = track.get("duration_ms").and_then(Value::as_u64)
                && dur_ms >= 1000
            {
                params.insert("duration".into(), (dur_ms / 1000).to_string());
            }
            if let Some(mbid) = track
                .get("musicbrainz_recording_id")
                .and_then(Value::as_str)
                .map(str::trim)
                && !mbid.is_empty()
            {
                params.insert("mbid".into(), mbid.to_string());
            }

            match call_lastfm_post(http, params, &cfg.api_secret) {
                Ok(_) => json!({ "ok": true }),
                Err(e) => api_error_json(e),
            }
        }
        "scrobble" => {
            if cfg.api_key.is_empty() || cfg.api_secret.is_empty() || cfg.session_key.is_empty() {
                return json!({ "ok": false, "message": "Last.fm credentials not configured." });
            }
            let Some(track) = req.get("track").and_then(Value::as_object) else {
                return json!({ "ok": false, "message": "Missing track metadata." });
            };
            let artist = track
                .get("artist")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let title = track
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if artist.is_empty() || title.is_empty() {
                return json!({ "ok": true, "skipped": true });
            }

            let track_duration_ms = req
                .get("track_duration_ms")
                .and_then(Value::as_u64)
                .or_else(|| track.get("duration_ms").and_then(Value::as_u64))
                .unwrap_or(0);
            let listened_ms = req.get("listened_ms").and_then(Value::as_u64).unwrap_or(0);
            let completed = req
                .get("completed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let skipped_early = req
                .get("skipped_early")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            if track_duration_ms < MIN_SCROBBLE_DURATION_MS || skipped_early {
                return json!({ "ok": true, "scrobbled": false, "reason": "below_threshold" });
            }
            let meets_pct = listened_ms
                .saturating_mul(100)
                >= track_duration_ms.saturating_mul(cfg.scrobble_threshold_pct);
            if !completed && !meets_pct && listened_ms < MAX_SCROBBLE_LISTEN_MS {
                return json!({ "ok": true, "scrobbled": false, "reason": "below_threshold" });
            }

            let timestamp = req
                .get("started_at")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let entry = PendingScrobble {
                artist: artist.to_string(),
                track: title.to_string(),
                album: track
                    .get("album")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string),
                track_number: track.get("track_number").and_then(Value::as_u64),
                duration_secs: if track_duration_ms >= 1000 {
                    Some(track_duration_ms / 1000)
                } else {
                    None
                },
                mbid: track
                    .get("musicbrainz_recording_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string),
                timestamp,
            };

            let mut queue = load_pending_scrobbles(kv);
            queue.push(entry);
            if queue.len() > MAX_QUEUED_SCROBBLES {
                let overflow = queue.len() - MAX_QUEUED_SCROBBLES;
                queue.drain(0..overflow);
            }

            match submit_scrobble_batch(http, &cfg, &queue) {
                Ok(_) => {
                    let count = queue.len();
                    save_pending_scrobbles(kv, &[]);
                    json!({ "ok": true, "scrobbled": true, "submitted": count })
                }
                Err(err @ ApiError::Transient { .. }) | Err(err @ ApiError::RateLimited { .. }) => {
                    save_pending_scrobbles(kv, &queue);
                    let mut resp = api_error_json(err);
                    if let Some(obj) = resp.as_object_mut() {
                        obj.insert("queued".into(), Value::from(queue.len()));
                    }
                    resp
                }
                Err(err @ ApiError::Permanent { .. }) => {
                    save_pending_scrobbles(kv, &[]);
                    api_error_json(err)
                }
            }
        }
        "feedback" => {
            if !cfg.sync_loved_tracks {
                return json!({ "ok": true, "skipped": true });
            }
            let action = req.get("action").and_then(Value::as_str).unwrap_or("");
            if action != "love" {
                return json!({ "ok": true, "skipped": true });
            }
            if cfg.api_key.is_empty() || cfg.api_secret.is_empty() || cfg.session_key.is_empty() {
                return json!({ "ok": false, "message": "Last.fm credentials not configured." });
            }
            let Some(track) = req.get("track").and_then(Value::as_object) else {
                return json!({ "ok": true, "skipped": true });
            };
            let artist = track
                .get("artist")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let title = track
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if artist.is_empty() || title.is_empty() {
                return json!({ "ok": true, "skipped": true });
            }
            let mut params = BTreeMap::new();
            params.insert("method".into(), "track.love".into());
            params.insert("api_key".into(), cfg.api_key.clone());
            params.insert("sk".into(), cfg.session_key.clone());
            params.insert("artist".into(), artist.to_string());
            params.insert("track".into(), title.to_string());
            match call_lastfm_post(http, params, &cfg.api_secret) {
                Ok(_) => json!({ "ok": true, "loved": true }),
                Err(e) => api_error_json(e),
            }
        }
        _ => json!({ "ok": true, "ignored": true }),
    }
}

/// Pure-Rust RFC 1321 MD5 implementation used solely for Last.fm API 2.0 `api_sig` signing.
fn md5_hex(data: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
        5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20,
        4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
        6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
        0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
        0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
        0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
        0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
        0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
        0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x6745_2301;
    let mut b0: u32 = 0xefcd_ab89;
    let mut c0: u32 = 0x98ba_dcfe;
    let mut d0: u32 = 0x1032_5476;

    for chunk in msg.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            let off = i * 4;
            *word = u32::from_le_bytes([
                chunk[off],
                chunk[off + 1],
                chunk[off + 2],
                chunk[off + 3],
            ]);
        }

        let mut a = a0;
        let mut b = b0;
        let mut c = c0;
        let mut d = d0;

        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }

        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut digest = [0u8; 16];
    digest[0..4].copy_from_slice(&a0.to_le_bytes());
    digest[4..8].copy_from_slice(&b0.to_le_bytes());
    digest[8..12].copy_from_slice(&c0.to_le_bytes());
    digest[12..16].copy_from_slice(&d0.to_le_bytes());

    let mut hex = String::with_capacity(32);
    for b in digest {
        hex.push(hex_lower(b >> 4));
        hex.push(hex_lower(b & 0x0F));
    }
    hex
}

fn hex_lower(n: u8) -> char {
    match n {
        0..=9 => (b'0' + n) as char,
        10..=15 => (b'a' + (n - 10)) as char,
        _ => '0',
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn md5_matches_rfc1321_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"a"), "0cc175b9c0f1b6a831c399e269772661");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"message digest"),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
        assert_eq!(
            md5_hex(b"abcdefghijklmnopqrstuvwxyz"),
            "c3fcd3d76192e4007dfb496cca67e13b"
        );
    }

    #[test]
    fn lastfm_api_signature_excludes_format_and_sorts_keys() {
        let mut p = BTreeMap::new();
        p.insert("method".into(), "auth.getSession".into());
        p.insert("api_key".into(), "key123".into());
        p.insert("token".into(), "tok456".into());
        p.insert("format".into(), "json".into());
        let sig = sign_params(&p, "sec789");
        assert_eq!(
            sig,
            md5_hex(b"api_keykey123methodauth.getSessiontokentok456sec789")
        );
    }

    struct MockKv(RefCell<BTreeMap<String, Vec<u8>>>);
    impl KvStore for MockKv {
        fn get(&self, key: &str) -> Option<Vec<u8>> {
            self.0.borrow().get(key).cloned()
        }
        fn set(&self, key: &str, value: &[u8]) {
            self.0.borrow_mut().insert(key.to_string(), value.to_vec());
        }
    }

    struct MockHttp {
        responses: RefCell<Vec<Result<HostHttpResponse, ApiError>>>,
        captured: RefCell<Vec<HostHttpRequest>>,
    }
    impl HttpTransport for MockHttp {
        fn request(&self, req: &HostHttpRequest) -> Result<HostHttpResponse, ApiError> {
            self.captured.borrow_mut().push(req.clone());
            self.responses.borrow_mut().remove(0)
        }
    }

    #[test]
    fn scrobble_queues_on_offline_failure_and_flushes_later() {
        let kv = MockKv(RefCell::new(BTreeMap::new()));
        let http = MockHttp {
            responses: RefCell::new(vec![
                Err(ApiError::Transient {
                    message: "offline".into(),
                }),
                Ok(HostHttpResponse {
                    status: 200,
                    headers: BTreeMap::new(),
                    body: r#"{"scrobbles":{"@attr":{"accepted":2}}}"#.into(),
                    error: None,
                }),
            ]),
            captured: RefCell::new(Vec::new()),
        };

        let settings = json!({
            "api_key": "k",
            "api_secret": "s",
            "session_key": "sk",
            "scrobble_threshold_pct": 50
        });

        let ev1 = json!({
            "op": "scrobble",
            "settings": settings,
            "started_at": 1700000000,
            "listened_ms": 180000,
            "track_duration_ms": 200000,
            "completed": true,
            "skipped_early": false,
            "track": { "artist": "Tool", "title": "Lateralus", "album": "Lateralus", "duration_ms": 200000 }
        });
        let r1 = handle_event_call(&ev1, &http, &kv);
        assert_eq!(r1["ok"], false);
        assert_eq!(r1["queued"], 1);
        assert_eq!(load_pending_scrobbles(&kv).len(), 1);

        let ev2 = json!({
            "op": "scrobble",
            "settings": settings,
            "started_at": 1700000300,
            "listened_ms": 190000,
            "track_duration_ms": 210000,
            "completed": true,
            "skipped_early": false,
            "track": { "artist": "Tool", "title": "Disposition", "album": "Lateralus", "duration_ms": 210000 }
        });
        let r2 = handle_event_call(&ev2, &http, &kv);
        assert_eq!(r2["ok"], true);
        assert_eq!(r2["submitted"], 2);
        assert!(load_pending_scrobbles(&kv).is_empty());

        let sent = http.captured.borrow();
        let body = sent[1].body.as_deref().unwrap();
        assert!(body.contains("track%5B0%5D=Lateralus"));
        assert!(body.contains("track%5B1%5D=Disposition"));
    }
}
