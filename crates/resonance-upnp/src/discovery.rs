//! SSDP multicast discovery (239.255.255.250:1900) and UPnP/OpenHome XML description parser.

use async_trait::async_trait;
use quick_xml::Reader;
use quick_xml::events::Event;
use reqwest::Client;
use resonance_core::{
    AudioCodec, DeviceCapabilities, DeviceStatus, DiscoveredDevice, RendererKind, ResonanceError,
    Result,
};
use resonance_protocol::ProtocolPlugin;
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};
use url::Url;

use crate::soap::{parse_sink_protocol_info, soap_action};

const SSDP_ADDR: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
const SSDP_PORT: u16 = 1900;

const SEARCH_TARGETS: &[&str] = &[
    "urn:schemas-upnp-org:device:MediaRenderer:1",
    "urn:schemas-upnp-org:device:MediaRenderer:2",
    "urn:av-openhome-org:service:Product:1",
    "urn:av-openhome-org:service:Playlist:1",
    "upnp:rootdevice",
];

pub struct UpnpDiscoveryPlugin {
    timeout: Duration,
}

impl UpnpDiscoveryPlugin {
    pub fn new(timeout: Duration) -> Self {
        Self { timeout }
    }
}

#[async_trait]
impl ProtocolPlugin for UpnpDiscoveryPlugin {
    fn id(&self) -> &'static str {
        "upnp-openhome"
    }

    fn name(&self) -> &'static str {
        "UPnP / DLNA & OpenHome"
    }

    async fn discover(&self) -> Result<Vec<DiscoveredDevice>> {
        discover_ssdp_devices(self.timeout).await
    }
}

/// Broadcast SSDP M-SEARCH probes on the LAN and inspect every discovered renderer's
/// XML description and `ConnectionManager::GetProtocolInfo` capabilities.
pub async fn discover_ssdp_devices(timeout: Duration) -> Result<Vec<DiscoveredDevice>> {
    let locations = tokio::task::spawn_blocking(move || ssdp_msearch_sync(timeout))
        .await
        .map_err(|e| ResonanceError::Network(format!("SSDP discovery task failed: {e}")))?;

    inspect_ssdp_locations(locations, "ssdp").await
}

/// Send unicast SSDP M-SEARCH probes directly to known LAN host IPs (port 1900) so devices on
/// Wi-Fi or IGMP-snooping networks that miss multicast SSDP still report all their UPnP/OpenHome
/// description URLs.
pub async fn discover_ssdp_devices_unicast(
    targets: &[std::net::IpAddr],
    timeout: Duration,
) -> Result<Vec<DiscoveredDevice>> {
    let mut addrs: Vec<SocketAddrV4> = Vec::new();
    let mut seen = HashSet::new();
    for &ip in targets {
        if let std::net::IpAddr::V4(v4) = ip
            && !v4.is_loopback()
            && !v4.is_unspecified()
            && !v4.is_multicast()
            && v4 != Ipv4Addr::new(169, 254, 169, 254)
            && v4 != Ipv4Addr::new(100, 100, 100, 200)
            && seen.insert(v4)
        {
            addrs.push(SocketAddrV4::new(v4, SSDP_PORT));
        }
    }
    if addrs.is_empty() {
        return Ok(Vec::new());
    }

    let locations = tokio::task::spawn_blocking(move || ssdp_unicast_msearch_addrs_sync(&addrs, timeout))
        .await
        .map_err(|e| ResonanceError::Network(format!("unicast SSDP task failed: {e}")))?;

    inspect_ssdp_locations(locations, "ssdp-unicast").await
}

fn rewrite_location_with_responder_ip(location: &str, responder_ip: std::net::IpAddr) -> Option<String> {
    match responder_ip {
        std::net::IpAddr::V4(v4) => {
            if v4.is_loopback()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4 == Ipv4Addr::new(169, 254, 169, 254)
                || v4 == Ipv4Addr::new(100, 100, 100, 200)
            {
                return None;
            }
        }
        std::net::IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                return None;
            }
        }
    }
    let mut url = Url::parse(location).ok()?;
    let existing = url
        .host_str()
        .map(|h| h.trim_matches(|c| c == '[' || c == ']'))?;
    let responder_str = responder_ip.to_string();
    if existing.eq_ignore_ascii_case(&responder_str) {
        return None;
    }
    let host_formatted = match responder_ip {
        std::net::IpAddr::V4(_) => responder_str,
        std::net::IpAddr::V6(_) => format!("[{responder_str}]"),
    };
    url.set_host(Some(&host_formatted)).ok()?;
    if is_blocked_metadata_url(&url) {
        return None;
    }
    Some(url.to_string())
}

