//! Security firewall for sandboxed plugins:
//! - Strict URL allowlist & SSRF protection for `resonance.http_request` and stream URLs
//! - Schema-driven setting validation, numeric clamping, and secret preservation

use resonance_core::{
    PluginPermissions, PluginSettingKind, PluginSettingSchema, ResonanceError, Result,
};
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use url::Url;

fn normalize_host(host: &str) -> String {
    host.trim()
        .trim_matches(|c| c == '[' || c == ']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

fn is_cloud_metadata_host(host_lower: &str) -> bool {
    host_lower == "169.254.169.254"
        || host_lower == "100.100.100.200"
        || host_lower == "metadata.google.internal"
        || host_lower.ends_with(".metadata.google.internal")
        || host_lower == "metadata.goog"
        || host_lower.ends_with(".metadata.goog")
        || host_lower == "metadata"
}

/// Validate an outbound URL requested by a sandboxed plugin against its declared permissions.
///
/// Security invariants:
/// - Only `http` and `https` schemes are permitted.
/// - Cloud metadata endpoints (`169.254.169.254`, `metadata.google.internal`, `metadata.goog`) are always blocked.
/// - Loopback, link-local, and RFC1918 private LAN addresses are blocked unless
///   `permissions.allow_lan == true`.
/// - External internet hosts must match `permissions.allowed_hosts` (exact host or `*.domain.tld`).
pub fn validate_outbound_url(raw_url: &str, permissions: &PluginPermissions) -> Result<Url> {
    let url = Url::parse(raw_url)
        .map_err(|e| ResonanceError::Plugin(format!("invalid URL '{raw_url}': {e}")))?;

    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(ResonanceError::Plugin(format!(
                "blocked URL scheme '{other}': plugins may only use http/https"
            )));
        }
    }

    let host = url
        .host_str()
        .ok_or_else(|| ResonanceError::Plugin("URL missing host".into()))?;
    let host_lower = normalize_host(host);
    if host_lower.is_empty() {
        return Err(ResonanceError::Plugin("URL missing host".into()));
    }

    // Always block cloud metadata hosts regardless of permissions
    if is_cloud_metadata_host(&host_lower) {
        return Err(ResonanceError::Plugin(format!(
            "SSRF protection blocked metadata host '{host}'"
        )));
    }

    // Check IP literal targets
    if let Ok(ip) = host_lower.parse::<IpAddr>() {
        if is_cloud_metadata_ip(ip) {
            return Err(ResonanceError::Plugin(format!(
                "SSRF protection blocked metadata IP '{ip}'"
            )));
        }
        if is_private_or_loopback_ip(ip) {
            if permissions.allow_lan {
                return Ok(url);
            }
            return Err(ResonanceError::Plugin(format!(
                "network access to private/loopback IP '{ip}' denied (plugin does not declare allow_lan = true)"
            )));
        }
        // Public IP literal must still match allowed_hosts explicitly
        if host_matches_allowlist(&host_lower, &permissions.allowed_hosts) {
            return Ok(url);
        }
        return Err(ResonanceError::Plugin(format!(
            "network access to IP '{ip}' denied (not listed in manifest permissions.allowed_hosts)"
        )));
    }

    // Block localhost / .local unless allow_lan is explicitly declared
    if host_lower == "localhost" || host_lower.ends_with(".localhost") || host_lower.ends_with(".local") {
        if permissions.allow_lan {
            return Ok(url);
        }
        return Err(ResonanceError::Plugin(format!(
            "network access to local host '{host}' denied (plugin does not declare allow_lan = true)"
        )));
    }

    if host_matches_allowlist(&host_lower, &permissions.allowed_hosts) {
        return Ok(url);
    }

    Err(ResonanceError::Plugin(format!(
        "network access to host '{host}' denied: not permitted by manifest permissions.allowed_hosts"
    )))
}

