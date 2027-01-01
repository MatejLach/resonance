//! Official standalone Emby Server bit-perfect lossless Music Source `.rplugin` for Resonance.
//!
//! Authentication (zero developer API keys required):
//! - Standard Emby username + password (`POST /emby/Users/AuthenticateByName`)
//! - Persists the returned access token inside isolated plugin `kv_storage`
//!
//! Lossless guarantee:
//! - Every track resolves to `/emby/Audio/{id}/stream?static=true` with `X-Emby-Token`,
//!   delivering the original lossless audio bytes directly off disk without transcoding.

use resonance_plugin_sdk::host;
use resonance_plugin_sdk::{HostHttpRequest, LogLevel, export_plugin_core, pack_ptr_len};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

export_plugin_core!();

const EMBY_AUTH_CLIENT: &str =
    r#"MediaBrowser Client="Resonance", Device="Resonance Server", DeviceId="resonance-emby-v1", Version="1.0.0""#;
const KV_SESSION_KEY: &str = "emby_session";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredSession {
    api_base: String,
    access_token: String,
    user_id: String,
    username: String,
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

/// Normalize Emby's `/emby` API base path cleanly (avoiding duplicate `/emby/emby`).
fn normalize_emby_api_base(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(
            "Emby Server URL is not configured. Enter your server URL (e.g. http://192.168.1.50:8096) in plugin settings."
                .into(),
        );
    }
    if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
        return Err("Emby Server URL must start with http:// or https://".into());
    }
    if trimmed.ends_with("/emby") {
        Ok(trimmed.to_string())
    } else {
        Ok(format!("{trimmed}/emby"))
    }
}

fn setting_str<'a>(settings: &'a Map<String, Value>, key: &str) -> &'a str {
    settings.get(key).and_then(Value::as_str).unwrap_or("").trim()
}