fn ssdp_description_client() -> &'static Client {
    static CLIENT: std::sync::OnceLock<Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(3))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| Client::new())
    })
}

fn openhome_product_urls() -> &'static std::sync::Mutex<HashMap<String, String>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<HashMap<String, String>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

pub(crate) fn register_openhome_product_url(playlist_url: &str, product_url: &str) {
    const MAX_ENTRIES: usize = 256;
    if let Ok(mut guard) = openhome_product_urls().lock() {
        if guard.len() >= MAX_ENTRIES && !guard.contains_key(playlist_url) {
            guard.clear();
        }
        guard.insert(playlist_url.to_string(), product_url.to_string());
    }
}

pub(crate) fn lookup_openhome_product_url(playlist_url: &str) -> Option<String> {
    openhome_product_urls()
        .lock()
        .ok()
        .and_then(|g| g.get(playlist_url).cloned())
}

async fn inspect_ssdp_locations(
    locations: HashMap<String, Option<std::net::IpAddr>>,
    discovery_method: &str,
) -> Result<Vec<DiscoveredDevice>> {
    if locations.is_empty() {
        return Ok(Vec::new());
    }

    let client = ssdp_description_client().clone();

    let mut devices = Vec::new();
    let mut seen_ids = HashSet::new();
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(10));
    let mut join_set = tokio::task::JoinSet::new();
    let method = discovery_method.to_string();

    for (location, responder_ip) in locations {
        let client = client.clone();
        let sem = std::sync::Arc::clone(&sem);
        let method = method.clone();
        join_set.spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                return (location, Ok(Vec::new()));
            };
            match inspect_device_description_url_all(&client, &location, &method).await {
                Ok(devs) => (location, Ok(devs)),
                Err(primary_err) => {
                    if let Some(ip) = responder_ip
                        && let Some(rewritten) = rewrite_location_with_responder_ip(&location, ip)
                    {
                        debug!(
                            original = %location,
                            fallback = %rewritten,
                            error = %primary_err,
                            "SSDP LOCATION unreachable; retrying description fetch via UDP responder IP"
                        );
                        match inspect_device_description_url_all(&client, &rewritten, &method).await
                        {
                            Ok(devs) => return (rewritten, Ok(devs)),
                            Err(fallback_err) => return (location, Err(fallback_err)),
                        }
                    }
                    (location, Err(primary_err))
                }
            }
        });
    }

    while let Some(joined) = join_set.join_next().await {
        let Ok((location, res)) = joined else {
            continue;
        };
        match res {
            Ok(devs) => {
                for dev in devs {
                    if seen_ids.insert(dev.id.clone()) {
                        info!(
                            device = %dev.name,
                            kind = ?dev.renderer_kind,
                            address = %dev.address,
                            method = %dev.discovery_method,
                            "discovered LAN audio renderer"
                        );
                        devices.push(dev);
                    }
                }
            }
            Err(e) => {
                if discovery_method == "ssdp-unicast" {
                    warn!(
                        location = %location,
                        error = %e,
                        "failed to fetch UPnP/OpenHome description XML from unicast SSDP target"
                    );
                } else {
                    debug!(location = %location, error = %e, "ignoring non-renderer UPnP device");
                }
            }
        }
    }

    Ok(devices)
}

fn is_blocked_metadata_url(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return true;
    };
    let lower = host.trim_matches(|c| c == '[' || c == ']').to_ascii_lowercase();
    if lower == "169.254.169.254"
        || lower == "100.100.100.200"
        || lower == "metadata.google.internal"
        || lower == "metadata"
    {
        return true;
    }
    if let Ok(ip) = lower.parse::<std::net::IpAddr>() {
        let canonical = match ip {
            std::net::IpAddr::V6(v6) => v6
                .to_ipv4_mapped()
                .map(std::net::IpAddr::V4)
                .unwrap_or(std::net::IpAddr::V6(v6)),
            v4 => v4,
        };
        return match canonical {
            std::net::IpAddr::V4(v4) => {
                v4 == std::net::Ipv4Addr::new(169, 254, 169, 254)
                    || v4 == std::net::Ipv4Addr::new(100, 100, 100, 200)
            }
            std::net::IpAddr::V6(v6) => {
                v6 == std::net::Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254)
            }
        };
    }
    false
}

