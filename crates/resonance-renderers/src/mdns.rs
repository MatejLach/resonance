//! Pure-Rust RFC 6762 / RFC 6763 mDNS + DNS-SD wire codec, LAN service browser,
//! and lightweight service advertiser (zero C/Avahi dependency).

use socket2::{Domain, Protocol, Socket, Type};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tracing::{debug, warn};

pub const MDNS_ADDR: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
pub const MDNS_PORT: u16 = 5353;

pub const DNS_TYPE_A: u16 = 1;
pub const DNS_TYPE_PTR: u16 = 12;
pub const DNS_TYPE_TXT: u16 = 16;
pub const DNS_TYPE_AAAA: u16 = 28;
pub const DNS_TYPE_SRV: u16 = 33;
pub const DNS_CLASS_IN: u16 = 1;

/// Enumerate active non-loopback IPv4 LAN interface addresses for multi-interface multicast.
pub fn local_ipv4_interfaces() -> Vec<Ipv4Addr> {
    let mut routed = Vec::new();
    let mut link_local = Vec::new();
    let mut seen = HashSet::new();

    if let Ok(netifas) = local_ip_address::list_afinet_netifas() {
        for (_name, ip) in netifas {
            if let IpAddr::V4(v4) = ip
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

/// A resolved DNS-SD service discovered via mDNS on the local network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdnsServiceRecord {
    pub service_type: String,
    pub instance_name: String,
    pub host_name: String,
    pub ip: IpAddr,
    pub port: u16,
    pub txt: HashMap<String, String>,
}

/// Raw parsed DNS resource record (subset used by mDNS/DNS-SD).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DnsRdata {
    Ptr(String),
    Srv {
        priority: u16,
        weight: u16,
        port: u16,
        target: String,
    },
    Txt(HashMap<String, String>),
    A(Ipv4Addr),
    Aaaa(std::net::Ipv6Addr),
    Other(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsRecord {
    pub name: String,
    pub rtype: u16,
    pub ttl: u32,
    pub rdata: DnsRdata,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsQuestion {
    pub name: String,
    pub qtype: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsPacket {
    pub id: u16,
    pub is_response: bool,
    pub questions: Vec<DnsQuestion>,
    pub answers: Vec<DnsRecord>,
}

/// Encode a DNS domain name into length-prefixed labels ending with a zero byte.
pub fn encode_dns_name(name: &str, out: &mut Vec<u8>) {
    for label in name.trim_end_matches('.').split('.') {
        if label.is_empty() {
            continue;
        }
        let bytes = label.as_bytes();
        let len = bytes.len().min(63);
        out.push(len as u8);
        out.extend_from_slice(&bytes[..len]);
    }
    out.push(0);
}

/// Decode a DNS domain name supporting RFC 1035 compression pointers (`0xC0..`).
pub fn decode_dns_name(packet: &[u8], mut offset: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut jumped = false;
    let mut end_offset = offset;
    let mut hops = 0usize;
    let mut total_bytes = 0usize;

    loop {
        if offset >= packet.len() || hops > 64 {
            return None;
        }
        let len = packet[offset];
        if len == 0 {
            if !jumped {
                end_offset = offset + 1;
            }
            break;
        } else if (len & 0xC0) == 0xC0 {
            if offset + 1 >= packet.len() {
                return None;
            }
            let ptr = (((len & 0x3F) as usize) << 8) | (packet[offset + 1] as usize);
            if !jumped {
                end_offset = offset + 2;
                jumped = true;
            }
            offset = ptr;
            hops += 1;
        } else if (len & 0xC0) != 0 {
            // Reserved RFC 1035 label type bits (0x40 / 0x80) are invalid in standard mDNS names.
            return None;
        } else {
            let l = len as usize;
            total_bytes = total_bytes.saturating_add(l + 1);
            if total_bytes > 255 {
                return None;
            }
            offset += 1;
            if offset + l > packet.len() {
                return None;
            }
            let label = String::from_utf8_lossy(&packet[offset..offset + l]).to_string();
            labels.push(label);
            offset += l;
            if !jumped {
                end_offset = offset;
            }
        }
    }

    Some((labels.join("."), end_offset))
}

/// Build an mDNS query packet for one or more `(name, qtype)` questions.
/// When `unicast_response` is true, sets the RFC 6762 QU bit (`0x8000`) on `QCLASS`.
pub fn build_mdns_query(questions: &[(&str, u16)], unicast_response: bool) -> Vec<u8> {
    let mut buf = Vec::with_capacity(12 + questions.len() * 48);
    // Header: ID=0, Flags=0 (standard query), QDCOUNT, ANCOUNT=0, NSCOUNT=0, ARCOUNT=0
    buf.extend_from_slice(&0u16.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());
    buf.extend_from_slice(&(questions.len() as u16).to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());

    let qclass = if unicast_response {
        DNS_CLASS_IN | 0x8000
    } else {
        DNS_CLASS_IN
    };
    for (name, qtype) in questions {
        encode_dns_name(name, &mut buf);
        buf.extend_from_slice(&qtype.to_be_bytes());
        buf.extend_from_slice(&qclass.to_be_bytes());
    }
    buf
}

/// Build an mDNS PTR query packet for one or more DNS-SD service types (e.g. `_googlecast._tcp.local`).
pub fn build_mdns_ptr_query(service_types: &[&str]) -> Vec<u8> {
    let questions: Vec<(&str, u16)> = service_types
        .iter()
        .map(|svc| (*svc, DNS_TYPE_PTR))
        .collect();
    build_mdns_query(&questions, true)
}

/// Build an unsolicited / solicited mDNS response packet advertising a service (PTR + SRV + TXT + A).
pub fn build_mdns_service_response(service: &MdnsServiceRecord, ttl: u32) -> Vec<u8> {
    let svc_type = service.service_type.trim_end_matches('.');
    let full_instance = if service.instance_name.ends_with(svc_type) {
        service.instance_name.trim_end_matches('.').to_string()
    } else {
        format!("{}.{svc_type}", service.instance_name.trim_end_matches('.'))
    };
    let host = service.host_name.trim_end_matches('.');

    let mut records: Vec<(&str, u16, Vec<u8>)> = Vec::new();

    // PTR: <service_type> -> <instance>.<service_type>
    let mut ptr_rdata = Vec::new();
    encode_dns_name(&full_instance, &mut ptr_rdata);
    records.push((svc_type, DNS_TYPE_PTR, ptr_rdata));

    // SRV: <instance>.<service_type> -> host:port
    let mut srv_rdata = Vec::new();
    srv_rdata.extend_from_slice(&0u16.to_be_bytes()); // priority
    srv_rdata.extend_from_slice(&0u16.to_be_bytes()); // weight
    srv_rdata.extend_from_slice(&service.port.to_be_bytes());
    encode_dns_name(host, &mut srv_rdata);
    records.push((&full_instance, DNS_TYPE_SRV, srv_rdata));

    // TXT: key=value pairs
    let mut txt_rdata = Vec::new();
    if service.txt.is_empty() {
        txt_rdata.push(0);
    } else {
        let mut pairs: Vec<(&String, &String)> = service.txt.iter().collect();
        pairs.sort_by_key(|(k, _)| *k);
        for (k, v) in pairs {
            let entry = if v.is_empty() {
                k.clone()
            } else {
                format!("{k}={v}")
            };
            let bytes = entry.as_bytes();
            let len = bytes.len().min(255);
            txt_rdata.push(len as u8);
            txt_rdata.extend_from_slice(&bytes[..len]);
        }
    }
    records.push((&full_instance, DNS_TYPE_TXT, txt_rdata));

    // A or AAAA record
    match service.ip {
        IpAddr::V4(v4) => records.push((host, DNS_TYPE_A, v4.octets().to_vec())),
        IpAddr::V6(v6) => records.push((host, DNS_TYPE_AAAA, v6.octets().to_vec())),
    }

    let mut buf = Vec::with_capacity(256);
    buf.extend_from_slice(&0u16.to_be_bytes()); // ID
    buf.extend_from_slice(&0x8400u16.to_be_bytes()); // QR=1, AA=1
    buf.extend_from_slice(&0u16.to_be_bytes()); // QDCOUNT
    buf.extend_from_slice(&(records.len() as u16).to_be_bytes()); // ANCOUNT
    buf.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
    buf.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT

    for (name, rtype, rdata) in records {
        encode_dns_name(name, &mut buf);
        buf.extend_from_slice(&rtype.to_be_bytes());
        buf.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        buf.extend_from_slice(&ttl.to_be_bytes());
        buf.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
        buf.extend_from_slice(&rdata);
    }

    buf
}

/// Parse an incoming DNS/mDNS packet into questions and answer/additional resource records.
pub fn parse_dns_packet(packet: &[u8]) -> Option<DnsPacket> {
    if packet.len() < 12 {
        return None;
    }
    let id = u16::from_be_bytes([packet[0], packet[1]]);
    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    let is_response = (flags & 0x8000) != 0;
    let qdcount = u16::from_be_bytes([packet[4], packet[5]]) as usize;
    let ancount = u16::from_be_bytes([packet[6], packet[7]]) as usize;
    let nscount = u16::from_be_bytes([packet[8], packet[9]]) as usize;
    let arcount = u16::from_be_bytes([packet[10], packet[11]]) as usize;

    let mut offset = 12usize;
    let mut questions = Vec::with_capacity(qdcount.min(64));
    for _ in 0..qdcount {
        let (name, next) = decode_dns_name(packet, offset)?;
        if next + 4 > packet.len() {
            return None;
        }
        let qtype = u16::from_be_bytes([packet[next], packet[next + 1]]);
        offset = next + 4;
        questions.push(DnsQuestion { name, qtype });
    }

    let total_rrs = ancount.saturating_add(nscount).saturating_add(arcount);
    let mut answers = Vec::with_capacity(total_rrs.min(64));
    for _ in 0..total_rrs {
        let (name, next) = decode_dns_name(packet, offset)?;
        if next + 10 > packet.len() {
            break;
        }
        let rtype = u16::from_be_bytes([packet[next], packet[next + 1]]);
        let ttl = u32::from_be_bytes([
            packet[next + 4],
            packet[next + 5],
            packet[next + 6],
            packet[next + 7],
        ]);
        let rdlen = u16::from_be_bytes([packet[next + 8], packet[next + 9]]) as usize;
        let rdata_start = next + 10;
        let rdata_end = rdata_start + rdlen;
        if rdata_end > packet.len() {
            break;
        }
        let rdata_slice = &packet[rdata_start..rdata_end];
        let rdata = match rtype {
            DNS_TYPE_PTR => match decode_dns_name(packet, rdata_start) {
                Some((target, _)) => DnsRdata::Ptr(target),
                None => DnsRdata::Other(rdata_slice.to_vec()),
            },
            DNS_TYPE_SRV if rdlen >= 6 => {
                let priority = u16::from_be_bytes([rdata_slice[0], rdata_slice[1]]);
                let weight = u16::from_be_bytes([rdata_slice[2], rdata_slice[3]]);
                let port = u16::from_be_bytes([rdata_slice[4], rdata_slice[5]]);
                match decode_dns_name(packet, rdata_start + 6) {
                    Some((target, _)) => DnsRdata::Srv {
                        priority,
                        weight,
                        port,
                        target,
                    },
                    None => DnsRdata::Other(rdata_slice.to_vec()),
                }
            }
            DNS_TYPE_TXT => DnsRdata::Txt(parse_txt_rdata(rdata_slice)),
            DNS_TYPE_A if rdlen == 4 => DnsRdata::A(Ipv4Addr::new(
                rdata_slice[0],
                rdata_slice[1],
                rdata_slice[2],
                rdata_slice[3],
            )),
            DNS_TYPE_AAAA if rdlen == 16 => {
                let mut octets = [0u8; 16];
                octets.copy_from_slice(rdata_slice);
                DnsRdata::Aaaa(std::net::Ipv6Addr::from(octets))
            }
            _ => DnsRdata::Other(rdata_slice.to_vec()),
        };

        answers.push(DnsRecord {
            name,
            rtype,
            ttl,
            rdata,
        });
        offset = rdata_end;
    }

    Some(DnsPacket {
        id,
        is_response,
        questions,
        answers,
    })
}

fn parse_txt_rdata(mut slice: &[u8]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    while !slice.is_empty() {
        let len = slice[0] as usize;
        slice = &slice[1..];
        if len == 0 || len > slice.len() {
            break;
        }
        let item = String::from_utf8_lossy(&slice[..len]);
        if let Some((k, v)) = item.split_once('=') {
            map.insert(k.to_string(), v.to_string());
        } else if !item.is_empty() {
            map.insert(item.to_string(), String::new());
        }
        slice = &slice[len..];
    }
    map
}

/// Correlate collected PTR, SRV, TXT, and A/AAAA records into complete [`MdnsServiceRecord`]s.
pub fn assemble_services(
    records: &[DnsRecord],
    service_types: &[&str],
) -> Vec<MdnsServiceRecord> {
    let tagged: Vec<(DnsRecord, Option<IpAddr>)> =
        records.iter().cloned().map(|r| (r, None)).collect();
    assemble_services_with_sources(&tagged, service_types)
}

/// Correlate collected mDNS records (each optionally tagged with the sender's UDP IP)
/// into complete [`MdnsServiceRecord`]s. Falls back to the responder's source IP when
/// an Avahi/mDNS responder omits the `A` record from its additional section.
pub fn assemble_services_with_sources(
    records: &[(DnsRecord, Option<IpAddr>)],
    service_types: &[&str],
) -> Vec<MdnsServiceRecord> {
    let wanted: Vec<String> = service_types
        .iter()
        .map(|s| s.trim_end_matches('.').to_ascii_lowercase())
        .collect();

    let mut ptr_to_svc: HashMap<String, String> = HashMap::new();
    let mut srvs: HashMap<String, (String, u16)> = HashMap::new();
    let mut txts: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut ips: HashMap<String, Vec<IpAddr>> = HashMap::new();
    let mut inst_source_ips: HashMap<String, IpAddr> = HashMap::new();
    let mut canonical_names: HashMap<String, String> = HashMap::new();

    for (rr, src_ip) in records {
        if rr.ttl == 0 {
            continue;
        }
        let name_lc = rr.name.trim_end_matches('.').to_ascii_lowercase();
        match &rr.rdata {
            DnsRdata::Ptr(instance) => {
                if wanted.contains(&name_lc) {
                    let inst_lc = instance.trim_end_matches('.').to_ascii_lowercase();
                    ptr_to_svc.insert(inst_lc.clone(), name_lc);
                    canonical_names
                        .entry(inst_lc.clone())
                        .or_insert_with(|| instance.trim_end_matches('.').to_string());
                    if let Some(ip) = *src_ip {
                        inst_source_ips.entry(inst_lc).or_insert(ip);
                    }
                }
            }
            DnsRdata::Srv { port, target, .. } => {
                srvs.insert(
                    name_lc.clone(),
                    (target.trim_end_matches('.').to_string(), *port),
                );
                canonical_names
                    .entry(name_lc.clone())
                    .or_insert_with(|| rr.name.trim_end_matches('.').to_string());
                if let Some(ip) = *src_ip {
                    inst_source_ips.insert(name_lc, ip);
                }
            }
            DnsRdata::Txt(map) => {
                txts.entry(name_lc).or_default().extend(map.clone());
            }
            DnsRdata::A(v4) => {
                let entry = ips.entry(name_lc).or_default();
                let ip = IpAddr::V4(*v4);
                if !entry.contains(&ip) {
                    entry.push(ip);
                }
            }
            DnsRdata::Aaaa(v6) => {
                let entry = ips.entry(name_lc).or_default();
                let ip = IpAddr::V6(*v6);
                if !entry.contains(&ip) {
                    entry.push(ip);
                }
            }
            DnsRdata::Other(_) => {}
        }
    }

    // Also include SRV records whose suffix matches one of `wanted` even if PTR arrived separately.
    for inst_lc in srvs.keys() {
        if !ptr_to_svc.contains_key(inst_lc) {
            for svc in &wanted {
                let suffix = format!(".{svc}");
                if inst_lc.ends_with(&suffix) && inst_lc.len() > suffix.len() {
                    ptr_to_svc.insert(inst_lc.clone(), svc.clone());
                    break;
                }
            }
        }
    }

    let mut out = Vec::new();
    for (inst_lc, svc_type) in ptr_to_svc {
        let Some((host_name, port)) = srvs.get(&inst_lc) else {
            continue;
        };
        let host_lc = host_name.to_ascii_lowercase();
        let src_ip = inst_source_ips.get(&inst_lc).copied();
        let chosen_ip = if let Some(host_ips) = ips.get(&host_lc) {
            // Prefer the UDP responder IP when it matches one of the host's advertised records
            // so secondary interfaces (hotspot/docker/AP) do not shadow the reachable LAN IP.
            src_ip
                .filter(|s| host_ips.contains(s))
                .or_else(|| {
                    host_ips
                        .iter()
                        .copied()
                        .find(|ip| matches!(ip, IpAddr::V4(v4) if !v4.is_link_local()))
                })
                .or_else(|| host_ips.iter().copied().find(IpAddr::is_ipv4))
                .or(src_ip)
                .or_else(|| host_ips.first().copied())
        } else {
            src_ip
        };
        let Some(ip) = chosen_ip else {
            continue;
        };
        let full_name = canonical_names
            .get(&inst_lc)
            .cloned()
            .unwrap_or_else(|| inst_lc.clone());
        let suffix = format!(".{svc_type}");
        let instance_name = if full_name.to_ascii_lowercase().ends_with(&suffix) {
            full_name[..full_name.len() - suffix.len()].to_string()
        } else {
            full_name
        };

        out.push(MdnsServiceRecord {
            service_type: svc_type,
            instance_name,
            host_name: host_name.clone(),
            ip,
            port: *port,
            txt: txts.get(&inst_lc).cloned().unwrap_or_default(),
        });
    }

    out.sort_by(|a, b| a.instance_name.cmp(&b.instance_name));
    out
}

/// Inspect collected mDNS records and return missing `(name, qtype)` follow-up queries
/// for any `PTR` without an `SRV`/`TXT` record or any `SRV` target without an `A` record.
pub fn collect_missing_followups(
    records: &[(DnsRecord, Option<IpAddr>)],
    service_types: &[&str],
) -> Vec<(String, u16)> {
    let wanted: Vec<String> = service_types
        .iter()
        .map(|s| s.trim_end_matches('.').to_ascii_lowercase())
        .collect();

    let mut ptr_instances: HashMap<String, String> = HashMap::new();
    let mut srvs: HashMap<String, String> = HashMap::new();
    let mut has_txt: HashSet<String> = HashSet::new();
    let mut has_a: HashSet<String> = HashSet::new();

    for (rr, _) in records {
        if rr.ttl == 0 {
            continue;
        }
        let name_lc = rr.name.trim_end_matches('.').to_ascii_lowercase();
        match &rr.rdata {
            DnsRdata::Ptr(instance) => {
                if wanted.contains(&name_lc) {
                    let clean = instance.trim_end_matches('.').to_string();
                    ptr_instances
                        .entry(clean.to_ascii_lowercase())
                        .or_insert(clean);
                }
            }
            DnsRdata::Srv { target, .. } => {
                let target_clean = target.trim_end_matches('.').to_string();
                srvs.insert(name_lc.clone(), target_clean);
                for svc in &wanted {
                    let suffix = format!(".{svc}");
                    if name_lc.ends_with(&suffix) && name_lc.len() > suffix.len() {
                        ptr_instances
                            .entry(name_lc.clone())
                            .or_insert_with(|| rr.name.trim_end_matches('.').to_string());
                        break;
                    }
                }
            }
            DnsRdata::Txt(_) => {
                has_txt.insert(name_lc);
            }
            DnsRdata::A(_) => {
                has_a.insert(name_lc);
            }
            DnsRdata::Aaaa(_) | DnsRdata::Other(_) => {}
        }
    }

    let mut followups = Vec::new();
    let mut seen = HashSet::new();
    for (inst_lc, inst_canonical) in &ptr_instances {
        if !srvs.contains_key(inst_lc) && seen.insert((inst_lc.clone(), DNS_TYPE_SRV)) {
            followups.push((inst_canonical.clone(), DNS_TYPE_SRV));
        }
        if !has_txt.contains(inst_lc) && seen.insert((inst_lc.clone(), DNS_TYPE_TXT)) {
            followups.push((inst_canonical.clone(), DNS_TYPE_TXT));
        }
        if let Some(target) = srvs.get(inst_lc) {
            let target_lc = target.to_ascii_lowercase();
            if !target_lc.is_empty()
                && !has_a.contains(&target_lc)
                && seen.insert((target_lc, DNS_TYPE_A))
            {
                followups.push((target.clone(), DNS_TYPE_A));
            }
        }
    }

    followups
}

fn send_mdns_on_all_interfaces(
    sock: &std::net::UdpSocket,
    ifaces: &[Ipv4Addr],
    dest: SocketAddr,
    packet: &[u8],
) {
    for &iface in ifaces {
        if !iface.is_unspecified() {
            let _ = socket2::SockRef::from(sock).set_multicast_if_v4(&iface);
        }
        let _ = sock.send_to(packet, dest);
    }
}

fn bind_mdns_multicast_listener(ifaces: &[Ipv4Addr]) -> Option<std::net::UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).ok()?;
    let _ = socket.set_reuse_address(true);
    #[cfg(unix)]
    let _ = socket.set_reuse_port(true);
    socket
        .bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, MDNS_PORT).into())
        .ok()?;
    let mut joined_any = false;
    for &iface in ifaces {
        if socket.join_multicast_v4(&MDNS_ADDR, &iface).is_ok() {
            joined_any = true;
        }
    }
    if !joined_any {
        let _ = socket.join_multicast_v4(&MDNS_ADDR, &Ipv4Addr::UNSPECIFIED);
    }
    let std_sock: std::net::UdpSocket = socket.into();
    let _ = std_sock.set_nonblocking(true);
    Some(std_sock)
}

/// Broadcast an mDNS PTR query on `224.0.0.251:5353` across all LAN interfaces and collect
/// resolved DNS-SD services (receiving both multicast `:5353` and unicast `QU` responses).
pub async fn discover_mdns_services(
    service_types: &[&str],
    timeout: Duration,
) -> Vec<MdnsServiceRecord> {
    let owned: Vec<String> = service_types.iter().map(|s| (*s).to_string()).collect();
    tokio::task::spawn_blocking(move || discover_mdns_sync(&owned, timeout))
        .await
        .unwrap_or_default()
}

fn discover_mdns_sync(service_types: &[String], timeout: Duration) -> Vec<MdnsServiceRecord> {
    if service_types.is_empty() {
        return Vec::new();
    }
    let refs: Vec<&str> = service_types.iter().map(|s| s.as_str()).collect();
    let ptr_questions: Vec<(&str, u16)> = refs.iter().map(|s| (*s, DNS_TYPE_PTR)).collect();
    let query_qu = build_mdns_query(&ptr_questions, true);
    let query_qm = build_mdns_query(&ptr_questions, false);

    let ifaces = local_ipv4_interfaces();

    let Ok(socket) = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)) else {
        warn!("failed to create UDP socket for mDNS browse");
        return Vec::new();
    };
    let _ = socket.set_reuse_address(true);
    if socket
        .bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into())
        .is_err()
    {
        return Vec::new();
    }
    let send_sock: std::net::UdpSocket = socket.into();
    let _ = send_sock.set_nonblocking(true);

    // Bind a shared multicast listener on UDP 5353 (coexisting with Avahi/mDNSResponder via
    // SO_REUSEADDR + SO_REUSEPORT) so multicast-only responders are received reliably.
    let mcast_sock = bind_mdns_multicast_listener(&ifaces);
    let dest = SocketAddr::V4(SocketAddrV4::new(MDNS_ADDR, MDNS_PORT));

    let send_query_burst = |qu_pkt: &[u8], qm_pkt: &[u8]| {
        send_mdns_on_all_interfaces(&send_sock, &ifaces, dest, qu_pkt);
        if mcast_sock.is_some() {
            send_mdns_on_all_interfaces(&send_sock, &ifaces, dest, qm_pkt);
        }
    };

    send_query_burst(&query_qu, &query_qm);

    let start = Instant::now();
    let deadline = start + timeout;
    let retry_1 = start + timeout / 3;
    let retry_2 = start + (timeout * 2) / 3;
    let mut sent_retry_1 = false;
    let mut sent_retry_2 = timeout < Duration::from_millis(1200);
    let mut sent_followups: HashSet<(String, u16)> = HashSet::new();

    let mut all_records: Vec<(DnsRecord, Option<IpAddr>)> = Vec::new();
    let mut buf = [0u8; 4096];

    while Instant::now() < deadline {
        let now = Instant::now();
        if !sent_retry_1 && now >= retry_1 {
            send_query_burst(&query_qu, &query_qm);
            sent_retry_1 = true;
        }
        if !sent_retry_2 && now >= retry_2 {
            send_query_burst(&query_qu, &query_qm);
            sent_retry_2 = true;
        }

        let mut received_any = false;
        let mut added_records = false;

        let mut drain_socket = |sock: &std::net::UdpSocket| {
            while let Ok((n, src)) = sock.recv_from(&mut buf) {
                received_any = true;
                if let Some(pkt) = parse_dns_packet(&buf[..n])
                    && pkt.is_response
                    && !pkt.answers.is_empty()
                {
                    added_records = true;
                    for ans in pkt.answers {
                        all_records.push((ans, Some(src.ip())));
                    }
                }
            }
        };

        drain_socket(&send_sock);
        if let Some(ref ms) = mcast_sock {
            drain_socket(ms);
        }

        if added_records {
            let missing = collect_missing_followups(&all_records, &refs);
            let pending: Vec<(String, u16)> = missing
                .into_iter()
                .filter(|(name, qtype)| sent_followups.insert((name.to_ascii_lowercase(), *qtype)))
                .collect();
            if !pending.is_empty() {
                for chunk in pending.chunks(8) {
                    let qs: Vec<(&str, u16)> =
                        chunk.iter().map(|(n, qt)| (n.as_str(), *qt)).collect();
                    let fq_qu = build_mdns_query(&qs, true);
                    let fq_qm = build_mdns_query(&qs, false);
                    send_query_burst(&fq_qu, &fq_qm);
                }
            }
        }

        if !received_any {
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    assemble_services_with_sources(&all_records, &refs)
}

/// Lightweight background mDNS responder that advertises a service on `224.0.0.251:5353`
/// (used by `resonance-bridge` so `resonance-server` discovers it automatically on the LAN).
pub struct MdnsAdvertiser {
    stop: Arc<AtomicBool>,
}

impl MdnsAdvertiser {
    pub fn spawn(service: MdnsServiceRecord) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let svc_type_lc = service.service_type.trim_end_matches('.').to_ascii_lowercase();
        let response_pkt = build_mdns_service_response(&service, 120);

        std::thread::Builder::new()
            .name("resonance-mdns-advertiser".into())
            .spawn(move || {
                let ifaces = local_ipv4_interfaces();
                let Ok(socket) = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)) else {
                    debug!("mDNS advertiser could not create UDP socket");
                    return;
                };
                let _ = socket.set_reuse_address(true);
                #[cfg(unix)]
                let _ = socket.set_reuse_port(true);
                let _ = socket.set_read_timeout(Some(Duration::from_millis(250)));

                // Bind to 5353 if available; fall back to ephemeral port for periodic announcements.
                let bound_5353 = socket
                    .bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, MDNS_PORT).into())
                    .is_ok();
                if !bound_5353
                    && socket
                        .bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into())
                        .is_err()
                {
                    return;
                }
                let mut joined_any = false;
                for &iface in &ifaces {
                    if socket.join_multicast_v4(&MDNS_ADDR, &iface).is_ok() {
                        joined_any = true;
                    }
                }
                if !joined_any {
                    let _ = socket.join_multicast_v4(&MDNS_ADDR, &Ipv4Addr::UNSPECIFIED);
                }

                let std_sock: std::net::UdpSocket = socket.into();
                let mcast = SocketAddr::V4(SocketAddrV4::new(MDNS_ADDR, MDNS_PORT));
                send_mdns_on_all_interfaces(&std_sock, &ifaces, mcast, &response_pkt);
                let mut last_announce = Instant::now();
                let mut buf = [0u8; 2048];

                while !stop_bg.load(Ordering::Relaxed) {
                    if last_announce.elapsed() >= Duration::from_secs(20) {
                        send_mdns_on_all_interfaces(&std_sock, &ifaces, mcast, &response_pkt);
                        last_announce = Instant::now();
                    }
                    if let Ok((n, src)) = std_sock.recv_from(&mut buf)
                        && let Some(pkt) = parse_dns_packet(&buf[..n])
                        && !pkt.is_response
                        && pkt.questions.iter().any(|q| {
                            q.name.trim_end_matches('.').eq_ignore_ascii_case(&svc_type_lc)
                        })
                    {
                        send_mdns_on_all_interfaces(&std_sock, &ifaces, mcast, &response_pkt);
                        if src.port() != MDNS_PORT {
                            let _ = std_sock.send_to(&response_pkt, src);
                        }
                    }
                }

                // Send goodbye packet (TTL=0) on clean shutdown
                let goodbye = build_mdns_service_response(&service, 0);
                send_mdns_on_all_interfaces(&std_sock, &ifaces, mcast, &goodbye);
            })
            .ok();

        Self { stop }
    }
}