/// Compute effective network permissions for a plugin invocation by appending the exact hostname
/// of any user-configured `server_url`, `instance_url`, `base_url`, or `url` setting (e.g. a
/// self-hosted HTTPS Jellyfin/Emby/Plex/Subsonic server or Mastodon instance) while keeping cloud
/// metadata endpoints unconditionally blocked.
pub fn effective_permissions_with_settings(
    base: &PluginPermissions,
    settings: &Map<String, Value>,
) -> PluginPermissions {
    let mut perms = base.clone();
    for key in ["server_url", "instance_url", "base_url", "url"] {
        if let Some(raw) = settings.get(key).and_then(Value::as_str)
            && let Ok(url) = Url::parse(raw.trim())
            && matches!(url.scheme(), "http" | "https")
            && let Some(host) = url.host_str()
        {
            let host_lower = normalize_host(host);
            let is_metadata = is_cloud_metadata_host(&host_lower)
                || host_lower
                    .parse::<IpAddr>()
                    .is_ok_and(is_cloud_metadata_ip);
            if !host_lower.is_empty()
                && !is_metadata
                && !perms
                    .allowed_hosts
                    .iter()
                    .any(|h| normalize_host(h) == host_lower)
            {
                perms.allowed_hosts.push(host_lower);
            }
        }
    }
    perms
}

/// Returns `true` only when a plugin's settings explicitly disable HTTPS certificate
/// verification (`verify_tls == false`) AND the target URL is an HTTPS endpoint targeting
/// either the plugin's configured `server_url` host or a private/LAN host (never arbitrary
/// public third-party cloud domains such as `plex.tv`).
///
/// By default (when `verify_tls` is `true` or absent), every HTTPS connection strictly
/// verifies server certificates against trusted CAs.
pub fn should_bypass_tls_verify_for_url(raw_url: &str, settings: &Map<String, Value>) -> bool {
    if !matches!(settings.get("verify_tls"), Some(Value::Bool(false))) {
        return false;
    }
    let Ok(url) = Url::parse(raw_url.trim()) else {
        return false;
    };
    if url.scheme() != "https" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host_lower = normalize_host(host);
    if host_lower.is_empty() || host_lower == "plex.tv" || host_lower.ends_with(".plex.tv") {
        return false;
    }
    if let Ok(ip) = host_lower.parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v4) => {
                v4.is_private() || v4.is_loopback() || v4.is_link_local()
            }
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local()
            }
        };
    }
    if host_lower == "localhost"
        || host_lower.ends_with(".local")
        || host_lower.ends_with(".lan")
        || host_lower.ends_with(".home.arpa")
        || host_lower.ends_with(".internal")
        || !host_lower.contains('.')
    {
        return true;
    }
    for key in ["server_url", "instance_url", "base_url", "url"] {
        if let Some(cfg_url) = settings.get(key).and_then(|v| v.as_str())
            && let Ok(parsed) = Url::parse(cfg_url.trim())
            && let Some(cfg_host) = parsed.host_str()
        {
            let cfg_lower = normalize_host(cfg_host);
            if cfg_lower == host_lower {
                return true;
            }
        }
    }
    false
}

fn host_matches_allowlist(host_lower: &str, allowed_hosts: &[String]) -> bool {
    for pattern in allowed_hosts {
        let pat = pattern.trim().trim_end_matches('.').to_ascii_lowercase();
        if pat.is_empty() {
            continue;
        }
        if let Some(suffix) = pat.strip_prefix("*.") {
            // `*.qobuz.com` matches `api.qobuz.com` and `a.b.qobuz.com`, not `evilqobuz.com`
            if host_lower.ends_with(&format!(".{suffix}")) && host_lower.len() > suffix.len() + 1 {
                return true;
            }
        } else if host_lower == pat {
            return true;
        }
    }
    false
}

fn canonicalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    }
}

pub fn is_cloud_metadata_ip(ip: IpAddr) -> bool {
    match canonicalize_ip(ip) {
        IpAddr::V4(v4) => {
            v4 == Ipv4Addr::new(169, 254, 169, 254) || v4 == Ipv4Addr::new(100, 100, 100, 200)
        }
        IpAddr::V6(v6) => v6 == Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254),
    }
}

pub fn is_private_or_loopback_ip(ip: IpAddr) -> bool {
    match canonicalize_ip(ip) {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                // Carrier-grade NAT 100.64.0.0/10
                || (v4.octets()[0] == 100 && (v4.octets()[1] & 0b1100_0000) == 64)
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_ipv6_unique_local(v6)
                || is_ipv6_link_local(v6)
        }
    }
}

fn is_ipv6_unique_local(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xfe00) == 0xfc00
}

fn is_ipv6_link_local(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xffc0) == 0xfe80
}

/// Validate a resolved peer IP address against the SSRF/LAN firewall policy.
pub fn validate_resolved_ip(ip: IpAddr, allow_lan: bool) -> Result<()> {
    let ip = canonicalize_ip(ip);
    if is_cloud_metadata_ip(ip) {
        return Err(ResonanceError::Plugin(format!(
            "SSRF protection blocked resolved metadata IP '{ip}'"
        )));
    }
    if is_private_or_loopback_ip(ip) && !allow_lan {
        return Err(ResonanceError::Plugin(format!(
            "SSRF protection blocked resolved private/loopback IP '{ip}' (allow_lan = false)"
        )));
    }
    Ok(())
}