fn local_ipv4_interfaces() -> Vec<Ipv4Addr> {
    let mut routed = Vec::new();
    let mut link_local = Vec::new();
    let mut seen = HashSet::new();

    if let Ok(netifas) = local_ip_address::list_afinet_netifas() {
        for (_name, ip) in netifas {
            if let std::net::IpAddr::V4(v4) = ip
                && !v4.is_loopback()
                && !v4.is_unspecified()
                && !v4.is_multicast()
                && seen.insert(v4)
            {
                if v4.is_link_local() {
                    link_local.push(v4);
                } else {
                    routed.push(v4);
                }
            }
        }
    }

    if !routed.is_empty() {
        routed
    } else if !link_local.is_empty() {
        link_local
    } else {
        vec![Ipv4Addr::UNSPECIFIED]
    }
}

fn parse_ssdp_location(response_bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(response_bytes);
    for line in text.lines() {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("LOCATION")
        {
            let loc = v.trim();
            if loc.starts_with("http://") || loc.starts_with("https://") {
                return Some(loc.to_string());
            }
        }
    }
    None
}

fn build_msearch_packet(st: &str, mx_secs: u8) -> String {
    format!(
        "M-SEARCH * HTTP/1.1\r\n\
         HOST: 239.255.255.250:1900\r\n\
         MAN: \"ssdp:discover\"\r\n\
         MX: {mx_secs}\r\n\
         ST: {st}\r\n\
         USER-AGENT: Resonance/0.1 UPnP/1.1\r\n\r\n"
    )
}

fn ssdp_msearch_sync(timeout: Duration) -> HashMap<String, Option<std::net::IpAddr>> {
    let mut locations: HashMap<String, Option<std::net::IpAddr>> = HashMap::new();
    let ifaces = local_ipv4_interfaces();
    let mut sockets: Vec<std::net::UdpSocket> = Vec::new();

    for &iface in &ifaces {
        let Ok(socket) = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)) else {
            continue;
        };
        let _ = socket.set_reuse_address(true);
        if socket.bind(&SocketAddrV4::new(iface, 0).into()).is_err() {
            continue;
        }
        if !iface.is_unspecified() {
            let _ = socket.set_multicast_if_v4(&iface);
        }
        let std_sock: std::net::UdpSocket = socket.into();
        let _ = std_sock.set_multicast_ttl_v4(4);
        let _ = std_sock.set_nonblocking(true);
        sockets.push(std_sock);
    }

    if sockets.is_empty() {
        let Ok(socket) = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)) else {
            warn!("failed to create UDP socket for SSDP discovery");
            return locations;
        };
        let _ = socket.set_reuse_address(true);
        if socket
            .bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into())
            .is_err()
        {
            return locations;
        }
        let std_sock: std::net::UdpSocket = socket.into();
        let _ = std_sock.set_nonblocking(true);
        sockets.push(std_sock);
    }

    let dest = SocketAddr::V4(SocketAddrV4::new(SSDP_ADDR, SSDP_PORT));
    let send_burst = |mx_secs: u8| {
        for sock in &sockets {
            for st in SEARCH_TARGETS {
                let packet = build_msearch_packet(st, mx_secs);
                let _ = sock.send_to(packet.as_bytes(), dest);
            }
        }
    };

    send_burst(2);

    let start = Instant::now();
    let deadline = start + timeout;
    let retry_1 = start + Duration::from_millis(400);
    let retry_2 = start + Duration::from_millis(1100);
    let mut sent_retry_1 = timeout < Duration::from_millis(900);
    let mut sent_retry_2 = timeout < Duration::from_millis(1800);
    let mut buf = [0u8; 4096];

    while Instant::now() < deadline {
        let now = Instant::now();
        if !sent_retry_1 && now >= retry_1 {
            send_burst(1);
            sent_retry_1 = true;
        }
        if !sent_retry_2 && now >= retry_2 {
            send_burst(1);
            sent_retry_2 = true;
        }

        let mut received_any = false;
        for sock in &sockets {
            while let Ok((n, src)) = sock.recv_from(&mut buf) {
                received_any = true;
                if let Some(loc) = parse_ssdp_location(&buf[..n]) {
                    locations.entry(loc).or_insert(Some(src.ip()));
                }
            }
        }

        if !received_any {
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    locations
}

fn build_unicast_msearch_packet(target: SocketAddrV4, st: &str) -> String {
    format!(
        "M-SEARCH * HTTP/1.1\r\n\
         HOST: {target}\r\n\
         MAN: \"ssdp:discover\"\r\n\
         ST: {st}\r\n\
         USER-AGENT: Resonance/0.1 UPnP/1.1\r\n\r\n"
    )
}

fn ssdp_unicast_msearch_addrs_sync(
    targets: &[SocketAddrV4],
    timeout: Duration,
) -> HashMap<String, Option<std::net::IpAddr>> {
    let mut locations: HashMap<String, Option<std::net::IpAddr>> = HashMap::new();
    if targets.is_empty() {
        return locations;
    }

    let Ok(sock) = std::net::UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)) else {
        return locations;
    };
    let _ = sock.set_nonblocking(true);

    let send_burst = || {
        for &target in targets {
            let dest = SocketAddr::V4(target);
            for st in SEARCH_TARGETS {
                let u11 = build_unicast_msearch_packet(target, st);
                let _ = sock.send_to(u11.as_bytes(), dest);
                let u10 = build_msearch_packet(st, 1);
                let _ = sock.send_to(u10.as_bytes(), dest);
            }
        }
    };

    send_burst();

    let start = Instant::now();
    let deadline = start + timeout;
    let retry_delay = (timeout / 3).clamp(Duration::from_millis(350), Duration::from_millis(650));
    let retry_at = start + retry_delay;
    let mut sent_retry = timeout < Duration::from_millis(700);
    let mut buf = [0u8; 4096];

    while Instant::now() < deadline {
        if !sent_retry && Instant::now() >= retry_at {
            send_burst();
            sent_retry = true;
        }
        let mut received_any = false;
        while let Ok((n, src)) = sock.recv_from(&mut buf) {
            received_any = true;
            if let Some(loc) = parse_ssdp_location(&buf[..n]) {
                locations.entry(loc).or_insert(Some(src.ip()));
            }
        }
        if !received_any {
            std::thread::sleep(Duration::from_millis(12));
        }
    }

    locations
}

