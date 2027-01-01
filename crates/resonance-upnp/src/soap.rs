//! UPnP SOAP 1.1 transport client, XML helpers, and DIDL-Lite metadata generator.

use quick_xml::Reader;
use quick_xml::events::Event;
use reqwest::Client;
use resonance_core::{AudioCodec, ResonanceError, Result, Track};
use std::collections::HashMap;
use std::time::Duration;

/// Build an HTTP client tuned for LAN UPnP/OpenHome SOAP endpoints.
///
/// Embedded UPnP HTTP servers (such as `libupnp`/`libnpupnp` in `upmpdcli`, Linn, WiiM,
/// and AVR firmware) often close idle HTTP/1.1 keep-alive connections unexpectedly, causing
/// non-idempotent SOAP `POST` requests to fail mid-session. Disabling idle pooling forces
/// fresh TCP connections on the LAN.
pub fn build_soap_client() -> Client {
    Client::builder()
        .pool_max_idle_per_host(0)
        .connect_timeout(Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_else(|_| Client::new())
}

/// Send a UPnP/OpenHome SOAP 1.1 action to `control_url` with the default 8-second timeout
/// and return a map of response XML leaf tags.
pub async fn soap_action(
    client: &Client,
    control_url: &str,
    service_type: &str,
    action: &str,
    args: &[(&str, &str)],
) -> Result<HashMap<String, String>> {
    soap_action_with_timeout(
        client,
        control_url,
        service_type,
        action,
        args,
        Duration::from_secs(8),
    )
    .await
}

/// Send a UPnP/OpenHome SOAP 1.1 action with an explicit per-request timeout.
///
/// Retries once on a fresh TCP connection if the embedded UPnP server abruptly drops the
/// socket mid-request (broken pipe / connection reset / incomplete HTTP message).
pub async fn soap_action_with_timeout(
    client: &Client,
    control_url: &str,
    service_type: &str,
    action: &str,
    args: &[(&str, &str)],
    timeout: Duration,
) -> Result<HashMap<String, String>> {
    let mut args_xml = String::new();
    for (k, v) in args {
        args_xml.push('<');
        args_xml.push_str(k);
        args_xml.push('>');
        args_xml.push_str(&xml_escape(v));
        args_xml.push_str("</");
        args_xml.push_str(k);
        args_xml.push('>');
    }

    let envelope = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
  <s:Body>
    <u:{action} xmlns:u="{service_type}">
      {args_xml}
    </u:{action}>
  </s:Body>
</s:Envelope>"#
    );

    let soap_action_header = format!("\"{service_type}#{action}\"");

    let mut attempt = 0usize;
    loop {
        match send_soap_once(
            client,
            control_url,
            action,
            &soap_action_header,
            &envelope,
            timeout,
        )
        .await
        {
            Ok(map) => return Ok(map),
            Err(err) if attempt == 0 && is_retryable_soap_network_error(&err) => {
                attempt += 1;
                tracing::debug!(
                    action = %action,
                    error = %err,
                    "SOAP connection dropped mid-request; retrying once on fresh connection"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(err) => return Err(err),
        }
    }
}

fn format_reqwest_error(err: &reqwest::Error) -> String {
    use std::error::Error as _;
    let mut msg = err.to_string();
    let mut src = err.source();
    while let Some(cause) = src {
        let part = cause.to_string();
        if !part.is_empty() && !msg.contains(&part) {
            msg.push_str(": ");
            msg.push_str(&part);
        }
        src = cause.source();
    }
    msg
}

async fn send_soap_once(
    client: &Client,
    control_url: &str,
    action: &str,
    soap_action_header: &str,
    envelope: &str,
    timeout: Duration,
) -> Result<HashMap<String, String>> {
    let mut resp = client
        .post(control_url)
        .timeout(timeout)
        .header("Content-Type", "text/xml; charset=\"utf-8\"")
        .header("Connection", "close")
        .header("SOAPAction", soap_action_header)
        .body(envelope.to_string())
        .send()
        .await
        .map_err(|e| {
            ResonanceError::Network(format!(
                "SOAP {action} request failed: {}",
                format_reqwest_error(&e)
            ))
        })?;

    let status = resp.status();
    const MAX_SOAP_BODY_BYTES: usize = 2 * 1024 * 1024;
    let mut raw = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        ResonanceError::Network(format!(
            "SOAP {action} body read failed: {}",
            format_reqwest_error(&e)
        ))
    })? {
        if raw.len().saturating_add(chunk.len()) > MAX_SOAP_BODY_BYTES {
            return Err(ResonanceError::Protocol {
                protocol: "UPnP/SOAP".into(),
                message: format!("SOAP {action} response exceeded 2 MiB limit"),
            });
        }
        raw.extend_from_slice(&chunk);
    }
    let body = String::from_utf8_lossy(&raw).into_owned();

    if !status.is_success() {
        let (code, desc) = parse_soap_fault(&body);
        tracing::debug!(
            action = %action,
            status = %status,
            soap_code = ?code,
            soap_desc = ?desc,
            raw_body = %body,
            "SOAP action failed"
        );
        let detail = match (code.as_deref(), desc.as_deref()) {
            (Some(c), Some(d)) => format!("{action} failed ({c}: {d})"),
            (Some(c), None) => format!("{action} failed (error {c})"),
            (None, Some(d)) => format!("{action} failed ({d})"),
            (None, None) => format!("{action} returned HTTP {status}"),
        };
        return Err(ResonanceError::Protocol {
            protocol: "UPnP/SOAP".into(),
            message: detail,
        });
    }

    Ok(extract_xml_leaf_values(&body))
}

