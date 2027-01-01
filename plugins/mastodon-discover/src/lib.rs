//! Official standalone Mastodon / Fediverse Discover Provider `.rplugin` for Resonance.
//!
//! Fetches recent `#NowPlaying` / `#MusicDiscovery` posts from any configured Mastodon
//! instance via the Mastodon REST API v1, strips HTML safely, extracts artist and track
//! mentions, and returns a recommendation shelf for the Resonance Discover screen.

use resonance_plugin_sdk::host;
use resonance_plugin_sdk::{HostHttpRequest, HostHttpResponse, export_plugin_core, pack_ptr_len};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet};

export_plugin_core!();

const USER_AGENT: &str = "Resonance-Mastodon-Discover/1.0.0 (https://resonance-player.org)";
const DEFAULT_INSTANCE_URL: &str = "https://mastodon.social";
const DEFAULT_RETRY_AFTER_SECS: u64 = 90;

#[derive(Debug, Clone)]
struct MastodonConfig {
    server_url: String,
    hashtags: Vec<String>,
    access_token: String,
    max_items: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ApiError {
    RateLimited { retry_after_secs: u64, message: String },
    Http { message: String },
}

trait HttpTransport {
    fn get_json(&self, url: &str, token: Option<&str>) -> Result<Value, ApiError>;
}

struct WasmHostHttp;

impl HttpTransport for WasmHostHttp {
    fn get_json(&self, url: &str, token: Option<&str>) -> Result<Value, ApiError> {
        let mut headers = BTreeMap::new();
        headers.insert("User-Agent".into(), USER_AGENT.into());
        headers.insert("Accept".into(), "application/json".into());
        if let Some(tok) = token
            && !tok.is_empty()
        {
            headers.insert("Authorization".into(), format!("Bearer {tok}"));
        }

        let req = HostHttpRequest {
            method: "GET".into(),
            url: url.to_string(),
            headers,
            body: None,
        };
        let resp = host::http_request(&req).map_err(|_| ApiError::Http {
            message: "Could not reach the configured Mastodon instance. Check the URL and your internet connection.".into(),
        })?;
        parse_mastodon_response(&resp)
    }
}

fn parse_mastodon_response(resp: &HostHttpResponse) -> Result<Value, ApiError> {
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
                "Mastodon instance is rate-limiting requests. Try again in about {retry_after_secs}s."
            ),
        });
    }
    if resp.status == 401 || resp.status == 403 {
        return Err(ApiError::Http {
            message: "This Mastodon instance requires an access token for hashtag timelines. Add a read-only token in plugin settings.".into(),
        });
    }
    if resp.status == 0 || resp.status >= 500 {
        return Err(ApiError::Http {
            message: "The Mastodon instance is temporarily unavailable. Try again shortly.".into(),
        });
    }
    if resp.status < 200 || resp.status >= 300 {
        return Err(ApiError::Http {
            message: format!("Mastodon instance returned HTTP {}.", resp.status),
        });
    }
    serde_json::from_str(&resp.body).map_err(|_| ApiError::Http {
        message: "Received an unexpected response from the Mastodon instance.".into(),
    })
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
pub extern "C" fn res_discover_call(ptr: i32, len: i32) -> i64 {
    let resp = match read_input_json(ptr, len) {
        Ok(req) => handle_discover_call(&req, &WasmHostHttp),
        Err(e) => json!({ "ok": false, "message": e, "shelves": [] }),
    };
    leak_json(&resp)
}

#[unsafe(no_mangle)]
pub extern "C" fn res_ui_action(ptr: i32, len: i32) -> i64 {
    let resp = match read_input_json(ptr, len) {
        Ok(req) => handle_ui_action(&req, &WasmHostHttp),
        Err(e) => json!({ "ok": false, "message": e }),
    };
    leak_json(&resp)
}

fn normalize_server_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let url = if trimmed.is_empty() {
        DEFAULT_INSTANCE_URL.to_string()
    } else if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or_else(|| "Instance URL must start with https://.".to_string())?;
    let host = rest.split('/').next().unwrap_or("");
    if host.is_empty() || host.contains(char::is_whitespace) {
        return Err("Enter a valid Mastodon instance URL (for example https://mastodon.social).".into());
    }
    Ok(url)
}

fn host_label(server_url: &str) -> String {
    server_url
        .strip_prefix("https://")
        .or_else(|| server_url.strip_prefix("http://"))
        .unwrap_or(server_url)
        .split('/')
        .next()
        .unwrap_or(server_url)
        .to_string()
}

