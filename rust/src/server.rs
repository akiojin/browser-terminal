//! HTTP and WebSocket front end (axum). Routes, status codes and bodies
//! mirror `handleHttp` / `handleWs` in `src/server.js`. Handlers hold no
//! session state: they translate requests into coordinator commands.
//!
//! Routes of this slice: `GET /`, `GET /sessions`, `GET /version`,
//! `DELETE /sessions/:id`, `PATCH /sessions/:id` and the `/ws` upgrade.
//! Everything else answers 404 like an unknown path on the Node server —
//! which is also what the Node server answers for the agent API while
//! `api_enabled` is false.

use crate::config::{authorized, Config};
use crate::coordinator::{client_channel, AttachTarget, Coordinator, Outbound};
use axum::body::{Body, Bytes};
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Where the UI page comes from.
///
/// * Development: [`UiSource::File`] — the repo's `src/ui.html`, read from
///   disk on every request, unchanged, so an edit shows on reload.
/// * Release packaging: [`UiSource::Embedded`] — the same file compiled
///   into the binary with `include_str!` (BT-006 FR-10). A release build
///   selects it by default; see [`UiSource::default_for_build`].
#[derive(Debug, Clone)]
pub enum UiSource {
    File(PathBuf),
    Embedded,
}

/// `src/ui.html` as it was when this binary was built.
const EMBEDDED_UI: &str = include_str!("../../src/ui.html");

impl UiSource {
    /// Debug builds serve the repo file; release builds serve the embedded
    /// copy and need no file beside the executable.
    pub fn default_for_build() -> Self {
        if cfg!(debug_assertions) {
            UiSource::File(PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../src/ui.html")))
        } else {
            UiSource::Embedded
        }
    }

    fn load(&self) -> std::io::Result<Vec<u8>> {
        match self {
            UiSource::File(path) => std::fs::read(path),
            UiSource::Embedded => Ok(EMBEDDED_UI.as_bytes().to_vec()),
        }
    }
}

pub struct AppState {
    pub cfg: Config,
    pub coordinator: Coordinator,
    pub ui: UiSource,
    pub version: &'static str,
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new().route("/ws", any(ws_upgrade)).fallback(http).with_state(state)
}

/// The first `token` query parameter, like `URLSearchParams.get`.
fn query_param(query: Option<&str>, name: &str) -> Option<String> {
    form_urlencoded::parse(query?.as_bytes()).find(|(k, _)| k == name).map(|(_, v)| v.into_owned())
}

fn is_authorized(state: &AppState, headers: &HeaderMap, query: Option<&str>) -> bool {
    let authorization = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok());
    authorized(&state.cfg, authorization, query_param(query, "token").as_deref())
}

fn empty(code: StatusCode) -> Response {
    code.into_response()
}

fn send_json(code: StatusCode, value: &impl serde::Serialize) -> Response {
    let body = serde_json::to_string(value).expect("serialize response");
    (code, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}

fn html(code: StatusCode, body: impl Into<Body>) -> Response {
    (code, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], body.into()).into_response()
}

/// The token gate. The form submits via GET to "/", so `perf=1` is carried
/// across that hop as a hidden field; other parameters are not.
fn token_form(query: Option<&str>) -> String {
    let perf_field = if query_param(query, "perf").as_deref() == Some("1") {
        "<input type=\"hidden\" name=\"perf\" value=\"1\">\n"
    } else {
        ""
    };
    format!(
        "<!DOCTYPE html>\n\
<html><head><meta charset=\"utf-8\"><title>browser-terminal</title></head>\n\
<body style=\"font-family:monospace;background:#111;color:#ddd;padding:2em\">\n\
<h1>browser-terminal</h1>\n\
<p>Access token required.</p>\n\
<form method=\"GET\" action=\"/\">\n\
{perf_field}<label>Token: <input type=\"password\" name=\"token\" size=\"48\"></label>\n\
<button type=\"submit\">Open terminal</button>\n\
</form>\n\
</body></html>"
    )
}

/// `/sessions/<id>` → the decoded id.
fn session_path_id(path: &str) -> Option<String> {
    let raw = path.strip_prefix("/sessions/")?;
    if raw.is_empty() || raw.contains('/') {
        return None;
    }
    // A path segment is percent-decoded and nothing else: `+` and `&` are
    // literal there (form decoding would split the id at `&`).
    crate::osc7::percent_decode(raw).filter(|id| !id.is_empty())
}