impl Drop for MdnsAdvertiser {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mdns_ptr_query_and_service_response_roundtrip() {
        let query = build_mdns_ptr_query(&["_googlecast._tcp.local", "_raop._tcp.local"]);
        let parsed_q = parse_dns_packet(&query).expect("valid query packet");
        assert!(!parsed_q.is_response);
        assert_eq!(parsed_q.questions.len(), 2);
        assert_eq!(parsed_q.questions[0].name, "_googlecast._tcp.local");
        assert_eq!(parsed_q.questions[0].qtype, DNS_TYPE_PTR);
        assert_eq!(parsed_q.questions[1].name, "_raop._tcp.local");

        let mut txt = HashMap::new();
        txt.insert("fn".into(), "KEF LS50 Wireless II".into());
        txt.insert("md".into(), "LS50W2".into());
        txt.insert("id".into(), "abc123".into());
        let svc = MdnsServiceRecord {
            service_type: "_googlecast._tcp.local".into(),
            instance_name: "KEF-LS50W2".into(),
            host_name: "kef-ls50.local".into(),
            ip: IpAddr::V4(Ipv4Addr::new(192, 168, 1, 88)),
            port: 8009,
            txt,
        };

        let resp = build_mdns_service_response(&svc, 120);
        let parsed_r = parse_dns_packet(&resp).expect("valid response packet");
        assert!(parsed_r.is_response);
        assert_eq!(parsed_r.answers.len(), 4);

