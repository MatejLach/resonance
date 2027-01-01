//! Official standalone Plex Media Server bit-perfect lossless Music Source `.rplugin` for Resonance.
//!
//! Authentication (zero developer API keys required):
//! - Official Plex v2 PIN OAuth (`POST https://plex.tv/api/v2/pins?strong=true` +
//!   `GET https://plex.tv/api/v2/pins/{id}`): users simply visit `https://plex.tv/link`
//!   and approve the code — no developer keys or manual token hunting required
//! - Automatic Plex Media Server discovery via `GET https://plex.tv/api/v2/resources`
//!   (preferring local LAN connections, with automatic fallback to `*.plex.direct` TLS).
//!
//! Lossless guarantee:
//! - Every track resolves its original media file part key (`/library/parts/.../file.flac`)
//!   and streams directly with `?download=1` + `X-Plex-Token`, bypassing Plex's transcoder
//!   completely for bit-exact lossless playback.

use resonance_plugin_sdk::host;
use resonance_plugin_sdk::{HostHttpRequest, LogLevel, export_plugin_core, pack_ptr_len};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

export_plugin_core!();

const PLEX_CLIENT_ID: &str = "resonance-plex-plugin-v1";
const PLEX_PRODUCT: &str = "Resonance";
const PLEX_VERSION: &str = "1.0.0";
const DEFAULT_PLEX_TV_BASE: &str = "https://plex.tv";
const KV_SESSION_KEY: &str = "plex_session";
const KV_PIN_KEY: &str = "plex_pending_pin";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PlexSession {
    auth_token: String,
    server_url: String,
    server_name: String,
    username: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingPlexPin {
    auth_base: String,
    pin_id: u64,
    code: String,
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
pub extern "C" fn res_source_call(ptr: i32, len: i32) -> i64 {
    let resp = match read_input_json(ptr, len) {
        Ok(req) => handle_source_call(&req),
        Err(e) => json!({ "ok": false, "error": e, "message": e }),
    };
    leak_json(&resp)
}

#[unsafe(no_mangle)]
pub extern "C" fn res_ui_action(ptr: i32, len: i32) -> i64 {
    let resp = match read_input_json(ptr, len) {
        Ok(req) => handle_ui_action(&req),
        Err(e) => json!({ "ok": false, "message": e }),
    };
    leak_json(&resp)
}

fn setting_str<'a>(settings: &'a Map<String, Value>, key: &str) -> &'a str {
    settings.get(key).and_then(Value::as_str).unwrap_or("").trim()
}

