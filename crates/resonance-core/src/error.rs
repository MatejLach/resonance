use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Standard JSON error payload returned by Resonance REST API v1 endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorResponse {
    /// Stable machine-readable snake_case error code (e.g. `bit_perfect_blocked`, `not_found`).
    pub code: String,
    /// Human-readable diagnostic message.
    pub error: String,
}

impl ErrorResponse {
    pub fn new(code: impl Into<String>, error: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            error: error.into(),
        }
    }
}

/// Unified error type across the Resonance server, audio engine, and protocols.
#[derive(Debug, Error)]
pub enum ResonanceError {
    #[error("bit-perfect playback blocked: {0}")]
    BitPerfectBlocked(String),

    #[error("unsupported audio format: {0}")]
    UnsupportedFormat(String),

    #[error("hardware audio error: {0}")]
    AudioHardware(String),

    #[error("audio decode error: {0}")]
    Decode(String),

    #[error("device not found: {0}")]
    DeviceNotFound(String),

    #[error("zone not found: {0}")]
    ZoneNotFound(String),

    #[error("track not found: {0}")]
    TrackNotFound(String),

    #[error("album not found: {0}")]
    AlbumNotFound(String),

    #[error("artist not found: {0}")]
    ArtistNotFound(String),

    #[error("playlist not found: {0}")]
    PlaylistNotFound(String),

    #[error("protocol error ({protocol}): {message}")]
    Protocol { protocol: String, message: String },

    #[error("network error: {0}")]
    Network(String),

    #[error("database error: {0}")]
    Database(String),

    #[error("configuration error: {0}")]
    Config(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    #[error("plugin not found: {0}")]
    PluginNotFound(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("plugin error: {0}")]
    Plugin(String),
}

impl ResonanceError {
    /// Stable machine-readable error code exposed in REST API v1 `ErrorResponse.code`.
    pub fn api_error_code(&self) -> &'static str {
        match self {
            Self::BitPerfectBlocked(_) => "bit_perfect_blocked",
            Self::UnsupportedFormat(_) => "unsupported_format",
            Self::AudioHardware(_) => "audio_hardware_error",
            Self::Decode(_) => "audio_decode_error",
            Self::DeviceNotFound(_) => "device_not_found",
            Self::ZoneNotFound(_) => "zone_not_found",
            Self::TrackNotFound(_) => "track_not_found",
            Self::AlbumNotFound(_) => "album_not_found",
            Self::ArtistNotFound(_) => "artist_not_found",
            Self::PlaylistNotFound(_) => "playlist_not_found",
            Self::PluginNotFound(_) => "plugin_not_found",
            Self::NotFound(_) => "not_found",
            Self::Protocol { .. } => "protocol_error",
            Self::Network(_) => "network_error",
            Self::Database(_) => "database_error",
            Self::Config(_) => "config_error",
            Self::Io(_) => "io_error",
            Self::InvalidArgument(_) => "invalid_argument",
            Self::Plugin(_) => "plugin_error",
        }
    }
}

pub type Result<T> = std::result::Result<T, ResonanceError>;