fn parse_hashtags(raw: &str) -> Vec<String> {
    let mut tags = Vec::new();
    let mut seen = HashSet::new();
    for part in raw.split([',', ' ', ';', '\n']) {
        let clean: String = part
            .trim()
            .trim_start_matches('#')
            .chars()
            .filter(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if !clean.is_empty() && seen.insert(clean.to_ascii_lowercase()) {
            tags.push(clean);
            if tags.len() >= 4 {
                break;
            }
        }
    }
    if tags.is_empty() {
        tags.push("NowPlaying".into());
        tags.push("MusicDiscovery".into());
    }
    tags
}

fn parse_config(settings: &Map<String, Value>) -> Result<MastodonConfig, String> {
    let raw_url = settings
        .get("server_url")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_INSTANCE_URL);
    let server_url = normalize_server_url(raw_url)?;
    let raw_tags = settings
        .get("hashtags")
        .and_then(Value::as_str)
        .unwrap_or("NowPlaying,MusicDiscovery");
    let access_token = settings
        .get("access_token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let max_items = settings
        .get("max_items")
        .and_then(Value::as_u64)
        .or_else(|| {
            settings
                .get("max_items")
                .and_then(Value::as_f64)
                .map(|v| v.round() as u64)
        })
        .unwrap_or(12)
        .clamp(4, 24) as usize;

    Ok(MastodonConfig {
        server_url,
        hashtags: parse_hashtags(raw_tags),
        access_token,
        max_items,
    })
}

fn verify_instance(http: &dyn HttpTransport, cfg: &MastodonConfig) -> Value {
    let url = format!("{}/api/v1/instance", cfg.server_url);
    let token = (!cfg.access_token.is_empty()).then_some(cfg.access_token.as_str());
    match http.get_json(&url, token) {
        Ok(val) => {
            let title = val
                .get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Mastodon");
            let host = host_label(&cfg.server_url);
            json!({
                "ok": true,
                "message": format!("Connected to {title} ({host})."),
                "account": host,
            })
        }
        Err(ApiError::RateLimited {
            retry_after_secs,
            message,
        }) => json!({
            "ok": false,
            "rate_limited": true,
            "retry_after_secs": retry_after_secs,
            "message": message,
        }),
        Err(ApiError::Http { message }) => json!({
            "ok": false,
            "message": message,
        }),
    }
}

fn handle_ui_action(req: &Value, http: &dyn HttpTransport) -> Value {
    let action_id = req.get("action_id").and_then(Value::as_str).unwrap_or("");
    let settings = req
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let cfg = match parse_config(&settings) {
        Ok(c) => c,
        Err(msg) => return json!({ "ok": false, "message": msg }),
    };

    match action_id {
        "verify_connection" => verify_instance(http, &cfg),
        _ => json!({ "ok": false, "message": format!("Unknown action '{action_id}'.") }),
    }
}

fn handle_discover_call(req: &Value, http: &dyn HttpTransport) -> Value {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    let settings = req
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let cfg = match parse_config(&settings) {
        Ok(c) => c,
        Err(msg) => return json!({ "ok": false, "message": msg, "shelves": [] }),
    };

    match op {
        "test_connection" => verify_instance(http, &cfg),
        "fetch_discover" => fetch_discover_shelves(req, http, &cfg),
        _ => json!({ "ok": false, "message": format!("Unknown op '{op}'."), "shelves": [] }),
    }
}

fn fetch_discover_shelves(req: &Value, http: &dyn HttpTransport, cfg: &MastodonConfig) -> Value {
    let top_artists: Vec<String> = req
        .pointer("/context/top_artists")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| s.len() >= 3)
                .collect()
        })
        .unwrap_or_default();

    let token = (!cfg.access_token.is_empty()).then_some(cfg.access_token.as_str());
    let mut parsed_items: Vec<(bool, Value)> = Vec::new();
    let mut seen_keys: HashSet<(String, String)> = HashSet::new();

    for tag in &cfg.hashtags {
        let url = format!("{}/api/v1/timelines/tag/{tag}?limit=20", cfg.server_url);
        let statuses = match http.get_json(&url, token) {
            Ok(Value::Array(arr)) => arr,
            Ok(_) => continue,
            Err(ApiError::RateLimited {
                retry_after_secs,
                message,
            }) => {
                if parsed_items.is_empty() {
                    return json!({
                        "rate_limited": true,
                        "retry_after_secs": retry_after_secs,
                        "message": message,
                        "shelves": [],
                    });
                }
                break;
            }
            Err(_) => continue,
        };

        for status in statuses {
            if status.get("sensitive").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let Some(html) = status.get("content").and_then(Value::as_str) else {
                continue;
            };
            let plain = html_to_plain_text(html);
            if plain.is_empty() {
                continue;
            }
            let Some((artist, title)) = extract_music_mention(&plain, &top_artists) else {
                continue;
            };

            let dedup_key = (
                artist.to_ascii_lowercase(),
                title.as_deref().unwrap_or("").to_ascii_lowercase(),
            );
            if !seen_keys.insert(dedup_key) {
                continue;
            }

            let acct = status
                .pointer("/account/acct")
                .and_then(Value::as_str)
                .map(|s| format!("@{}", s.trim_start_matches('@')));
            let source_url = status
                .get("url")
                .and_then(Value::as_str)
                .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
                .map(ToString::to_string);
            let excerpt = build_excerpt(&plain, 160);
            let reason = if excerpt.is_empty() {
                format!("Posted under #{tag}")
            } else {
                excerpt
            };

            let matches_taste = top_artists
                .iter()
                .any(|a| a.eq_ignore_ascii_case(&artist));

            parsed_items.push((
                matches_taste,
                json!({
                    "artist": artist,
                    "title": title,
                    "reason": reason,
                    "author": acct,
                    "source_url": source_url,
                }),
            ));
        }
    }

    parsed_items.sort_by_key(|(matches_taste, _)| !*matches_taste);
    let items: Vec<Value> = parsed_items
        .into_iter()
        .take(cfg.max_items)
        .map(|(_, item)| item)
        .collect();

    if items.is_empty() {
        return json!({ "shelves": [] });
    }

    let tag_list = cfg
        .hashtags
        .iter()
        .map(|t| format!("#{t}"))
        .collect::<Vec<_>>()
        .join(", ");
    let host = host_label(&cfg.server_url);

    json!({
        "shelves": [
            {
                "title": format!("Fediverse ({tag_list})"),
                "subtitle": format!("Recent music mentions from {host}"),
                "items": items,
            }
        ]
    })
}