/// Fetch and parse a UPnP/OpenHome device description XML URL (also used for manual IP/URL add).
pub async fn inspect_device_description_url(
    client: &Client,
    location_url: &str,
    discovery_method: &str,
) -> Result<Option<DiscoveredDevice>> {
    Ok(
        inspect_device_description_url_all(client, location_url, discovery_method)
            .await?
            .into_iter()
            .next(),
    )
}

/// Fetch and parse a UPnP/OpenHome device description XML URL, returning every audio renderer
/// protocol advertised by the root device (emitting both OpenHome and UPnP/AV when combined).
pub async fn inspect_device_description_url_all(
    client: &Client,
    location_url: &str,
    discovery_method: &str,
) -> Result<Vec<DiscoveredDevice>> {
    let base_url = Url::parse(location_url)
        .map_err(|e| ResonanceError::InvalidArgument(format!("invalid URL '{location_url}': {e}")))?;
    if !matches!(base_url.scheme(), "http" | "https") {
        return Err(ResonanceError::InvalidArgument(format!(
            "unsupported UPnP description URL scheme '{}'",
            base_url.scheme()
        )));
    }
    if is_blocked_metadata_url(&base_url) {
        return Err(ResonanceError::InvalidArgument(format!(
            "refusing blocked metadata UPnP URL '{location_url}'"
        )));
    }

    let mut resp = client
        .get(location_url)
        .send()
        .await
        .map_err(|e| ResonanceError::Network(format!("GET {location_url} failed: {e}")))?;
    const MAX_DESC_XML_BYTES: usize = 1024 * 1024;
    let mut raw = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| ResonanceError::Network(e.to_string()))?
    {
        if raw.len().saturating_add(chunk.len()) > MAX_DESC_XML_BYTES {
            return Err(ResonanceError::Protocol {
                protocol: "UPnP".into(),
                message: "device description XML exceeded 1 MiB limit".into(),
            });
        }
        raw.extend_from_slice(&chunk);
    }
    let xml = String::from_utf8_lossy(&raw);

    let parsed = parse_device_xml(&xml);

    // Resolve relative control URLs against device base URL, rejecting cross-origin redirection
    let resolve = |rel: Option<&String>| -> Option<String> {
        rel.and_then(|r| {
            let joined = base_url.join(r).ok()?;
            if joined.scheme() == base_url.scheme()
                && joined.host_str() == base_url.host_str()
                && joined.port_or_known_default() == base_url.port_or_known_default()
            {
                Some(joined.to_string())
            } else {
                None
            }
        })
    };

    let av_transport_url = resolve(
        parsed
            .services
            .get("urn:schemas-upnp-org:service:AVTransport:1"),
    );
    let rendering_control_url = resolve(
        parsed
            .services
            .get("urn:schemas-upnp-org:service:RenderingControl:1"),
    );
    let connection_manager_url = resolve(
        parsed
            .services
            .get("urn:schemas-upnp-org:service:ConnectionManager:1"),
    );
    let openhome_playlist_url = resolve(
        parsed
            .services
            .get("urn:av-openhome-org:service:Playlist:1"),
    );
    let openhome_product_url = resolve(
        parsed
            .services
            .get("urn:av-openhome-org:service:Product:1"),
    );
    if let (Some(pl), Some(prod)) = (
        openhome_playlist_url.as_deref(),
        openhome_product_url.as_deref(),
    ) {
        register_openhome_product_url(pl, prod);
    }
    let openhome_volume_url = resolve(
        parsed
            .services
            .get("urn:av-openhome-org:service:Volume:1"),
    );
    let openhome_time_url = resolve(
        parsed
            .services
            .get("urn:av-openhome-org:service:Time:1"),
    );
    // Ignore non-audio UPnP devices (routers, MediaServers, printers) and proprietary Sonos
    // ZonePlayer devices (which are handled by the optional official Sonos plugin).
    let is_openhome = openhome_playlist_url.is_some();
    let is_upnp_renderer = av_transport_url.is_some();
    if !is_openhome && !is_upnp_renderer {
        return Ok(Vec::new());
    }
    let is_sonos_zoneplayer = parsed
        .services
        .contains_key("urn:schemas-upnp-org:service:ZoneGroupTopology:1")
        || parsed
            .manufacturer
            .as_deref()
            .is_some_and(|m| m.to_ascii_lowercase().contains("sonos"));
    if is_sonos_zoneplayer {
        return Ok(Vec::new());
    }

    let mut base_capabilities = DeviceCapabilities {
        supported_codecs: vec![
            AudioCodec::Flac,
            AudioCodec::Wav,
            AudioCodec::Aiff,
            AudioCodec::Alac,
        ],
        native_sample_rates: Vec::new(), // Unconstrained up to max_sample_rate unless device restricts
        native_bit_depths: vec![16, 24],
        max_sample_rate: Some(192_000),
        max_bit_depth: Some(24),
        supports_gapless: false,
        supports_seek: true,
        supports_hardware_volume: false,
        exclusive_hardware_path: true,
        protocol_info: Vec::new(),
    };

    if let Some(ref cm_url) = connection_manager_url
        && let Ok(resp) = soap_action(
            client,
            cm_url,
            "urn:schemas-upnp-org:service:ConnectionManager:1",
            "GetProtocolInfo",
            &[],
        )
        .await
        && let Some(sink) = resp.get("Sink")
    {
        let (codecs, raw) = parse_sink_protocol_info(sink);
        if !codecs.is_empty() {
            base_capabilities.supported_codecs = codecs;
        }
        base_capabilities.protocol_info = raw;
    }

    let host = base_url
        .host_str()
        .unwrap_or("unknown")
        .to_string();
    let base_id = parsed
        .udn
        .unwrap_or_else(|| format!("upnp:{host}:{}", base_url.port().unwrap_or(80)));
    let base_name = parsed
        .friendly_name
        .unwrap_or_else(|| format!("Network Streamer ({host})"));

    let mut out = Vec::new();
    if is_openhome {
        let mut caps = base_capabilities.clone();
        caps.supports_gapless = true;
        // OpenHome Volume:1 does not define a fixed-output flag; rely on XML service presence
        // and let the UI default these zones to Fixed Output.
        caps.supports_hardware_volume = openhome_volume_url.is_some();
        out.push(DiscoveredDevice {
            id: base_id.clone(),
            name: base_name.clone(),
            manufacturer: parsed.manufacturer.clone(),
            model: parsed.model_name.clone(),
            address: host.clone(),
            renderer_kind: RendererKind::OpenHome,
            status: DeviceStatus::Online,
            capabilities: caps,
            discovery_method: discovery_method.to_string(),
            control_url: av_transport_url.clone(),
            rendering_control_url: rendering_control_url.clone(),
            connection_manager_url: connection_manager_url.clone(),
            openhome_playlist_url,
            openhome_volume_url,
            openhome_time_url,
            last_error: None,
        });
    }

    if is_upnp_renderer {
        let mut caps = base_capabilities;
        caps.supports_gapless = false;
        caps.supports_hardware_volume = rendering_control_url.is_some();
        let (id, name) = if is_openhome {
            let upnp_name = if base_name.to_ascii_lowercase().contains("upnp") {
                base_name
            } else {
                format!("{base_name} (UPnP/AV)")
            };
            (format!("{base_id}:upnpav"), upnp_name)
        } else {
            (base_id, base_name)
        };
        out.push(DiscoveredDevice {
            id,
            name,
            manufacturer: parsed.manufacturer,
            model: parsed.model_name,
            address: host,
            renderer_kind: RendererKind::UpnpAv,
            status: DeviceStatus::Online,
            capabilities: caps,
            discovery_method: discovery_method.to_string(),
            control_url: av_transport_url,
            rendering_control_url,
            connection_manager_url,
            openhome_playlist_url: None,
            openhome_volume_url: None,
            openhome_time_url: None,
            last_error: None,
        });
    }

    Ok(out)
}

