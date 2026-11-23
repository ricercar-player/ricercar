//! GENA eventing from the control point side: subscribe to a renderer's
//! `LastChange`, receive its NOTIFYs on a small listener, hand over the
//! changed variables.

use std::net::{Ipv4Addr, TcpListener};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use quick_xml::Reader;
use quick_xml::events::Event;

use crate::{client, http, soap, xml};

/// Seconds asked for a subscription; renewed at half.
const LEASE: u64 = 300;

/// A changed state variable: (service path on our callback, name, value).
/// Volume and Mute only for the `Master` channel.
pub type Change = (String, String, String);

/// The variables of a `LastChange` document: `<Volume channel="Master"
/// val="30"/>` gives ("Volume", "30").
pub fn parse_last_change(doc: &str) -> Vec<(String, String)> {
    let mut reader = Reader::from_str(doc);
    let mut out = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let name = e.local_name().as_ref().to_string();
                let attr = |k: &str| {
                    e.attributes()
                        .flatten()
                        .find(|a| a.key.local_name().as_ref() == k)
                        .map(|a| xml::attr_value(&a))
                };
                if let Some(val) = attr("val").filter(|_| name != "InstanceID") {
                    let master = attr("channel").is_none_or(|c| c == "Master");
                    if master {
                        out.push((name, val));
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    out
}

/// The `LastChange` of a NOTIFY body, parsed.
fn changes_of(body: &[u8]) -> Vec<(String, String)> {
    // The property set is a SOAP-like document: `LastChange` is an argument
    // of the first (only) element, its text the escaped event document.
    let text = String::from_utf8_lossy(body);
    let text = match text.trim_start().strip_prefix("<?xml") {
        Some(rest) => rest.split_once("?>").map_or("", |(_, r)| r).to_string(),
        None => text.into_owned(),
    };
    let wrapped = text.replace("propertyset", "Body");
    let Ok((_, args)) = soap::parse(format!("<e>{wrapped}</e>").as_bytes()) else {
        return Vec::new();
    };
    args.iter()
        .find(|(k, _)| k == "LastChange")
        .map(|(_, v)| parse_last_change(v))
        .unwrap_or_default()
}

pub struct Listener {
    pub port: u16,
    pub rx: Receiver<Change>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Listener {
    /// Listen on `ip` (the interface the renderer is reached from). NOTIFYs
    /// to `/<name>` come out as changes tagged with `name`.
    pub fn start(ip: Ipv4Addr) -> std::io::Result<Listener> {
        let l = TcpListener::bind((ip, 0))?;
        let port = l.local_addr()?.port();
        let (tx, rx) = channel();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop2 = stop.clone();
        std::thread::Builder::new()
            .name("ricercar-gena".into())
            .spawn(move || serve(l, tx, stop2))?;
        Ok(Listener { port, rx, stop })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        // Unblock accept.
        let _ = std::net::TcpStream::connect_timeout(
            &(Ipv4Addr::LOCALHOST, self.port).into(),
            Duration::from_millis(100),
        );
    }
}

fn serve(l: TcpListener, tx: Sender<Change>, stop: std::sync::Arc<std::sync::atomic::AtomicBool>) {
    for conn in l.incoming() {
        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let Ok(mut s) = conn else { continue };
        let _ = s.set_read_timeout(Some(http::READ_TIMEOUT));
        let Some(req) = http::read_request(&mut s) else {
            continue;
        };
        http::write_response(&mut s, 200, "text/plain", b"");
        if req.method != "NOTIFY" {
            continue;
        }
        let name = req.route().trim_start_matches('/').to_string();
        for (k, v) in changes_of(&req.body) {
            if tx.send((name.clone(), k, v)).is_err() {
                return;
            }
        }
    }
}

/// A live subscription of ours to one service.
pub struct Subscription {
    url: String,
    callback: String,
    bind: Option<Ipv4Addr>,
    sid: Option<String>,
    renew_at: Instant,
}

impl Subscription {
    /// Subscribe to `event_url` with a callback to `ip:port/name`.
    pub fn new(
        bind: Option<Ipv4Addr>,
        event_url: &str,
        ip: Ipv4Addr,
        port: u16,
        name: &str,
    ) -> Subscription {
        let mut s = Subscription {
            url: event_url.to_string(),
            callback: format!("<http://{ip}:{port}/{name}>"),
            bind,
            sid: None,
            renew_at: Instant::now(),
        };
        s.renew();
        s
    }

    /// Subscribe, or renew when it is time. A failed renewal subscribes
    /// again at the next try; an unreachable service just stays silent.
    pub fn renew(&mut self) {
        if self.url.is_empty() || Instant::now() < self.renew_at {
            return;
        }
        let mut headers = vec![("TIMEOUT", format!("Second-{LEASE}"))];
        match &self.sid {
            Some(sid) => headers.push(("SID", sid.clone())),
            None => {
                headers.push(("CALLBACK", self.callback.clone()));
                headers.push(("NT", "upnp:event".into()));
            }
        }
        match client::request(self.bind, "SUBSCRIBE", &self.url, &headers, &[]) {
            Ok(r) if r.status == 200 => {
                self.sid = r.header("sid").map(str::to_string).or(self.sid.take());
                self.renew_at = Instant::now() + Duration::from_secs(LEASE / 2);
            }
            _ => {
                self.sid = None;
                self.renew_at = Instant::now() + Duration::from_secs(30);
            }
        }
    }

    pub fn cancel(&mut self) {
        if let Some(sid) = self.sid.take() {
            let _ = client::request(self.bind, "UNSUBSCRIBE", &self.url, &[("SID", sid)], &[]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn last_change_variables() {
        let doc = r#"<Event xmlns="urn:schemas-upnp-org:metadata-1-0/AVT/"><InstanceID val="0"><TransportState val="PLAYING"/><CurrentTrackURI val="http://h/a.flac"/></InstanceID></Event>"#;
        let v = parse_last_change(doc);
        assert!(v.contains(&("TransportState".into(), "PLAYING".into())));
        assert!(v.contains(&("CurrentTrackURI".into(), "http://h/a.flac".into())));
        let rc = r#"<Event><InstanceID val="0"><Volume channel="Master" val="37"/><Volume channel="LF" val="1"/><Mute channel="Master" val="1"/></InstanceID></Event>"#;
        let v = parse_last_change(rc);
        assert!(v.contains(&("Volume".into(), "37".into())));
        assert!(!v.contains(&("Volume".into(), "1".into())));
        assert!(v.contains(&("Mute".into(), "1".into())));
    }

    #[test]
    fn listener_delivers_notifies() {
        let l = Listener::start(Ipv4Addr::LOCALHOST).unwrap();
        let lc = xml::escape(
            r#"<Event><InstanceID val="0"><TransportState val="PAUSED_PLAYBACK"/></InstanceID></Event>"#,
        );
        let body = format!(
            "<?xml version=\"1.0\"?><e:propertyset xmlns:e=\"urn:schemas-upnp-org:event-1-0\"><e:property><LastChange>{lc}</LastChange></e:property></e:propertyset>"
        );
        let mut c = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, l.port)).unwrap();
        write!(
            c,
            "NOTIFY /avt HTTP/1.1\r\nHOST: x\r\nNT: upnp:event\r\nNTS: upnp:propchange\r\nSID: uuid:1\r\nSEQ: 0\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let got = l.rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(
            got,
            (
                "avt".into(),
                "TransportState".into(),
                "PAUSED_PLAYBACK".into()
            )
        );
    }
}
