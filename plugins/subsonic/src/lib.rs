//! Official standalone Subsonic / OpenSubsonic Music Source `.rplugin` for Resonance.
//!
//! Supports Navidrome, Gonic, Airsonic, and other Subsonic 1.13+ / OpenSubsonic servers.
//!
//! Authentication modes:
//! - `token_salt`: standard Subsonic `u` + `t=md5(password + salt)` + `s=salt`
//! - `api_key`: OpenSubsonic `apiKeyAuthentication` (`apiKey=...`, omitting `u`/`p`/`t`/`s`)
//!
//! Raw delivery:
//! - Every resolved stream URL uses `/rest/stream?id=<songId>&format=raw` and never sends
//!   `maxBitRate`, instructing upstream servers to bypass transcoding profiles.

use resonance_plugin_sdk::host;
use resonance_plugin_sdk::{HostHttpRequest, LogLevel, export_plugin_core, pack_ptr_len};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

export_plugin_core!();

const SUBSONIC_API_VERSION: &str = "1.16.1";
const SUBSONIC_CLIENT_NAME: &str = "resonance";
const KV_SALT_SEQ_KEY: &str = "subsonic_salt_seq";
const ALBUMS_PER_PAGE: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthMode {
    TokenSalt,
    ApiKey,
}

#[derive(Debug, Clone)]
struct SubsonicConfig {
    base_url: String,
    auth_mode: AuthMode,
    username: String,
    secret: String,
    lossless_only: bool,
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

fn normalize_server_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(
            "Server URL is not configured. Enter your Subsonic server URL (e.g. http://192.168.1.50:4533) in plugin settings."
                .into(),
        );
    }
    if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
        return Err("Server URL must start with http:// or https://".into());
    }
    let stripped = trimmed.strip_suffix("/rest").unwrap_or(trimmed).trim_end_matches('/');
    Ok(stripped.to_string())
}

fn parse_config(settings: &Map<String, Value>) -> Result<SubsonicConfig, String> {
    let base_url = normalize_server_url(setting_str(settings, "server_url"))?;
    let auth_mode = match setting_str(settings, "auth_mode") {
        "api_key" => AuthMode::ApiKey,
        _ => AuthMode::TokenSalt,
    };
    let username = setting_str(settings, "username").to_string();
    let secret = setting_str(settings, "password").to_string();
    if secret.is_empty() {
        return Err(match auth_mode {
            AuthMode::ApiKey => "Enter your OpenSubsonic API key in plugin settings.".into(),
            AuthMode::TokenSalt => "Enter your Subsonic password in plugin settings.".into(),
        });
    }
    if auth_mode == AuthMode::TokenSalt && username.is_empty() {
        return Err("Enter your Subsonic username in plugin settings.".into());
    }
    let lossless_only = setting_bool(settings, "lossless_only", true);
    Ok(SubsonicConfig {
        base_url,
        auth_mode,
        username,
        secret,
        lossless_only,
    })
}

static SALT_CUR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SALT_END: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn next_salt() -> String {
    use std::sync::atomic::Ordering;
    let cur = SALT_CUR.load(Ordering::Relaxed);
    let end = SALT_END.load(Ordering::Relaxed);
    let next = if cur > 0 && cur < end {
        SALT_CUR.store(cur + 1, Ordering::Relaxed);
        cur
    } else {
        let prev = host::kv_get(KV_SALT_SEQ_KEY)
            .and_then(|b| std::str::from_utf8(&b).ok().and_then(|s| s.parse::<u64>().ok()))
            .unwrap_or(0);
        let block_start = prev.wrapping_add(1);
        let block_end = block_start.wrapping_add(64);
        let _ = host::kv_set(KV_SALT_SEQ_KEY, block_end.to_string().as_bytes());
        SALT_CUR.store(block_start.wrapping_add(1), Ordering::Relaxed);
        SALT_END.store(block_end, Ordering::Relaxed);
        block_start
    };
    format!("res{next:08x}a7c3")
}