/// Resolve `host:port` and verify every returned IP address against `permissions` before connecting,
/// preventing DNS rebinding and hostname-to-internal-IP SSRF.
pub async fn resolve_and_validate_host(
    host: &str,
    port: u16,
    permissions: &PluginPermissions,
) -> Result<Vec<std::net::SocketAddr>> {
    let trimmed = host.trim().trim_matches(|c| c == '[' || c == ']');
    let addrs: Vec<std::net::SocketAddr> = if let Ok(ip) = trimmed.parse::<IpAddr>() {
        vec![std::net::SocketAddr::new(ip, port)]
    } else {
        tokio::net::lookup_host((trimmed, port))
            .await
            .map_err(|e| ResonanceError::Network(format!("DNS lookup failed for '{trimmed}': {e}")))?
            .collect()
    };

    if addrs.is_empty() {
        return Err(ResonanceError::Network(format!(
            "DNS lookup returned no addresses for '{trimmed}'"
        )));
    }

    for addr in &addrs {
        validate_resolved_ip(addr.ip(), permissions.allow_lan)?;
    }
    Ok(addrs)
}

/// Custom `reqwest` DNS resolver that validates every resolved IP address before `reqwest`
/// opens a socket, eliminating DNS-rebinding TOCTOU across all plugin HTTP requests.
#[derive(Debug, Clone)]
pub struct ValidatingDnsResolver {
    pub allow_lan: bool,
}

impl reqwest::dns::Resolve for ValidatingDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let allow_lan = self.allow_lan;
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?
                .collect();
            if addrs.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("DNS lookup returned no addresses for '{host}'"),
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            for addr in &addrs {
                if let Err(err) = validate_resolved_ip(addr.ip(), allow_lan) {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        err.to_string(),
                    )) as Box<dyn std::error::Error + Send + Sync>);
                }
            }
            let iter: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