/// Convert Mastodon status HTML into plain text with preserved line breaks and decoded entities.
fn html_to_plain_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut chars = html.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '<' {
            let mut tag = String::new();
            for tc in chars.by_ref() {
                if tc == '>' {
                    break;
                }
                tag.push(tc);
            }
            let lower = tag.trim().to_ascii_lowercase();
            if (lower.starts_with("br")
                || lower == "/p"
                || lower.starts_with("/p ")
                || lower == "p"
                || lower.starts_with("p "))
                && !out.ends_with('\n')
                && !out.is_empty()
            {
                out.push('\n');
            }
        } else if c == '&' {
            let mut ent = String::new();
            let mut found_semi = false;
            while let Some(&nc) = chars.peek() {
                if nc == ';' {
                    chars.next();
                    found_semi = true;
                    break;
                }
                if nc.is_whitespace() || nc == '<' || ent.len() > 10 {
                    break;
                }
                ent.push(nc);
                chars.next();
            }
            if found_semi {
                match ent.as_str() {
                    "amp" => out.push('&'),
                    "lt" => out.push('<'),
                    "gt" => out.push('>'),
                    "quot" => out.push('"'),
                    "apos" | "#39" => out.push('\''),
                    "nbsp" => out.push(' '),
                    "ndash" => out.push('–'),
                    "mdash" => out.push('—'),
                    _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                        if let Ok(cp) = u32::from_str_radix(&ent[2..], 16)
                            && let Some(ch) = char::from_u32(cp)
                        {
                            out.push(ch);
                        }
                    }
                    _ if ent.starts_with('#') => {
                        if let Ok(cp) = ent[1..].parse::<u32>()
                            && let Some(ch) = char::from_u32(cp)
                        {
                            out.push(ch);
                        }
                    }
                    _ => {
                        out.push('&');
                        out.push_str(&ent);
                        out.push(';');
                    }
                }
            } else {
                out.push('&');
                out.push_str(&ent);
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn strip_urls_and_hashtags(line: &str) -> String {
    let mut kept = Vec::new();
    for tok in line.split_whitespace() {
        let lower = tok.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") || tok.starts_with('#') {
            continue;
        }
        kept.push(tok);
    }
    kept.join(" ")
}

fn strip_leading_np_prefix(s: &str) -> &str {
    let mut cur = s.trim();
    loop {
        let next = cur
            .trim_start_matches(|c: char| {
                matches!(c, '🎵' | '🎶' | '🎧' | '💿' | '🎸' | '🎹' | '▶' | '▸' | '•' | '*' | '-')
                    || c.is_whitespace()
            });
        let lower = next.to_ascii_lowercase();
        let stripped = if lower.starts_with("now playing:") {
            &next["now playing:".len()..]
        } else if lower.starts_with("nowplaying:") {
            &next["nowplaying:".len()..]
        } else if lower.starts_with("np:") {
            &next["np:".len()..]
        } else if lower.starts_with("listening to:") {
            &next["listening to:".len()..]
        } else if lower.starts_with("spinning:") {
            &next["spinning:".len()..]
        } else if lower.starts_with("now playing ") {
            &next["now playing ".len()..]
        } else {
            next
        };
        let stripped = stripped.trim();
        if stripped.len() == cur.len() {
            return stripped;
        }
        cur = stripped;
    }
}