fn build_endpoint_url_with_salt(
    cfg: &SubsonicConfig,
    endpoint: &str,
    extra_params: &[(&str, &str)],
    fixed_salt: Option<&str>,
) -> String {
    let ep = endpoint.trim_start_matches('/');
    let mut url = format!(
        "{}/rest/{ep}?v={}&c={}&f=json",
        cfg.base_url, SUBSONIC_API_VERSION, SUBSONIC_CLIENT_NAME
    );
    match cfg.auth_mode {
        AuthMode::ApiKey => {
            url.push_str("&apiKey=");
            url.push_str(&url_encode(&cfg.secret));
        }
        AuthMode::TokenSalt => {
            let salt = match fixed_salt {
                Some(s) => s.to_string(),
                None => next_salt(),
            };
            let mut salted = String::with_capacity(cfg.secret.len() + salt.len());
            salted.push_str(&cfg.secret);
            salted.push_str(&salt);
            let token = md5_hex(salted.as_bytes());
            url.push_str("&u=");
            url.push_str(&url_encode(&cfg.username));
            url.push_str("&t=");
            url.push_str(&token);
            url.push_str("&s=");
            url.push_str(&url_encode(&salt));
        }
    }
    for (k, v) in extra_params {
        url.push('&');
        url.push_str(k);
        url.push('=');
        url.push_str(&url_encode(v));
    }
    url
}

fn build_endpoint_url(cfg: &SubsonicConfig, endpoint: &str, extra_params: &[(&str, &str)]) -> String {
    build_endpoint_url_with_salt(cfg, endpoint, extra_params, None)
}

fn build_cover_art_url(cfg: &SubsonicConfig, cover_art_id: &str) -> String {
    // Deterministic salt per coverArt ID keeps the artwork URL identical across all tracks
    // on the same album so the host fetches each album cover only once.
    let salt = format!("resart{}", &md5_hex(cover_art_id.as_bytes())[..8]);
    build_endpoint_url_with_salt(
        cfg,
        "getCoverArt",
        &[("id", cover_art_id), ("size", "600")],
        Some(&salt),
    )
}

fn default_headers() -> BTreeMap<String, String> {
    let mut h = BTreeMap::new();
    h.insert("Accept".into(), "application/json".into());
    h
}

fn format_http_error_detail(error: Option<String>, body: &str) -> String {
    if let Some(err) = error.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        return err;
    }
    let trimmed = body.trim();
    if let Ok(val) = serde_json::from_str::<Value>(trimmed)
        && let Some(msg) = val
            .get("subsonic-response")
            .and_then(|r| r.get("error"))
            .and_then(|e| e.get("message"))
            .or_else(|| val.get("error"))
            .or_else(|| val.get("message"))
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

fn subsonic_get(
    cfg: &SubsonicConfig,
    endpoint: &str,
    extra_params: &[(&str, &str)],
) -> Result<Value, String> {
    let url = build_endpoint_url(cfg, endpoint, extra_params);
    let resp = host::http_request(&HostHttpRequest {
        method: "GET".into(),
        url,
        headers: default_headers(),
        body: None,
    })?;
    if !(200..300).contains(&resp.status) {
        let detail = format_http_error_detail(resp.error, &resp.body);
        return Err(format!("Subsonic {endpoint} returned HTTP {}: {detail}", resp.status));
    }
    let mut parsed: Value = serde_json::from_str(&resp.body)
        .map_err(|e| format!("invalid JSON from Subsonic {endpoint}: {e}"))?;
    let body = parsed
        .as_object_mut()
        .and_then(|o| o.remove("subsonic-response"))
        .ok_or_else(|| format!("Subsonic {endpoint} response missing subsonic-response"))?;
    let status = body.get("status").and_then(Value::as_str).unwrap_or("");
    if status != "ok" {
        if let Some(err) = body.get("error") {
            let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown Subsonic error");
            return Err(format!("Subsonic error (code {code}): {msg}"));
        }
        return Err(format!("Subsonic {endpoint} returned status '{status}'"));
    }
    Ok(body)
}

fn handle_ui_action(req: &Value) -> Value {
    let action_id = req.get("action_id").and_then(Value::as_str).unwrap_or("");
    let settings = req
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    match action_id {
        "verify_connection" => match ping_server(&settings) {
            Ok((message, _account)) => json!({ "ok": true, "message": message }),
            Err(e) => json!({ "ok": false, "message": e }),
        },
        other => json!({ "ok": false, "message": format!("Unknown action '{other}'") }),
    }
}

fn ping_server(settings: &Map<String, Value>) -> Result<(String, String), String> {
    let cfg = parse_config(settings)?;
    let body = subsonic_get(&cfg, "ping", &[])?;
    let server_type = body
        .get("type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Subsonic server");
    let server_version = body
        .get("serverVersion")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            body.get("version")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("unknown");
    let open_tag = if body
        .get("openSubsonic")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        " (OpenSubsonic)"
    } else {
        ""
    };
    let account = match cfg.auth_mode {
        AuthMode::ApiKey => "API Key".to_string(),
        AuthMode::TokenSalt => cfg.username,
    };
    Ok((
        format!("Connected to {server_type} {server_version}{open_tag}"),
        account,
    ))
}