/// Extract `(errorCode, errorDescription)` from a UPnP/OpenHome SOAP Fault XML body.
pub fn parse_soap_fault(xml: &str) -> (Option<String>, Option<String>) {
    let fields = extract_xml_leaf_values(xml);
    let code = fields
        .get("errorCode")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let desc = fields
        .get("errorDescription")
        .or_else(|| fields.get("faultstring"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s != "UPnPError");
    (code, desc)
}

/// True when a SOAP network error reflects an abrupt socket close/reset from an embedded
/// UPnP server (excluding hard offline errors like `connection refused` or request timeouts).
pub fn is_retryable_soap_network_error(err: &ResonanceError) -> bool {
    match err {
        ResonanceError::Network(message) => {
            let low = message.to_ascii_lowercase();
            if low.contains("connection refused")
                || low.contains("timed out")
                || low.contains("timeout")
                || low.contains("dns error")
                || low.contains("no route to host")
            {
                return false;
            }
            low.contains("connection closed before message completed")
                || low.contains("incomplete message")
                || low.contains("connection reset")
                || low.contains("broken pipe")
                || low.contains("unexpected eof")
                || low.contains("channel closed")
        }
        _ => false,
    }
}

/// True when a UPnP/OpenHome SOAP error matches a specific numeric UPnP/OpenHome fault code.
pub fn is_soap_error_code(err: &ResonanceError, code: &str) -> bool {
    match err {
        ResonanceError::Protocol { message, .. } => {
            let paren = format!("({code}:");
            let plain = format!("error {code})");
            message.contains(&paren) || message.contains(&plain)
        }
        _ => false,
    }
}

/// True when an OpenHome Playlist action failed because the referenced track ID no longer exists.
pub fn is_openhome_id_not_found_error(err: &ResonanceError) -> bool {
    match err {
        ResonanceError::Protocol { message, .. } => {
            is_soap_error_code(err, "800")
                || message.to_ascii_lowercase().contains("id not found")
        }
        _ => false,
    }
}

/// True when a UPnP/OpenHome SOAP error is a transient state/source-switch fault
/// (e.g. `501 Action Failed` on a Volumio/upmpdcli session, `701 Transition not available`,
/// `705 Transport is locked`, or a dropped LAN socket).
pub fn is_transient_soap_error(err: &ResonanceError) -> bool {
    if is_retryable_soap_network_error(err) {
        return true;
    }
    match err {
        ResonanceError::Protocol { message, .. } => {
            message.contains("(501:")
                || message.contains("error 501")
                || message.contains("(701:")
                || message.contains("error 701")
                || message.contains("(705:")
                || message.contains("error 705")
                || message.contains("Action Failed")
                || message.contains("Transition not available")
                || message.contains("Transport is locked")
                || message.contains("HTTP 500")
                || message.contains("HTTP 503")
        }
        _ => false,
    }
}

/// Parse all simple `<Tag>value</Tag>` pairs from a SOAP XML response.
pub fn extract_xml_leaf_values(xml: &str) -> HashMap<String, String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut values = HashMap::new();
    let mut current_tag: Option<String> = None;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_string();
                current_tag = Some(name);
            }
            Ok(Event::Text(e)) => {
                if let Some(ref tag) = current_tag
                    && let Ok(text) = e.unescape()
                {
                    values.insert(tag.clone(), text.into_owned());
                }
            }
            Ok(Event::End(_)) => {
                current_tag = None;
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }

    values
}