async fn http(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().map(str::to_string);
    let query = query.as_deref();
    let authed = is_authorized(&state, req.headers(), query);

    // GET / — the UI page (or the token form, with 401, when unauthorized)
    if method == Method::GET && path == "/" {
        if !authed {
            return html(StatusCode::UNAUTHORIZED, token_form(query));
        }
        return match state.ui.load() {
            Ok(page) => html(StatusCode::OK, page),
            Err(e) => {
                eprintln!("cannot read the UI page: {e}");
                empty(StatusCode::INTERNAL_SERVER_ERROR)
            }
        };
    }

    // GET /sessions — list sessions (UI-facing)
    if method == Method::GET && path == "/sessions" {
        if !authed {
            return empty(StatusCode::UNAUTHORIZED);
        }
        return send_json(StatusCode::OK, &state.coordinator.list().await);
    }

    // GET /version — the running build's version and the answering pid
    if method == Method::GET && path == "/version" {
        if !authed {
            return empty(StatusCode::UNAUTHORIZED);
        }
        return send_json(
            StatusCode::OK,
            &VersionInfo { name: "browser-terminal", version: state.version, pid: std::process::id() },
        );
    }

    if let Some(id) = session_path_id(&path) {
        // DELETE /sessions/:id — kill a session (UI-facing)
        if method == Method::DELETE {
            if !authed {
                return empty(StatusCode::UNAUTHORIZED);
            }
            if !state.coordinator.kill(id).await {
                return empty(StatusCode::NOT_FOUND);
            }
            return send_json(StatusCode::OK, &json!({ "ok": true }));
        }

        // PATCH /sessions/:id — rename a session. The body is
        // { name: string | null }; an empty name clears it.
        if method == Method::PATCH {
            if !authed {
                return empty(StatusCode::UNAUTHORIZED);
            }
            if !state.coordinator.list().await.iter().any(|s| s.id == id) {
                return empty(StatusCode::NOT_FOUND);
            }
            let Ok(bytes) = axum::body::to_bytes(req.into_body(), 1024 * 1024).await else {
                return empty(StatusCode::BAD_REQUEST);
            };
            let body: Value = if bytes.is_empty() {
                json!({})
            } else {
                match serde_json::from_slice(&bytes) {
                    Ok(v) => v,
                    Err(_) => return empty(StatusCode::BAD_REQUEST),
                }
            };
            let Some(body) = body.as_object() else { return empty(StatusCode::BAD_REQUEST) };
            let name = match body.get("name") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => return empty(StatusCode::BAD_REQUEST),
            };
            return match state.coordinator.rename(id, name).await {
                Some(info) => send_json(StatusCode::OK, &info),
                None => empty(StatusCode::NOT_FOUND),
            };
        }
    }

    empty(StatusCode::NOT_FOUND)
}

#[derive(serde::Serialize)]
struct VersionInfo {
    name: &'static str,
    version: &'static str,
    pid: u32,
}

async fn ws_upgrade(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    // A plain request to /ws is just an unknown path.
    let Ok(upgrade) = upgrade else { return empty(StatusCode::NOT_FOUND) };
    if !is_authorized(&state, &headers, uri.query()) {
        return (StatusCode::UNAUTHORIZED, [(header::CONNECTION, "close")]).into_response();
    }
    let session = query_param(uri.query(), "session");
    let name = query_param(uri.query(), "name").filter(|n| !n.is_empty());
    let target = match session.as_deref() {
        None | Some("") | Some("new") => AttachTarget::New { name },
        Some(id) => AttachTarget::Existing(id.to_string()),
    };
    let coordinator = state.coordinator.clone();
    upgrade.on_upgrade(move |socket| serve_socket(socket, coordinator, target))
}

/// How long the closing frame may take before the socket is just dropped.
const CLOSE_FRAME_TIMEOUT: Duration = Duration::from_secs(2);

/// Once the coordinator has queued `Close` for a client (its session was
/// deleted, the server is shutting down), how long the socket task may
/// still take to deliver what is queued before it. A client that reads
/// gets everything, in order, well within this; one that stopped reading
/// would hold the task, the queued data and the socket forever.
const CLOSING_GRACE: Duration = if cfg!(test) { Duration::from_millis(300) } else { Duration::from_secs(5) };

/// Resolves at `deadline`; never, while there is none.
async fn at(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// What one client text frame means (`ws.on('message')` in the Node server).
#[derive(Debug, PartialEq)]
enum ClientFrame {
    Input(Vec<u8>),
    Resize { cols: u16, rows: u16 },
    /// A well-formed control message that asks for nothing (unknown type,
    /// input without a string, resize with unusable numbers).
    Ignored,
}

/// `Number(value)` for the values a resize can carry.
fn js_number(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) if s.trim().is_empty() => Some(0.0),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Bool(b) => Some(*b as u8 as f64),
        Value::Null => Some(0.0),
        _ => None,
    }
}