fn setting_bool(settings: &Map<String, Value>, key: &str, default: bool) -> bool {
    settings.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn auth_base_url(settings: &Map<String, Value>) -> String {
    let custom = setting_str(settings, "plex_auth_base").trim_end_matches('/');
    if custom.is_empty() {
        DEFAULT_PLEX_TV_BASE.to_string()
    } else {
        custom.to_string()
    }
}

fn plex_headers(token: Option<&str>) -> BTreeMap<String, String> {
    let mut h = BTreeMap::new();
    h.insert("Accept".into(), "application/json".into());
    h.insert("X-Plex-Product".into(), PLEX_PRODUCT.into());
    h.insert("X-Plex-Version".into(), PLEX_VERSION.into());
    h.insert("X-Plex-Client-Identifier".into(), PLEX_CLIENT_ID.into());
    h.insert("X-Plex-Device".into(), "Resonance Music Server".into());
    h.insert("X-Plex-Platform".into(), "Linux".into());
    if let Some(tok) = token
        && !tok.is_empty()
    {
        h.insert("X-Plex-Token".into(), tok.to_string());
    }
    h
}

fn load_session() -> Option<PlexSession> {
    let raw = host::kv_get(KV_SESSION_KEY)?;
    serde_json::from_slice(&raw).ok()
}

fn save_session(sess: &PlexSession) {
    if let Ok(bytes) = serde_json::to_vec(sess) {
        let _ = host::kv_set(KV_SESSION_KEY, &bytes);
    }
}

const KV_SECTION_KEY: &str = "plex_music_section";

fn clear_session() {
    let _ = host::kv_set(KV_SESSION_KEY, b"");
    let _ = host::kv_set(KV_PIN_KEY, b"");
    let _ = host::kv_set(KV_SECTION_KEY, b"");
}

fn resolve_active_session(settings: &Map<String, Value>) -> Result<PlexSession, String> {
    let mut sess = load_session().ok_or_else(|| {
        "Not signed in to Plex yet. Click 'Start Plex Sign-In', approve the code at plex.tv/link, then click 'Complete Plex Sign-In'."
            .to_string()
    })?;
    if sess.auth_token.is_empty() {
        return Err("Saved Plex session is empty. Please sign in with Plex PIN again.".into());
    }
    let configured_url = setting_str(settings, "server_url").trim_end_matches('/');
    if !configured_url.is_empty() {
        sess.server_url = configured_url.to_string();
    }
    if sess.server_url.is_empty() {
        return Err(
            "No Plex Media Server URL configured or discovered. Click 'Discover Servers' or enter your Plex Server URL."
                .into(),
        );
    }
    Ok(sess)
}

/// Discover Plex Media Servers associated with `auth_token`, preferring local LAN connections.
fn discover_plex_servers(
    auth_base: &str,
    auth_token: &str,
) -> Result<Vec<(String, String, String)>, String> {
    let resp = host::http_request(&HostHttpRequest {
        method: "GET".into(),
        url: format!("{auth_base}/api/v2/resources?includeHttps=1&includeRelay=0"),
        headers: plex_headers(Some(auth_token)),
        body: None,
    })?;
    if !(200..300).contains(&resp.status) {
        return Err(format!("Plex server discovery failed (HTTP {})", resp.status));
    }
    let parsed: Value = serde_json::from_str(&resp.body)
        .map_err(|e| format!("invalid Plex resources JSON: {e}"))?;
    let devices = parsed.as_array().cloned().unwrap_or_default();

    let mut servers = Vec::new();
    for dev in devices {
        let provides = dev.get("provides").and_then(Value::as_str).unwrap_or("");
        if !provides.split(',').any(|p| p.trim() == "server") {
            continue;
        }
        let name = dev
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("Plex Media Server")
            .to_string();
        let dev_token = dev
            .get("accessToken")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(auth_token)
            .to_string();

        if let Some(conns) = dev.get("connections").and_then(Value::as_array) {
            // Prefer non-relay local LAN connection first, then remote HTTPS
            let preferred = conns
                .iter()
                .find(|c| {
                    c.get("local").and_then(Value::as_bool) == Some(true)
                        && c.get("relay").and_then(Value::as_bool) != Some(true)
                })
                .or_else(|| {
                    conns
                        .iter()
                        .find(|c| c.get("relay").and_then(Value::as_bool) != Some(true))
                })
                .or_else(|| conns.first());

            if let Some(uri) = preferred
                .and_then(|c| c.get("uri"))
                .and_then(Value::as_str)
                .map(|s| s.trim_end_matches('/').to_string())
                .filter(|s| !s.is_empty())
            {
                servers.push((name, uri, dev_token));
            }
        }
    }
    Ok(servers)
}

fn fetch_plex_username(auth_base: &str, auth_token: &str) -> String {
    host::http_request(&HostHttpRequest {
        method: "GET".into(),
        url: format!("{auth_base}/api/v2/user"),
        headers: plex_headers(Some(auth_token)),
        body: None,
    })
    .ok()
    .and_then(|r| serde_json::from_str::<Value>(&r.body).ok())
    .and_then(|v| {
        v.get("username")
            .or_else(|| v.get("title"))
            .or_else(|| v.get("email"))
            .and_then(Value::as_str)
            .map(ToString::to_string)
    })
    .unwrap_or_else(|| "Plex User".to_string())
}

fn handle_ui_action(req: &Value) -> Value {
    let action_id = req.get("action_id").and_then(Value::as_str).unwrap_or("");
    let settings = req
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let auth_base = auth_base_url(&settings);

    match action_id {
        "plex_pin_start" => {
            let resp = match host::http_request(&HostHttpRequest {
                method: "POST".into(),
                url: format!("{auth_base}/api/v2/pins?strong=true"),
                headers: plex_headers(None),
                body: None,
            }) {
                Ok(r) => r,
                Err(e) => {
                    return json!({
                        "ok": false,
                        "message": format!("Failed contacting plex.tv to create a sign-in PIN: {e}"),
                    });
                }
            };
            if !(200..300).contains(&resp.status) {
                return json!({
                    "ok": false,
                    "message": format!("Plex PIN creation failed (HTTP {})", resp.status),
                });
            }
            let parsed: Value = match serde_json::from_str(&resp.body) {
                Ok(v) => v,
                Err(e) => {
                    return json!({
                        "ok": false,
                        "message": format!("Invalid Plex PIN response: {e}"),
                    });
                }
            };
            let Some(pin_id) = parsed.get("id").and_then(Value::as_u64) else {
                return json!({ "ok": false, "message": "Plex PIN response missing id." });
            };
            let Some(code) = parsed
                .get("code")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return json!({ "ok": false, "message": "Plex PIN response missing code." });
            };

            let pending = PendingPlexPin {
                auth_base: auth_base.clone(),
                pin_id,
                code: code.to_string(),
            };
            if let Ok(bytes) = serde_json::to_vec(&pending) {
                let _ = host::kv_set(KV_PIN_KEY, &bytes);
            }

            let auth_link = format!(
                "https://app.plex.tv/auth#?clientID={PLEX_CLIENT_ID}&code={code}&context%5Bdevice%5D%5Bproduct%5D={PLEX_PRODUCT}"
            );
            json!({
                "ok": true,
                "message": format!("Plex Code: {code} — Visit https://plex.tv/link (or {auth_link}) to approve Resonance, then click 'Complete Plex Sign-In'."),
            })
        }
        "plex_pin_complete" => {
            let Some(raw) = host::kv_get(KV_PIN_KEY) else {
                return json!({
                    "ok": false,
                    "message": "No pending Plex sign-in code. Click 'Start Plex Sign-In' first.",
                });
            };
            let pending: PendingPlexPin = match serde_json::from_slice(&raw) {
                Ok(p) => p,
                Err(_) => {
                    return json!({
                        "ok": false,
                        "message": "No pending Plex sign-in code. Click 'Start Plex Sign-In' first.",
                    });
                }
            };
            let resp = match host::http_request(&HostHttpRequest {
                method: "GET".into(),
                url: format!("{}/api/v2/pins/{}", pending.auth_base, pending.pin_id),
                headers: plex_headers(None),
                body: None,
            }) {
                Ok(r) => r,
                Err(e) => {
                    return json!({
                        "ok": false,
                        "message": format!("Failed checking Plex PIN status: {e}"),
                    });
                }
            };
            if !(200..300).contains(&resp.status) {
                return json!({
                    "ok": false,
                    "message": format!("Plex PIN check returned HTTP {}", resp.status),
                });
            }
            let parsed: Value = match serde_json::from_str(&resp.body) {
                Ok(v) => v,
                Err(e) => {
                    return json!({ "ok": false, "message": format!("Invalid Plex PIN JSON: {e}") });
                }
            };
            let Some(token) = parsed
                .get("authToken")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return json!({
                    "ok": false,
                    "message": format!("Code {} is not authorized yet. Approve it at https://plex.tv/link and click 'Complete Plex Sign-In' again.", pending.code),
                });
            };

            let username = fetch_plex_username(&pending.auth_base, token);
            let manual_url = setting_str(&settings, "server_url").trim_end_matches('/');
            let mut chosen_url = manual_url.to_string();
            let mut chosen_name = "Plex Media Server".to_string();
            let mut chosen_token = token.to_string();
            let mut settings_patch = Map::new();

            if let Ok(servers) = discover_plex_servers(&pending.auth_base, token)
                && let Some((name, uri, srv_tok)) = servers.first()
            {
                chosen_name = name.clone();
                if chosen_url.is_empty() {
                    chosen_url = uri.clone();
                    chosen_token = srv_tok.clone();
                    settings_patch.insert("server_url".into(), Value::String(chosen_url.clone()));
                }
            }

            save_session(&PlexSession {
                auth_token: chosen_token,
                server_url: chosen_url.clone(),
                server_name: chosen_name.clone(),
                username: username.clone(),
            });
            let _ = host::kv_set(KV_PIN_KEY, b"");

            let msg = if chosen_url.is_empty() {
                format!("Signed in to Plex as '{username}'. Enter your Plex Server URL in settings and click Sync.")
            } else {
                format!("Signed in to Plex as '{username}' — connected to '{chosen_name}' ({chosen_url})!")
            };
            json!({
                "ok": true,
                "message": msg,
                "settings": settings_patch,
            })
        }
        "discover_servers" => {
            let Some(mut sess) = load_session() else {
                return json!({
                    "ok": false,
                    "message": "Sign in with 'Start Plex Sign-In' first before discovering servers.",
                });
            };
            match discover_plex_servers(&auth_base, &sess.auth_token) {
                Ok(servers) if !servers.is_empty() => {
                    let (name, uri, srv_tok) = servers[0].clone();
                    sess.server_name = name.clone();
                    sess.server_url = uri.clone();
                    sess.auth_token = srv_tok;
                    save_session(&sess);
                    let list: Vec<String> = servers
                        .iter()
                        .map(|(n, u, _)| format!("{n} ({u})"))
                        .collect();
                    json!({
                        "ok": true,
                        "message": format!("Discovered {} Plex server(s): {}. Selected '{}'.", servers.len(), list.join(", "), name),
                        "settings": { "server_url": uri },
                    })
                }
                Ok(_) => json!({
                    "ok": false,
                    "message": "No Plex Media Servers were found on this Plex account.",
                }),
                Err(e) => json!({ "ok": false, "message": e }),
            }
        }
        "sign_out" => {
            clear_session();
            json!({ "ok": true, "message": "Signed out of Plex and cleared saved session token." })
        }
        other => json!({ "ok": false, "message": format!("Unknown action '{other}'") }),
    }
}