        let assembled = assemble_services(&parsed_r.answers, &["_googlecast._tcp.local"]);
        assert_eq!(assembled.len(), 1);
        assert_eq!(assembled[0].instance_name, "KEF-LS50W2");
        assert_eq!(assembled[0].ip, IpAddr::V4(Ipv4Addr::new(192, 168, 1, 88)));
        assert_eq!(assembled[0].port, 8009);
        assert_eq!(
            assembled[0].txt.get("fn").map(String::as_str),
            Some("KEF LS50 Wireless II")
        );
    }

    #[test]
    fn test_dns_name_compression_pointer_decoding() {
        // Construct a packet with a compressed pointer at offset 16 pointing back to offset 12 ("local.")
        let mut pkt = vec![0u8; 12];
        // offset 12: "\x05local\x00" (7 bytes -> ends at 19)
        pkt.extend_from_slice(&[5, b'l', b'o', b'c', b'a', b'l', 0]);
        // offset 19: "\x04test\xC0\x0C" -> "test.local"
        pkt.extend_from_slice(&[4, b't', b'e', b's', b't', 0xC0, 12]);

        let (name, next) = decode_dns_name(&pkt, 19).expect("decode compressed name");
        assert_eq!(name, "test.local");
        assert_eq!(next, 26);
    }