fn clean_field(s: &str) -> String {
    s.trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '“' | '”' | '‘' | '’' | '(' | ')' | '[' | ']'))
        .trim()
        .to_string()
}

fn is_reasonable_name(s: &str) -> bool {
    let len = s.chars().count();
    (2..=80).contains(&len)
        && s.chars().any(char::is_alphanumeric)
        && !s.contains("http://")
        && !s.contains("https://")
}

/// Extract `(artist, optional_title)` from a plain-text Mastodon post.
fn extract_music_mention(plain: &str, top_artists: &[String]) -> Option<(String, Option<String>)> {
    for raw_line in plain.lines() {
        let cleaned = strip_urls_and_hashtags(raw_line);
        let line = strip_leading_np_prefix(&cleaned);
        if line.len() < 5 {
            continue;
        }

        // Pattern: "Track Title" by Artist
        if let Some((left, right)) = split_quoted_by(line) {
            let title = clean_field(left);
            let artist = clean_field(right);
            if is_reasonable_name(&artist) && is_reasonable_name(&title) {
                return Some((artist, Some(title)));
            }
        }

        // Pattern: Artist - Track Title (or en/em dash)
        for sep in [" — ", " – ", " - "] {
            if let Some((left, right)) = line.split_once(sep) {
                let artist = clean_field(left);
                // If there is a second dash (e.g. Artist - Track - Album), keep track title crisp.
                let title_raw = right.split(sep).next().unwrap_or(right);
                let title = clean_field(title_raw);
                if is_reasonable_name(&artist) && is_reasonable_name(&title) {
                    return Some((artist, Some(title)));
                }
            }
        }
    }

    // Fallback: check if the post mentions one of the user's top library artists.
    let lower_plain = plain.to_ascii_lowercase();
    for artist in top_artists {
        let needle = artist.to_ascii_lowercase();
        if needle.len() >= 4 && lower_plain.contains(&needle) {
            return Some((artist.clone(), None));
        }
    }

    None
}

fn split_quoted_by(line: &str) -> Option<(&str, &str)> {
    let lower = line.to_ascii_lowercase();
    let idx = lower.find("\" by ").or_else(|| lower.find("” by "))?;
    let sep_len = if lower[idx..].starts_with("\" by ") {
        "\" by ".len()
    } else {
        "” by ".len()
    };
    let left = line[..idx].trim();
    let right = line[idx + sep_len..].trim();
    if left.is_empty() || right.is_empty() {
        return None;
    }
    Some((left, right))
}

fn build_excerpt(plain: &str, max_chars: usize) -> String {
    let collapsed = plain
        .split_whitespace()
        .filter(|w| !w.starts_with("http://") && !w.starts_with("https://"))
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.chars().count() <= max_chars {
        collapsed
    } else {
        let mut s: String = collapsed.chars().take(max_chars.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_artist_dash_track_from_mastodon_html() {
        let html = r#"<p>🎧 Now playing: Radiohead — Weird Fishes/Arpeggi <a href="https://mastodon.social/tags/NowPlaying">#NowPlaying</a></p>"#;
        let plain = html_to_plain_text(html);
        let parsed = extract_music_mention(&plain, &[]).expect("should parse");
        assert_eq!(parsed.0, "Radiohead");
        assert_eq!(parsed.1.as_deref(), Some("Weird Fishes/Arpeggi"));
    }

    #[test]
    fn parses_quoted_title_by_artist() {
        let html = r#"<p>&quot;Teardrop&quot; by Massive Attack #NowPlaying #MusicDiscovery</p>"#;
        let plain = html_to_plain_text(html);
        let parsed = extract_music_mention(&plain, &[]).expect("should parse");
        assert_eq!(parsed.0, "Massive Attack");
        assert_eq!(parsed.1.as_deref(), Some("Teardrop"));
    }

    #[test]
    fn fallback_matches_library_artist_mention() {
        let html = r#"<p>Spinning my original pressing of Boards of Canada tonight! #vinyl #NowPlaying</p>"#;
        let plain = html_to_plain_text(html);
        let parsed =
            extract_music_mention(&plain, &["Boards of Canada".into()]).expect("should match");
        assert_eq!(parsed.0, "Boards of Canada");
        assert_eq!(parsed.1, None);
    }
}