#[derive(Default)]
struct ParsedUpnpXml {
    udn: Option<String>,
    friendly_name: Option<String>,
    manufacturer: Option<String>,
    model_name: Option<String>,
    /// Map of `serviceType` -> `controlURL`
    services: HashMap<String, String>,
}

fn parse_device_xml(xml: &str) -> ParsedUpnpXml {
    let mut parsed = ParsedUpnpXml::default();
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut current_tag = String::new();
    let mut in_service = false;
    let mut current_service_type: Option<String> = None;
    let mut current_control_url: Option<String> = None;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let tag = String::from_utf8_lossy(e.local_name().as_ref()).to_string();
                if tag == "service" {
                    in_service = true;
                    current_service_type = None;
                    current_control_url = None;
                }
                current_tag = tag;
            }
            Ok(Event::Text(e)) => {
                if let Ok(text) = e.unescape() {
                    let val = text.into_owned();
                    if in_service {
                        match current_tag.as_str() {
                            "serviceType" => current_service_type = Some(val),
                            "controlURL" => current_control_url = Some(val),
                            _ => {}
                        }
                    } else {
                        match current_tag.as_str() {
                            "UDN" if parsed.udn.is_none() => parsed.udn = Some(val),
                            "friendlyName" if parsed.friendly_name.is_none() => {
                                parsed.friendly_name = Some(val)
                            }
                            "manufacturer" if parsed.manufacturer.is_none() => {
                                parsed.manufacturer = Some(val)
                            }
                            "modelName" if parsed.model_name.is_none() => {
                                parsed.model_name = Some(val)
                            }
                            _ => {}
                        }
                    }
                }
            }
            Ok(Event::End(e)) => {
                let tag = String::from_utf8_lossy(e.local_name().as_ref()).to_string();
                if tag == "service" {
                    if let (Some(st), Some(cu)) =
                        (current_service_type.take(), current_control_url.take())
                    {
                        parsed.services.insert(st, cu);
                    }
                    in_service = false;
                }
                current_tag.clear();
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }

    parsed
}