/// Sanitize backend, network, SOAP/XML, HTML, or JSON error payloads into a concise,
/// human-readable message suitable for end-user GUI banners and CLI output.
pub fn sanitize_user_error(raw: &str) -> String {
    let mut text = raw
        .chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                ' '
            } else {
                c
            }
        })
        .collect::<String>()
        .trim()
        .to_string();

    // Unwrap nested JSON error envelopes even when wrapped with HTTP status prefixes or trailing notes.
    for _ in 0..3 {
        if let Some(json_start) = text.find('{')
            && let Some(Ok(val)) = serde_json::Deserializer::from_str(&text[json_start..])
                .into_iter::<serde_json::Value>()
                .next()
            && let Some(inner) = val
                .get("error")
                .or_else(|| val.get("message"))
                .or_else(|| val.get("detail"))
                .or_else(|| val.get("title"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            text = inner.to_string();
            continue;
        }
        break;
    }

    loop {
        let before = text.clone();
        for prefix in [
            "network error:",
            "protocol error (UPnP/SOAP):",
            "protocol error (OpenHome):",
            "protocol error (UPnP):",
            "plugin error:",
            "database error:",
            "invalid argument:",
            "HTTP 500 Internal Server Error:",
            "HTTP 502 Bad Gateway:",
            "HTTP 503 Service Unavailable:",
        ] {
            if let Some(rest) = text.strip_prefix(prefix) {
                text = rest.trim().to_string();
            }
        }
        if text == before {
            break;
        }
    }

    let lower_markup = text.to_ascii_lowercase();
    if lower_markup.contains("<?xml")
        || lower_markup.contains("<s:envelope")
        || lower_markup.contains("<soap:envelope")
        || lower_markup.contains("<soap-env:envelope")
        || lower_markup.contains("<upnperror")
        || lower_markup.contains("<subsonic-response")
        || lower_markup.contains("<error>")
        || lower_markup.contains("<error ")
    {
        let is_soap_or_upnp = lower_markup.contains("<s:envelope")
            || lower_markup.contains("<soap:envelope")
            || lower_markup.contains("<soap-env:envelope")
            || lower_markup.contains("<upnperror");
        let code = extract_xml_tag_value_ci(&text, "errorCode")
            .or_else(|| extract_xml_attr_value_ci(&text, "error", "code"));
        let desc = extract_xml_tag_value_ci(&text, "errorDescription")
            .or_else(|| extract_xml_tag_value_ci(&text, "faultstring"))
            .or_else(|| extract_xml_tag_value_ci(&text, "message"))
            .or_else(|| extract_xml_attr_value_ci(&text, "error", "message"))
            .or_else(|| extract_xml_tag_value_ci(&text, "error"));
        let prefix = text
            .split('<')
            .next()
            .unwrap_or("")
            .trim()
            .trim_end_matches(':')
            .to_string();
        text = match (code, desc) {
            (Some(c), Some(d)) if !prefix.is_empty() => format!("{prefix} ({c}: {d})"),
            (Some(c), Some(d)) if is_soap_or_upnp => format!("Playback device error ({c}: {d})"),
            (Some(_), Some(d)) => d,
            (None, Some(d)) if !prefix.is_empty() => format!("{prefix}: {d}"),
            (None, Some(d)) => d,
            _ if !prefix.is_empty() => prefix,
            _ if is_soap_or_upnp => "The playback device rejected the command.".to_string(),
            _ => "The server returned an unexpected response.".to_string(),
        };
    } else if lower_markup.contains("<!doctype")
        || lower_markup.contains("<html")
        || lower_markup.contains("<head")
        || lower_markup.contains("<body")
    {
        text = "The server returned an unexpected response.".to_string();
    }

    let lower = text.to_ascii_lowercase();
    if lower.contains("(501:") || (lower.contains("501") && lower.contains("action failed")) {
        return "The playback device couldn't run that command (it may be busy or switching inputs). Please try again.".into();
    }
    if lower.contains("(701:") || lower.contains("transition not available") {
        return "The playback device isn't ready for that action right now. Please try again.".into();
    }
    if lower.contains("(716:") || lower.contains("resource not found") {
        return "The playback device could not reach the audio stream. Check that your server is reachable on the local network.".into();
    }
    if lower.contains("connection refused") {
        return "Could not connect to the target device or server (connection refused).".into();
    }
    if lower.contains("timed out") || lower.contains("timeout") {
        return "The device or server took too long to respond. Please try again.".into();
    }

    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return "An unexpected error occurred.".into();
    }
    const MAX_LEN: usize = 220;
    if collapsed.chars().count() > MAX_LEN {
        let truncated: String = collapsed.chars().take(MAX_LEN - 1).collect();
        format!("{}…", truncated.trim_end())
    } else {
        collapsed
    }
}

