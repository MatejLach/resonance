//! Official standalone Wikipedia & Wikimedia Commons Metadata Provider `.rplugin` for Resonance.
//!
//! Supplies artist and album photo galleries plus optional encyclopedia summaries for the
//! Now Playing About screen via the MediaWiki Action API, with music-aware disambiguation,
//! junk/icon filtering, and polite `Retry-After` rate-limit handling.

use resonance_plugin_sdk::host;
use resonance_plugin_sdk::{
    HostHttpRequest, HostHttpResponse, LogLevel, export_plugin_core, pack_ptr_len,
};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

export_plugin_core!();

const USER_AGENT: &str = "Resonance-Wikipedia-Plugin/1.0.0 (https://resonance-player.org)";
const DEFAULT_RETRY_AFTER_SECS: u64 = 90;
const MIN_IMAGE_WIDTH: u32 = 220;
const MIN_IMAGE_HEIGHT: u32 = 160;
const MAX_ALLOWED_IMAGES: usize = 8;

const SUPPORTED_LANGUAGES: &[&str] = &[
    "en", "de", "fr", "es", "it", "pt", "ja", "pl", "sk", "cs", "nl", "sv",
];

#[derive(Debug, Clone)]
struct WikiConfig {
    language: String,
    include_images: bool,
    include_article: bool,
    max_images: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ApiError {
    RateLimited { retry_after_secs: u64, message: String },
    Http { message: String },
}

trait HttpTransport {
    fn get_json(&self, url: &str) -> Result<Value, ApiError>;
}

struct WasmHostHttp;

impl HttpTransport for WasmHostHttp {
    fn get_json(&self, url: &str) -> Result<Value, ApiError> {
        let mut headers = BTreeMap::new();
        headers.insert("User-Agent".into(), USER_AGENT.into());
        headers.insert("Api-User-Agent".into(), USER_AGENT.into());
        headers.insert("Accept".into(), "application/json".into());

        let req = HostHttpRequest {
            method: "GET".into(),
            url: url.to_string(),
            headers,
            body: None,
        };
        let resp = host::http_request(&req).map_err(|_| ApiError::Http {
            message: "Could not reach Wikipedia. Check your internet connection and try again."
                .into(),
        })?;
        parse_wiki_http_response(&resp)
    }
}

fn parse_wiki_http_response(resp: &HostHttpResponse) -> Result<Value, ApiError> {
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
                "Wikipedia is temporarily rate-limiting requests. Try again in about {retry_after_secs}s."
            ),
        });
    }
    if resp.status == 403 {
        return Err(ApiError::Http {
            message: "Wikipedia declined the request. Try again later or check your network."
                .into(),
        });
    }
    if resp.status >= 500 || resp.status == 0 {
        return Err(ApiError::Http {
            message: "Wikipedia is temporarily unavailable. Try again shortly.".into(),
        });
    }
    if resp.status < 200 || resp.status >= 300 {
        return Err(ApiError::Http {
            message: "Could not load data from Wikipedia right now. Try again later.".into(),
        });
    }

    let val: Value = serde_json::from_str(&resp.body).map_err(|_| ApiError::Http {
        message: "Received an unexpected response from Wikipedia. Try again later.".into(),
    })?;
    if let Some(err_obj) = val.get("error").and_then(Value::as_object) {
        let code = err_obj.get("code").and_then(Value::as_str).unwrap_or("");
        if code == "ratelimited" || code == "maxlag" {
            return Err(ApiError::RateLimited {
                retry_after_secs: DEFAULT_RETRY_AFTER_SECS,
                message: "Wikipedia is busy right now. Try again in a moment.".into(),
            });
        }
        return Err(ApiError::Http {
            message: "Wikipedia returned an error for this query.".into(),
        });
    }
    Ok(val)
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
pub extern "C" fn res_metadata_call(ptr: i32, len: i32) -> i64 {
    let resp = match read_input_json(ptr, len) {
        Ok(req) => handle_metadata_call(&req, &WasmHostHttp),
        Err(e) => json!({ "found": false, "ok": false, "message": e }),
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

fn parse_config(settings: &Map<String, Value>) -> WikiConfig {
    let raw_lang = settings
        .get("language")
        .and_then(Value::as_str)
        .unwrap_or("en")
        .trim()
        .to_ascii_lowercase();
    let language = if SUPPORTED_LANGUAGES.contains(&raw_lang.as_str()) {
        raw_lang
    } else {
        "en".to_string()
    };
    let include_images = settings
        .get("include_images")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let include_article = settings
        .get("include_article")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let max_images = settings
        .get("max_images")
        .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.round() as u64)))
        .unwrap_or(6)
        .clamp(1, MAX_ALLOWED_IMAGES as u64) as usize;

    WikiConfig {
        language,
        include_images,
        include_article,
        max_images,
    }
}