pub fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

/// Generate standards-compliant DIDL-Lite XML metadata for UPnP AVTransport & OpenHome Playlist.
/// Includes exact sampleFrequency, bitsPerSample, nrAudioChannels, duration, and DLNA flags so
/// audiophile streamers (Volumio, Eversolo, Linn, WiiM) display accurate hi-res track info.
pub fn build_didl_lite(
    track: &Track,
    stream_url: &str,
    mime_type: &str,
    artwork_url: Option<&str>,
) -> String {
    let duration = format_upnp_duration(track.duration_ms);
    let artist = track.artist_name.as_deref().unwrap_or("Unknown Artist");
    let album = track.album_title.as_deref().unwrap_or("Unknown Album");
    let track_num = track.track_number.unwrap_or(1);
    let is_dsp = stream_url.contains("/dsp.wav");
    let is_unpacked = stream_url.contains("/lossless.wav");
    let dlna_flags = dlna_protocol_info(mime_type, is_dsp);

    let art_xml = match artwork_url {
        Some(art) => format!("<upnp:albumArtURI>{}</upnp:albumArtURI>", xml_escape(art)),
        None => String::new(),
    };
    let size_attr = if is_dsp || is_unpacked || track.file_size_bytes == 0 {
        String::new()
    } else {
        format!(r#" size="{}""#, track.file_size_bytes)
    };

    format!(
        r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/"><item id="{id}" parentID="0" restricted="1"><dc:title>{title}</dc:title><dc:creator>{artist}</dc:creator><upnp:artist>{artist}</upnp:artist><upnp:album>{album}</upnp:album><upnp:originalTrackNumber>{track_num}</upnp:originalTrackNumber><upnp:class>object.item.audioItem.musicTrack</upnp:class>{art_xml}<res protocolInfo="{proto}" duration="{duration}" sampleFrequency="{sr}" bitsPerSample="{bits}" nrAudioChannels="{ch}"{size_attr}>{url}</res></item></DIDL-Lite>"#,
        id = xml_escape(&track.id),
        title = xml_escape(&track.title),
        artist = xml_escape(artist),
        album = xml_escape(album),
        track_num = track_num,
        art_xml = art_xml,
        proto = dlna_flags,
        duration = duration,
        sr = track.sample_rate,
        bits = track.bit_depth,
        ch = track.channels,
        size_attr = size_attr,
        url = xml_escape(stream_url),
    )
}

fn dlna_protocol_info(mime: &str, converted: bool) -> String {
    let ci = if converted { "1" } else { "0" };
    format!(
        "http-get:*:{mime}:DLNA.ORG_OP=01;DLNA.ORG_CI={ci};DLNA.ORG_FLAGS=01700000000000000000000000000000"
    )
}

/// Format milliseconds as UPnP `H:MM:SS.mmm` duration string.
pub fn format_upnp_duration(ms: u64) -> String {
    let total_secs = ms / 1000;
    let millis = ms % 1000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    format!("{hours}:{mins:02}:{secs:02}.{millis:03}")
}

/// Parse UPnP `H:MM:SS`, `HH:MM:SS.mmm`, or `H:MM:SS.F0/F1` into milliseconds.
pub fn parse_upnp_duration(s: &str) -> Option<u64> {
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed == "NOT_IMPLEMENTED" {
        return None;
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    if parts.len() != 3 {
        return None;
    }
    let hours: u64 = parts[0].parse().ok()?;
    let mins: u64 = parts[1].parse().ok()?;
    let (sec_str, frac_str) = match parts[2].split_once('.') {
        Some((sec, frac)) => (sec, Some(frac)),
        None => (parts[2], None),
    };
    let secs: u64 = sec_str.parse().ok()?;
    let ms: u64 = match frac_str {
        None | Some("") => 0,
        Some(frac) => {
            if let Some((num_s, den_s)) = frac.split_once('/') {
                let num: u64 = num_s.trim().parse().ok()?;
                let den: u64 = den_s.trim().parse().ok()?;
                if den == 0 {
                    return None;
                }
                let frac_ms = (num as f64 / den as f64) * 1_000.0;
                if frac_ms.is_finite() && frac_ms >= 0.0 && frac_ms <= u64::MAX as f64 {
                    frac_ms.round() as u64
                } else {
                    return None;
                }
            } else {
                if !frac.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let digits = &frac[..frac.len().min(3)];
                match digits.len() {
                    0 => 0,
                    1 => digits.parse::<u64>().ok()?.checked_mul(100)?,
                    2 => digits.parse::<u64>().ok()?.checked_mul(10)?,
                    _ => digits.parse::<u64>().ok()?,
                }
            }
        }
    };
    let total_secs = hours
        .checked_mul(3600)?
        .checked_add(mins.checked_mul(60)?)?
        .checked_add(secs)?;
    total_secs.checked_mul(1000)?.checked_add(ms)
}

/// Parse UPnP `ConnectionManager::GetProtocolInfo` sink CSV string into supported `AudioCodec`s.
pub fn parse_sink_protocol_info(sink: &str) -> (Vec<AudioCodec>, Vec<String>) {
    let mut codecs = Vec::new();
    let mut raw = Vec::new();

    for entry in sink.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
        raw.push(entry.to_string());
        let lower = entry.to_ascii_lowercase();
        let mut add = |c: AudioCodec| {
            if !codecs.contains(&c) {
                codecs.push(c);
            }
        };
        if lower.contains("audio/flac") || lower.contains("audio/x-flac") {
            add(AudioCodec::Flac);
        }
        if lower.contains("audio/wav")
            || lower.contains("audio/x-wav")
            || lower.contains("audio/l16")
            || lower.contains("audio/l24")
        {
            add(AudioCodec::Wav);
        }
        if lower.contains("audio/aiff") || lower.contains("audio/x-aiff") {
            add(AudioCodec::Aiff);
        }
        if lower.contains("audio/mp4")
            || lower.contains("audio/m4a")
            || lower.contains("audio/x-m4a")
            || lower.contains("audio/alac")
        {
            add(AudioCodec::Alac);
        }
        if lower.contains("audio/dsd") || lower.contains("audio/x-dsd") || lower.contains("audio/x-dsf") {
            add(AudioCodec::Dsd);
        }
        if lower.contains("audio/mpeg") {
            add(AudioCodec::Mp3);
        }
        if lower.contains("audio/ogg") {
            add(AudioCodec::OggVorbis);
        }
    }

    (codecs, raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_upnp_duration_handles_fractional_and_frame_formats() {
        assert_eq!(parse_upnp_duration("0:01:02"), Some(62_000));
        assert_eq!(parse_upnp_duration("0:00:01.5"), Some(1_500));
        assert_eq!(parse_upnp_duration("0:00:01.05"), Some(1_050));
        assert_eq!(parse_upnp_duration("0:00:01.005"), Some(1_005));
        assert_eq!(parse_upnp_duration("1:02:03.456"), Some(3_723_456));
        assert_eq!(parse_upnp_duration("0:00:01.12/24"), Some(1_500));
        assert_eq!(parse_upnp_duration("NOT_IMPLEMENTED"), None);
    }

    #[test]
    fn test_parse_upnp_duration_rejects_overflow_and_malformed_inputs() {
        for bad in [
            "",
            "99999999999999999999:00:00",
            "18446744073709551615:59:59",
            "5124095576031:00:00",
            "5124095576030:26:00",
            "0:00:01.1/0",
            "0:00:01.999999999999999999999/1",
            "0:00:01.-5",
            "NaN:00:00",
            "0:01",
            "0:01:02:03",
        ] {
            assert_eq!(
                parse_upnp_duration(bad),
                None,
                "expected malformed/overflow duration '{bad}' to return None"
            );
        }
    }

    #[tokio::test]
    async fn test_soap_client_retries_abrupt_socket_drop_on_fresh_connection() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let srv_attempts = Arc::clone(&attempts);
        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let n = srv_attempts.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                if n == 0 {
                    // Simulate an embedded UPnP server dropping a socket mid-request.
                    drop(sock);
                    continue;
                }
                let body = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:TransportStateResponse xmlns:u="urn:av-openhome-org:service:Playlist:1"><Value>Playing</Value></u:TransportStateResponse></s:Body></s:Envelope>"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let client = build_soap_client();
        let resp = soap_action(
            &client,
            &format!("http://{addr}/oh/playlist"),
            "urn:av-openhome-org:service:Playlist:1",
            "TransportState",
            &[],
        )
        .await
        .expect("SOAP client should retry once after abrupt socket close");

        assert_eq!(resp.get("Value").map(String::as_str), Some("Playing"));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        srv.abort();
    }
}