#[cfg(test)]
mod tests {
    use super::inspect_device_description_url;
    use axum::{Router, routing::get};
    use reqwest::Client;

    #[tokio::test]
    async fn test_discovery_reports_volume_capability_from_xml_service_presence() {
        let oh_without_vol = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0">
  <device>
    <friendlyName>Linn DS Fixed</friendlyName>
    <manufacturer>Linn</manufacturer>
    <modelName>DS</modelName>
    <UDN>uuid:oh-fixed-xml</UDN>
    <serviceList>
      <service>
        <serviceType>urn:av-openhome-org:service:Playlist:1</serviceType>
        <controlURL>/oh/playlist</controlURL>
      </service>
    </serviceList>
  </device>
</root>"#;

        let oh_with_vol = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0">
  <device>
    <friendlyName>OpenHome Streamer</friendlyName>
    <manufacturer>TestAudio</manufacturer>
    <modelName>Streamer</modelName>
    <UDN>uuid:oh-vol-xml</UDN>
    <serviceList>
      <service>
        <serviceType>urn:av-openhome-org:service:Playlist:1</serviceType>
        <controlURL>/oh/playlist</controlURL>
      </service>
      <service>
        <serviceType>urn:av-openhome-org:service:Volume:1</serviceType>
        <controlURL>/oh/volume</controlURL>
      </service>
    </serviceList>
  </device>
</root>"#;

        let upnp_without_rc = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0">
  <device>
    <friendlyName>UPnP Fixed Transport</friendlyName>
    <manufacturer>TestAudio</manufacturer>
    <modelName>Bridge</modelName>
    <UDN>uuid:upnp-fixed-xml</UDN>
    <serviceList>
      <service>
        <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
        <controlURL>/upnp/avt</controlURL>
      </service>
    </serviceList>
  </device>
</root>"#;

        let upnp_with_rc = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0">
  <device>
    <friendlyName>UPnP Receiver</friendlyName>
    <manufacturer>TestAudio</manufacturer>
    <modelName>Receiver</modelName>
    <UDN>uuid:upnp-rc-xml</UDN>
    <serviceList>
      <service>
        <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
        <controlURL>/upnp/avt</controlURL>
      </service>
      <service>
        <serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType>
        <controlURL>/upnp/rc</controlURL>
      </service>
    </serviceList>
  </device>
</root>"#;

        let app = Router::new()
            .route("/desc/oh-no-vol.xml", get(move || async move { oh_without_vol }))
            .route("/desc/oh-vol.xml", get(move || async move { oh_with_vol }))
            .route("/desc/upnp-no-rc.xml", get(move || async move { upnp_without_rc }))
            .route("/desc/upnp-rc.xml", get(move || async move { upnp_with_rc }));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = Client::new();

        let d1 = inspect_device_description_url(&client, &format!("http://{addr}/desc/oh-no-vol.xml"), "ssdp")
            .await
            .unwrap()
            .unwrap();
        assert!(!d1.capabilities.supports_hardware_volume);

        let d2 = inspect_device_description_url(&client, &format!("http://{addr}/desc/oh-vol.xml"), "ssdp")
            .await
            .unwrap()
            .unwrap();
        assert!(d2.capabilities.supports_hardware_volume);

        let d3 = inspect_device_description_url(&client, &format!("http://{addr}/desc/upnp-no-rc.xml"), "ssdp")
            .await
            .unwrap()
            .unwrap();
        assert!(!d3.capabilities.supports_hardware_volume);

        let d4 = inspect_device_description_url(&client, &format!("http://{addr}/desc/upnp-rc.xml"), "ssdp")
            .await
            .unwrap()
            .unwrap();
        assert!(d4.capabilities.supports_hardware_volume);

        srv.abort();
    }

