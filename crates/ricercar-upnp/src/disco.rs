//! Control point discovery: `M-SEARCH` on the chosen interface, device
//! descriptions, and the list of MediaServers and MediaRenderers found.

use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use quick_xml::Reader;
use quick_xml::events::Event;
use socket2::{Domain, Protocol, Socket, Type};
use url::Url;

use crate::client;
use crate::ssdp::{GROUP, Iface, PORT, Scope};
use crate::xml;

pub const MEDIA_SERVER: &str = "urn:schemas-upnp-org:device:MediaServer:1";
pub const MEDIA_RENDERER: &str = "urn:schemas-upnp-org:device:MediaRenderer:1";
pub const CONTENT_DIRECTORY: &str = "urn:schemas-upnp-org:service:ContentDirectory";
pub const AV_TRANSPORT: &str = "urn:schemas-upnp-org:service:AVTransport";
pub const RENDERING_CONTROL: &str = "urn:schemas-upnp-org:service:RenderingControl";
pub const CONNECTION_MANAGER: &str = "urn:schemas-upnp-org:service:ConnectionManager";

/// A service of a device, with absolute URLs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    /// `serviceType`, e.g. `urn:schemas-upnp-org:service:ContentDirectory:1`.
    pub kind: String,
    pub control: String,
    pub events: String,
}

/// A device as its description document tells it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// `UDN` without the `uuid:` prefix.
    pub udn: String,
    pub name: String,
    pub kind: String,
    pub manufacturer: String,
    pub model: String,
    pub location: String,
    pub services: Vec<Service>,
    /// The interface address the device was reached from.
    pub via: Option<Ipv4Addr>,
}

impl Device {
    pub fn is_server(&self) -> bool {
        self.kind
            .starts_with("urn:schemas-upnp-org:device:MediaServer:")
    }

    pub fn is_renderer(&self) -> bool {
        self.kind
            .starts_with("urn:schemas-upnp-org:device:MediaRenderer:")
    }

    /// The service of `urn` (without its version), in any version.
    pub fn service(&self, urn: &str) -> Option<&Service> {
        self.services
            .iter()
            .find(|s| s.kind.rsplit_once(':').is_some_and(|(k, _)| k == urn))
    }
}

/// Parse a device description fetched from `location`. `None` when it is no
/// device with a UDN.
pub fn parse_description(location: &str, text: &str) -> Option<Device> {
    let mut reader = Reader::from_str(text);
    let mut path: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut d = Device {
        udn: String::new(),
        name: String::new(),
        kind: String::new(),
        manufacturer: String::new(),
        model: String::new(),
        location: location.to_string(),
        services: Vec::new(),
        via: None,
    };
    let mut url_base = String::new();
    // (type, control, events) of the service being read.
    let mut svc: (String, String, String) = Default::default();
    let mut services: Vec<(String, String, String)> = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                path.push(e.local_name().as_ref().to_string());
                cur.clear();
            }
            Ok(Event::Text(t)) => cur.push_str(&t.into_inner()),
            Ok(Event::GeneralRef(r)) => cur.push_str(&xml::resolve_ref(&r)),
            Ok(Event::End(_)) => {
                let p: Vec<&str> = path.iter().map(String::as_str).collect();
                let v = cur.trim().to_string();
                match p.as_slice() {
                    ["root", "URLBase"] => url_base = v,
                    ["root", "device", "deviceType"] => d.kind = v,
                    ["root", "device", "friendlyName"] => d.name = v,
                    ["root", "device", "manufacturer"] => d.manufacturer = v,
                    ["root", "device", "modelName"] => d.model = v,
                    ["root", "device", "UDN"] => {
                        d.udn = v.strip_prefix("uuid:").unwrap_or(&v).to_string()
                    }
                    ["root", "device", "serviceList", "service", "serviceType"] => svc.0 = v,
                    ["root", "device", "serviceList", "service", "controlURL"] => svc.1 = v,
                    ["root", "device", "serviceList", "service", "eventSubURL"] => svc.2 = v,
                    ["root", "device", "serviceList", "service"] => {
                        services.push(std::mem::take(&mut svc))
                    }
                    _ => {}
                }
                cur.clear();
                path.pop();
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    if d.udn.is_empty() {
        return None;
    }
    // Relative URLs are relative to URLBase, else to the description's own.
    let base = Url::parse(&url_base)
        .or_else(|_| Url::parse(location))
        .ok()?;
    let abs = |u: &str| {
        if u.is_empty() {
            String::new()
        } else {
            base.join(u).map(|u| u.to_string()).unwrap_or_default()
        }
    };
    d.services = services
        .into_iter()
        .filter(|s| !s.0.is_empty() && !s.1.is_empty())
        .map(|s| Service {
            kind: s.0,
            control: abs(&s.1),
            events: abs(&s.2),
        })
        .collect();
    if d.name.is_empty() {
        d.name = d.model.clone();
    }
    Some(d)
}