    #[test]
    fn test_mdns_source_ip_fallback_followups_and_case_insensitive_volumio_service() {
        let sender_ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 143));
        let mut txt = HashMap::new();
        txt.insert("volumioName".into(), "Bedroom Rivo Plus SE".into());
        txt.insert("UUID".into(), "74fc5993-055d-40ca-b818-9771a61b1662".into());

        // Avahi reply with PTR + SRV + TXT for _Volumio._tcp.local, omitting the A record,
        // plus a PTR-only reply for _raop._tcp.local and a TTL=0 goodbye record.
        let records = vec![
            (
                DnsRecord {
                    name: "_Volumio._tcp.local".into(),
                    rtype: DNS_TYPE_PTR,
                    ttl: 120,
                    rdata: DnsRdata::Ptr("Bedroom Rivo Plus SE._Volumio._tcp.local".into()),
                },
                Some(sender_ip),
            ),
            (
                DnsRecord {
                    name: "Bedroom Rivo Plus SE._Volumio._tcp.local".into(),
                    rtype: DNS_TYPE_SRV,
                    ttl: 120,
                    rdata: DnsRdata::Srv {
                        priority: 0,
                        weight: 0,
                        port: 3000,
                        target: "bedroom-rivo-plus-se.local".into(),
                    },
                },
                Some(sender_ip),
            ),
            (
                DnsRecord {
                    name: "Bedroom Rivo Plus SE._Volumio._tcp.local".into(),
                    rtype: DNS_TYPE_TXT,
                    ttl: 120,
                    rdata: DnsRdata::Txt(txt),
                },
                Some(sender_ip),
            ),
            (
                DnsRecord {
                    name: "_raop._tcp.local".into(),
                    rtype: DNS_TYPE_PTR,
                    ttl: 120,
                    rdata: DnsRdata::Ptr(
                        "E4C43BF8AE66@Bedroom Rivo Plus SE._raop._tcp.local".into(),
                    ),
                },
                Some(sender_ip),
            ),
            (
                DnsRecord {
                    name: "Offline._Volumio._tcp.local".into(),
                    rtype: DNS_TYPE_SRV,
                    ttl: 0,
                    rdata: DnsRdata::Srv {
                        priority: 0,
                        weight: 0,
                        port: 3000,
                        target: "offline.local".into(),
                    },
                },
                Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 200))),
            ),
        ];

        let followups = collect_missing_followups(
            &records,
            &["_Volumio._tcp.local", "_raop._tcp.local"],
        );
        assert!(followups.contains(&("bedroom-rivo-plus-se.local".into(), DNS_TYPE_A)));
        assert!(followups.contains(&(
            "E4C43BF8AE66@Bedroom Rivo Plus SE._raop._tcp.local".into(),
            DNS_TYPE_SRV
        )));
        assert!(followups.contains(&(
            "E4C43BF8AE66@Bedroom Rivo Plus SE._raop._tcp.local".into(),
            DNS_TYPE_TXT
        )));

        // Even without an A record, assemble_services_with_sources resolves via UDP sender IP.
        let resolved = assemble_services_with_sources(&records, &["_Volumio._tcp.local"]);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].instance_name, "Bedroom Rivo Plus SE");
        assert_eq!(resolved[0].host_name, "bedroom-rivo-plus-se.local");
        assert_eq!(resolved[0].ip, sender_ip);
        assert_eq!(resolved[0].port, 3000);
        assert_eq!(
            resolved[0].txt.get("volumioName").map(String::as_str),
            Some("Bedroom Rivo Plus SE")
        );

        // Verify QU vs QM QCLASS encoding on build_mdns_query.
        let q_qu = build_mdns_query(&[("_Volumio._tcp.local", DNS_TYPE_PTR)], true);
        let q_qm = build_mdns_query(&[("_Volumio._tcp.local", DNS_TYPE_PTR)], false);
        assert_eq!(&q_qu[q_qu.len() - 2..], &(DNS_CLASS_IN | 0x8000).to_be_bytes());
        assert_eq!(&q_qm[q_qm.len() - 2..], &DNS_CLASS_IN.to_be_bytes());
    }

    #[test]
    fn test_mdns_multi_a_record_prefers_responder_ip_over_hotspot_interface() {
        let lan_ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50));
        let hotspot_ip = Ipv4Addr::new(192, 168, 211, 1);
        let records = vec![
            (
                DnsRecord {
                    name: "_Volumio._tcp.local".into(),
                    rtype: DNS_TYPE_PTR,
                    ttl: 120,
                    rdata: DnsRdata::Ptr("Living Volumio._Volumio._tcp.local".into()),
                },
                Some(lan_ip),
            ),
            (
                DnsRecord {
                    name: "Living Volumio._Volumio._tcp.local".into(),
                    rtype: DNS_TYPE_SRV,
                    ttl: 120,
                    rdata: DnsRdata::Srv {
                        priority: 0,
                        weight: 0,
                        port: 3000,
                        target: "living-volumio.local".into(),
                    },
                },
                Some(lan_ip),
            ),
            (
                DnsRecord {
                    name: "living-volumio.local".into(),
                    rtype: DNS_TYPE_A,
                    ttl: 120,
                    rdata: DnsRdata::A(Ipv4Addr::new(192, 168, 1, 50)),
                },
                Some(lan_ip),
            ),
            // Secondary hotspot/AP A record arriving last must not shadow the reachable LAN IP.
            (
                DnsRecord {
                    name: "living-volumio.local".into(),
                    rtype: DNS_TYPE_A,
                    ttl: 120,
                    rdata: DnsRdata::A(hotspot_ip),
                },
                Some(lan_ip),
            ),
        ];

        let resolved = assemble_services_with_sources(&records, &["_Volumio._tcp.local"]);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].ip, lan_ip);
    }

    #[test]
    fn test_mdns_parser_adversarial_and_deterministic_fuzz() {
        // Huge qdcount=65535 on short packet must fail fast without large allocation or panic.
        let mut huge_qd = vec![0u8; 16];
        huge_qd[4] = 0xFF;
        huge_qd[5] = 0xFF;
        assert!(parse_dns_packet(&huge_qd).is_none());

        // Self-referential compression pointer loop (0xC0 0x0C pointing back to offset 12).
        let mut loop_pkt = vec![0u8; 18];
        loop_pkt[5] = 1; // qdcount = 1
        loop_pkt[12] = 0xC0;
        loop_pkt[13] = 0x0C;
        assert!(parse_dns_packet(&loop_pkt).is_none());

        // Reserved label type bits (0x40 and 0x80) must be rejected cleanly.
        for bad_label in [0x40u8, 0x80] {
            let mut pkt = vec![0u8; 20];
            pkt[5] = 1;
            pkt[12] = bad_label | 0x03;
            pkt[13] = b'a';
            pkt[14] = b'b';
            pkt[15] = b'c';
            pkt[16] = 0;
            assert!(parse_dns_packet(&pkt).is_none());
        }

        // RFC 1035 >255-byte domain name must be rejected.
        let mut long_name = vec![0u8; 12];
        long_name[5] = 1; // qdcount = 1
        for _ in 0..5 {
            long_name.push(60);
            long_name.extend_from_slice(&[b'a'; 60]);
        }
        long_name.push(0);
        long_name.extend_from_slice(&[0, 12, 0, 1]);
        assert!(parse_dns_packet(&long_name).is_none());

        // Deterministic byte fuzz over 500 random packets.
        let mut seed: u64 = 0xDEAD_BEEF_CAFE_BABE;
        for _ in 0..500 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let len = (seed % 256) as usize;
            let mut pkt = Vec::with_capacity(len);
            for _ in 0..len {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                pkt.push((seed >> 32) as u8);
            }
            let _ = parse_dns_packet(&pkt);
        }
    }
}