fn handle_source_call(req: &Value) -> Value {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    let settings = req
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    match op {
        "test_connection" => match resolve_active_session(&settings) {
            Ok(sess) => {
                let resp = host::http_request(&HostHttpRequest {
                    method: "GET".into(),
                    url: format!("{}/", sess.server_url),
                    headers: plex_headers(Some(&sess.auth_token)),
                    body: None,
                });
                match resp {
                    Ok(r) if (200..300).contains(&r.status) => {
                        let parsed: Value = serde_json::from_str(&r.body).unwrap_or(Value::Null);
                        let mc = parsed.get("MediaContainer");
                        let name = mc
                            .and_then(|m| m.get("friendlyName"))
                            .and_then(Value::as_str)
                            .unwrap_or(&sess.server_name);
                        let ver = mc
                            .and_then(|m| m.get("version"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let label = if ver.is_empty() {
                            name.to_string()
                        } else {
                            format!("{name} v{ver}")
                        };
                        json!({
                            "ok": true,
                            "message": format!("Connected to {label} (bit-perfect direct file streaming)"),
                            "account": sess.username,
                        })
                    }
                    Ok(r) => json!({
                        "ok": false,
                        "message": format!("Plex server returned HTTP {}", r.status),
                    }),
                    Err(e) => json!({ "ok": false, "message": format!("Could not reach Plex server: {e}") }),
                }
            }
            Err(e) => json!({ "ok": false, "message": e }),
        },
        "list_catalog" => {
            let cursor = req
                .get("cursor")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(0);
            let limit = req.get("limit").and_then(Value::as_u64).unwrap_or(100).clamp(1, 200) as usize;
            match fetch_plex_catalog(&settings, cursor, limit) {
                Ok((tracks, next_cursor)) => json!({
                    "tracks": tracks,
                    "next_cursor": next_cursor,
                }),
                Err(e) => {
                    host::log(LogLevel::Error, &format!("Plex list_catalog error: {e}"));
                    json!({ "tracks": [], "error": e })
                }
            }
        }
        "search" => {
            let query = req.get("query").and_then(Value::as_str).unwrap_or("").trim();
            let limit = req.get("limit").and_then(Value::as_u64).unwrap_or(50).clamp(1, 200) as usize;
            if query.is_empty() {
                return json!({ "tracks": [] });
            }
            match search_plex_tracks(&settings, query, limit) {
                Ok(tracks) => json!({ "tracks": tracks }),
                Err(e) => {
                    host::log(LogLevel::Error, &format!("Plex search error: {e}"));
                    json!({ "tracks": [], "error": e })
                }
            }
        }
        "resolve_stream" => {
            let rating_key = req
                .get("external_track_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if rating_key.is_empty() {
                return json!({ "error": "missing external_track_id" });
            }
            match resolve_plex_direct_stream(&settings, rating_key) {
                Ok((stream_url, headers)) => json!({
                    "stream_url": stream_url,
                    "headers": headers,
                }),
                Err(e) => json!({ "error": e }),
            }
        }
        "list_playlists" => match list_plex_playlists(&settings) {
            Ok(playlists) => json!({ "ok": true, "playlists": playlists }),
            Err(e) => {
                host::log(LogLevel::Error, &format!("Plex list_playlists error: {e}"));
                json!({ "ok": false, "playlists": [], "error": e })
            }
        },
        "get_playlist_tracks" => {
            let playlist_id = req
                .get("playlist_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if playlist_id.is_empty() {
                return json!({ "ok": false, "error": "missing playlist_id" });
            }
            match fetch_plex_playlist_tracks(&settings, playlist_id) {
                Ok((name, description, tracks)) => json!({
                    "ok": true,
                    "name": name,
                    "description": description,
                    "tracks": tracks,
                }),
                Err(e) => {
                    host::log(
                        LogLevel::Error,
                        &format!("Plex get_playlist_tracks error: {e}"),
                    );
                    json!({ "ok": false, "tracks": [], "error": e })
                }
            }
        }
        other => json!({ "ok": false, "error": format!("unsupported music_source op '{other}'") }),
    }
}

fn list_plex_playlists(settings: &Map<String, Value>) -> Result<Vec<Value>, String> {
    let sess = resolve_active_session(settings)?;
    let url = format!("{}/playlists?playlistType=audio", sess.server_url);
    let resp = host::http_request(&HostHttpRequest {
        method: "GET".into(),
        url,
        headers: plex_headers(Some(&sess.auth_token)),
        body: None,
    })?;
    if resp.status == 401 {
        clear_session();
        return Err("Plex token expired; please sign in again.".into());
    }
    if !(200..300).contains(&resp.status) {
        return Err(format!("Plex playlists query failed (HTTP {})", resp.status));
    }
    let parsed: Value = serde_json::from_str(&resp.body)
        .map_err(|e| format!("invalid Plex playlists JSON: {e}"))?;
    let metadata = parsed
        .get("MediaContainer")
        .and_then(|mc| mc.get("Metadata"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut out = Vec::new();
    for item in metadata {
        let Some(rating_key) = item
            .get("ratingKey")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let name = item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Plex Playlist");
        let desc = item
            .get("summary")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty());
        let track_count = item
            .get("leafCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let duration_ms = item.get("duration").and_then(Value::as_u64);
        out.push(json!({
            "external_id": rating_key,
            "name": name,
            "description": desc,
            "track_count": track_count,
            "duration_ms": duration_ms,
        }));
    }
    Ok(out)
}

type PlaylistTracksPayload = (Option<String>, Option<String>, Vec<Value>);

fn fetch_plex_playlist_tracks(
    settings: &Map<String, Value>,
    playlist_id: &str,
) -> Result<PlaylistTracksPayload, String> {
    let sess = resolve_active_session(settings)?;
    let lossless_only = setting_bool(settings, "lossless_only", true);

    let url = format!(
        "{}/playlists/{}/items",
        sess.server_url,
        url_encode(playlist_id)
    );
    let resp = host::http_request(&HostHttpRequest {
        method: "GET".into(),
        url,
        headers: plex_headers(Some(&sess.auth_token)),
        body: None,
    })?;
    if resp.status == 401 {
        clear_session();
        return Err("Plex token expired; please sign in again.".into());
    }
    if !(200..300).contains(&resp.status) {
        return Err(format!(
            "Plex playlist items query failed (HTTP {})",
            resp.status
        ));
    }
    let parsed: Value = serde_json::from_str(&resp.body)
        .map_err(|e| format!("invalid Plex playlist items JSON: {e}"))?;
    let mc = parsed.get("MediaContainer");
    let pl_name = mc
        .and_then(|m| m.get("title"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(ToString::to_string);
    let pl_desc = mc
        .and_then(|m| m.get("summary"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(ToString::to_string);
    let metadata = mc
        .and_then(|m| m.get("Metadata"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let tracks = parse_plex_metadata_tracks(&sess, metadata, lossless_only);
    Ok((pl_name, pl_desc, tracks))
}

fn resolve_music_section_key(
    sess: &PlexSession,
    settings: &Map<String, Value>,
) -> Result<String, String> {
    let explicit = setting_str(settings, "library_section");
    if !explicit.is_empty() {
        return Ok(explicit.to_string());
    }
    if let Some(raw) = host::kv_get(KV_SECTION_KEY)
        && let Ok(cached) = serde_json::from_slice::<Value>(&raw)
        && cached.get("server_url").and_then(Value::as_str) == Some(sess.server_url.as_str())
        && let Some(key) = cached
            .get("key")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    {
        return Ok(key.to_string());
    }

    let resp = host::http_request(&HostHttpRequest {
        method: "GET".into(),
        url: format!("{}/library/sections", sess.server_url),
        headers: plex_headers(Some(&sess.auth_token)),
        body: None,
    })?;
    if !(200..300).contains(&resp.status) {
        return Err(format!("Plex /library/sections failed (HTTP {})", resp.status));
    }
    let parsed: Value = serde_json::from_str(&resp.body)
        .map_err(|e| format!("invalid Plex sections JSON: {e}"))?;
    let dirs = parsed
        .get("MediaContainer")
        .and_then(|mc| mc.get("Directory"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    for dir in dirs {
        if dir.get("type").and_then(Value::as_str) == Some("artist")
            && let Some(key) = dir.get("key").and_then(Value::as_str)
        {
            if let Ok(bytes) = serde_json::to_vec(&json!({
                "server_url": sess.server_url,
                "key": key,
            })) {
                let _ = host::kv_set(KV_SECTION_KEY, &bytes);
            }
            return Ok(key.to_string());
        }
    }
    Err("No Music library section (type=\"artist\") was found on your Plex server.".into())
}

fn fetch_plex_catalog(
    settings: &Map<String, Value>,
    start: usize,
    limit: usize,
) -> Result<(Vec<Value>, Option<String>), String> {
    let sess = resolve_active_session(settings)?;
    let section_key = resolve_music_section_key(&sess, settings)?;
    let lossless_only = setting_bool(settings, "lossless_only", true);
    let page_limit = limit.clamp(1, 200);

    let url = format!(
        "{}/library/sections/{}/all?type=10&X-Plex-Container-Start={start}&X-Plex-Container-Size={page_limit}",
        sess.server_url,
        url_encode(&section_key)
    );
    let resp = host::http_request(&HostHttpRequest {
        method: "GET".into(),
        url,
        headers: plex_headers(Some(&sess.auth_token)),
        body: None,
    })?;
    if resp.status == 401 {
        clear_session();
        return Err("Plex token expired; please sign in again.".into());
    }
    if !(200..300).contains(&resp.status) {
        return Err(format!("Plex library query failed (HTTP {})", resp.status));
    }

    let parsed: Value = serde_json::from_str(&resp.body)
        .map_err(|e| format!("invalid Plex tracks JSON: {e}"))?;
    let mc = parsed.get("MediaContainer");
    let total = mc
        .and_then(|m| m.get("totalSize"))
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let empty: [Value; 0] = [];
    let metadata: &[Value] = match mc.and_then(|m| m.get("Metadata")) {
        Some(Value::Array(arr)) => arr.as_slice(),
        Some(obj @ Value::Object(_)) => std::slice::from_ref(obj),
        _ => &empty,
    };
    let raw_count = metadata.len();

    let tracks = parse_plex_metadata_tracks(&sess, metadata, lossless_only);
    let next_start = start + raw_count;
    let has_more = if total > 0 {
        raw_count > 0 && next_start < total
    } else {
        raw_count >= page_limit
    };
    let next_cursor = if has_more {
        Some(next_start.to_string())
    } else {
        None
    };
    Ok((tracks, next_cursor))
}

fn search_plex_tracks(
    settings: &Map<String, Value>,
    query: &str,
    limit: usize,
) -> Result<Vec<Value>, String> {
    let sess = resolve_active_session(settings)?;
    let lossless_only = setting_bool(settings, "lossless_only", true);

    let url = format!(
        "{}/search?type=10&query={}&X-Plex-Container-Start=0&X-Plex-Container-Size={limit}",
        sess.server_url,
        url_encode(query)
    );
    let resp = host::http_request(&HostHttpRequest {
        method: "GET".into(),
        url,
        headers: plex_headers(Some(&sess.auth_token)),
        body: None,
    })?;
    if !(200..300).contains(&resp.status) {
        return Err(format!("Plex search failed (HTTP {})", resp.status));
    }
    let parsed: Value = serde_json::from_str(&resp.body)
        .map_err(|e| format!("invalid Plex search JSON: {e}"))?;
    let metadata = parsed
        .get("MediaContainer")
        .and_then(|m| m.get("Metadata"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    Ok(parse_plex_metadata_tracks(&sess, metadata, lossless_only))
}

fn parse_plex_metadata_tracks(
    sess: &PlexSession,
    items: &[Value],
    lossless_only: bool,
) -> Vec<Value> {
    let mut tracks = Vec::with_capacity(items.len());
    for item in items {
        let rating_key = match item.get("ratingKey") {
            Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
            Some(Value::Number(n)) => n.to_string(),
            _ => continue,
        };

        let (codec, sample_rate, bit_depth, channels) = extract_plex_audio_specs(item);
        if lossless_only && !is_lossless_codec(&codec) {
            continue;
        }

        let title = item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Untitled")
            .to_string();
        let artist = item
            .get("originalTitle")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| item.get("grandparentTitle").and_then(Value::as_str))
            .unwrap_or("Unknown Artist")
            .to_string();
        let album = item
            .get("parentTitle")
            .and_then(Value::as_str)
            .unwrap_or("Unknown Album")
            .to_string();
        let duration_ms = item.get("duration").and_then(Value::as_u64).unwrap_or(0);
        let track_number = item.get("index").and_then(Value::as_u64);
        let disc_number = item.get("parentIndex").and_then(Value::as_u64);
        let year = item
            .get("parentYear")
            .or_else(|| item.get("year"))
            .and_then(Value::as_i64);
        let file_size_bytes = item
            .get("Media")
            .and_then(Value::as_array)
            .and_then(|m| m.first())
            .and_then(|m| m.get("Part"))
            .and_then(Value::as_array)
            .and_then(|p| p.first())
            .and_then(|p| p.get("size"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        // Prefer album-level parentThumb so all tracks on an album share one deduplicated artwork URL.
        let artwork_url = item
            .get("parentThumb")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                item.get("thumb")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .map(|p| {
                let sep = if p.contains('?') { '&' } else { '?' };
                format!(
                    "{}{p}{sep}X-Plex-Token={}",
                    sess.server_url,
                    url_encode(&sess.auth_token)
                )
            });

        tracks.push(json!({
            "external_id": rating_key,
            "title": title,
            "artist": artist,
            "album": album,
            "track_number": track_number,
            "disc_number": disc_number,
            "duration_ms": duration_ms,
            "year": year,
            "codec": codec,
            "sample_rate": sample_rate,
            "bit_depth": bit_depth,
            "channels": channels,
            "file_size_bytes": file_size_bytes,
            "artwork_url": artwork_url,
        }));
    }
    tracks
}

fn resolve_plex_direct_stream(
    settings: &Map<String, Value>,
    rating_key: &str,
) -> Result<(String, BTreeMap<String, String>), String> {
    let sess = resolve_active_session(settings)?;
    let resp = host::http_request(&HostHttpRequest {
        method: "GET".into(),
        url: format!(
            "{}/library/metadata/{}",
            sess.server_url,
            url_encode(rating_key)
        ),
        headers: plex_headers(Some(&sess.auth_token)),
        body: None,
    })?;
    if !(200..300).contains(&resp.status) {
        return Err(format!(
            "Plex metadata lookup for track '{rating_key}' failed (HTTP {})",
            resp.status
        ));
    }
    let parsed: Value = serde_json::from_str(&resp.body)
        .map_err(|e| format!("invalid Plex metadata JSON: {e}"))?;
    let part_key = parsed
        .get("MediaContainer")
        .and_then(|mc| mc.get("Metadata"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|item| item.get("Media"))
        .and_then(Value::as_array)
        .and_then(|m| m.first())
        .and_then(|media| media.get("Part"))
        .and_then(Value::as_array)
        .and_then(|p| p.first())
        .and_then(|part| part.get("key"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("Plex track '{rating_key}' has no direct media Part.key"))?;

    // Direct `/library/parts/...?download=1` fetches the original lossless file bytes
    // verbatim without ever engaging Plex's transcoder
    let stream_url = format!("{}{}?download=1", sess.server_url, part_key);
    Ok((stream_url, plex_headers(Some(&sess.auth_token))))
}

fn extract_plex_audio_specs(item: &Value) -> (String, u32, u8, u8) {
    let media = item
        .get("Media")
        .and_then(Value::as_array)
        .and_then(|a| a.first());
    let part = media
        .and_then(|m| m.get("Part"))
        .and_then(Value::as_array)
        .and_then(|a| a.first());
    let stream = part
        .and_then(|p| p.get("Stream"))
        .and_then(Value::as_array)
        .and_then(|streams| {
            streams
                .iter()
                .find(|s| s.get("streamType").and_then(Value::as_u64) == Some(2))
                .or_else(|| streams.first())
        });

    let container = media
        .and_then(|m| m.get("container"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let raw_codec = media
        .and_then(|m| m.get("audioCodec"))
        .and_then(Value::as_str)
        .or_else(|| stream.and_then(|s| s.get("codec")).and_then(Value::as_str))
        .unwrap_or(&container)
        .to_ascii_lowercase();

    let codec = if raw_codec.contains("flac") || container == "flac" {
        "flac".into()
    } else if raw_codec.contains("alac") {
        "alac".into()
    } else if raw_codec.starts_with("pcm") || container == "wav" {
        "wav".into()
    } else if container == "aiff" || container == "aif" {
        "aiff".into()
    } else if raw_codec.contains("dsd") || container == "dsf" || container == "dff" {
        "dsd".into()
    } else if raw_codec.contains("wavpack") || container == "wv" {
        "wavpack".into()
    } else if raw_codec.contains("ape") || container == "ape" {
        "ape".into()
    } else if !raw_codec.is_empty() {
        raw_codec
    } else {
        "unknown".into()
    };

    let sample_rate = stream
        .and_then(|s| s.get("samplingRate"))
        .and_then(Value::as_u64)
        .unwrap_or(44_100) as u32;
    let bit_depth = stream
        .and_then(|s| s.get("bitDepth"))
        .and_then(Value::as_u64)
        .unwrap_or(16) as u8;
    let channels = media
        .and_then(|m| m.get("audioChannels"))
        .and_then(Value::as_u64)
        .or_else(|| stream.and_then(|s| s.get("channels")).and_then(Value::as_u64))
        .unwrap_or(2) as u8;

    (codec, sample_rate, bit_depth, channels)
}

fn is_lossless_codec(codec: &str) -> bool {
    matches!(
        codec,
        "flac" | "alac" | "wav" | "aiff" | "dsd" | "dsf" | "dff" | "wavpack" | "ape" | "pcm"
    )
}

fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push('%');
                out.push_str(&format!("{b:02X}"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_plex_metadata_track_parsing_and_lossless_filter() {
        let sess = PlexSession {
            auth_token: "plex-tok-123".into(),
            server_url: "http://192.168.1.40:32400".into(),
            server_name: "Home Plex".into(),
            username: "audiophile".into(),
        };
        let items = vec![
            json!({
                "ratingKey": "1001",
                "title": "So What",
                "originalTitle": "Miles Davis",
                "parentTitle": "Kind of Blue",
                "index": 1,
                "parentIndex": 1,
                "duration": 562000,
                "parentYear": 1959,
                "thumb": "/library/metadata/1000/thumb/123",
                "Media": [{
                    "container": "flac",
                    "audioCodec": "flac",
                    "audioChannels": 2,
                    "Part": [{
                        "key": "/library/parts/500/file.flac",
                        "size": 123456789,
                        "Stream": [{
                            "streamType": 2,
                            "codec": "flac",
                            "samplingRate": 96000,
                            "bitDepth": 24,
                            "channels": 2
                        }]
                    }]
                }]
            }),
            json!({
                "ratingKey": "1002",
                "title": "Compressed Preview",
                "grandparentTitle": "Sample Artist",
                "Media": [{
                    "container": "mp3",
                    "audioCodec": "mp3",
                    "audioChannels": 2
                }]
            }),
        ];

        let lossless_only = parse_plex_metadata_tracks(&sess, &items, true);
        assert_eq!(lossless_only.len(), 1);
        assert_eq!(lossless_only[0]["external_id"], "1001");
        assert_eq!(lossless_only[0]["codec"], "flac");
        assert_eq!(lossless_only[0]["sample_rate"], 96000);
        assert_eq!(lossless_only[0]["bit_depth"], 24);
        assert_eq!(lossless_only[0]["channels"], 2);

        let all = parse_plex_metadata_tracks(&sess, &items, false);
        assert_eq!(all.len(), 2);

        let hdrs = plex_headers(Some("plex-tok-123"));
        assert_eq!(hdrs.get("X-Plex-Token").map(String::as_str), Some("plex-tok-123"));
        assert_eq!(url_encode("Kind of Blue"), "Kind%20of%20Blue");
    }
}

