//! Talking to the product on this machine: the resident host's local,
//! token-authenticated endpoint (BT-002 FR-11), and a candidate's ready
//! report. Plain HTTP/1.1 over a TCP connection to the configured address,
//! one request per connection, nothing kept.

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub status: u16,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn json(&self) -> Option<serde_json::Value> {
        serde_json::from_slice(&self.body).ok()
    }
}

/// Where a product configured with `bind` and `port` is reached from this
/// machine: an address bound to "everything" is reached on the loopback.
pub fn address(bind: &str, port: u16) -> String {
    match bind {
        "0.0.0.0" | "" => format!("127.0.0.1:{port}"),
        "::" => format!("[::1]:{port}"),
        host if host.contains(':') && !host.starts_with('[') => format!("[{host}]:{port}"),
        host => format!("{host}:{port}"),
    }
}

/// One request. `Err`: nobody answered there (or not in time, or not HTTP).
pub fn request(address: &str, method: &str, path: &str, token: &str, body: Option<&[u8]>, timeout: Duration) -> io::Result<Reply> {
    request_with(address, method, path, token, None, body, timeout)
}

/// [`request`], with the operation key of a locked session (BT-010).
pub fn request_with(address: &str, method: &str, path: &str, token: &str, key: Option<&str>, body: Option<&[u8]>, timeout: Duration) -> io::Result<Reply> {
    let key = match key {
        // A line of its own in the head, so nothing that could begin another.
        Some(key) if !key.is_empty() && key.bytes().all(|b| b.is_ascii_graphic()) => format!("X-BT-Operation-Key: {key}\r\n"),
        Some(_) => return Err(io::Error::new(io::ErrorKind::InvalidInput, "not an operation key")),
        None => String::new(),
    };
    let target = address.to_socket_addrs()?.next().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such address"))?;
    let mut stream = TcpStream::connect_timeout(&target, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let body = body.unwrap_or_default();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\n{key}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer)?;
    parse(&answer).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "not an HTTP answer"))
}

fn parse(answer: &[u8]) -> Option<Reply> {
    let end = answer.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&answer[..end]).ok()?;
    let mut lines = head.split("\r\n");
    let mut status_line = lines.next()?.split(' ');
    if !status_line.next()?.starts_with("HTTP/1.") {
        return None;
    }
    let status: u16 = status_line.next()?.parse().ok()?;
    let chunked = lines.any(|l| {
        l.split_once(':').is_some_and(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked"))
    });
    let raw = &answer[end + 4..];
    Some(Reply { status, body: if chunked { dechunk(raw)? } else { raw.to_vec() } })
}

fn dechunk(mut raw: &[u8]) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let line_end = raw.windows(2).position(|w| w == b"\r\n")?;
        let size_text = std::str::from_utf8(&raw[..line_end]).ok()?;
        let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
        raw = &raw[line_end + 2..];
        if size == 0 {
            return Some(body);
        }
        body.extend_from_slice(raw.get(..size)?);
        raw = raw.get(size + 2..)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn an_address_bound_to_everything_is_reached_on_the_loopback() {
        assert_eq!(address("127.0.0.1", 17337), "127.0.0.1:17337");
        assert_eq!(address("0.0.0.0", 80), "127.0.0.1:80");
        assert_eq!(address("::", 80), "[::1]:80");
        assert_eq!(address("::1", 80), "[::1]:80");
        assert_eq!(address("192.168.1.5", 8080), "192.168.1.5:8080");
    }

    #[test]
    fn answers_are_read_with_a_length_chunked_or_until_the_close() {
        assert_eq!(parse(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}"), Some(Reply { status: 200, body: b"{}".to_vec() }));
        assert_eq!(parse(b"HTTP/1.1 503 Service Unavailable\r\n\r\n"), Some(Reply { status: 503, body: vec![] }));
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\n{\"a\r\n4;x=y\r\n\":1}\r\n0\r\n\r\n";
        assert_eq!(parse(chunked).unwrap().json(), Some(serde_json::json!({ "a": 1 })));
        for bad in [&b"hello"[..], b"SSH-2.0\r\n\r\n", b"HTTP/1.1 abc OK\r\n\r\n", b"HTTP/1.1 200 OK\r\n", b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\nab"] {
            assert_eq!(parse(bad), None, "{:?}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn a_request_carries_the_token_and_the_body_and_nobody_listening_is_an_error() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut seen = Vec::new();
            let mut byte = [0u8; 1];
            while !seen.ends_with(b"{\"ticket\":\"t\"}") && stream.read(&mut byte).unwrap() == 1 {
                seen.push(byte[0]);
            }
            stream.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 4\r\n\r\ntrue").unwrap();
            String::from_utf8(seen).unwrap()
        });
        let reply = request(&address, "POST", "/update/apply", "secret", Some(b"{\"ticket\":\"t\"}"), Duration::from_secs(5)).unwrap();
        assert_eq!((reply.status, reply.body.as_slice()), (202, b"true".as_slice()));
        let seen = server.join().unwrap();
        assert!(seen.starts_with("POST /update/apply HTTP/1.1\r\n"), "{seen}");
        assert!(seen.contains("\r\nAuthorization: Bearer secret\r\n") && seen.contains("\r\nContent-Length: 14\r\n"), "{seen}");
        // The listener is gone now.
        assert!(request(&address, "GET", "/version", "secret", None, Duration::from_secs(2)).is_err());
    }
}