/// Fetch and parse the description at `location`.
pub fn describe(bind: Option<Ipv4Addr>, location: &str) -> Option<Device> {
    let r = client::get(bind, location).ok()?;
    let mut d = parse_description(location, &r.text())?;
    d.via = bind;
    Some(d)
}

/// `LOCATION` of the answers to an M-SEARCH, one per device description.
pub(crate) fn locations_in(reply: &str) -> Option<String> {
    let mut lines = reply.lines();
    if !lines.next()?.contains("200") {
        return None;
    }
    lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("location"))
        .map(|(_, v)| v.trim().to_string())
}

/// Send an `M-SEARCH` for each of `sts` from `local` to `dst` and collect
/// the description URLs that answer within `wait`.
pub(crate) fn msearch(
    local: Ipv4Addr,
    dst: SocketAddr,
    sts: &[&str],
    wait: Duration,
) -> Vec<String> {
    let Ok(sock) = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)) else {
        return Vec::new();
    };
    // The answers come back to this port (`HTTP_PORT`), any if it is taken.
    let bind = |port| sock.bind(&SocketAddr::new(local.into(), port).into());
    if bind(crate::HTTP_PORT).or_else(|_| bind(0)).is_err() {
        return Vec::new();
    }
    let _ = sock.set_multicast_if_v4(&local);
    let _ = sock.set_multicast_ttl_v4(4);
    let sock: UdpSocket = sock.into();
    let mx = wait.as_secs().clamp(1, 5);
    for st in sts {
        let msg = format!(
            "M-SEARCH * HTTP/1.1\r\nHOST: {GROUP}:{PORT}\r\nMAN: \"ssdp:discover\"\r\nMX: {mx}\r\nST: {st}\r\nUSER-AGENT: {}\r\n\r\n",
            crate::http::SERVER
        );
        // UDP loses packets: twice.
        for _ in 0..2 {
            let _ = sock.send_to(msg.as_bytes(), dst);
        }
    }
    let end = Instant::now() + wait;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut buf = [0u8; 2048];
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() || sock.set_read_timeout(Some(left)).is_err() {
            break;
        }
        let Ok((n, _)) = sock.recv_from(&mut buf) else {
            break;
        };
        if let Some(l) = locations_in(&String::from_utf8_lossy(&buf[..n]))
            && seen.insert(l.clone())
        {
            out.push(l);
        }
    }
    out
}