fn extract_xml_tag_value_ci(xml: &str, tag: &str) -> Option<String> {
    let target = tag.to_ascii_lowercase();
    let bytes = xml.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let lt = xml[pos..].find('<')? + pos;
        let gt = xml[lt..].find('>')? + lt;
        let raw_tag = xml[lt + 1..gt].trim();
        if raw_tag.starts_with('/') || raw_tag.starts_with('!') || raw_tag.starts_with('?') || raw_tag.ends_with('/') {
            pos = gt + 1;
            continue;
        }
        let name = raw_tag.split_whitespace().next().unwrap_or("");
        let local_name = name.rsplit(':').next().unwrap_or(name);
        if local_name.eq_ignore_ascii_case(&target) {
            let content_start = gt + 1;
            let mut scan = content_start;
            while scan < bytes.len() {
                let next_lt = xml[scan..].find('<')? + scan;
                let next_gt = xml[next_lt..].find('>')? + next_lt;
                let close_raw = xml[next_lt + 1..next_gt].trim();
                if let Some(rest) = close_raw.strip_prefix('/') {
                    let close_name = rest.trim();
                    let close_local = close_name.rsplit(':').next().unwrap_or(close_name);
                    if close_local.eq_ignore_ascii_case(&target) {
                        let val = xml.get(content_start..next_lt)?.trim();
                        if !val.is_empty() && !val.contains('<') {
                            return Some(val.to_string());
                        }
                        break;
                    }
                }
                scan = next_gt + 1;
            }
        }
        pos = gt + 1;
    }
    None
}

fn extract_xml_attr_value_ci(xml: &str, tag: &str, attr: &str) -> Option<String> {
    let target_tag = tag.to_ascii_lowercase();
    let target_attr = attr.to_ascii_lowercase();
    let mut pos = 0usize;
    while pos < xml.len() {
        let lt = xml[pos..].find('<')? + pos;
        let gt = xml[lt..].find('>')? + lt;
        let raw_tag = xml[lt + 1..gt].trim().trim_end_matches('/').trim();
        if raw_tag.starts_with('/') || raw_tag.starts_with('!') || raw_tag.starts_with('?') {
            pos = gt + 1;
            continue;
        }
        let mut parts = raw_tag.splitn(2, char::is_whitespace);
        let name = parts.next().unwrap_or("");
        let local_name = name.rsplit(':').next().unwrap_or(name);
        if local_name.eq_ignore_ascii_case(&target_tag)
            && let Some(attrs) = parts.next()
        {
            let lower_attrs = attrs.to_ascii_lowercase();
            for quote in ['"', '\''] {
                let needle = format!("{target_attr}={quote}");
                if let Some(idx) = lower_attrs.find(&needle) {
                    let val_start = idx + needle.len();
                    if let Some(end_rel) = attrs[val_start..].find(quote) {
                        let val = attrs[val_start..val_start + end_rel].trim();
                        if !val.is_empty() {
                            return Some(val.to_string());
                        }
                    }
                }
            }
        }
        pos = gt + 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_user_error_unwraps_json_trailing_text_and_case_insensitive_markup() {
        assert_eq!(
            sanitize_user_error(r#"HTTP 500: {"code":"plugin_error","error":"token expired"} (retry)"#),
            "token expired"
        );
        assert_eq!(
            sanitize_user_error("<!doctype HTML><HTML><BODY>502 Bad Gateway</BODY></HTML>"),
            "The server returned an unexpected response."
        );
        let soap = r#"<SOAP-ENV:Envelope><SOAP-ENV:Body><SOAP-ENV:Fault><faultstring>Device busy</faultstring></SOAP-ENV:Fault></SOAP-ENV:Body></SOAP-ENV:Envelope>"#;
        assert_eq!(sanitize_user_error(soap), "Device busy");
        assert_eq!(
            sanitize_user_error("bad\x00input\x1b[31mmsg"),
            "bad input [31mmsg"
        );
    }

    #[test]
    fn sanitize_user_error_handles_rfc7807_subsonic_xml_and_namespaced_faults() {
        assert_eq!(
            sanitize_user_error(r#"{"title":"Forbidden","detail":"Invalid API key provided"}"#),
            "Invalid API key provided"
        );
        assert_eq!(
            sanitize_user_error(r#"{"title":"Service Unavailable"}"#),
            "Service Unavailable"
        );
        let subsonic = r#"<?xml version="1.0" encoding="UTF-8"?><subsonic-response status="failed"><error code="40" message="Wrong username or password"/></subsonic-response>"#;
        assert_eq!(
            sanitize_user_error(subsonic),
            "Wrong username or password"
        );
        let ns_soap = r#"<s:Envelope><s:Body><s:Fault><s:faultstring>Renderer offline</s:faultstring><detail><UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode xmlns="urn:x">501</errorCode><errorDescription>Action Failed</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>"#;
        assert!(
            sanitize_user_error(ns_soap).contains("couldn't run that command"),
            "expected friendly 501 Action Failed mapping, got: {}",
            sanitize_user_error(ns_soap)
        );
    }
}

