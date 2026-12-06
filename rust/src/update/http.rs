//! Fetching over HTTPS, with the system's own HTTP stack (Windows:
//! WinHTTP — the system's TLS, certificates and proxy settings; nothing
//! is linked that the system does not ship).
//!
//! What is fetched is not trusted because of how it was fetched: the
//! signed manifest decides ([`super::manifest`]). This only has to bring
//! bytes, never more than asked for, and never over plain HTTP — except to
//! this machine itself in a test build (the tests' own server).

use std::io::Write;

use super::stage::Download;

/// Sent with every request. It names the product and nothing about the
/// machine or its user.
pub const USER_AGENT: &str = "browser-terminal-updater";

#[derive(Debug, Clone, PartialEq, Eq)]
struct Url {
    secure: bool,
    host: String,
    port: u16,
    /// Path and query, starting with `/`.
    path: String,
}

/// Strict: `https://host[:port]/path`. `http://127.0.0.1:port/…` is
/// accepted only when `plain_loopback` is allowed.
fn parse_url(url: &str, plain_loopback: bool) -> Result<Url, String> {
    let (secure, rest) = match (url.strip_prefix("https://"), url.strip_prefix("http://")) {
        (Some(rest), _) => (true, rest),
        (None, Some(rest)) => (false, rest),
        _ => return Err(format!("not an https URL: {url}")),
    };
    let (authority, path) = match rest.find('/') {
        Some(at) => (&rest[..at], &rest[at..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, port.parse::<u16>().map_err(|_| format!("bad port in {url}"))?),
        None => (authority, if secure { 443 } else { 80 }),
    };
    let plain_host = !host.is_empty() && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    if !plain_host || url.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        return Err(format!("not a plain URL: {url}"));
    }
    if !secure && !(plain_loopback && host == "127.0.0.1") {
        return Err(format!("not an https URL: {url}"));
    }
    Ok(Url { secure, host: host.to_string(), port, path: path.to_string() })
}

/// The system's HTTP stack.
#[derive(Debug, Clone, Copy)]
pub struct System {
    /// Allow `http://127.0.0.1` (the tests' server). Never in a release.
    pub plain_loopback: bool,
    pub timeout_ms: i32,
}

impl Default for System {
    fn default() -> Self {
        System { plain_loopback: false, timeout_ms: 30_000 }
    }
}

impl Download for System {
    fn fetch(&self, url: &str, limit: u64, out: &mut dyn Write) -> Result<(), String> {
        let parsed = parse_url(url, self.plain_loopback && cfg!(debug_assertions))?;
        get(&parsed, self.timeout_ms, limit, out).map_err(|why| format!("{url}: {why}"))
    }
}

#[cfg(not(windows))]
fn get(_url: &Url, _timeout_ms: i32, _limit: u64, _out: &mut dyn Write) -> Result<(), String> {
    Err("fetching is not supported on this platform yet".into())
}