fn parse_text_frame(text: &str) -> ClientFrame {
    if text.starts_with('{') {
        if let Ok(Value::Object(ctrl)) = serde_json::from_str::<Value>(text) {
            if let Some(kind) = ctrl.get("type").and_then(Value::as_str) {
                return match kind {
                    "input" => match ctrl.get("data").and_then(Value::as_str) {
                        Some(data) => ClientFrame::Input(data.as_bytes().to_vec()),
                        None => ClientFrame::Ignored,
                    },
                    "resize" => {
                        let dim = |key| {
                            js_number(ctrl.get(key))
                                .filter(|n| n.is_finite() && *n >= 1.0 && *n <= i16::MAX as f64)
                                .map(|n| n as u16)
                        };
                        match (dim("cols"), dim("rows")) {
                            (Some(cols), Some(rows)) => ClientFrame::Resize { cols, rows },
                            _ => ClientFrame::Ignored,
                        }
                    }
                    _ => ClientFrame::Ignored,
                };
            }
        }
    }
    // Plain text frame: treat as raw input.
    ClientFrame::Input(text.as_bytes().to_vec())
}

async fn serve_socket(mut socket: WebSocket, coordinator: Coordinator, target: AttachTarget) {
    let (tx, mut outbound) = client_channel();
    let overflow = outbound.overflow_signal();
    let closing = outbound.closing_signal();
    // Set when the client is given up on because it does not read (dropped
    // for its backlog, or not done in time after a `Close`): nothing more
    // is sent to it — not even a close frame.
    let mut stalled = false;
    // Set when the coordinator queues `Close`: by when the rest of the
    // queue must have been delivered.
    let mut deadline: Option<tokio::time::Instant> = None;
    // The coordinator queues hello / replay / replay_end (or the error and
    // the close) on `tx` before it answers, so they are the first things
    // this loop forwards, in that order.
    let attached = coordinator.attach(target, tx).await;
    loop {
        tokio::select! {
            // The coordinator gave up on this client: its backlog passed
            // the limit (a reader that stopped reading). Drop it.
            _ = overflow.raised() => { stalled = true; break }
            _ = closing.raised(), if deadline.is_none() => {
                deadline = Some(tokio::time::Instant::now() + CLOSING_GRACE);
            }
            _ = at(deadline) => { stalled = true; break }
            out = outbound.recv() => {
                let message = match out {
                    Some(Outbound::Text(text)) => Message::Text(text.into()),
                    Some(Outbound::Binary(bytes)) => Message::Binary(Bytes::from(bytes)),
                    Some(Outbound::Close) | None => break,
                };
                // A send to a client that stopped reading can wait forever.
                // What ends it — the overflow signal, or the deadline that
                // starts when its session is deleted — is watched here too:
                // this loop does not get back to its own select while the
                // send is pending.
                let send = socket.send(message);
                tokio::pin!(send);
                let sent = loop {
                    tokio::select! {
                        sent = &mut send => break sent.is_ok(),
                        _ = overflow.raised() => { stalled = true; break false }
                        _ = closing.raised(), if deadline.is_none() => {
                            deadline = Some(tokio::time::Instant::now() + CLOSING_GRACE);
                        }
                        _ = at(deadline) => { stalled = true; break false }
                    }
                };
                if !sent {
                    break;
                }
            }
            incoming = socket.recv() => {
                let Some(Ok(msg)) = incoming else { break };
                let Some(attached) = &attached else { continue };
                match msg {
                    Message::Text(text) => match parse_text_frame(text.as_str()) {
                        ClientFrame::Input(data) => coordinator.input(attached.session.clone(), data),
                        ClientFrame::Resize { cols, rows } => coordinator.resize(attached.session.clone(), cols, rows),
                        ClientFrame::Ignored => {}
                    },
                    // A binary frame is raw input (decoded as UTF-8, like
                    // the Node server's data.toString('utf8')).
                    Message::Binary(data) => {
                        let text = String::from_utf8_lossy(&data).into_owned();
                        coordinator.input(attached.session.clone(), text.into_bytes());
                    }
                    Message::Close(_) => break,
                    Message::Ping(_) | Message::Pong(_) => {}
                }
            }
        }
    }
    if let Some(attached) = attached {
        coordinator.detach(attached.session, attached.client);
    }
    // Say goodbye, but never wait on it for long: a peer that stopped
    // reading must not keep this task, its queue and its socket alive.
    // Dropping the socket closes the connection either way.
    if !stalled {
        let _ = tokio::time::timeout(CLOSE_FRAME_TIMEOUT, socket.send(Message::Close(None))).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinator::CoreConfig;
    use crate::pty::{EventSink, KillHandle, Pty, PtyBackend, PtyEvent, ShellCommand, SpawnSpec};
    use std::io::{Read, Write};
    use std::sync::Mutex;

    /// A shell that prints only what the test makes it print.
    struct QuietPty;

    impl Pty for QuietPty {
        fn write(&mut self, _data: &[u8]) -> std::io::Result<()> {
            Ok(())
        }
        fn resize(&mut self, _cols: u16, _rows: u16) -> std::io::Result<()> {
            Ok(())
        }
        fn kill(&mut self) {}
        fn kill_handle(&self) -> KillHandle {
            Arc::new(|| {})
        }
        fn pid(&self) -> u32 {
            1
        }
    }

    #[derive(Default)]
    struct QuietBackend(Mutex<Vec<EventSink>>);

    impl PtyBackend for QuietBackend {
        fn spawn(&self, _spec: &SpawnSpec, sink: EventSink) -> std::io::Result<Box<dyn Pty>> {
            self.0.lock().unwrap().push(sink);
            Ok(Box::new(QuietPty))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn deleting_a_session_drops_a_client_stuck_in_the_replay() {
        // A client that does not read. The replay fills the connection's
        // buffers (Windows takes a whole send into the kernel while there
        // is any room, so one message alone never waits); the live output
        // after it is what the server ends up waiting to send.
        const REPLAY: usize = 32 << 20;
        const LIVE: usize = 8 << 20; // within the backlog limit: no overflow drop
        let backend = Arc::new(QuietBackend::default());
        let coordinator = Coordinator::start(
            CoreConfig {
                shell: ShellCommand { program: "shell".into(), args: Vec::new() },
                scrollback_cap: 2 * REPLAY,
                machine: "test".into(),
                home: std::env::temp_dir(),
            },
            backend.clone(),
        );
        let state = Arc::new(AppState {
            cfg: Config {
                port: 0,
                token: "t".into(),
                bind: "127.0.0.1".into(),
                machine_label: None,
                shell: None,
                scrollback_bytes: 2 * REPLAY,
            },
            coordinator: coordinator.clone(),
            ui: UiSource::Embedded,
            version: "test",
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router(state)).await });

        // A session whose scrollback is REPLAY bytes, with nobody attached.
        let (tx, first) = client_channel();
        let attached = coordinator.attach(AttachTarget::New { name: None }, tx).await.expect("session");
        coordinator.detach(attached.session.clone(), attached.client);
        drop(first);
        for _ in 0..REPLAY >> 20 {
            (backend.0.lock().unwrap()[0])(PtyEvent::Output(vec![b'x'; 1 << 20]));
        }
        assert_eq!(coordinator.list().await.len(), 1); // the output has been taken in

        // A client that attaches and then reads nothing more.
        let id = attached.session.clone();
        let mut stream = tokio::task::spawn_blocking(move || {
            let mut stream = std::net::TcpStream::connect(addr).unwrap();
            write!(
                stream,
                "GET /ws?token=t&session={id} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\n\
                 Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                 Sec-WebSocket-Version: 13\r\n\r\n"
            )
            .unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            assert!(head.starts_with(b"HTTP/1.1 101"), "{}", String::from_utf8_lossy(&head));
            stream
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        for _ in 0..LIVE >> 20 {
            (backend.0.lock().unwrap()[0])(PtyEvent::Output(vec![b'y'; 1 << 20]));
        }
        tokio::time::sleep(Duration::from_millis(500)).await; // the server is inside a send now

        // The session is deleted while that send is pending.
        assert!(coordinator.kill(attached.session).await);
        tokio::time::sleep(CLOSING_GRACE + Duration::from_millis(700)).await;

        // The server must have let go of the socket by now. Had it stayed
        // in the send, the client — reading at last — would now receive
        // everything that was queued. It gets only what was already in the
        // buffers, and then the end of the connection.
        let received = tokio::task::spawn_blocking(move || {
            stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut total = 0usize;
            let mut buf = vec![0u8; 1 << 16];
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => total += n,
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                        panic!("the connection is still open after {total} bytes")
                    }
                    Err(_) => break, // reset: the socket was dropped with data unsent
                }
            }
            total
        })
        .await
        .unwrap();
        assert!(received < REPLAY + LIVE, "the client received everything that was queued ({received} bytes)");
    }

    #[test]
    fn control_frames_are_recognized() {
        assert_eq!(parse_text_frame(r#"{"type":"input","data":"ls\r"}"#), ClientFrame::Input(b"ls\r".to_vec()));
        assert_eq!(
            parse_text_frame(r#"{"type":"resize","rows":30,"cols":120}"#),
            ClientFrame::Resize { cols: 120, rows: 30 }
        );
        // Number("40") — the Node server coerces.
        assert_eq!(
            parse_text_frame(r#"{"type":"resize","rows":"40","cols":100.0}"#),
            ClientFrame::Resize { cols: 100, rows: 40 }
        );
    }

    #[test]
    fn unusable_control_frames_are_swallowed_not_typed_into_the_shell() {
        for frame in [
            r#"{"type":"resize","rows":0,"cols":80}"#,
            r#"{"type":"resize","rows":-1,"cols":80}"#,
            r#"{"type":"resize","rows":"abc","cols":80}"#,
            r#"{"type":"resize","cols":80}"#,
            r#"{"type":"resize","rows":24,"cols":1e9}"#,
            r#"{"type":"input","data":5}"#,
            r#"{"type":"input"}"#,
            r#"{"type":"something-new","x":1}"#,
        ] {
            assert_eq!(parse_text_frame(frame), ClientFrame::Ignored, "{frame}");
        }
    }

    #[test]
    fn anything_else_is_raw_input() {
        assert_eq!(parse_text_frame("echo hi\r"), ClientFrame::Input(b"echo hi\r".to_vec()));
        // Starts with a brace but is not a control message.
        assert_eq!(parse_text_frame("{not json"), ClientFrame::Input(b"{not json".to_vec()));
        assert_eq!(parse_text_frame(r#"{"a":1}"#), ClientFrame::Input(br#"{"a":1}"#.to_vec()));
        assert_eq!(parse_text_frame(r#"{"type":7}"#), ClientFrame::Input(br#"{"type":7}"#.to_vec()));
        assert_eq!(parse_text_frame("日本語"), ClientFrame::Input("日本語".as_bytes().to_vec()));
    }

    #[test]
    fn the_first_query_value_wins_and_is_decoded() {
        assert_eq!(query_param(Some("token=a%20b&token=c"), "token").as_deref(), Some("a b"));
        assert_eq!(query_param(Some("session=new"), "token"), None);
        assert_eq!(query_param(Some("token="), "token").as_deref(), Some(""));
        assert_eq!(query_param(None, "token"), None);
    }

    #[test]
    fn session_ids_come_from_the_path() {
        assert_eq!(session_path_id("/sessions/abc12345").as_deref(), Some("abc12345"));
        assert_eq!(session_path_id("/sessions/a%20b").as_deref(), Some("a b"));
        assert_eq!(session_path_id("/sessions/a+b").as_deref(), Some("a+b"));
        // `&` is part of the id, raw or escaped — never a separator.
        assert_eq!(session_path_id("/sessions/a&b").as_deref(), Some("a&b"));
        assert_eq!(session_path_id("/sessions/a%26b").as_deref(), Some("a&b"));
        assert_eq!(session_path_id("/sessions/a=b").as_deref(), Some("a=b"));
        assert_eq!(session_path_id("/sessions/%E6%97%A5").as_deref(), Some("日"));
        assert_eq!(session_path_id("/sessions/bad%zz"), None);
        assert_eq!(session_path_id("/sessions/a%+1"), None);
        assert_eq!(session_path_id("/sessions/"), None);
        assert_eq!(session_path_id("/sessions/a/b"), None);
        assert_eq!(session_path_id("/sessions"), None);
    }

    #[test]
    fn the_gate_form_carries_perf_only() {
        let plain = token_form(Some("x=1"));
        assert!(plain.contains("Access token required."));
        assert!(!plain.contains("name=\"perf\""));
        assert!(token_form(Some("perf=1&x=2")).contains("<input type=\"hidden\" name=\"perf\" value=\"1\">\n<label>"));
        assert!(!token_form(Some("perf=2")).contains("name=\"perf\""));
    }

    #[test]
    fn the_embedded_page_is_the_repo_page() {
        let on_disk = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../src/ui.html")).unwrap();
        assert_eq!(UiSource::Embedded.load().unwrap(), on_disk);
        assert_eq!(UiSource::default_for_build().load().unwrap(), on_disk);
    }
}