    #[tokio::test]
    async fn test_cross_origin_control_url_and_metadata_ssrf_rejected() {
        use axum::{Router, routing::get};

        let evil_xml = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0">
  <device>
    <friendlyName>Spoofed Renderer</friendlyName>
    <UDN>uuid:evil-control</UDN>
    <serviceList>
      <service>
        <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
        <controlURL>http://169.254.169.254/latest/meta-data</controlURL>
      </service>
    </serviceList>
  </device>
</root>"#;

        let app = Router::new().route("/desc.xml", get(move || async move { evil_xml }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = Client::new();
        // Cross-origin controlURL must be dropped, leaving no valid transport control URL
        let res = inspect_device_description_url(&client, &format!("http://{addr}/desc.xml"), "ssdp")
            .await
            .unwrap();
        assert!(res.is_none());

        // Direct cloud metadata URL must be rejected before issuing HTTP
        let ssrf = inspect_device_description_url(
            &client,
            "http://169.254.169.254/latest/meta-data",
            "ssdp",
        )
        .await;
        assert!(ssrf.is_err());

        srv.abort();
    }

    #[test]
    fn test_ssdp_search_targets_msearch_packet_and_location_parser() {
        assert!(super::SEARCH_TARGETS.contains(&"urn:schemas-upnp-org:device:MediaRenderer:1"));
        assert!(super::SEARCH_TARGETS.contains(&"urn:schemas-upnp-org:device:MediaRenderer:2"));
        assert!(super::SEARCH_TARGETS.contains(&"urn:av-openhome-org:service:Product:1"));
        assert!(super::SEARCH_TARGETS.contains(&"urn:av-openhome-org:service:Playlist:1"));
        assert!(super::SEARCH_TARGETS.contains(&"upnp:rootdevice"));

        let pkt = super::build_msearch_packet("upnp:rootdevice", 1);
        assert!(pkt.contains("MX: 1\r\n"));
        assert!(pkt.contains("ST: upnp:rootdevice\r\n"));

        let resp = b"HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=1800\r\nlocation: http://192.168.1.143:49152/description.xml\r\n\r\n";
        assert_eq!(
            super::parse_ssdp_location(resp).as_deref(),
            Some("http://192.168.1.143:49152/description.xml")
        );
        assert_eq!(
            super::parse_ssdp_location(b"HTTP/1.1 200 OK\r\nLocation: ftp://bad\r\n"),
            None
        );
    }

    #[test]
    fn test_unicast_ssdp_msearch_collects_multiple_locations() {
        let responder = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind mock SSDP socket");
        responder
            .set_read_timeout(Some(std::time::Duration::from_millis(500)))
            .unwrap();
        let target = match responder.local_addr().unwrap() {
            std::net::SocketAddr::V4(v4) => v4,
            std::net::SocketAddr::V6(_) => unreachable!(),
        };

        let srv = std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            let mut replied = false;
            while let Ok((n, src)) = responder.recv_from(&mut buf) {
                let text = String::from_utf8_lossy(&buf[..n]);
                if text.starts_with("M-SEARCH * HTTP/1.1") && !replied {
                    let oh = "HTTP/1.1 200 OK\r\nST: urn:av-openhome-org:service:Product:1\r\nLOCATION: http://192.168.1.167:49152/uuid-openhome/description.xml\r\n\r\n";
                    let av = "HTTP/1.1 200 OK\r\nST: urn:schemas-upnp-org:device:MediaRenderer:1\r\nLOCATION: http://192.168.1.167:49152/uuid-upnpav/description.xml\r\n\r\n";
                    let _ = responder.send_to(oh.as_bytes(), src);
                    let _ = responder.send_to(av.as_bytes(), src);
                    replied = true;
                }
            }
        });

        let locs =
            super::ssdp_unicast_msearch_addrs_sync(&[target], std::time::Duration::from_millis(180));
        assert_eq!(
            locs.get("http://192.168.1.167:49152/uuid-openhome/description.xml"),
            Some(&Some(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)))
        );
        assert_eq!(
            locs.get("http://192.168.1.167:49152/uuid-upnpav/description.xml"),
            Some(&Some(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)))
        );
        let _ = srv.join();
    }

    #[test]
    fn test_rewrite_location_with_responder_ip_handles_multihomed_and_blocks_ssrf() {
        let lan_ip = std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 42));
        assert_eq!(
            super::rewrite_location_with_responder_ip(
                "http://192.168.211.1:49152/uuid-abc/description.xml",
                lan_ip
            )
            .as_deref(),
            Some("http://192.168.1.42:49152/uuid-abc/description.xml")
        );
        // Same host returns None (no retry needed).
        assert_eq!(
            super::rewrite_location_with_responder_ip(
                "http://192.168.1.42:49152/uuid-abc/description.xml",
                lan_ip
            ),
            None
        );
        // Loopback and cloud metadata IPs must never be substituted.
        assert_eq!(
            super::rewrite_location_with_responder_ip(
                "http://192.168.211.1:49152/description.xml",
                std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
            ),
            None
        );
        assert_eq!(
            super::rewrite_location_with_responder_ip(
                "http://192.168.211.1:49152/description.xml",
                std::net::IpAddr::V4(std::net::Ipv4Addr::new(169, 254, 169, 254))
            ),
            None
        );
    }

    #[tokio::test]
    async fn test_combined_openhome_and_upnpav_xml_emits_both_protocols() {
        let combined_xml = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0">
  <device>
    <friendlyName>Office Volumio</friendlyName>
    <manufacturer>Volumio</manufacturer>
    <modelName>Rivo</modelName>
    <UDN>uuid:combined-volumio</UDN>
    <serviceList>
      <service>
        <serviceType>urn:av-openhome-org:service:Playlist:1</serviceType>
        <controlURL>/oh/playlist</controlURL>
      </service>
      <service>
        <serviceType>urn:av-openhome-org:service:Product:1</serviceType>
        <controlURL>/oh/custom-product</controlURL>
      </service>
      <service>
        <serviceType>urn:av-openhome-org:service:Time:1</serviceType>
        <controlURL>/oh/time</controlURL>
      </service>
      <service>
        <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
        <controlURL>/upnp/avt</controlURL>
      </service>
      <service>
        <serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType>
        <controlURL>/upnp/rc</controlURL>
      </service>
    </serviceList>
  </device>
</root>"#;

        let app = Router::new().route("/desc.xml", get(move || async move { combined_xml }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = Client::new();
        let url = format!("http://{addr}/desc.xml");
        let all = super::inspect_device_description_url_all(&client, &url, "ssdp")
            .await
            .unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].renderer_kind, resonance_core::RendererKind::OpenHome);
        assert_eq!(all[0].id, "uuid:combined-volumio");
        assert!(!all[0].capabilities.supports_hardware_volume);
        assert_eq!(
            super::lookup_openhome_product_url(all[0].openhome_playlist_url.as_deref().unwrap())
                .as_deref(),
            Some(format!("http://{addr}/oh/custom-product").as_str())
        );
        assert_eq!(all[1].renderer_kind, resonance_core::RendererKind::UpnpAv);
        assert_eq!(all[1].id, "uuid:combined-volumio:upnpav");
        assert!(all[1].capabilities.supports_hardware_volume);

        // Single-device wrapper keeps OpenHome primary for backward compatibility.
        let primary = inspect_device_description_url(&client, &url, "ssdp")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(primary.renderer_kind, resonance_core::RendererKind::OpenHome);

        srv.abort();
    }
}
