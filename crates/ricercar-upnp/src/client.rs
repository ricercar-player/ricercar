//! Blocking HTTP/1.1 client for the control point side: device descriptions,
//! SOAP actions, GENA subscriptions. One request per connection, http only
//! (UPnP is plain HTTP on the LAN), bound to the chosen interface.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket, Type};
use url::Url;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
/// Browsing a big folder can keep a small server busy for a while.
const IO_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_HEAD: usize = 64 * 1024;
const MAX_BODY: usize = 16 * 1024 * 1024;

pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

/// Connect to the host of `url`, from `bind` when given (the address of the
/// chosen interface), within `CONNECT_TIMEOUT`.
fn connect(url: &Url, bind: Option<Ipv4Addr>) -> io::Result<TcpStream> {
    if url.scheme() != "http" {
        return Err(bad("only http:// URLs are supported"));
    }
    let host = url.host_str().ok_or_else(|| bad("no host"))?;
    let port = url.port_or_known_default().unwrap_or(80);
    let mut last = io::Error::other("no address");
    for addr in (host, port).to_socket_addrs()? {
        let SocketAddr::V4(_) = addr else { continue };
        let sock = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
        if let Some(ip) = bind {
            sock.bind(&SocketAddr::new(ip.into(), 0).into())?;
        }
        match sock.connect_timeout(&addr.into(), CONNECT_TIMEOUT) {
            Ok(()) => {
                let s: TcpStream = sock.into();
                s.set_read_timeout(Some(IO_TIMEOUT))?;
                s.set_write_timeout(Some(IO_TIMEOUT))?;
                return Ok(s);
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// One request; the whole answer is read (at most `MAX_BODY`).
pub fn request(
    bind: Option<Ipv4Addr>,
    method: &str,
    url: &str,
    headers: &[(&str, String)],
    body: &[u8],
) -> io::Result<Reply> {
    let url = Url::parse(url).map_err(|e| bad(&e.to_string()))?;
    let mut s = connect(&url, bind)?;
    let mut target = url.path().to_string();
    if let Some(q) = url.query() {
        target.push('?');
        target.push_str(q);
    }
    let host = match url.port() {
        Some(p) => format!("{}:{p}", url.host_str().unwrap_or("")),
        None => url.host_str().unwrap_or("").to_string(),
    };
    let mut head = format!(
        "{method} {target} HTTP/1.1\r\nHOST: {host}\r\nUSER-AGENT: {}\r\nCONNECTION: close\r\n",
        crate::http::SERVER
    );
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() || method == "POST" {
        head.push_str(&format!("CONTENT-LENGTH: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    // One write: small servers read the request in one go.
    let mut msg = head.into_bytes();
    msg.extend_from_slice(body);
    s.write_all(&msg)?;
    read_reply(&mut s, method == "HEAD")
}

fn read_reply(s: &mut impl Read, head_only: bool) -> io::Result<Reply> {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 8192];
    let end = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p + 4;
        }
        if buf.len() > MAX_HEAD || Instant::now() > deadline {
            return Err(bad("response head too long"));
        }
        let n = s.read(&mut tmp)?;
        if n == 0 {
            return Err(bad("connection closed before the response"));
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    let mut lines = head.lines();
    let status: u16 = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| bad("bad status line"))?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    let find = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };
    let chunked = find("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked"));
    let length: Option<usize> = find("content-length").and_then(|v| v.parse().ok());
    let mut rest = buf[end..].to_vec();
    let body = if head_only || status == 204 || status == 304 {
        Vec::new()
    } else if chunked {
        read_chunked(s, rest)?
    } else {
        let want = length.unwrap_or(MAX_BODY).min(MAX_BODY);
        while rest.len() < want {
            let n = s.read(&mut tmp)?;
            if n == 0 {
                break;
            }
            rest.extend_from_slice(&tmp[..n]);
        }
        rest.truncate(want);
        rest
    };
    Ok(Reply {
        status,
        headers,
        body,
    })
}

/// Decode a chunked body; `pending` holds what was already read past the head.
fn read_chunked(s: &mut impl Read, mut pending: Vec<u8>) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut tmp = [0u8; 8192];
    let mut pos = 0;
    loop {
        // Size line.
        let line_end = loop {
            if let Some(p) = pending[pos..].windows(2).position(|w| w == b"\r\n") {
                break pos + p;
            }
            let n = s.read(&mut tmp)?;
            if n == 0 {
                return Err(bad("truncated chunked body"));
            }
            if pending.len() - pos > MAX_HEAD {
                return Err(bad("bad chunk size"));
            }
            pending.extend_from_slice(&tmp[..n]);
        };
        let size_text = String::from_utf8_lossy(&pending[pos..line_end]).into_owned();
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| bad("bad chunk size"))?;
        if size > MAX_BODY {
            return Err(bad("body too large"));
        }
        pos = line_end + 2;
        if size == 0 {
            return Ok(out);
        }
        while pending.len() < pos + size + 2 {
            let n = s.read(&mut tmp)?;
            if n == 0 {
                return Err(bad("truncated chunk"));
            }
            pending.extend_from_slice(&tmp[..n]);
        }
        out.extend_from_slice(&pending[pos..pos + size]);
        if out.len() > MAX_BODY {
            return Err(bad("body too large"));
        }
        pos += size + 2;
    }
}

pub fn get(bind: Option<Ipv4Addr>, url: &str) -> io::Result<Reply> {
    let r = request(bind, "GET", url, &[], &[])?;
    if r.status / 100 != 2 {
        return Err(io::Error::other(format!("HTTP {} from {url}", r.status)));
    }
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// Serve one canned answer, return the request seen.
    pub(crate) fn once(answer: &'static [u8]) -> (String, std::thread::JoinHandle<String>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/x?a=1", l.local_addr().unwrap());
        let t = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut buf = vec![0u8; 4096];
            let n = c.read(&mut buf).unwrap();
            c.write_all(answer).unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        (url, t)
    }

    #[test]
    fn plain_and_chunked_bodies() {
        let (url, t) = once(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX-A: b\r\n\r\nhello");
        let r = request(
            None,
            "POST",
            &url,
            &[("SOAPACTION", "\"u#A\"".into())],
            b"xyz",
        )
        .unwrap();
        assert_eq!(
            (r.status, r.text().as_str(), r.header("x-a")),
            (200, "hello", Some("b"))
        );
        let seen = t.join().unwrap();
        assert!(seen.starts_with("POST /x?a=1 HTTP/1.1\r\n"));
        assert!(seen.contains("SOAPACTION: \"u#A\"") && seen.contains("CONTENT-LENGTH: 3"));

        let (url, t) = once(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nWiki\r\n5;ext\r\npedia\r\n0\r\n\r\n",
        );
        assert_eq!(get(None, &url).unwrap().text(), "Wikipedia");
        t.join().unwrap();

        let (url, t) = once(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
        assert!(get(None, &url).is_err());
        t.join().unwrap();
    }

    #[test]
    fn only_http() {
        assert!(request(None, "GET", "https://example.com/", &[], &[]).is_err());
    }
}