/// Read an HTTP response body incrementally up to `max_bytes`, aborting early if exceeded
/// (safe against chunked responses that omit `Content-Length`).
pub async fn read_response_bytes_bounded(
    mut resp: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>> {
    if let Some(len) = resp.content_length()
        && len as usize > max_bytes
    {
        return Err(ResonanceError::Plugin(format!(
            "{label} exceeded {max_bytes} byte limit"
        )));
    }
    let cap = resp
        .content_length()
        .map(|l| (l as usize).min(max_bytes))
        .unwrap_or(0)
        .min(1024 * 1024);
    let mut buf = Vec::with_capacity(cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| ResonanceError::Network(format!("failed reading {label}: {e}")))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(ResonanceError::Plugin(format!(
                "{label} exceeded {max_bytes} byte limit"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Strip userinfo, query parameters, and fragments from a URL before logging or displaying it.
pub fn sanitize_url_for_log(raw_url: &str) -> String {
    match Url::parse(raw_url.trim()) {
        Ok(mut url) => {
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.set_query(None);
            url.set_fragment(None);
            url.to_string()
        }
        Err(_) => "<invalid-url>".to_string(),
    }
}

/// Validate incoming plugin settings against the manifest's `settings` schema,
/// clamping numeric bounds and preserving existing secrets when omitted/null.
pub fn validate_and_merge_settings(
    schema: &[PluginSettingSchema],
    existing: &Map<String, Value>,
    incoming: &Map<String, Value>,
) -> Result<(Map<String, Value>, HashSet<String>)> {
    let mut merged = existing.clone();
    let mut secret_keys = HashSet::new();

    for def in schema {
        if def.kind == PluginSettingKind::Secret {
            secret_keys.insert(def.key.clone());
        }
        let Some(raw_val) = incoming.get(&def.key) else {
            // Preserve existing or default
            if !merged.contains_key(&def.key)
                && !def.default.is_null()
                && def.kind != PluginSettingKind::Secret
            {
                merged.insert(def.key.clone(), def.default.clone());
            }
            continue;
        };

        match def.kind {
            PluginSettingKind::Number => {
                let mut n = raw_val.as_f64().ok_or_else(|| {
                    ResonanceError::InvalidArgument(format!(
                        "setting '{}' must be a number",
                        def.key
                    ))
                })?;
                if !n.is_finite() {
                    return Err(ResonanceError::InvalidArgument(format!(
                        "setting '{}' must be a finite number",
                        def.key
                    )));
                }
                if let Some(min) = def.min {
                    n = n.max(min);
                }
                if let Some(max) = def.max {
                    n = n.min(max);
                }
                merged.insert(def.key.clone(), Value::from(n));
            }
            PluginSettingKind::Boolean => {
                let b = raw_val.as_bool().ok_or_else(|| {
                    ResonanceError::InvalidArgument(format!(
                        "setting '{}' must be a boolean",
                        def.key
                    ))
                })?;
                merged.insert(def.key.clone(), Value::Bool(b));
            }
            PluginSettingKind::String => {
                let s = raw_val.as_str().ok_or_else(|| {
                    ResonanceError::InvalidArgument(format!(
                        "setting '{}' must be a string",
                        def.key
                    ))
                })?;
                if s.len() > 8192 {
                    return Err(ResonanceError::InvalidArgument(format!(
                        "setting '{}' exceeds maximum string length",
                        def.key
                    )));
                }
                merged.insert(def.key.clone(), Value::String(s.to_string()));
            }
            PluginSettingKind::Select => {
                let s = raw_val.as_str().ok_or_else(|| {
                    ResonanceError::InvalidArgument(format!(
                        "setting '{}' must be a string option",
                        def.key
                    ))
                })?;
                if !def.options.is_empty() && !def.options.iter().any(|o| o.value == s) {
                    return Err(ResonanceError::InvalidArgument(format!(
                        "setting '{}' value '{}' is not one of the allowed options",
                        def.key, s
                    )));
                }
                merged.insert(def.key.clone(), Value::String(s.to_string()));
            }
            PluginSettingKind::Secret => {
                // Null or omitted keeps existing secret untouched; empty string clears it
                if raw_val.is_null() {
                    continue;
                }
                let s = raw_val.as_str().ok_or_else(|| {
                    ResonanceError::InvalidArgument(format!(
                        "secret setting '{}' must be a string",
                        def.key
                    ))
                })?;
                if s.len() > 8192 {
                    return Err(ResonanceError::InvalidArgument(format!(
                        "secret setting '{}' exceeds maximum length",
                        def.key
                    )));
                }
                merged.insert(def.key.clone(), Value::String(s.to_string()));
            }
            PluginSettingKind::File => {
                // Stores optional display filename for an uploaded binary blob; binary data is uploaded
                // via the dedicated blob endpoint.
                if raw_val.is_null() {
                    continue;
                }
                let s = raw_val.as_str().ok_or_else(|| {
                    ResonanceError::InvalidArgument(format!(
                        "file setting '{}' must be a filename string",
                        def.key
                    ))
                })?;
                if s.len() > 512 {
                    return Err(ResonanceError::InvalidArgument(format!(
                        "file setting '{}' filename is too long",
                        def.key
                    )));
                }
                merged.insert(def.key.clone(), Value::String(s.to_string()));
            }
        }
    }

    // Reject unknown setting keys not declared in schema
    let declared: HashSet<&str> = schema.iter().map(|s| s.key.as_str()).collect();
    for k in incoming.keys() {
        if !declared.contains(k.as_str()) {
            return Err(ResonanceError::InvalidArgument(format!(
                "unknown plugin setting key '{k}'"
            )));
        }
    }

    Ok((merged, secret_keys))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ssrf_and_allowlist_firewall() {
        let offline = PluginPermissions::default();
        assert!(validate_outbound_url("https://api.qobuz.com/v1", &offline).is_err());
        assert!(validate_outbound_url("http://127.0.0.1:8765/api/v1/health", &offline).is_err());
        assert!(validate_outbound_url("http://localhost:8765/api/v1/health", &offline).is_err());
        assert!(validate_outbound_url("http://169.254.169.254/latest/meta-data/", &offline).is_err());
        assert!(validate_outbound_url("file:///etc/passwd", &offline).is_err());

        let qobuz_perms = PluginPermissions {
            allowed_hosts: vec!["api.qobuz.com".into(), "*.streaming.qobuz.com".into()],
            allow_lan: false,
            kv_storage: true,
        };
        assert!(validate_outbound_url("https://api.qobuz.com/api.json/0.2/", &qobuz_perms).is_ok());
        assert!(validate_outbound_url("https://eu.streaming.qobuz.com/track.flac", &qobuz_perms).is_ok());
        assert!(validate_outbound_url("https://evilqobuz.com/steal", &qobuz_perms).is_err());
        assert!(validate_outbound_url("http://127.0.0.1:8765/api/v1/plugins", &qobuz_perms).is_err());
        assert!(validate_outbound_url("http://192.168.1.5/admin", &qobuz_perms).is_err());

        let lan_perms = PluginPermissions {
            allowed_hosts: vec![],
            allow_lan: true,
            kv_storage: false,
        };
        assert!(validate_outbound_url("http://192.168.1.42:8080/play", &lan_perms).is_ok());
        assert!(validate_outbound_url("http://127.0.0.1:9999/test", &lan_perms).is_ok());
        // Cloud metadata STILL blocked even with allow_lan
        assert!(validate_outbound_url("http://169.254.169.254/latest/meta-data/", &lan_perms).is_err());
        // External internet STILL blocked when not in allowed_hosts
        assert!(validate_outbound_url("https://example.com/exfil", &lan_perms).is_err());
    }

    #[test]
    fn test_effective_permissions_allows_configured_server_url_but_blocks_metadata() {
        let base = PluginPermissions {
            allowed_hosts: vec![],
            allow_lan: true,
            kv_storage: true,
        };
        let mut settings = Map::new();
        settings.insert(
            "server_url".into(),
            Value::String("https://music.myhome.example:8920/jellyfin".into()),
        );
        let eff = effective_permissions_with_settings(&base, &settings);
        assert!(
            validate_outbound_url("https://music.myhome.example:8920/Audio/1/stream?static=true", &eff)
                .is_ok()
        );
        // Unrelated external hosts remain blocked
        assert!(validate_outbound_url("https://evil.example/steal", &eff).is_err());
        // Cloud metadata endpoints remain blocked even if configured as server_url
        let mut meta_settings = Map::new();
        meta_settings.insert(
            "server_url".into(),
            Value::String("http://169.254.169.254/latest".into()),
        );
        let eff_meta = effective_permissions_with_settings(&base, &meta_settings);
        assert!(
            validate_outbound_url("http://169.254.169.254/latest/meta-data/", &eff_meta).is_err()
        );

        let mut gcp_meta = Map::new();
        gcp_meta.insert(
            "server_url".into(),
            Value::String("http://metadata.google.internal".into()),
        );
        let eff_gcp = effective_permissions_with_settings(&base, &gcp_meta);
        assert!(
            validate_outbound_url("http://metadata.google.internal/computeMetadata/v1/", &eff_gcp)
                .is_err()
        );
    }

    #[test]
    fn test_tls_verification_defaults_strict_and_protects_cloud_auth() {
        let empty = Map::new();
        assert!(!should_bypass_tls_verify_for_url(
            "https://192.168.1.50:4533/rest/ping",
            &empty
        ));

        let mut strict = Map::new();
        strict.insert("verify_tls".into(), Value::Bool(true));
        assert!(!should_bypass_tls_verify_for_url(
            "https://192.168.1.50:4533/rest/ping",
            &strict
        ));

        let mut allow_self_signed = Map::new();
        allow_self_signed.insert("verify_tls".into(), Value::Bool(false));
        assert!(should_bypass_tls_verify_for_url(
            "https://192.168.1.50:4533/rest/ping",
            &allow_self_signed
        ));
        assert!(should_bypass_tls_verify_for_url(
            "https://music.myhome.lan:8096/System/Info",
            &allow_self_signed
        ));
        assert!(!should_bypass_tls_verify_for_url(
            "http://192.168.1.50:4533/rest/ping",
            &allow_self_signed
        ));
        // Official Plex cloud sign-in always verifies CA certificates
        assert!(!should_bypass_tls_verify_for_url(
            "https://plex.tv/api/v2/pins",
            &allow_self_signed
        ));
        assert!(!should_bypass_tls_verify_for_url(
            "https://clients.plex.tv/api/v2/resources",
            &allow_self_signed
        ));
        // Unconfigured arbitrary public domains still require valid CA certificates
        assert!(!should_bypass_tls_verify_for_url(
            "https://api.example.com/v1/test",
            &allow_self_signed
        ));
        // A user-configured public server_url host can opt in to self-signed certs
        let mut with_custom_host = allow_self_signed.clone();
        with_custom_host.insert(
            "server_url".into(),
            Value::String("https://music.example.org:8096".into()),
        );
        assert!(should_bypass_tls_verify_for_url(
            "https://music.example.org:8096/System/Info",
            &with_custom_host
        ));
        assert!(!should_bypass_tls_verify_for_url(
            "https://other.example.org/System/Info",
            &with_custom_host
        ));
    }

    #[test]
    fn test_ipv4_mapped_ipv6_metadata_and_url_sanitization() {
        let lan = PluginPermissions {
            allow_lan: true,
            allowed_hosts: vec![],
            kv_storage: false,
        };
        let public = PluginPermissions {
            allow_lan: false,
            allowed_hosts: vec![],
            kv_storage: false,
        };

        assert!(validate_outbound_url("http://[::ffff:169.254.169.254]/latest", &lan).is_err());
        assert!(validate_outbound_url("http://[fd00:ec2::254]/latest", &lan).is_err());
        assert!(validate_outbound_url("http://100.100.100.200/latest", &lan).is_err());
        assert!(validate_outbound_url("http://[::ffff:127.0.0.1]:8765/", &public).is_err());
        assert!(validate_outbound_url("http://[::ffff:10.0.0.1]:8096/", &public).is_err());

        let mut meta_v6 = Map::new();
        meta_v6.insert(
            "server_url".into(),
            Value::String("http://[::ffff:169.254.169.254]/latest".into()),
        );
        let eff = effective_permissions_with_settings(&lan, &meta_v6);
        assert!(validate_outbound_url("http://[::ffff:169.254.169.254]/latest", &eff).is_err());

        assert_eq!(
            sanitize_url_for_log("https://user:secret@nas.local:4533/rest/stream?p=tok&s=salt#frag"),
            "https://nas.local:4533/rest/stream"
        );
    }

    #[test]
    fn test_trailing_dot_fqdn_and_metadata_goog_blocked() {
        let lan = PluginPermissions {
            allow_lan: true,
            allowed_hosts: vec!["api.example.com".into()],
            kv_storage: false,
        };
        for blocked in [
            "http://metadata.goog/computeMetadata/v1/",
            "http://sub.metadata.goog/v1/",
            "http://metadata.google.internal./computeMetadata/v1/",
            "http://metadata./",
            "http://169.254.169.254./latest",
        ] {
            assert!(
                validate_outbound_url(blocked, &lan).is_err(),
                "expected metadata URL '{blocked}' to be blocked"
            );
        }

        // Trailing-dot allowlisted domain normalizes cleanly to api.example.com
        assert!(validate_outbound_url("https://api.example.com./v1/info", &lan).is_ok());

        // Self-signed TLS bypass must not activate on plex.tv. with trailing dot
        let mut insecure = Map::new();
        insecure.insert("verify_tls".into(), Value::Bool(false));
        assert!(!should_bypass_tls_verify_for_url(
            "https://plex.tv./api/v2/pins",
            &insecure
        ));
    }

    #[test]
    fn test_effective_permissions_auto_allowlists_all_documented_url_keys() {
        let base = PluginPermissions {
            allow_lan: false,
            allowed_hosts: vec![],
            kv_storage: false,
        };
        let mut settings = Map::new();
        settings.insert("server_url".into(), Value::String("https://navidrome.example.org".into()));
        settings.insert("instance_url".into(), Value::String("https://mastodon.example.net".into()));
        settings.insert("base_url".into(), Value::String("https://api.example.io/v1".into()));
        settings.insert("url".into(), Value::String("https://media.example.dev".into()));

        let eff = effective_permissions_with_settings(&base, &settings);
        for allowed in [
            "https://navidrome.example.org/rest/ping",
            "https://mastodon.example.net/api/v1/timelines/tag/music",
            "https://api.example.io/v1/tracks",
            "https://media.example.dev/stream",
        ] {
            assert!(
                validate_outbound_url(allowed, &eff).is_ok(),
                "expected configured URL host '{allowed}' to be auto-allowlisted"
            );
        }
        assert!(validate_outbound_url("https://unconfigured.example.com/", &eff).is_err());

        // Cloud metadata endpoints must never be allowlisted via any URL setting key
        let mut meta = Map::new();
        meta.insert("instance_url".into(), Value::String("http://169.254.169.254/latest".into()));
        meta.insert("base_url".into(), Value::String("http://metadata.google.internal/".into()));
        let eff_meta = effective_permissions_with_settings(&base, &meta);
        assert!(validate_outbound_url("http://169.254.169.254/latest", &eff_meta).is_err());
        assert!(validate_outbound_url("http://metadata.google.internal/", &eff_meta).is_err());
    }
}