fn setting_bool(settings: &Map<String, Value>, key: &str, default: bool) -> bool {
    settings.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn load_session() -> Option<StoredSession> {
    let raw = host::kv_get(KV_SESSION_KEY)?;
    serde_json::from_slice(&raw).ok()
}

fn save_session(session: &StoredSession) {
    if let Ok(bytes) = serde_json::to_vec(session) {
        let _ = host::kv_set(KV_SESSION_KEY, &bytes);
    }
}

fn clear_session() {
    let _ = host::kv_set(KV_SESSION_KEY, b"");
}

fn emby_headers(token: Option<&str>) -> BTreeMap<String, String> {
    let mut h = BTreeMap::new();
    h.insert("Accept".into(), "application/json".into());
    if let Some(tok) = token {
        h.insert(
            "X-Emby-Authorization".into(),
            format!(r#"{EMBY_AUTH_CLIENT}, Token="{tok}""#),
        );
        h.insert("X-Emby-Token".into(), tok.to_string());
    } else {
        h.insert("X-Emby-Authorization".into(), EMBY_AUTH_CLIENT.to_string());
    }
    h
}

fn format_http_error_detail(error: Option<String>, body: &str) -> String {
    if let Some(err) = error.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        return err;
    }
    let trimmed = body.trim();
    if let Ok(val) = serde_json::from_str::<Value>(trimmed)
        && let Some(msg) = val
            .get("Message")
            .or_else(|| val.get("message"))
            .or_else(|| val.get("detail"))
            .or_else(|| val.get("title"))
            .or_else(|| val.get("error"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return msg.chars().take(160).collect();
    }
    let lower = trimmed.to_ascii_lowercase();
    if trimmed.is_empty()
        || lower.contains("<!doctype")
        || lower.contains("<html")
        || lower.contains("<?xml")
    {
        return "unexpected server response".to_string();
    }
    let collapsed: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(160).collect()
}

fn authenticate_emby(
    api_base: &str,
    username: &str,
    password: &str,
) -> Result<StoredSession, String> {
    if username.is_empty() {
        return Err("Enter your Emby username and password in plugin settings.".into());
    }
    let mut headers = emby_headers(None);
    headers.insert("Content-Type".into(), "application/json".into());
    let body = json!({
        "Username": username,
        "Pw": password,
    })
    .to_string();

    let resp = host::http_request(&HostHttpRequest {
        method: "POST".into(),
        url: format!("{api_base}/Users/AuthenticateByName"),
        headers,
        body: Some(body),
    })?;
    if resp.status == 401 || resp.status == 403 {
        return Err("Emby rejected the username or password.".into());
    }
    if !(200..300).contains(&resp.status) {
        let detail = format_http_error_detail(resp.error, &resp.body);
        return Err(format!("Emby login failed (HTTP {}): {detail}", resp.status));
    }

    let parsed: Value = serde_json::from_str(&resp.body)
        .map_err(|e| format!("invalid Emby login response: {e}"))?;
    let access_token = parsed
        .get("AccessToken")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Emby login response missing AccessToken".to_string())?
        .to_string();
    let user_id = parsed
        .get("User")
        .and_then(|u| u.get("Id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Emby login response missing User.Id".to_string())?
        .to_string();
    let resolved_name = parsed
        .get("User")
        .and_then(|u| u.get("Name"))
        .and_then(Value::as_str)
        .unwrap_or(username)
        .to_string();

    let session = StoredSession {
        api_base: api_base.to_string(),
        access_token,
        user_id,
        username: resolved_name,
    };
    save_session(&session);
    Ok(session)
}

fn ensure_session(settings: &Map<String, Value>) -> Result<StoredSession, String> {
    let api_base = normalize_emby_api_base(setting_str(settings, "server_url"))?;
    if let Some(sess) = load_session()
        && sess.api_base == api_base
        && !sess.access_token.is_empty()
        && !sess.user_id.is_empty()
    {
        return Ok(sess);
    }
    let username = setting_str(settings, "username");
    let password = setting_str(settings, "password");
    authenticate_emby(&api_base, username, password)
}

fn handle_ui_action(req: &Value) -> Value {
    let action_id = req.get("action_id").and_then(Value::as_str).unwrap_or("");
    let settings = req
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    match action_id {
        "sign_in" => {
            let api_base = match normalize_emby_api_base(setting_str(&settings, "server_url")) {
                Ok(u) => u,
                Err(e) => return json!({ "ok": false, "message": e }),
            };
            let username = setting_str(&settings, "username");
            let password = setting_str(&settings, "password");
            match authenticate_emby(&api_base, username, password) {
                Ok(sess) => json!({
                    "ok": true,
                    "message": format!("Signed in to Emby as '{}'. Ready to sync lossless music!", sess.username),
                }),
                Err(e) => json!({ "ok": false, "message": e }),
            }
        }
        "sign_out" => {
            clear_session();
            json!({ "ok": true, "message": "Signed out of Emby and cleared saved session." })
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
        "test_connection" => match ensure_session(&settings) {
            Ok(sess) => {
                let info = host::http_request(&HostHttpRequest {
                    method: "GET".into(),
                    url: format!("{}/System/Info/Public", sess.api_base),
                    headers: emby_headers(Some(&sess.access_token)),
                    body: None,
                });
                let server_name = info
                    .ok()
                    .and_then(|r| serde_json::from_str::<Value>(&r.body).ok())
                    .and_then(|v| {
                        let name = v.get("ServerName")?.as_str()?;
                        let ver = v.get("Version").and_then(Value::as_str).unwrap_or("");
                        Some(if ver.is_empty() {
                            name.to_string()
                        } else {
                            format!("{name} v{ver}")
                        })
                    })
                    .unwrap_or_else(|| "Emby Server".into());
                json!({
                    "ok": true,
                    "message": format!("Connected to {server_name} (bit-perfect static=true streaming)"),
                    "account": sess.username,
                })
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
            match fetch_items(&settings, None, cursor, limit) {
                Ok((tracks, next_cursor)) => json!({
                    "tracks": tracks,
                    "next_cursor": next_cursor,
                }),
                Err(e) => {
                    host::log(LogLevel::Error, &format!("Emby list_catalog error: {e}"));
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
            match fetch_items(&settings, Some(query), 0, limit) {
                Ok((tracks, _)) => json!({ "tracks": tracks }),
                Err(e) => {
                    host::log(LogLevel::Error, &format!("Emby search error: {e}"));
                    json!({ "tracks": [], "error": e })
                }
            }
        }
        "resolve_stream" => {
            let ext_id = req
                .get("external_track_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if ext_id.is_empty() {
                return json!({ "error": "missing external_track_id" });
            }
            match ensure_session(&settings) {
                Ok(sess) => {
                    // `static=true` guarantees unmodified bit-perfect original lossless bytes.
                    let stream_url = format!(
                        "{}/Audio/{}/stream?static=true",
                        sess.api_base,
                        url_encode(ext_id)
                    );
                    json!({
                        "stream_url": stream_url,
                        "headers": emby_headers(Some(&sess.access_token)),
                    })
                }
                Err(e) => json!({ "error": e }),
            }
        }
        "list_playlists" => match list_emby_playlists(&settings) {
            Ok(playlists) => json!({ "ok": true, "playlists": playlists }),
            Err(e) => {
                host::log(LogLevel::Error, &format!("Emby list_playlists error: {e}"));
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
            match fetch_emby_playlist_tracks(&settings, playlist_id) {
                Ok((name, description, tracks)) => json!({
                    "ok": true,
                    "name": name,
                    "description": description,
                    "tracks": tracks,
                }),
                Err(e) => {
                    host::log(
                        LogLevel::Error,
                        &format!("Emby get_playlist_tracks error: {e}"),
                    );
                    json!({ "ok": false, "tracks": [], "error": e })
                }
            }
        }
        other => json!({ "ok": false, "error": format!("unsupported music_source op '{other}'") }),
    }
}

fn list_emby_playlists(settings: &Map<String, Value>) -> Result<Vec<Value>, String> {
    let sess = ensure_session(settings)?;
    let url = format!(
        "{}/Users/{}/Items?IncludeItemTypes=Playlist&Recursive=true&Fields=Overview,ChildCount",
        sess.api_base,
        url_encode(&sess.user_id)
    );
    let resp = host::http_request(&HostHttpRequest {
        method: "GET".into(),
        url,
        headers: emby_headers(Some(&sess.access_token)),
        body: None,
    })?;
    if resp.status == 401 {
        clear_session();
        return Err("Emby session expired; please sign in again.".into());
    }
    if !(200..300).contains(&resp.status) {
        return Err(format!("Emby playlists query failed (HTTP {})", resp.status));
    }
    let parsed: Value = serde_json::from_str(&resp.body)
        .map_err(|e| format!("invalid Emby playlists JSON: {e}"))?;
    let items = parsed
        .get("Items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut out = Vec::new();
    for item in items {
        let Some(id) = item.get("Id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        if let Some(mt) = item.get("MediaType").and_then(Value::as_str)
            && !mt.eq_ignore_ascii_case("Audio")
            && !mt.is_empty()
        {
            continue;
        }
        let name = item
            .get("Name")
            .and_then(Value::as_str)
            .unwrap_or("Emby Playlist");
        let desc = item
            .get("Overview")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty());
        let track_count = item
            .get("ChildCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let duration_ms = item
            .get("RunTimeTicks")
            .and_then(Value::as_u64)
            .map(|t| t / 10_000);
        out.push(json!({
            "external_id": id,
            "name": name,
            "description": desc,
            "track_count": track_count,
            "duration_ms": duration_ms,
        }));
    }
    Ok(out)
}

type PlaylistTracksPayload = (Option<String>, Option<String>, Vec<Value>);

fn fetch_emby_playlist_tracks(
    settings: &Map<String, Value>,
    playlist_id: &str,
) -> Result<PlaylistTracksPayload, String> {
    let sess = ensure_session(settings)?;
    let lossless_only = setting_bool(settings, "lossless_only", true);

    let mut pl_name: Option<String> = None;
    let mut pl_desc: Option<String> = None;
    if let Ok(meta_resp) = host::http_request(&HostHttpRequest {
        method: "GET".into(),
        url: format!(
            "{}/Users/{}/Items/{}",
            sess.api_base,
            url_encode(&sess.user_id),
            url_encode(playlist_id)
        ),
        headers: emby_headers(Some(&sess.access_token)),
        body: None,
    }) && (200..300).contains(&meta_resp.status)
        && let Ok(meta) = serde_json::from_str::<Value>(&meta_resp.body)
    {
        pl_name = meta.get("Name").and_then(Value::as_str).map(ToString::to_string);
        pl_desc = meta
            .get("Overview")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(ToString::to_string);
    }

    let url = format!(
        "{}/Playlists/{}/Items?UserId={}&Fields=MediaSources,MediaStreams,Genres,ProductionYear,AlbumArtist",
        sess.api_base,
        url_encode(playlist_id),
        url_encode(&sess.user_id)
    );
    let resp = host::http_request(&HostHttpRequest {
        method: "GET".into(),
        url,
        headers: emby_headers(Some(&sess.access_token)),
        body: None,
    })?;
    if resp.status == 401 {
        clear_session();
        return Err("Emby session expired; please sign in again.".into());
    }
    if !(200..300).contains(&resp.status) {
        return Err(format!(
            "Emby playlist items query failed (HTTP {})",
            resp.status
        ));
    }
    let parsed: Value = serde_json::from_str(&resp.body)
        .map_err(|e| format!("invalid Emby playlist items JSON: {e}"))?;
    let items = parsed
        .get("Items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut tracks = Vec::with_capacity(items.len());
    for item in items {
        let Some(id) = item.get("Id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        let (codec, sample_rate, bit_depth, channels) = extract_audio_specs(&item);
        if lossless_only && !is_lossless_codec(&codec) {
            continue;
        }
        let title = item
            .get("Name")
            .and_then(Value::as_str)
            .unwrap_or("Untitled")
            .to_string();
        let artist = item
            .get("Artists")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .or_else(|| item.get("AlbumArtist").and_then(Value::as_str))
            .unwrap_or("Unknown Artist")
            .to_string();
        let album = item
            .get("Album")
            .and_then(Value::as_str)
            .unwrap_or("Unknown Album")
            .to_string();
        let duration_ms = item
            .get("RunTimeTicks")
            .and_then(Value::as_u64)
            .map(|ticks| ticks / 10_000)
            .unwrap_or(0);
        let track_number = item.get("IndexNumber").and_then(Value::as_u64);
        let disc_number = item.get("ParentIndexNumber").and_then(Value::as_u64);
        let year = item.get("ProductionYear").and_then(Value::as_i64);
        let genre = item
            .get("Genres")
            .and_then(Value::as_array)
            .and_then(|g| g.first())
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let artwork_url = build_emby_artwork_url(&sess, &item, id);
        let file_size_bytes = extract_file_size_bytes(&item);

        tracks.push(json!({
            "external_id": id,
            "title": title,
            "artist": artist,
            "album": album,
            "track_number": track_number,
            "disc_number": disc_number,
            "duration_ms": duration_ms,
            "year": year,
            "genre": genre,
            "codec": codec,
            "sample_rate": sample_rate,
            "bit_depth": bit_depth,
            "channels": channels,
            "file_size_bytes": file_size_bytes,
            "artwork_url": artwork_url,
        }));
    }

    Ok((pl_name, pl_desc, tracks))
}

fn build_emby_artwork_url(sess: &StoredSession, item: &Value, item_id: &str) -> String {
    let album_id = item
        .get("AlbumId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (art_id, tag) = match album_id {
        Some(aid) => (
            aid,
            item.get("AlbumPrimaryImageTag")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        ),
        None => (
            item_id,
            item.get("ImageTags")
                .and_then(|t| t.get("Primary"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        ),
    };
    let mut url = format!(
        "{}/Items/{}/Images/Primary?maxWidth=800&api_key={}",
        sess.api_base,
        url_encode(art_id),
        url_encode(&sess.access_token)
    );
    if let Some(t) = tag {
        url.push_str("&tag=");
        url.push_str(&url_encode(t));
    }
    url
}

fn extract_file_size_bytes(item: &Value) -> u64 {
    item.get("MediaSources")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|ms| ms.get("Size"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

fn fetch_items(
    settings: &Map<String, Value>,
    search_term: Option<&str>,
    start_index: usize,
    limit: usize,
) -> Result<(Vec<Value>, Option<String>), String> {
    let sess = ensure_session(settings)?;
    let lossless_only = setting_bool(settings, "lossless_only", true);
    let library_id = setting_str(settings, "library_id");
    let page_limit = limit.clamp(1, 200);

    let mut url = format!(
        "{}/Users/{}/Items?IncludeItemTypes=Audio&Recursive=true&Fields=MediaSources,MediaStreams,Genres,ProductionYear,AlbumArtist&SortBy=AlbumArtist,Album,ParentIndexNumber,IndexNumber&StartIndex={start_index}&Limit={page_limit}",
        sess.api_base,
        url_encode(&sess.user_id)
    );
    if !library_id.is_empty() {
        url.push_str("&ParentId=");
        url.push_str(&url_encode(library_id));
    }
    if let Some(q) = search_term {
        url.push_str("&SearchTerm=");
        url.push_str(&url_encode(q));
    }

    let resp = host::http_request(&HostHttpRequest {
        method: "GET".into(),
        url,
        headers: emby_headers(Some(&sess.access_token)),
        body: None,
    })?;

    if resp.status == 401 {
        clear_session();
        return Err("Emby session expired; please sign in again.".into());
    }
    if !(200..300).contains(&resp.status) {
        return Err(format!("Emby Items query failed (HTTP {})", resp.status));
    }

    let parsed: Value = serde_json::from_str(&resp.body)
        .map_err(|e| format!("invalid Emby Items JSON: {e}"))?;
    let total = parsed
        .get("TotalRecordCount")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let items = parsed
        .get("Items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let raw_count = items.len();

    let mut tracks = Vec::with_capacity(raw_count);
    for item in items {
        let Some(id) = item.get("Id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        let (codec, sample_rate, bit_depth, channels) = extract_audio_specs(item);
        if lossless_only && !is_lossless_codec(&codec) {
            continue;
        }
        let title = item
            .get("Name")
            .and_then(Value::as_str)
            .unwrap_or("Untitled")
            .to_string();
        let artist = item
            .get("Artists")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .or_else(|| item.get("AlbumArtist").and_then(Value::as_str))
            .unwrap_or("Unknown Artist")
            .to_string();
        let album = item
            .get("Album")
            .and_then(Value::as_str)
            .unwrap_or("Unknown Album")
            .to_string();
        let duration_ms = item
            .get("RunTimeTicks")
            .and_then(Value::as_u64)
            .map(|ticks| ticks / 10_000)
            .unwrap_or(0);
        let track_number = item.get("IndexNumber").and_then(Value::as_u64);
        let disc_number = item.get("ParentIndexNumber").and_then(Value::as_u64);
        let year = item.get("ProductionYear").and_then(Value::as_i64);
        let genre = item
            .get("Genres")
            .and_then(Value::as_array)
            .and_then(|g| g.first())
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let artwork_url = build_emby_artwork_url(&sess, item, id);
        let file_size_bytes = extract_file_size_bytes(item);

        tracks.push(json!({
            "external_id": id,
            "title": title,
            "artist": artist,
            "album": album,
            "track_number": track_number,
            "disc_number": disc_number,
            "duration_ms": duration_ms,
            "year": year,
            "genre": genre,
            "codec": codec,
            "sample_rate": sample_rate,
            "bit_depth": bit_depth,
            "channels": channels,
            "file_size_bytes": file_size_bytes,
            "artwork_url": artwork_url,
        }));
    }

    let next_start = start_index + raw_count;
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

fn extract_audio_specs(item: &Value) -> (String, u32, u8, u8) {
    let media_source = item
        .get("MediaSources")
        .and_then(Value::as_array)
        .and_then(|a| a.first());
    let container = media_source
        .and_then(|ms| ms.get("Container"))
        .and_then(Value::as_str)
        .or_else(|| item.get("Container").and_then(Value::as_str))
        .unwrap_or("");
    let audio_stream = media_source
        .and_then(|ms| ms.get("MediaStreams"))
        .and_then(Value::as_array)
        .or_else(|| item.get("MediaStreams").and_then(Value::as_array))
        .and_then(|streams| {
            streams
                .iter()
                .find(|s| s.get("Type").and_then(Value::as_str) == Some("Audio"))
        });

    let raw_codec = audio_stream
        .and_then(|s| s.get("Codec"))
        .and_then(Value::as_str)
        .unwrap_or(container)
        .to_ascii_lowercase();

    let codec = normalize_codec(&raw_codec, &container.to_ascii_lowercase());
    let sample_rate = audio_stream
        .and_then(|s| s.get("SampleRate"))
        .and_then(Value::as_u64)
        .unwrap_or(44_100) as u32;
    let bit_depth = audio_stream
        .and_then(|s| s.get("BitDepth"))
        .and_then(Value::as_u64)
        .unwrap_or(16) as u8;
    let channels = audio_stream
        .and_then(|s| s.get("Channels"))
        .and_then(Value::as_u64)
        .unwrap_or(2) as u8;

    (codec, sample_rate, bit_depth, channels)
}

fn normalize_codec(codec: &str, container: &str) -> String {
    if codec.contains("flac") || container == "flac" {
        "flac".into()
    } else if codec.contains("alac") {
        "alac".into()
    } else if codec.starts_with("pcm") || container == "wav" {
        "wav".into()
    } else if container == "aiff" || container == "aif" {
        "aiff".into()
    } else if codec.contains("dsd") || container == "dsf" || container == "dff" {
        "dsd".into()
    } else if codec.contains("wavpack") || container == "wv" {
        "wavpack".into()
    } else if codec.contains("ape") || container == "ape" {
        "ape".into()
    } else if !codec.is_empty() {
        codec.to_string()
    } else {
        "unknown".into()
    }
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
    fn test_emby_url_normalization_error_detail_and_audio_specs() {
        assert_eq!(
            normalize_emby_api_base("http://192.168.1.50:8096/").unwrap(),
            "http://192.168.1.50:8096/emby"
        );
        assert_eq!(
            normalize_emby_api_base("http://192.168.1.50:8096/emby/").unwrap(),
            "http://192.168.1.50:8096/emby"
        );
        assert!(normalize_emby_api_base("ftp://192.168.1.50").is_err());

        // Error detail extractor must parse JSON messages and suppress raw HTML/XML bodies
        assert_eq!(
            format_http_error_detail(None, r#"{"Message":"Invalid credentials"}"#),
            "Invalid credentials"
        );
        assert_eq!(
            format_http_error_detail(None, "<html><body>502 Bad Gateway</body></html>"),
            "unexpected server response"
        );

        let item = json!({
            "Container": "flac",
            "MediaStreams": [{
                "Type": "Audio",
                "Codec": "flac",
                "SampleRate": 96000,
                "BitDepth": 24,
                "Channels": 2
            }]
        });
        let (codec, sr, bd, ch) = extract_audio_specs(&item);
        assert_eq!(codec, "flac");
        assert_eq!((sr, bd, ch), (96_000, 24, 2));
        assert!(is_lossless_codec(&codec));
        assert!(!is_lossless_codec("mp3"));
        assert_eq!(url_encode("a b/c?d"), "a%20b%2Fc%3Fd");
    }
}

