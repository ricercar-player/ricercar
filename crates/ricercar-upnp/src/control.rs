//! SOAP actions sent to other devices (control point side).

use std::net::Ipv4Addr;

use crate::client;
use crate::disco::Service;
use crate::{soap, xml};

#[derive(Debug)]
pub enum SoapError {
    Io(std::io::Error),
    /// The device answered with a UPnP error.
    Upnp {
        code: u32,
        description: String,
    },
    Http(u16),
    Parse,
}

impl std::fmt::Display for SoapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SoapError::Io(e) => write!(f, "{e}"),
            SoapError::Upnp { code, description } => write!(f, "UPnP error {code}: {description}"),
            SoapError::Http(s) => write!(f, "HTTP {s}"),
            SoapError::Parse => write!(f, "unreadable answer"),
        }
    }
}

impl std::error::Error for SoapError {}

pub fn envelope(service: &str, action: &str, args: &[(&str, &str)]) -> String {
    let mut s = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body><u:{action} xmlns:u=\"{service}\">"
    );
    for (k, v) in args {
        s.push_str(&format!("<{k}>{}</{k}>", xml::escape(v)));
    }
    s.push_str(&format!("</u:{action}></s:Body></s:Envelope>"));
    s
}

/// The `errorCode` and `errorDescription` of a SOAP fault.
pub(crate) fn fault_of(body: &str) -> Option<(u32, String)> {
    let inner = |tag: &str| {
        let open = format!("<{tag}>");
        let from = body.find(&open)? + open.len();
        let to = body[from..].find("</")? + from;
        Some(body[from..to].trim().to_string())
    };
    Some((
        inner("errorCode")?.parse().ok()?,
        inner("errorDescription").unwrap_or_default(),
    ))
}

/// Call `action` of `svc`; the output arguments in the order received.
pub fn call(
    bind: Option<Ipv4Addr>,
    svc: &Service,
    action: &str,
    args: &[(&str, &str)],
) -> Result<Vec<(String, String)>, SoapError> {
    let body = envelope(&svc.kind, action, args);
    let reply = client::request(
        bind,
        "POST",
        &svc.control,
        &[
            ("CONTENT-TYPE", "text/xml; charset=\"utf-8\"".into()),
            ("SOAPACTION", format!("\"{}#{action}\"", svc.kind)),
        ],
        body.as_bytes(),
    )
    .map_err(SoapError::Io)?;
    if reply.status == 200 {
        return soap::parse(&reply.body)
            .map(|(_, out)| out)
            .map_err(|_| SoapError::Parse);
    }
    match fault_of(&reply.text()) {
        Some((code, description)) => Err(SoapError::Upnp { code, description }),
        None => Err(SoapError::Http(reply.status)),
    }
}

/// One output argument by name.
pub fn out<'a>(args: &'a [(String, String)], name: &str) -> &'a str {
    args.iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
        .unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn answer(status: &str, body: String) -> (Service, std::thread::JoinHandle<String>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let svc = Service {
            kind: "urn:schemas-upnp-org:service:ContentDirectory:1".into(),
            control: format!("http://{}/ctl", l.local_addr().unwrap()),
            events: String::new(),
        };
        let status = status.to_string();
        let t = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut buf = vec![0u8; 8192];
            let n = c.read(&mut buf).unwrap();
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/xml\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            c.write_all(resp.as_bytes()).unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        (svc, t)
    }

    #[test]
    fn call_sends_the_action_and_reads_the_answer() {
        let (svc, t) = answer(
            "200 OK",
            soap::response_body(
                "Browse",
                "urn:schemas-upnp-org:service:ContentDirectory:1",
                &[
                    ("Result", "<DIDL-Lite>a&b</DIDL-Lite>"),
                    ("TotalMatches", "7"),
                ],
            ),
        );
        let r = call(
            None,
            &svc,
            "Browse",
            &[("ObjectID", "0&1"), ("StartingIndex", "0")],
        )
        .unwrap();
        assert_eq!(out(&r, "Result"), "<DIDL-Lite>a&b</DIDL-Lite>");
        assert_eq!(out(&r, "TotalMatches"), "7");
        let seen = t.join().unwrap();
        assert!(
            seen.contains("SOAPACTION: \"urn:schemas-upnp-org:service:ContentDirectory:1#Browse\"")
        );
        assert!(seen.contains("<ObjectID>0&amp;1</ObjectID>"));
    }

    #[test]
    fn faults_carry_the_upnp_code() {
        let (svc, t) = answer(
            "500 Internal Server Error",
            soap::fault(701, "No such object"),
        );
        let e = call(None, &svc, "Browse", &[]).unwrap_err();
        assert!(matches!(e, SoapError::Upnp { code: 701, .. }));
        assert!(e.to_string().contains("No such object"));
        t.join().unwrap();
        let (svc, t) = answer("404 Not Found", String::new());
        assert!(matches!(
            call(None, &svc, "X", &[]).unwrap_err(),
            SoapError::Http(404)
        ));
        t.join().unwrap();
    }
}