/// Devices of `kinds` (device type URNs) found on the interfaces of `scope`,
/// plus those at the `extra` description URLs (networks where multicast does
/// not get through). Devices of `own` (ricercar's own UDNs) are left out.
pub fn discover(scope: Scope, kinds: &[&str], extra: &[String], own: &[String]) -> Vec<Device> {
    let wait = Duration::from_secs(3);
    let group = SocketAddr::new(GROUP.into(), PORT);
    let mut found: Vec<(Option<Ipv4Addr>, String)> = Vec::new();
    let ifaces: Vec<Iface> = scope.ifaces();
    std::thread::scope(|s| {
        let jobs: Vec<_> = ifaces
            .iter()
            .map(|i| {
                let ip = i.ip;
                s.spawn(move || (ip, msearch(ip, group, kinds, wait)))
            })
            .collect();
        for j in jobs {
            if let Ok((ip, locs)) = j.join() {
                found.extend(locs.into_iter().map(|l| (Some(ip), l)));
            }
        }
    });
    let via = match scope {
        Scope::One(i) => Some(i.ip),
        Scope::All => None,
    };
    found.extend(extra.iter().map(|u| (via, u.clone())));
    let mut seen_loc = HashSet::new();
    let mut seen_udn: HashSet<String> = own.iter().cloned().collect();
    let mut out = Vec::new();
    for (bind, loc) in found {
        if !seen_loc.insert(loc.clone()) {
            continue;
        }
        let Some(d) = describe(bind, &loc) else {
            continue;
        };
        if (d.is_server() || d.is_renderer()) && seen_udn.insert(d.udn.clone()) {
            out.push(d);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const DESC: &str = r#"<?xml version="1.0"?><root xmlns="urn:schemas-upnp-org:device-1-0"><specVersion><major>1</major><minor>0</minor></specVersion><device><deviceType>urn:schemas-upnp-org:device:MediaServer:1</deviceType><friendlyName>NAS &amp; Co: minidlna</friendlyName><manufacturer>Justin Maggard</manufacturer><modelName>Windows Media Connect compatible (MiniDLNA)</modelName><UDN>uuid:4d696e69-444c-164e-9d41-001122334455</UDN><serviceList><service><serviceType>urn:schemas-upnp-org:service:ContentDirectory:1</serviceType><serviceId>urn:upnp-org:serviceId:ContentDirectory</serviceId><controlURL>/ctl/ContentDir</controlURL><eventSubURL>/evt/ContentDir</eventSubURL><SCPDURL>/ContentDir.xml</SCPDURL></service><service><serviceType>urn:schemas-upnp-org:service:ConnectionManager:1</serviceType><serviceId>urn:upnp-org:serviceId:ConnectionManager</serviceId><controlURL>ctl/ConnectionMgr</controlURL><eventSubURL>/evt/ConnectionMgr</eventSubURL><SCPDURL>/ConnectionMgr.xml</SCPDURL></service></serviceList><deviceList><device><deviceType>urn:x:device:Embedded:1</deviceType><friendlyName>inner</friendlyName><UDN>uuid:inner</UDN></device></deviceList></device></root>"#;

    #[test]
    fn parses_a_media_server_description() {
        let d = parse_description("http://192.168.1.9:8200/rootDesc.xml", DESC).unwrap();
        assert!(d.is_server() && !d.is_renderer());
        assert_eq!(d.name, "NAS & Co: minidlna");
        assert_eq!(d.udn, "4d696e69-444c-164e-9d41-001122334455");
        let cd = d.service(CONTENT_DIRECTORY).unwrap();
        assert_eq!(cd.control, "http://192.168.1.9:8200/ctl/ContentDir");
        assert_eq!(cd.events, "http://192.168.1.9:8200/evt/ContentDir");
        // A relative URL without a leading slash resolves against the description.
        assert_eq!(
            d.service(CONNECTION_MANAGER).unwrap().control,
            "http://192.168.1.9:8200/ctl/ConnectionMgr"
        );
        assert!(d.service(AV_TRANSPORT).is_none());
        assert!(parse_description("http://h/x", "<root><device/></root>").is_none());
    }

    #[test]
    fn search_answers() {
        let ok = "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=1800\r\nLocation: http://10.0.0.2:8200/rootDesc.xml\r\nST: x\r\n\r\n";
        assert_eq!(
            locations_in(ok).as_deref(),
            Some("http://10.0.0.2:8200/rootDesc.xml")
        );
        assert_eq!(
            locations_in("NOTIFY * HTTP/1.1\r\nLOCATION: http://a/\r\n\r\n"),
            None
        );
    }

    #[test]
    fn msearch_collects_unicast_answers() {
        // A fake device answering one M-SEARCH on loopback.
        let dev = UdpSocket::bind("127.0.0.1:0").unwrap();
        let dst = dev.local_addr().unwrap();
        let t = std::thread::spawn(move || {
            let mut buf = [0u8; 1024];
            let (n, from) = dev.recv_from(&mut buf).unwrap();
            let q = String::from_utf8_lossy(&buf[..n]).into_owned();
            assert!(q.starts_with("M-SEARCH * HTTP/1.1") && q.contains(MEDIA_RENDERER));
            // The same device twice: one answer is kept.
            for _ in 0..2 {
                dev.send_to(
                    b"HTTP/1.1 200 OK\r\nLOCATION: http://127.0.0.1:1/d.xml\r\n\r\n",
                    from,
                )
                .unwrap();
            }
        });
        let found = msearch(
            Ipv4Addr::LOCALHOST,
            dst,
            &[MEDIA_RENDERER],
            Duration::from_millis(600),
        );
        t.join().unwrap();
        assert_eq!(found, ["http://127.0.0.1:1/d.xml"]);
    }
}