fn api_base(lang: &str) -> String {
    format!("https://{lang}.wikipedia.org/w/api.php")
}

fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push_str("%20"),
            _ => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0F) as usize] as char);
            }
        }
    }
    out
}

fn handle_ui_action(req: &Value, http: &dyn HttpTransport) -> Value {
    let action_id = req.get("action_id").and_then(Value::as_str).unwrap_or("");
    let settings = req
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if action_id == "verify_connection" {
        let cfg = parse_config(&settings);
        let res = run_test_connection(&cfg, http);
        json!({
            "ok": res.get("ok").and_then(Value::as_bool).unwrap_or(false),
            "message": res.get("message").and_then(Value::as_str).unwrap_or("Check failed"),
        })
    } else {
        json!({ "ok": false, "message": "Unknown action" })
    }
}

fn handle_metadata_call(req: &Value, http: &dyn HttpTransport) -> Value {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    let settings = req
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let cfg = parse_config(&settings);

    match op {
        "test_connection" => run_test_connection(&cfg, http),
        "fetch_lyrics" => json!({ "unsupported": true }),
        "fetch_artist_info" => {
            let artist = req.get("artist").and_then(Value::as_object);
            let name = artist
                .and_then(|a| a.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if name.is_empty() || is_generic_unknown(name) {
                return json!({ "found": false });
            }
            let album_title = artist
                .and_then(|a| a.get("album_title"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !is_generic_unknown(s));
            fetch_artist_entry(&cfg, name, album_title, http)
        }
        "fetch_album_info" => {
            let album = req.get("album").and_then(Value::as_object);
            let title = album
                .and_then(|a| a.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let artist = album
                .and_then(|a| a.get("artist"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !is_generic_unknown(s));
            if title.is_empty() || is_generic_unknown(title) {
                return json!({ "found": false });
            }
            let year = album.and_then(|a| a.get("year")).and_then(Value::as_i64);
            fetch_album_entry(&cfg, title, artist, year, http)
        }
        _ => json!({ "unsupported": true }),
    }
}

fn run_test_connection(cfg: &WikiConfig, http: &dyn HttpTransport) -> Value {
    let url = format!(
        "{}?action=query&meta=siteinfo&siprop=general&format=json&formatversion=2",
        api_base(&cfg.language)
    );
    match http.get_json(&url) {
        Ok(val) => {
            let site_name = val
                .pointer("/query/general/sitename")
                .and_then(Value::as_str)
                .unwrap_or("Wikipedia");
            let server = format!("{}.wikipedia.org", cfg.language);
            json!({
                "ok": true,
                "message": format!("Connected to {site_name} ({server})"),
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

fn api_error_to_metadata_json(err: ApiError) -> Value {
    match err {
        ApiError::RateLimited {
            retry_after_secs,
            message,
        } => {
            host::log(LogLevel::Warn, &message);
            json!({
                "found": false,
                "rate_limited": true,
                "retry_after_secs": retry_after_secs,
                "message": message,
            })
        }
        ApiError::Http { message } => {
            host::log(LogLevel::Warn, &message);
            json!({
                "found": false,
                "message": message,
            })
        }
    }
}

fn is_generic_unknown(s: &str) -> bool {
    let lower = s.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "" | "unknown" | "unknown artist" | "unknown album" | "various artists" | "va" | "none"
    )
}

fn search_wikipedia(
    cfg: &WikiConfig,
    query: &str,
    limit: usize,
    http: &dyn HttpTransport,
) -> Result<Vec<(String, String)>, ApiError> {
    let url = format!(
        "{}?action=query&list=search&srnamespace=0&srlimit={}&srprop=snippet&format=json&formatversion=2&srsearch={}",
        api_base(&cfg.language),
        limit,
        url_encode(query)
    );
    let val = http.get_json(&url)?;
    let items = val
        .pointer("/query/search")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let title = item.get("title").and_then(Value::as_str)?.trim();
                    if title.is_empty() {
                        return None;
                    }
                    let snippet = strip_html_inline(
                        item.get("snippet").and_then(Value::as_str).unwrap_or(""),
                    );
                    Some((title.to_string(), snippet))
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(items)
}

fn fetch_artist_entry(
    cfg: &WikiConfig,
    artist_name: &str,
    album_title: Option<&str>,
    http: &dyn HttpTransport,
) -> Value {
    if !cfg.include_images && !cfg.include_article {
        return json!({ "found": false });
    }

    let music_query = format!(
        "\"{artist_name}\" band OR musician OR singer OR rapper OR composer OR music"
    );
    let mut candidates = match search_wikipedia(cfg, &music_query, 6, http) {
        Ok(c) => c,
        Err(e) => return api_error_to_metadata_json(e),
    };

    let mut best = pick_best_artist_title(&candidates, artist_name, album_title);
    if best.is_none() {
        candidates = match search_wikipedia(cfg, artist_name, 5, http) {
            Ok(c) => c,
            Err(e) => return api_error_to_metadata_json(e),
        };
        best = pick_best_artist_title(&candidates, artist_name, album_title);
    }

    let Some(page_title) = best else {
        return json!({ "found": false });
    };

    match fetch_page_bundle(cfg, &page_title, "Wikipedia", http) {
        Ok(Some(bundle)) => build_artist_response(cfg, bundle),
        Ok(None) => json!({ "found": false }),
        Err(e) => api_error_to_metadata_json(e),
    }
}

fn fetch_album_entry(
    cfg: &WikiConfig,
    album_title: &str,
    artist_name: Option<&str>,
    year: Option<i64>,
    http: &dyn HttpTransport,
) -> Value {
    if !cfg.include_images && !cfg.include_article {
        return json!({ "found": false });
    }

    let query = match artist_name {
        Some(artist) => format!("\"{album_title}\" \"{artist}\" album"),
        None => format!("\"{album_title}\" album"),
    };
    let candidates = match search_wikipedia(cfg, &query, 5, http) {
        Ok(c) => c,
        Err(e) => return api_error_to_metadata_json(e),
    };
    let Some(page_title) = pick_best_album_title(&candidates, album_title, artist_name, year)
    else {
        return json!({ "found": false });
    };

    match fetch_page_bundle(cfg, &page_title, "Wikipedia (Album)", http) {
        Ok(Some(bundle)) => build_album_response(cfg, bundle),
        Ok(None) => json!({ "found": false }),
        Err(e) => api_error_to_metadata_json(e),
    }
}

struct WikiPageBundle {
    title: String,
    extract: Option<String>,
    full_url: Option<String>,
    section_heading: String,
    images: Vec<Value>,
}

fn fetch_page_bundle(
    cfg: &WikiConfig,
    page_title: &str,
    default_heading: &str,
    http: &dyn HttpTransport,
) -> Result<Option<WikiPageBundle>, ApiError> {
    let url = format!(
        "{}?action=query&format=json&formatversion=2&redirects=1&titles={}&prop=extracts|pageimages|info|images&exintro=1&explaintext=1&exchars=1400&piprop=thumbnail|original&pithumbsize=1200&inprop=url&imlimit=24",
        api_base(&cfg.language),
        url_encode(page_title)
    );
    let val = http.get_json(&url)?;
    let Some(page) = val
        .pointer("/query/pages/0")
        .and_then(Value::as_object)
    else {
        return Ok(None);
    };
    if page.get("missing").and_then(Value::as_bool) == Some(true) {
        return Ok(None);
    }

    let resolved_title = page
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(page_title)
        .trim()
        .to_string();
    let extract = page
        .get("extract")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !looks_like_disambiguation_text(s))
        .map(ToString::to_string);
    let full_url = page
        .get("fullurl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
        .map(ToString::to_string);

    let mut images: Vec<Value> = Vec::new();
    let mut seen_urls: Vec<String> = Vec::new();

    if cfg.include_images {
        let lead_filename = page
            .get("pageimage")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("File:{s}"));

        let mut file_titles: Vec<String> = Vec::new();
        if let Some(ref lead) = lead_filename
            && is_candidate_photo_filename(lead)
        {
            file_titles.push(lead.clone());
        }
        if let Some(arr) = page.get("images").and_then(Value::as_array) {
            for item in arr {
                let Some(t) = item.get("title").and_then(Value::as_str) else {
                    continue;
                };
                if is_candidate_photo_filename(t)
                    && !file_titles.iter().any(|existing| existing.eq_ignore_ascii_case(t))
                {
                    file_titles.push(t.to_string());
                }
                if file_titles.len() >= cfg.max_images + 4 {
                    break;
                }
            }
        }

        if !file_titles.is_empty() {
            let resolved = fetch_wikimedia_image_info(cfg, &file_titles, http)?;
            for img in resolved {
                if images.len() >= cfg.max_images {
                    break;
                }
                if let Some(u) = img.get("url").and_then(Value::as_str)
                    && !seen_urls.iter().any(|s| s == u)
                {
                    seen_urls.push(u.to_string());
                    images.push(img);
                }
            }
        }

        // Fall back to the page's lead thumbnail if imageinfo returned nothing (e.g. local fair-use file).
        if images.is_empty()
            && let Some(thumb) = page.get("thumbnail").and_then(Value::as_object)
            && let Some(src) = thumb.get("source").and_then(Value::as_str)
            && is_allowed_raster_url(src)
        {
            let w = thumb.get("width").and_then(Value::as_u64).unwrap_or(0) as u32;
            let h = thumb.get("height").and_then(Value::as_u64).unwrap_or(0) as u32;
            if w >= MIN_IMAGE_WIDTH && h >= MIN_IMAGE_HEIGHT {
                images.push(json!({
                    "url": src,
                    "caption": resolved_title,
                    "attribution": "Wikipedia",
                    "source_url": full_url,
                }));
            }
        }
    }

    if extract.is_none() && images.is_empty() {
        return Ok(None);
    }

    Ok(Some(WikiPageBundle {
        title: resolved_title,
        extract,
        full_url,
        section_heading: default_heading.to_string(),
        images,
    }))
}

fn fetch_wikimedia_image_info(
    cfg: &WikiConfig,
    file_titles: &[String],
    http: &dyn HttpTransport,
) -> Result<Vec<Value>, ApiError> {
    if file_titles.is_empty() {
        return Ok(Vec::new());
    }
    let joined = file_titles.join("|");
    let url = format!(
        "{}?action=query&format=json&formatversion=2&titles={}&prop=imageinfo&iiprop=url|size|mime|extmetadata&iiurlwidth=1200",
        api_base(&cfg.language),
        url_encode(&joined)
    );
    let val = http.get_json(&url)?;
    let Some(pages) = val.pointer("/query/pages").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };

    // Preserve the caller's ordering (lead photo first).
    let mut by_title: Vec<(String, Value)> = Vec::new();
    for page in pages {
        let Some(title) = page.get("title").and_then(Value::as_str) else {
            continue;
        };
        let Some(info) = page.pointer("/imageinfo/0").and_then(Value::as_object) else {
            continue;
        };
        let mime = info
            .get("mime")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        if !matches!(
            mime.as_str(),
            "image/jpeg" | "image/png" | "image/webp" | "image/gif"
        ) {
            continue;
        }
        let thumb_w = info
            .get("thumbwidth")
            .or_else(|| info.get("width"))
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32;
        let thumb_h = info
            .get("thumbheight")
            .or_else(|| info.get("height"))
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32;
        if thumb_w < MIN_IMAGE_WIDTH || thumb_h < MIN_IMAGE_HEIGHT {
            continue;
        }

        let image_url = info
            .get("thumburl")
            .or_else(|| info.get("url"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !is_allowed_raster_url(image_url) {
            continue;
        }

        let extmeta = info.get("extmetadata").and_then(Value::as_object);
        let caption = extmeta_field(extmeta, "ImageDescription")
            .or_else(|| extmeta_field(extmeta, "ObjectName"))
            .unwrap_or_else(|| clean_filename_caption(title));
        let attribution = extmeta_field(extmeta, "Artist")
            .or_else(|| extmeta_field(extmeta, "Credit"));
        let license = extmeta_field(extmeta, "LicenseShortName");
        let source_url = info
            .get("descriptionurl")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
            .map(ToString::to_string);

        let entry = json!({
            "url": image_url,
            "caption": caption,
            "attribution": attribution,
            "license": license,
            "source_url": source_url,
        });
        by_title.push((title.to_string(), entry));
    }

    let mut ordered = Vec::new();
    for wanted in file_titles {
        let wanted_norm = wanted.replace('_', " ");
        if let Some(pos) = by_title
            .iter()
            .position(|(t, _)| t.replace('_', " ").eq_ignore_ascii_case(&wanted_norm))
        {
            ordered.push(by_title.remove(pos).1);
        }
    }
    for (_, rem) in by_title {
        ordered.push(rem);
    }
    Ok(ordered)
}

fn extmeta_field(extmeta: Option<&Map<String, Value>>, key: &str) -> Option<String> {
    let raw = extmeta?
        .get(key)?
        .get("value")?
        .as_str()?;
    let cleaned = strip_html_inline(raw);
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

fn clean_filename_caption(file_title: &str) -> String {
    let base = file_title
        .split_once(':')
        .map(|(_, rest)| rest)
        .unwrap_or(file_title);
    let without_ext = match base.rsplit_once('.') {
        Some((stem, _)) => stem,
        None => base,
    };
    without_ext.replace('_', " ").trim().to_string()
}

fn build_artist_response(cfg: &WikiConfig, bundle: WikiPageBundle) -> Value {
    let mut sections = Vec::new();
    if cfg.include_article
        && let Some(ref text) = bundle.extract
    {
        sections.push(json!({
            "title": format!("{} ({})", bundle.title, bundle.section_heading),
            "body": text,
            "source_url": bundle.full_url,
            "attribution": format!("Wikipedia ({}) · CC BY-SA 4.0", cfg.language),
        }));
    }
    let found = !sections.is_empty() || !bundle.images.is_empty();
    json!({
        "found": found,
        "sections": sections,
        "images": bundle.images,
    })
}

fn build_album_response(cfg: &WikiConfig, bundle: WikiPageBundle) -> Value {
    let mut sections = Vec::new();
    if cfg.include_article
        && let Some(ref text) = bundle.extract
    {
        sections.push(json!({
            "title": format!("{} ({})", bundle.title, bundle.section_heading),
            "body": text,
            "source_url": bundle.full_url,
            "attribution": format!("Wikipedia ({}) · CC BY-SA 4.0", cfg.language),
        }));
    }
    let found = !sections.is_empty() || !bundle.images.is_empty();
    json!({
        "found": found,
        "sections": sections,
        "images": bundle.images,
    })
}

fn normalize_cmp(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn looks_like_disambiguation_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("may refer to:")
        || lower.contains("can refer to:")
        || lower.contains("most commonly refers to:")
}

fn has_music_context(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    const MUSIC_TERMS: &[&str] = &[
        "band",
        "musician",
        "singer",
        "songwriter",
        "rapper",
        "composer",
        "guitarist",
        "drummer",
        "bassist",
        "pianist",
        "vocalist",
        "trumpeter",
        "saxophonist",
        "orchestra",
        "quartet",
        "quintet",
        "trio",
        "duo",
        "album",
        "discography",
        "record label",
        "heavy metal",
        "rock",
        "jazz",
        "hip hop",
        "electronic",
        "classical",
        "punk",
        "folk",
        "indie",
        "pop music",
        "studio album",
        "musical group",
        "music producer",
        "dj",
    ];
    MUSIC_TERMS.iter().any(|t| lower.contains(t))
}

fn score_artist_candidate(
    title: &str,
    snippet: &str,
    artist_name: &str,
    album_title: Option<&str>,
) -> i32 {
    let title_lower = title.to_ascii_lowercase();
    if title_lower.contains("(disambiguation)") || looks_like_disambiguation_text(snippet) {
        return -1000;
    }
    if title_lower.starts_with("list of ")
        || title_lower.ends_with(" discography")
        || title_lower.contains(" songs")
    {
        return -500;
    }

    let artist_norm = normalize_cmp(artist_name);
    let base_title = title
        .split_once(" (")
        .map(|(b, _)| b)
        .unwrap_or(title);
    let base_norm = normalize_cmp(base_title);
    let qualifier = title
        .split_once(" (")
        .map(|(_, q)| q.trim_end_matches(')').to_ascii_lowercase());

    let mut score = 0i32;
    if base_norm == artist_norm {
        score += 100;
    } else if base_norm == format!("the {artist_norm}")
        || artist_norm == format!("the {base_norm}")
    {
        score += 90;
    } else if base_norm.contains(&artist_norm) && artist_norm.len() >= 4 {
        score += 35;
    } else {
        return -200;
    }

    if let Some(ref qual) = qualifier {
        const MUSIC_QUALS: &[&str] = &[
            "band",
            "musician",
            "singer",
            "rapper",
            "group",
            "duo",
            "trio",
            "composer",
            "music",
            "dj",
            "producer",
            "artist",
            "orchestra",
        ];
        const NON_MUSIC_QUALS: &[&str] = &[
            "album",
            "song",
            "film",
            "movie",
            "novel",
            "book",
            "city",
            "town",
            "river",
            "planet",
            "company",
            "footballer",
            "politician",
            "actor",
            "mythology",
            "video game",
            "tv series",
        ];
        if MUSIC_QUALS.iter().any(|q| qual.contains(q)) {
            score += 80;
        } else if NON_MUSIC_QUALS.iter().any(|q| qual.contains(q)) {
            score -= 160;
        }
    }

    if has_music_context(snippet) {
        score += 50;
    } else if qualifier.is_none() {
        score -= 60;
    }

    if let Some(alb) = album_title {
        let alb_norm = normalize_cmp(alb);
        if alb_norm.len() >= 3 && normalize_cmp(snippet).contains(&alb_norm) {
            score += 45;
        }
    }

    score
}

fn pick_best_artist_title(
    candidates: &[(String, String)],
    artist_name: &str,
    album_title: Option<&str>,
) -> Option<String> {
    candidates
        .iter()
        .map(|(t, s)| (t, score_artist_candidate(t, s, artist_name, album_title)))
        .filter(|(_, score)| *score >= 80)
        .max_by_key(|(_, score)| *score)
        .map(|(t, _)| t.clone())
}

fn score_album_candidate(
    title: &str,
    snippet: &str,
    album_title: &str,
    artist_name: Option<&str>,
    year: Option<i64>,
) -> i32 {
    let title_lower = title.to_ascii_lowercase();
    if title_lower.contains("(disambiguation)") || looks_like_disambiguation_text(snippet) {
        return -1000;
    }

    let alb_norm = normalize_cmp(album_title);
    let base_title = title.split_once(" (").map(|(b, _)| b).unwrap_or(title);
    let base_norm = normalize_cmp(base_title);
    let qualifier = title
        .split_once(" (")
        .map(|(_, q)| q.trim_end_matches(')').to_ascii_lowercase());

    let mut score = 0i32;
    if base_norm == alb_norm {
        score += 100;
    } else if base_norm.contains(&alb_norm) && alb_norm.len() >= 4 {
        score += 30;
    } else {
        return -200;
    }

    let snippet_lower = snippet.to_ascii_lowercase();
    if let Some(ref qual) = qualifier {
        if qual.contains("album") || qual.contains("ep") || qual.contains("soundtrack") {
            score += 80;
        } else if qual.contains("song")
            || qual.contains("band")
            || qual.contains("film")
            || qual.contains("novel")
        {
            score -= 120;
        }
    }

    if snippet_lower.contains("studio album")
        || snippet_lower.contains("live album")
        || snippet_lower.contains("debut album")
        || snippet_lower.contains("album by")
        || snippet_lower.contains("soundtrack album")
        || snippet_lower.contains("extended play")
    {
        score += 55;
    } else if qualifier.is_none() {
        score -= 70;
    }

    if let Some(artist) = artist_name {
        let art_norm = normalize_cmp(artist);
        if art_norm.len() >= 2
            && (normalize_cmp(snippet).contains(&art_norm)
                || qualifier
                    .as_deref()
                    .is_some_and(|q| normalize_cmp(q).contains(&art_norm)))
        {
            score += 60;
        } else {
            score -= 60;
        }
    }

    if let Some(y) = year
        && snippet.contains(&y.to_string())
    {
        score += 20;
    }

    score
}

fn pick_best_album_title(
    candidates: &[(String, String)],
    album_title: &str,
    artist_name: Option<&str>,
    year: Option<i64>,
) -> Option<String> {
    candidates
        .iter()
        .map(|(t, s)| (t, score_album_candidate(t, s, album_title, artist_name, year)))
        .filter(|(_, score)| *score >= 95)
        .max_by_key(|(_, score)| *score)
        .map(|(t, _)| t.clone())
}

fn is_candidate_photo_filename(file_title: &str) -> bool {
    let lower = file_title.trim().to_ascii_lowercase();
    let has_photo_ext = lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".png")
        || lower.ends_with(".webp");
    if !has_photo_ext {
        return false;
    }

    const BLOCKED_PATTERNS: &[&str] = &[
        "commons-logo",
        "wikidata-logo",
        "wikiquote",
        "wikisource",
        "wiktionary",
        "wikinews",
        "wikibooks",
        "wiki_letter",
        "wikipedia-logo",
        "ambox",
        "padlock",
        "lock-",
        "question_book",
        "edit-clear",
        "folder_hexagonal",
        "flag_of_",
        "symbol_",
        "icon",
        "stub",
        "nuvola",
        "crystal_clear",
        "portal",
        "speaker",
        "loudspeaker",
        "treble_clef",
        "musical_note",
        "gnome-",
        "disambig",
        "merge",
        "split",
        "star_full",
        "star_empty",
        "star_half",
        "gold_record",
        "platinum_record",
        "silver_record",
        "signature",
        "autograph",
        "wordmark",
        "logo",
        "cscr-featured",
        "oojs_ui",
        "red_pog",
        "blue_pog",
        "increase2",
        "decrease2",
        "steady2",
    ];
    !BLOCKED_PATTERNS.iter().any(|pat| lower.contains(pat))
}

fn is_allowed_raster_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    (lower.starts_with("https://upload.wikimedia.org/")
        || lower.starts_with("https://commons.wikimedia.org/"))
        && !lower.ends_with(".svg")
        && !lower.ends_with(".svg.png")
}

fn strip_html_inline(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => {
                in_tag = false;
                out.push(' ');
            }
            _ if in_tag => {}
            '\r' | '\n' | '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'");
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct MockHttp {
        responses: RefCell<Vec<Result<Value, ApiError>>>,
        urls: RefCell<Vec<String>>,
    }

    impl MockHttp {
        fn new(responses: Vec<Result<Value, ApiError>>) -> Self {
            Self {
                responses: RefCell::new(responses),
                urls: RefCell::new(Vec::new()),
            }
        }
    }

    impl HttpTransport for MockHttp {
        fn get_json(&self, url: &str) -> Result<Value, ApiError> {
            self.urls.borrow_mut().push(url.to_string());
            let mut queue = self.responses.borrow_mut();
            if queue.is_empty() {
                Err(ApiError::Http {
                    message: "unexpected extra HTTP request in test".into(),
                })
            } else {
                queue.remove(0)
            }
        }
    }

    #[test]
    fn artist_disambiguation_prefers_band_over_city_or_monarch() {
        let candidates = vec![
            (
                "Queen".to_string(),
                "A queen is a female monarch ruling a kingdom.".to_string(),
            ),
            (
                "Queen (band)".to_string(),
                "Queen are a British rock band formed in London in 1970.".to_string(),
            ),
            (
                "Queen (disambiguation)".to_string(),
                "Queen may refer to: a monarch or a band.".to_string(),
            ),
        ];
        assert_eq!(
            pick_best_artist_title(&candidates, "Queen", Some("A Night at the Opera")),
            Some("Queen (band)".into())
        );

        let city_only = vec![(
            "Boston".to_string(),
            "Boston is the capital and most populous city of Massachusetts.".to_string(),
        )];
        assert_eq!(pick_best_artist_title(&city_only, "Boston", None), None);
    }

    #[test]
    fn album_disambiguation_prefers_album_matching_artist() {
        let candidates = vec![
            (
                "Toxicity".to_string(),
                "Toxicity is the degree to which a chemical substance can damage an organism."
                    .to_string(),
            ),
            (
                "Toxicity (album)".to_string(),
                "Toxicity is the second studio album by Armenian-American heavy metal band System of a Down, released in 2001.".to_string(),
            ),
            (
                "Toxicity (song)".to_string(),
                "Toxicity is a song by System of a Down.".to_string(),
            ),
        ];
        assert_eq!(
            pick_best_album_title(&candidates, "Toxicity", Some("System of a Down"), Some(2001)),
            Some("Toxicity (album)".into())
        );
    }

    #[test]
    fn filename_filter_keeps_photos_and_drops_icons_logos_and_svgs() {
        assert!(is_candidate_photo_filename("File:Miles_Davis_1955.jpg"));
        assert!(is_candidate_photo_filename("File:Band_Live_Stage.PNG"));
        assert!(!is_candidate_photo_filename("File:Commons-logo.svg"));
        assert!(!is_candidate_photo_filename("File:Flag_of_the_United_States.png"));
        assert!(!is_candidate_photo_filename("File:Band_wordmark_logo.png"));
        assert!(!is_candidate_photo_filename("File:Sample_audio.ogg"));
    }

    #[test]
    fn rate_limit_429_respects_retry_after_and_aborts_cleanly() {
        let mut headers = BTreeMap::new();
        headers.insert("retry-after".into(), "45".into());
        let err = parse_wiki_http_response(&HostHttpResponse {
            status: 429,
            headers,
            body: "<html>Too Many Requests</html>".into(),
            error: None,
        })
        .unwrap_err();
        assert_eq!(
            err,
            ApiError::RateLimited {
                retry_after_secs: 45,
                message: "Wikipedia is temporarily rate-limiting requests. Try again in about 45s."
                    .into(),
            }
        );

        let mock = MockHttp::new(vec![Err(err)]);
        let resp = handle_metadata_call(
            &json!({
                "op": "fetch_artist_info",
                "artist": { "name": "Miles Davis" },
                "settings": { "language": "en", "include_images": true }
            }),
            &mock,
        );
        assert_eq!(resp.get("found").and_then(Value::as_bool), Some(false));
        assert_eq!(resp.get("rate_limited").and_then(Value::as_bool), Some(true));
        assert_eq!(resp.get("retry_after_secs").and_then(Value::as_u64), Some(45));
        assert_eq!(
            mock.urls.borrow().len(),
            1,
            "must stop issuing further requests immediately on HTTP 429"
        );
    }

    #[test]
    fn fetch_artist_info_returns_gallery_and_summary_and_skips_lyrics() {
        let mock = MockHttp::new(vec![
            Ok(json!({
                "query": {
                    "search": [
                        {
                            "title": "Miles Davis",
                            "snippet": "Miles Dewey Davis III was an American jazz trumpeter, bandleader, and composer."
                        }
                    ]
                }
            })),
            Ok(json!({
                "query": {
                    "pages": [{
                        "title": "Miles Davis",
                        "fullurl": "https://en.wikipedia.org/wiki/Miles_Davis",
                        "extract": "Miles Dewey Davis III was an American jazz trumpeter and bandleader.",
                        "pageimage": "Miles_Davis_by_Palumbo.jpg",
                        "images": [
                            { "title": "File:Commons-logo.svg" },
                            { "title": "File:Miles_Davis_by_Palumbo.jpg" },
                            { "title": "File:Miles_Davis_Live_1984.jpg" }
                        ]
                    }]
                }
            })),
            Ok(json!({
                "query": {
                    "pages": [
                        {
                            "title": "File:Miles Davis Live 1984.jpg",
                            "imageinfo": [{
                                "thumburl": "https://upload.wikimedia.org/wikipedia/commons/thumb/a/a1/Miles_Davis_Live_1984.jpg/1200px-Miles_Davis_Live_1984.jpg",
                                "thumbwidth": 1200,
                                "thumbheight": 800,
                                "mime": "image/jpeg",
                                "descriptionurl": "https://commons.wikimedia.org/wiki/File:Miles_Davis_Live_1984.jpg",
                                "extmetadata": {
                                    "ImageDescription": { "value": "<b>Miles Davis</b> performing in 1984" },
                                    "Artist": { "value": "<a href='x'>Jane Photographer</a>" },
                                    "LicenseShortName": { "value": "CC BY-SA 3.0" }
                                }
                            }]
                        },
                        {
                            "title": "File:Miles Davis by Palumbo.jpg",
                            "imageinfo": [{
                                "thumburl": "https://upload.wikimedia.org/wikipedia/commons/thumb/b/b2/Miles_Davis_by_Palumbo.jpg/1200px-Miles_Davis_by_Palumbo.jpg",
                                "thumbwidth": 900,
                                "thumbheight": 1100,
                                "mime": "image/jpeg",
                                "descriptionurl": "https://commons.wikimedia.org/wiki/File:Miles_Davis_by_Palumbo.jpg",
                                "extmetadata": {
                                    "ImageDescription": { "value": "Miles Davis in 1955" },
                                    "Artist": { "value": "Tom Palumbo" },
                                    "LicenseShortName": { "value": "CC BY-SA 2.0" }
                                }
                            }]
                        }
                    ]
                }
            })),
        ]);

        let lyr = handle_metadata_call(&json!({ "op": "fetch_lyrics" }), &mock);
        assert_eq!(lyr.get("unsupported").and_then(Value::as_bool), Some(true));

        let resp = handle_metadata_call(
            &json!({
                "op": "fetch_artist_info",
                "artist": { "name": "Miles Davis", "album_title": "Kind of Blue" },
                "settings": { "language": "en", "include_images": true, "include_article": true, "max_images": 4 }
            }),
            &mock,
        );
        assert_eq!(resp.get("found").and_then(Value::as_bool), Some(true));
        let images = resp.get("images").and_then(Value::as_array).unwrap();
        assert_eq!(images.len(), 2);
        // Lead pageimage must be ordered first
        assert_eq!(
            images[0].get("caption").and_then(Value::as_str),
            Some("Miles Davis in 1955")
        );
        assert_eq!(
            images[1].get("caption").and_then(Value::as_str),
            Some("Miles Davis performing in 1984")
        );
        assert_eq!(
            images[1].get("attribution").and_then(Value::as_str),
            Some("Jane Photographer")
        );
        let sections = resp.get("sections").and_then(Value::as_array).unwrap();
        assert_eq!(sections.len(), 1);
        assert_eq!(
            sections[0].get("title").and_then(Value::as_str),
            Some("Miles Davis (Wikipedia)")
        );
    }
}