#[cfg(windows)]
fn get(url: &Url, timeout_ms: i32, limit: u64, out: &mut dyn Write) -> Result<(), String> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Networking::WinHttp::*;

    struct Handle(*mut core::ffi::c_void);
    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: a handle WinHTTP returned, closed once.
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
    let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain(std::iter::once(0)).collect() };
    let last = |what: &str| format!("{what}: {}", std::io::Error::last_os_error());
    let opened = |handle: *mut core::ffi::c_void, what: &str| if handle.is_null() { Err(last(what)) } else { Ok(Handle(handle)) };

    // SAFETY: every pointer passed is to a live, NUL-terminated buffer or
    // a local of the documented type; handles are closed by `Handle`.
    unsafe {
        let session = opened(WinHttpOpen(wide(USER_AGENT).as_ptr(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, null(), null(), 0), "opening the session")?;
        WinHttpSetTimeouts(session.0, timeout_ms, timeout_ms, timeout_ms, timeout_ms);
        let connection = opened(WinHttpConnect(session.0, wide(&url.host).as_ptr(), url.port, 0), "connecting")?;
        let flags = if url.secure { WINHTTP_FLAG_SECURE } else { 0 };
        let request = opened(WinHttpOpenRequest(connection.0, wide("GET").as_ptr(), wide(&url.path).as_ptr(), null(), null(), null(), flags), "opening the request")?;
        // The release API wants to be told what is asked of it; an asset
        // is asked for as bytes.
        let accept = wide("Accept: application/octet-stream, application/vnd.github+json, application/json\r\n");
        WinHttpAddRequestHeaders(request.0, accept.as_ptr(), u32::MAX, WINHTTP_ADDREQ_FLAG_ADD);
        if WinHttpSendRequest(request.0, null(), 0, null(), 0, 0, 0) == 0 {
            return Err(last("sending the request"));
        }
        if WinHttpReceiveResponse(request.0, null_mut()) == 0 {
            return Err(last("receiving the answer"));
        }
        let (mut status, mut size) = (0u32, 4u32);
        if WinHttpQueryHeaders(request.0, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, null(), (&mut status as *mut u32).cast(), &mut size, null_mut()) == 0 {
            return Err(last("reading the status"));
        }
        if status != 200 {
            return Err(format!("HTTP {status}"));
        }
        // The length the server announced, if it did. WinHTTP itself hands
        // over a body that broke off early as if it had ended.
        let (mut announced, mut size) = (0u32, 4u32);
        let announced = (WinHttpQueryHeaders(request.0, WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER, null(), (&mut announced as *mut u32).cast(), &mut size, null_mut()) != 0)
            .then_some(announced as u64);
        if announced.is_some_and(|length| length > limit) {
            return Err(format!("more than {limit} bytes"));
        }
        let mut buffer = vec![0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            let mut read = 0u32;
            if WinHttpReadData(request.0, buffer.as_mut_ptr().cast(), buffer.len() as u32, &mut read) == 0 {
                return Err(last("reading the body"));
            }
            if read == 0 {
                return match announced {
                    Some(length) if length != total => Err(format!("the answer broke off after {total} of {length} bytes")),
                    _ => Ok(()),
                };
            }
            total += read as u64;
            if total > limit {
                return Err(format!("more than {limit} bytes"));
            }
            out.write_all(&buffer[..read as usize]).map_err(|e| e.to_string())?;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn only_https_urls_are_fetched() {
        let https = |host: &str, port, path: &str| Ok(Url { secure: true, host: host.into(), port, path: path.into() });
        assert_eq!(parse_url("https://api.github.com/repos/a/b/releases?per_page=30", false), https("api.github.com", 443, "/repos/a/b/releases?per_page=30"));
        assert_eq!(parse_url("https://example.test:8443", false), https("example.test", 8443, "/"));
        for url in [
            "http://api.github.com/x", "http://127.0.0.1:8000/x", "ftp://example.test/x", "file:///C:/x", "example.test/x", "", "https://", "https:///x",
            "https://user@example.test/x", "https://example.test:port/x", "https://example.test:99999/x", "https://exa mple.test/x", "https://example.test/a b",
            "https://example.test/x\r\nHost: evil", "//example.test/x",
        ] {
            assert!(parse_url(url, false).is_err(), "{url:?}");
        }
        // The tests' own server, and only that.
        assert_eq!(parse_url("http://127.0.0.1:8000/x", true), Ok(Url { secure: false, host: "127.0.0.1".into(), port: 8000, path: "/x".into() }));
        for url in ["http://localhost:8000/x", "http://example.test/x", "http://127.0.0.2:8000/x", "http://10.0.0.1/x"] {
            assert!(parse_url(url, true).is_err(), "{url:?}");
        }
    }

    #[cfg(windows)]
    pub(crate) mod with_a_server {
        use super::super::*;
        use std::io::{Read, Write};
        use std::net::TcpListener;

        /// A server on this machine that answers each path with a canned
        /// answer; returns its base URL and what it was asked.
        pub(crate) fn serve(answers: Vec<(&'static str, String, Vec<u8>)>) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let log = seen.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { break };
                    let mut request = Vec::new();
                    let mut byte = [0u8; 1];
                    while !request.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                        request.push(byte[0]);
                    }
                    let text = String::from_utf8_lossy(&request).into_owned();
                    log.lock().unwrap().push(text.clone());
                    let path = text.split_whitespace().nth(1).unwrap_or("").to_string();
                    let (head, body) = match answers.iter().find(|(p, _, _)| *p == path) {
                        Some((_, head, body)) => (head.clone(), body.clone()),
                        None => ("HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(), Vec::new()),
                    };
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&body);
                }
            });
            (base, seen)
        }

        pub(crate) fn ok(body: &[u8]) -> String {
            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())
        }

        fn fetch(url: &str, limit: u64) -> Result<Vec<u8>, String> {
            let mut out = Vec::new();
            System { plain_loopback: true, timeout_ms: 5_000 }.fetch(url, limit, &mut out).map(|()| out)
        }

        #[test]
        fn a_body_arrives_whole_and_the_request_names_only_the_product() {
            let body: Vec<u8> = (0..200_000u32).map(|n| (n % 251) as u8).collect();
            let (base, seen) = serve(vec![("/file?x=1", ok(&body), body.clone())]);
            assert_eq!(fetch(&format!("{base}/file?x=1"), body.len() as u64).unwrap(), body);
            let request = seen.lock().unwrap()[0].clone();
            assert!(request.starts_with("GET /file?x=1 HTTP/1.1\r\n"), "{request}");
            assert!(request.contains("User-Agent: browser-terminal-updater\r\n"), "{request}");
            // Nothing about the machine or the user goes out.
            let user = std::env::var("USERNAME").unwrap_or_default();
            let machine = std::env::var("COMPUTERNAME").unwrap_or_default();
            assert!(user.is_empty() || !request.contains(&user), "{request}");
            assert!(machine.is_empty() || !request.contains(&machine), "{request}");
            assert!(!request.to_ascii_lowercase().contains("cookie") && !request.to_ascii_lowercase().contains("authorization"), "{request}");
        }

        #[test]
        fn more_than_the_limit_is_an_error_and_is_not_delivered_whole() {
            let body = vec![7u8; 300_000];
            let (base, _) = serve(vec![("/big", ok(&body), body.clone())]);
            let mut out = Vec::new();
            let error = System { plain_loopback: true, timeout_ms: 5_000 }.fetch(&format!("{base}/big"), 100_000, &mut out).unwrap_err();
            assert!(error.contains("more than 100000 bytes"), "{error}");
            // An announced length over the limit is refused before a byte.
            assert!(out.is_empty(), "{}", out.len());
        }

        #[test]
        fn an_answer_that_is_not_200_or_breaks_off_is_an_error() {
            let (base, _) = serve(vec![
                ("/gone", "HTTP/1.1 410 Gone\r\nContent-Length: 4\r\nConnection: close\r\n\r\n".into(), b"gone".to_vec()),
                ("/error", "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(), vec![]),
                // Says 1000 bytes, sends 10, closes.
                ("/short", "HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n".into(), vec![1u8; 10]),
            ]);
            assert!(fetch(&format!("{base}/gone"), 100).unwrap_err().ends_with("HTTP 410"));
            assert!(fetch(&format!("{base}/error"), 100).unwrap_err().ends_with("HTTP 500"));
            assert!(fetch(&format!("{base}/missing"), 100).unwrap_err().ends_with("HTTP 404"));
            let short = fetch(&format!("{base}/short"), 2000).unwrap_err();
            assert!(short.ends_with("the answer broke off after 10 of 1000 bytes"), "{short}");
        }

        #[test]
        fn nobody_listening_is_an_error() {
            let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
            assert!(fetch(&format!("http://127.0.0.1:{port}/x"), 100).is_err());
        }

        /// A release build of the same code does not talk plain HTTP even
        /// to this machine — and no build does without being told to.
        #[test]
        fn plain_http_needs_the_test_switch() {
            let (base, seen) = serve(vec![("/x", ok(b"x"), b"x".to_vec())]);
            let mut out = Vec::new();
            let error = System::default().fetch(&format!("{base}/x"), 10, &mut out).unwrap_err();
            assert!(error.starts_with("not an https URL"), "{error}");
            assert!(seen.lock().unwrap().is_empty());
        }
    }
}