fn handle_source_call(req: &Value) -> Value {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    let settings = req
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    match op {
        "test_connection" => match ping_server(&settings) {
            Ok((message, account)) => json!({
                "ok": true,
                "message": message,
                "account": account,
            }),
            Err(e) => json!({ "ok": false, "message": e }),
        },
        "list_catalog" => {
            let offset = req
                .get("cursor")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(0);
            match fetch_catalog_page(&settings, offset) {
                Ok((tracks, next_cursor)) => json!({
                    "tracks": tracks,
                    "next_cursor": next_cursor,
                }),
                Err(e) => {
                    host::log(LogLevel::Error, &format!("Subsonic list_catalog error: {e}"));
                    json!({ "tracks": [], "error": e })
                }
            }
        }
        "search" => {
            let query = req.get("query").and_then(Value::as_str).unwrap_or("").trim();
            let limit = req
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(50)
                .clamp(1, 200) as usize;
            if query.is_empty() {
                return json!({ "tracks": [] });
            }
            match search_tracks(&settings, query, limit) {
                Ok(tracks) => json!({ "tracks": tracks }),
                Err(e) => {
                    host::log(LogLevel::Error, &format!("Subsonic search error: {e}"));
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
            match parse_config(&settings) {
                Ok(cfg) => {
                    let stream_url =
                        build_endpoint_url(&cfg, "stream", &[("id", ext_id), ("format", "raw")]);
                    json!({
                        "stream_url": stream_url,
                        "headers": {},
                    })
                }
                Err(e) => json!({ "error": e }),
            }
        }
        "list_playlists" => match list_subsonic_playlists(&settings) {
            Ok(playlists) => json!({ "ok": true, "playlists": playlists }),
            Err(e) => {
                host::log(LogLevel::Error, &format!("Subsonic list_playlists error: {e}"));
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
            match fetch_subsonic_playlist_tracks(&settings, playlist_id) {
                Ok((name, description, tracks)) => json!({
                    "ok": true,
                    "name": name,
                    "description": description,
                    "tracks": tracks,
                }),
                Err(e) => {
                    host::log(
                        LogLevel::Error,
                        &format!("Subsonic get_playlist_tracks error: {e}"),
                    );
                    json!({ "ok": false, "tracks": [], "error": e })
                }
            }
        }
        other => json!({ "ok": false, "error": format!("unsupported music_source op '{other}'") }),
    }
}

fn fetch_catalog_page(
    settings: &Map<String, Value>,
    offset: usize,
) -> Result<(Vec<Value>, Option<String>), String> {
    const MAX_TRACKS_PER_PAGE: usize = 100;
    let cfg = parse_config(settings)?;
    let size_str = ALBUMS_PER_PAGE.to_string();
    let offset_str = offset.to_string();

    let body = match subsonic_get(
        &cfg,
        "getAlbumList2",
        &[
            ("type", "alphabeticalByName"),
            ("size", &size_str),
            ("offset", &offset_str),
        ],
    ) {
        Ok(v) => v,
        Err(ref e) if e.contains("(code 70)") => return Ok((Vec::new(), None)),
        Err(e) => return Err(e),
    };

    // Some XML-to-JSON Subsonic servers return a single object instead of a 1-element array.
    let single_album_slice: [Value; 0] = [];
    let albums_raw = body.get("albumList2").and_then(|al| al.get("album"));
    let albums: &[Value] = match albums_raw {
        Some(Value::Array(arr)) => arr.as_slice(),
        Some(obj @ Value::Object(_)) => std::slice::from_ref(obj),
        _ => &single_album_slice,
    };

    let album_count = albums.len();
    if album_count == 0 {
        return Ok((Vec::new(), None));
    }

    let mut tracks = Vec::new();
    let mut albums_processed = 0usize;
    let mut yielded_early = false;
    for alb in albums {
        albums_processed += 1;
        let Some(album_id) = alb
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        let detail_body = match subsonic_get(&cfg, "getAlbum", &[("id", album_id)]) {
            Ok(v) => v,
            Err(e) => {
                host::log(
                    LogLevel::Warn,
                    &format!("Subsonic getAlbum '{album_id}' failed: {e}"),
                );
                continue;
            }
        };
        let Some(album_obj) = detail_body.get("album") else {
            continue;
        };

        let album_title = non_empty_field(album_obj, "name")
            .or_else(|| non_empty_field(album_obj, "title"));
        let album_artist = non_empty_field(album_obj, "displayArtist")
            .or_else(|| non_empty_field(album_obj, "artist"));
        let album_genre = non_empty_field(album_obj, "genre");
        let album_year = album_obj
            .get("year")
            .and_then(Value::as_i64)
            .filter(|&y| y > 0);
        let album_cover = non_empty_field(album_obj, "coverArt")
            .or_else(|| non_empty_field(alb, "coverArt"));

        let songs: &[Value] = match album_obj.get("song") {
            Some(Value::Array(arr)) => arr.as_slice(),
            Some(obj @ Value::Object(_)) => std::slice::from_ref(obj),
            _ => &[],
        };

        for song in songs {
            if let Some(track) = map_subsonic_song(
                &cfg,
                song,
                album_title.as_deref(),
                album_artist.as_deref(),
                album_genre.as_deref(),
                album_year,
                album_cover.as_deref(),
            ) {
                tracks.push(track);
            }
        }

        // Yield early after large albums / box sets so each WASM call stays fast and bounded.
        if tracks.len() >= MAX_TRACKS_PER_PAGE && albums_processed < album_count {
            yielded_early = true;
            break;
        }
    }

    let next_cursor = if yielded_early || album_count >= ALBUMS_PER_PAGE {
        Some((offset + albums_processed).to_string())
    } else {
        None
    };

    Ok((tracks, next_cursor))
}

fn search_tracks(
    settings: &Map<String, Value>,
    query: &str,
    limit: usize,
) -> Result<Vec<Value>, String> {
    let cfg = parse_config(settings)?;
    let limit_str = limit.to_string();
    let body = subsonic_get(
        &cfg,
        "search3",
        &[
            ("query", query),
            ("artistCount", "0"),
            ("albumCount", "0"),
            ("songCount", &limit_str),
        ],
    )?;

    let songs = body
        .get("searchResult3")
        .and_then(|sr| sr.get("song"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut tracks = Vec::with_capacity(songs.len());
    for song in &songs {
        if let Some(track) = map_subsonic_song(&cfg, song, None, None, None, None, None) {
            tracks.push(track);
        }
    }
    Ok(tracks)
}

fn list_subsonic_playlists(settings: &Map<String, Value>) -> Result<Vec<Value>, String> {
    let cfg = parse_config(settings)?;
    let body = subsonic_get(&cfg, "getPlaylists", &[])?;
    let items = body
        .get("playlists")
        .and_then(|p| p.get("playlist"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut out = Vec::with_capacity(items.len());
    for pl in items {
        let Some(id) = pl
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let name = non_empty_field(&pl, "name").unwrap_or_else(|| "Untitled Playlist".into());
        let description = non_empty_field(&pl, "comment");
        let track_count = pl.get("songCount").and_then(Value::as_u64).unwrap_or(0);
        let duration_ms = pl
            .get("duration")
            .and_then(Value::as_u64)
            .map(|s| s.saturating_mul(1000));
        out.push(json!({
            "external_id": id,
            "name": name,
            "description": description,
            "track_count": track_count,
            "duration_ms": duration_ms,
        }));
    }
    Ok(out)
}

type PlaylistTracksPayload = (Option<String>, Option<String>, Vec<Value>);

fn fetch_subsonic_playlist_tracks(
    settings: &Map<String, Value>,
    playlist_id: &str,
) -> Result<PlaylistTracksPayload, String> {
    let cfg = parse_config(settings)?;
    let body = subsonic_get(&cfg, "getPlaylist", &[("id", playlist_id)])?;
    let pl = body
        .get("playlist")
        .ok_or_else(|| format!("getPlaylist returned no playlist payload for id '{playlist_id}'"))?;

    let name = non_empty_field(pl, "name");
    let description = non_empty_field(pl, "comment");
    let entries = pl
        .get("entry")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut tracks = Vec::with_capacity(entries.len());
    for song in &entries {
        if let Some(track) = map_subsonic_song(&cfg, song, None, None, None, None, None) {
            tracks.push(track);
        }
    }
    Ok((name, description, tracks))
}

fn map_subsonic_song(
    cfg: &SubsonicConfig,
    song: &Value,
    fallback_album: Option<&str>,
    fallback_artist: Option<&str>,
    fallback_genre: Option<&str>,
    fallback_year: Option<i64>,
    fallback_cover_art: Option<&str>,
) -> Option<Value> {
    if song.get("isDir").and_then(Value::as_bool).unwrap_or(false)
        || song.get("isVideo").and_then(Value::as_bool).unwrap_or(false)
    {
        return None;
    }
    let id = song
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;

    let suffix = song
        .get("suffix")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let content_type = song
        .get("contentType")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    let codec = normalize_codec(&suffix, &content_type);
    if cfg.lossless_only && !is_lossless_codec(&codec) {
        return None;
    }

    let title = non_empty_field(song, "title").unwrap_or_else(|| id.to_string());
    let artist = non_empty_field(song, "displayArtist")
        .or_else(|| non_empty_field(song, "artist"))
        .or_else(|| fallback_artist.map(ToString::to_string))
        .unwrap_or_else(|| "Unknown Artist".into());
    let album = non_empty_field(song, "album")
        .or_else(|| fallback_album.map(ToString::to_string))
        .unwrap_or_else(|| "Unknown Album".into());
    let track_number = song.get("track").and_then(Value::as_u64).filter(|&n| n > 0);
    let disc_number = song
        .get("discNumber")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0);
    let duration_ms = song
        .get("duration")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .saturating_mul(1000);
    let year = song
        .get("year")
        .and_then(Value::as_i64)
        .filter(|&y| y > 0)
        .or(fallback_year);
    let genre = non_empty_field(song, "genre").or_else(|| fallback_genre.map(ToString::to_string));

    let sample_rate = song
        .get("samplingRate")
        .and_then(Value::as_u64)
        .filter(|&sr| sr > 0)
        .unwrap_or(44_100) as u32;
    let bit_depth = song
        .get("bitDepth")
        .and_then(Value::as_u64)
        .filter(|&bd| bd > 0)
        .map(|bd| bd.min(32) as u8)
        .unwrap_or(16);
    let channels = song
        .get("channelCount")
        .and_then(Value::as_u64)
        .filter(|&ch| ch > 0)
        .map(|ch| ch.min(16) as u8)
        .unwrap_or(2);
    let file_size_bytes = song.get("size").and_then(Value::as_u64).unwrap_or(0);

    let cover_art_id = fallback_cover_art
        .map(ToString::to_string)
        .or_else(|| non_empty_field(song, "coverArt"));
    let artwork_url = cover_art_id
        .as_deref()
        .map(|cid| build_cover_art_url(cfg, cid));

    Some(json!({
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
    }))
}

fn non_empty_field(obj: &Value, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn normalize_codec(suffix: &str, content_type: &str) -> String {
    match suffix {
        "flac" => return "flac".into(),
        "alac" => return "alac".into(),
        "wav" => return "wav".into(),
        "aif" | "aiff" => return "aiff".into(),
        "dsf" => return "dsf".into(),
        "dff" => return "dff".into(),
        "wv" => return "wavpack".into(),
        "ape" => return "ape".into(),
        "mp3" => return "mp3".into(),
        "aac" => return "aac".into(),
        "ogg" | "oga" => return "vorbis".into(),
        "opus" => return "opus".into(),
        _ => {}
    }
    if content_type.contains("flac") {
        "flac".into()
    } else if content_type.contains("alac") {
        "alac".into()
    } else if content_type.contains("wav") || content_type.contains("pcm") {
        "wav".into()
    } else if content_type.contains("aiff") {
        "aiff".into()
    } else if content_type.contains("dsf") {
        "dsf".into()
    } else if content_type.contains("dff") || content_type.contains("dsd") {
        "dff".into()
    } else if content_type.contains("wavpack") {
        "wavpack".into()
    } else if content_type.contains("ape") {
        "ape".into()
    } else if content_type.contains("mpeg") || content_type.contains("mp3") {
        "mp3".into()
    } else if content_type.contains("aac") {
        "aac".into()
    } else if content_type.contains("opus") {
        "opus".into()
    } else if content_type.contains("ogg") || content_type.contains("vorbis") {
        "vorbis".into()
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

/// Pure-Rust RFC 1321 MD5 returning lowercase 32-char hex string.
fn md5_hex(input: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in msg.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            *word = u32::from_le_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }

        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let f = f
                .wrapping_add(a)
                .wrapping_add(K[i])
                .wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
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

    let mut out = String::with_capacity(32);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_md5_rfc1321_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"a"), "0cc175b9c0f1b6a831c399e269772661");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"message digest"),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
        // Subsonic spec example: md5("sesame" + "c19b2d")
        assert_eq!(
            md5_hex(b"sesamec19b2d"),
            "26719a1196d2a940705a59634eb18eab"
        );
    }
}
