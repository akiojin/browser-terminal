//! Fetching over HTTPS, with the system's own HTTP stack — the system's
//! TLS, certificates and proxy settings; nothing is linked that the system
//! does not ship. Windows: WinHTTP. macOS: Foundation's URL loading
//! (`NSURLSession`), in a session that keeps nothing — no cookies, no
//! cache, no credentials. Linux: not yet.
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

#[cfg(not(any(windows, target_os = "macos")))]
fn get(_url: &Url, _timeout_ms: i32, _limit: u64, _out: &mut dyn Write) -> Result<(), String> {
    Err("fetching is not supported on this platform yet".into())
}

#[cfg(target_os = "macos")]
fn get(url: &Url, timeout_ms: i32, limit: u64, out: &mut dyn Write) -> Result<(), String> {
    macos::get(url, timeout_ms, limit, out)
}

/// macOS: one request in a session of its own. The system calls back on
/// a queue of its own; what it brings is handed to the calling thread,
/// which counts it, writes it out, and calls the request off when it is
/// more than was asked for.
#[cfg(target_os = "macos")]
mod macos {
    use super::{Url, USER_AGENT};
    use objc2::rc::{autoreleasepool, Retained};
    use objc2::runtime::ProtocolObject;
    use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass};
    use objc2_foundation::{
        NSData, NSError, NSHTTPURLResponse, NSMutableURLRequest, NSObject, NSObjectProtocol, NSString, NSURLSession, NSURLSessionConfiguration,
        NSURLSessionDataDelegate, NSURLSessionDataTask, NSURLSessionDelegate, NSURLSessionTask, NSURLSessionTaskDelegate, NSURL,
    };
    use std::io::Write;
    use std::sync::mpsc;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// What the answer's head said: the status, and the length it
    /// announced (if it did).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Head {
        status: i64,
        announced: Option<u64>,
    }

    enum Event {
        Data(Option<Head>, Vec<u8>),
        /// The request is over: its head, and what went wrong, if
        /// anything did.
        Done(Option<Head>, Option<String>),
    }

    fn head_of(task: &NSURLSessionTask) -> Option<Head> {
        let response = task.response()?;
        let response = response.downcast::<NSHTTPURLResponse>().ok()?;
        Some(Head { status: response.statusCode() as i64, announced: u64::try_from(response.expectedContentLength()).ok() })
    }

    define_class!(
        // SAFETY: NSObject has no subclassing requirements; the class
        // implements no `Drop`.
        #[unsafe(super(NSObject))]
        #[ivars = Mutex<mpsc::Sender<Event>>]
        struct Listener;

        unsafe impl NSObjectProtocol for Listener {}

        unsafe impl NSURLSessionDelegate for Listener {}

        unsafe impl NSURLSessionTaskDelegate for Listener {
            #[unsafe(method(URLSession:task:didCompleteWithError:))]
            fn done(&self, _session: &NSURLSession, task: &NSURLSessionTask, error: Option<&NSError>) {
                let error = error.map(|error| format!("{} (code {})", error.localizedDescription(), error.code()));
                let _ = self.ivars().lock().unwrap().send(Event::Done(head_of(task), error));
            }
        }

        unsafe impl NSURLSessionDataDelegate for Listener {
            #[unsafe(method(URLSession:dataTask:didReceiveData:))]
            fn data(&self, _session: &NSURLSession, task: &NSURLSessionDataTask, data: &NSData) {
                let _ = self.ivars().lock().unwrap().send(Event::Data(head_of(task), data.to_vec()));
            }
        }
    );

    /// Ends the session — and with it the request, if it still runs —
    /// when the fetch is over, however it ends. (A session holds on to
    /// its delegate until it is invalidated.)
    struct Session(Retained<NSURLSession>);

    impl Drop for Session {
        fn drop(&mut self) {
            self.0.invalidateAndCancel();
        }
    }

    pub(super) fn get(url: &Url, timeout_ms: i32, limit: u64, out: &mut dyn Write) -> Result<(), String> {
        autoreleasepool(|_| {
            let text = format!("{}://{}:{}{}", if url.secure { "https" } else { "http" }, url.host, url.port, url.path);
            let address = NSURL::URLWithString(&NSString::from_str(&text)).ok_or("the address is not one the system can ask")?;
            let request = NSMutableURLRequest::requestWithURL(&address);
            let header = |name: &str, value: &str| request.setValue_forHTTPHeaderField(Some(&NSString::from_str(value)), &NSString::from_str(name));
            header("User-Agent", USER_AGENT);
            // The release API wants to be told what is asked of it; an
            // asset is asked for as bytes.
            header("Accept", "application/octet-stream, application/vnd.github+json, application/json");
            // Left alone, the stack names the languages the user reads,
            // and asks for a packed body: then the announced length is
            // the packed one, and no longer says whether all arrived.
            header("Accept-Language", "en");
            header("Accept-Encoding", "identity");

            // Ephemeral: nothing is kept between requests and nothing on
            // disk — no cookie, no cache, no credential.
            let configuration = NSURLSessionConfiguration::ephemeralSessionConfiguration();
            let seconds = f64::from(timeout_ms.max(1)) / 1000.0;
            configuration.setTimeoutIntervalForRequest(seconds);
            let (events, arrived) = mpsc::channel();
            let listener: Retained<Listener> = {
                let listener = Listener::alloc().set_ivars(Mutex::new(events));
                // SAFETY: NSObject's `init`, on a freshly allocated
                // object whose instance variables are set.
                unsafe { msg_send![super(listener), init] }
            };
            // SAFETY: no queue is named: the session makes a serial one
            // of its own, and the listener only sends on a channel.
            let session = Session(unsafe {
                NSURLSession::sessionWithConfiguration_delegate_delegateQueue(&configuration, Some(ProtocolObject::from_ref(&*listener)), None)
            });
            let task = session.0.dataTaskWithRequest(&request);
            task.resume();

            // The stack's own limit is on silence; this one is on a
            // callback that never comes at all.
            let patience = Duration::from_millis(timeout_ms.max(1) as u64) + Duration::from_secs(5);
            let mut total = 0u64;
            let mut last = Instant::now();
            let checked = |head: Option<Head>| -> Result<Head, String> {
                let head = head.ok_or("the answer is not an HTTP answer")?;
                if head.status != 200 {
                    return Err(format!("HTTP {}", head.status));
                }
                if head.announced.is_some_and(|length| length > limit) {
                    return Err(format!("more than {limit} bytes"));
                }
                Ok(head)
            };
            loop {
                let event = arrived.recv_timeout(patience.saturating_sub(last.elapsed())).map_err(|_| "the request timed out".to_string())?;
                last = Instant::now();
                match event {
                    Event::Data(head, bytes) => {
                        checked(head)?;
                        total += bytes.len() as u64;
                        if total > limit {
                            return Err(format!("more than {limit} bytes"));
                        }
                        out.write_all(&bytes).map_err(|e| e.to_string())?;
                    }
                    Event::Done(head, error) => {
                        // What the answer said comes first: a refused
                        // status is that, whatever else went wrong.
                        let head = match (head, &error) {
                            (None, Some(why)) => return Err(why.clone()),
                            (head, _) => checked(head)?,
                        };
                        return match (head.announced, error) {
                            (Some(length), _) if length != total => Err(format!("the answer broke off after {total} of {length} bytes")),
                            (_, Some(why)) => Err(why),
                            _ => Ok(()),
                        };
                    }
                }
            }
        })
    }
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

    #[cfg(any(windows, target_os = "macos"))]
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
            let user = std::env::var(if cfg!(windows) { "USERNAME" } else { "USER" }).unwrap_or_default();
            let machine = if cfg!(windows) { std::env::var("COMPUTERNAME").unwrap_or_default() } else { gethostname::gethostname().to_string_lossy().into_owned() };
            assert!(user.is_empty() || !request.contains(&user), "{request}");
            assert!(machine.is_empty() || !request.contains(&machine), "{request}");
            assert!(!request.to_ascii_lowercase().contains("cookie") && !request.to_ascii_lowercase().contains("authorization"), "{request}");
            // Nor the languages the user reads (the system's stack would
            // send them by itself), and the body comes as it is — what is
            // counted and hashed is what was sent.
            if cfg!(target_os = "macos") {
                assert!(request.contains("Accept-Language: en\r\n"), "{request}");
                assert!(request.contains("Accept-Encoding: identity\r\n"), "{request}");
            }
        }

        /// A release asset is asked of the API and found somewhere else:
        /// the answer says where, and the stack goes there.
        #[test]
        fn a_redirect_is_followed() {
            let body = b"the asset".to_vec();
            let (base, seen) = serve(vec![
                ("/asset", "HTTP/1.1 302 Found\r\nLocation: /elsewhere\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(), vec![]),
                ("/elsewhere", ok(&body), body.clone()),
            ]);
            assert_eq!(fetch(&format!("{base}/asset"), 100).unwrap(), body);
            assert_eq!(seen.lock().unwrap().len(), 2);
        }

        /// A server that answers nothing is given up on after the time
        /// allowed, not waited for.
        #[test]
        fn a_server_that_says_nothing_is_given_up_on() {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/x", listener.local_addr().unwrap());
            let started = std::time::Instant::now();
            let mut out = Vec::new();
            assert!(System { plain_loopback: true, timeout_ms: 1_500 }.fetch(&url, 100, &mut out).is_err());
            assert!(started.elapsed() < std::time::Duration::from_secs(20), "{:?}", started.elapsed());
            drop(listener);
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
            // (macOS: the stack notices itself, and says "the network
            // connection was lost" before it hands over a byte.)
            assert!(short.ends_with("the answer broke off after 10 of 1000 bytes") || (cfg!(target_os = "macos") && short.ends_with("(code -1005)")), "{short}");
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
