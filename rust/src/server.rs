//! HTTP and WebSocket front end (axum). Routes, status codes and bodies
//! mirror `handleHttp` / `handleWs` in `src/server.js`. Handlers hold no
//! session state: they translate requests into coordinator commands.
//!
//! Routes: `GET /`, `GET /sessions`, `GET /version`, `DELETE /sessions/:id`,
//! `PATCH /sessions/:id`, `POST /sessions/:id/move` (BT-003 FR-60: the
//! order of the tabs), the `/ws` upgrade, the past-session routes
//! (BT-003 FR-30: `GET /past-sessions`, `POST /sessions/:id/close`,
//! `POST /past-sessions/:id/reopen`, `DELETE /past-sessions/:id`, and
//! FR-58: `GET /past-sessions/:id/preview` — an
//! addition the Node server does not have), and the agent API (BT-006
//! FR-11 item 23) when the config has `api_enabled = true`. Only the
//! method/path pairs in `shared_agent_path` reuse page handlers.
//!
//! Until the restore at start has been executed, everything that shows or
//! touches sessions answers 503 (BT-003 FR-10, FR-12): a 200 with the
//! still-empty list would make an open tab drop the sessions it holds and
//! create fresh shells. `/` and `/version` answer from the start.

use crate::coordinator::Attached;
use crate::resume::{valid_client_id, Parked, Registration, Resumable, Unacked};
use std::collections::VecDeque;
use crate::session_lock::{Action, Close, Denied, Outcome};
use crate::audit::{AuditLog, LineAudit};
use crate::config::{authorized, Config};
use crate::coordinator::{client_channel_in, AttachTarget, BacklogDir, MAX_CLIENT_BACKLOG_BYTES, Coordinator, ExecOutcome, MoveError, Outbound, WsInput};
use crate::perf::{perf_line, PerfLog, MAX_PERF_BODY_BYTES};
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
use std::sync::atomic::{AtomicBool, Ordering};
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
    /// Set once the restore at start has been executed. Sessions are not
    /// served before that.
    pub ready: Arc<AtomicBool>,
    /// A completed hold serves only the page and its read-only list.
    pub pending: Arc<crate::supervisor::RestoreHold>,
    pub audit: Option<AuditLog>,
    /// Where `POST /perf` appends; `None`: the route answers 500, as an
    /// unwritable file does.
    pub perf: Option<PerfLog>,
    /// Where the output of a client that stopped reading waits (see
    /// [`crate::outbox`]).
    pub backlog: BacklogDir,
    /// The WebSocket connections being served.
    pub sockets: Sockets,
    /// The clients a later connection can go on with (FR-26).
    pub resumable: Resumable,
    /// Set in a candidate started on trial (BT-002 FR-20): while it is on
    /// trial only `/version` and its ready report answer.
    pub trial: Option<Arc<crate::update::trial::TrialState>>,
    /// The install this product runs from, for the update endpoints;
    /// `None` when it is not an installed copy.
    pub update: Option<Arc<crate::update::resident::UpdateHost>>,
    /// The config file this server was started with, as the gate says it
    /// to who looks for the token (Issue #241).
    pub config_path: Option<PathBuf>,
}

/// How long the end of the server waits for the socket tasks to deliver
/// what is queued and close: the grace a client that does not read gets,
/// the closing frame, and a moment more.
pub const SOCKET_DRAIN_TIMEOUT: Duration =
    Duration::from_millis(CLOSING_GRACE.as_millis() as u64 + CLOSE_FRAME_TIMEOUT.as_millis() as u64 + 1000);

/// Counts the WebSocket connections being served, so that the end of the
/// server can wait until they are done.
#[derive(Clone, Default)]
pub struct Sockets(Arc<SocketsInner>);

#[derive(Default)]
struct SocketsInner {
    open: std::sync::atomic::AtomicUsize,
    none_left: tokio::sync::Notify,
}

/// One connection being served; dropping it says the connection is done.
struct OpenSocket(Sockets);

impl Sockets {
    fn enter(&self) -> OpenSocket {
        self.0.open.fetch_add(1, Ordering::AcqRel);
        OpenSocket(self.clone())
    }

    /// How many connections are being served.
    pub fn open(&self) -> usize {
        self.0.open.load(Ordering::Acquire)
    }

    /// Resolves when no connection is being served.
    pub async fn drained(&self) {
        loop {
            let waiting = self.0.none_left.notified();
            tokio::pin!(waiting);
            // Registered before the look: a connection that ends between
            // the look and the wait is not missed.
            waiting.as_mut().enable();
            if self.open() == 0 {
                return;
            }
            waiting.await;
        }
    }
}

impl Drop for OpenSocket {
    fn drop(&mut self) {
        if self.0 .0.open.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0 .0.none_left.notify_waiters();
        }
    }
}

impl AppState {
    fn ready(&self) -> bool {
        self.ready.load(Ordering::Acquire) && self.pending.sessions().is_none()
    }

    fn on_trial(&self) -> bool {
        self.trial.as_ref().is_some_and(|trial| trial.on_trial())
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new().route("/ws", any(ws_upgrade)).fallback(http).with_state(state)
}

fn action_response(result: Result<Outcome, Denied>) -> Response {
    match result {
        Ok(Outcome::Key(key, revision)) => not_stored(send_json(StatusCode::OK, &json!({ "key": key, "revision": revision }))),
        Ok(Outcome::Info(info)) => send_json(StatusCode::OK, &info),
        Ok(Outcome::Done) => send_json(StatusCode::OK, &json!({ "ok": true })),
        Err(Denied::Locked) => send_json(StatusCode::CONFLICT, &json!({ "code": "locked" })),
        Err(Denied::Updating) => updating(),
        Err(Denied::Missing) => empty(StatusCode::NOT_FOUND),
        Err(Denied::Running) => running(),
        Err(Denied::Shell(message)) => send_json(StatusCode::INTERNAL_SERVER_ERROR, &json!({ "error": message })),
    }
}

/// 409: the session was left as it is, a program runs in it.
fn running() -> Response {
    send_json(StatusCode::CONFLICT, &json!({ "running": true }))
}

fn query_param(query: Option<&str>, name: &str) -> Option<String> {
    form_urlencoded::parse(query?.as_bytes()).find(|(k, _)| k == name).map(|(_, v)| v.into_owned())
}

fn authorization(headers: &HeaderMap) -> Option<&str> {
    headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok())
}

/// Whether the request is let in: with the token (`Authorization`,
/// `?token=`), from anywhere — or, for this server's own page, with the
/// cookie the browser was given when it was first let in (Issue #240;
/// [`crate::gate`]). The cookie is the page's: it does not count for the
/// agent API (`/api/…`), which is asked with the token as before.
/// `socket`: the request is a WebSocket's.
fn is_authorized(state: &AppState, method: &Method, path: &str, headers: &HeaderMap, query: Option<&str>, socket: bool) -> bool {
    authorized(&state.cfg, authorization(headers), query_param(query, "token").as_deref())
        || (!path.starts_with("/api/")
            && crate::gate::has_cookie(headers, state.cfg.port, &state.cfg.token)
            && crate::gate::from_own_page(method, headers, socket))
}

/// The answer, with the cookie that lets this browser in from now on.
fn with_cookie(state: &AppState, mut response: Response) -> Response {
    if let Ok(line) = crate::gate::set_cookie(state.cfg.port, &state.cfg.token).parse() {
        response.headers_mut().append(header::SET_COOKIE, line);
    }
    response
}

/// Not kept by the browser or anything between: the gate, and the answer
/// to its form.
fn not_stored(mut response: Response) -> Response {
    response.headers_mut().insert(header::CACHE_CONTROL, axum::http::HeaderValue::from_static("no-store"));
    response
}

/// The largest request body read (a rename, an API command).
const MAX_BODY_BYTES: usize = 1024 * 1024;

/// How long a refused body is read on for (see [`too_large`]).
const REFUSED_BODY_READ: Duration = Duration::from_secs(2);

/// 413, after the rest of the body has been read and dropped
/// ([`read_out`]).
async fn too_large(body: &mut Body) -> Response {
    read_out(body).await;
    empty(StatusCode::PAYLOAD_TOO_LARGE)
}

/// Read what is left of a request body and drop it — as far as it comes
/// within [`REFUSED_BODY_READ`] and [`MAX_BODY_BYTES`]: a client that
/// sends more, or slower, or stops halfway, is answered then all the same
/// (and may see its connection reset instead of the answer).
async fn read_out(body: &mut Body) {
    let rest = async {
        let mut read = 0usize;
        while let Some(Ok(data)) = next_data(body).await {
            read += data.len();
            if read > MAX_BODY_BYTES {
                break;
            }
        }
    };
    let _ = tokio::time::timeout(REFUSED_BODY_READ, rest).await;
}

/// A request body the handler and [`http`] both hold: what the handler
/// has not read of it is read out before the answer goes.
struct SharedBody(Arc<std::sync::Mutex<Body>>);

impl axum::body::HttpBody for SharedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Bytes>, axum::Error>>> {
        let mut body = self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        std::pin::Pin::new(&mut *body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).size_hint()
    }
}

/// The next piece of a request body; `None` at its end.
async fn next_data(body: &mut Body) -> Option<Result<Bytes, axum::Error>> {
    use axum::body::HttpBody;
    loop {
        let frame = std::future::poll_fn(|cx| std::pin::Pin::new(&mut *body).poll_frame(cx)).await?;
        match frame {
            // (Trailers are not data: read past.)
            Ok(frame) => {
                if let Ok(data) = frame.into_data() {
                    return Some(Ok(data));
                }
            }
            Err(e) => return Some(Err(e)),
        }
    }
}

/// As in readJsonBody, an empty body is an empty object.
async fn json_bytes(req: Request) -> Option<Bytes> {
    let bytes = axum::body::to_bytes(req.into_body(), MAX_BODY_BYTES).await.ok()?;
    Some(if bytes.is_empty() { Bytes::from_static(b"{}") } else { bytes })
}

async fn read_json_body(req: Request) -> Option<Value> {
    serde_json::from_slice(&json_bytes(req).await?).ok()
}

/// The agent API's gate (`apiGuard`), in the Node server's order: disabled
/// is 404 whoever asks, then the token, and only then the 503 of a start
/// that has not restored yet. `None`: go ahead.
fn api_guard(state: &AppState, authorized: bool) -> Option<StatusCode> {
    if !state.cfg.api_enabled {
        Some(StatusCode::NOT_FOUND)
    } else if !authorized {
        Some(StatusCode::UNAUTHORIZED)
    } else if !state.ready() {
        Some(StatusCode::SERVICE_UNAVAILABLE)
    } else {
        None
    }
}

/// `String(value || '')` for what a JSON body can carry as a command or a
/// name: text as it is, a number or `true` as its text, and nothing for
/// what JavaScript calls falsy. Arrays and objects are not commands.
fn js_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) if n.as_f64() != Some(0.0) => match n.as_f64() {
            // JavaScript writes a whole number without a fraction: 1.0 is "1".
            Some(f) if !n.is_i64() && !n.is_u64() && f.fract() == 0.0 && f.abs() < 1e21 => format!("{f:.0}"),
            _ => n.to_string(),
        },
        Some(Value::Bool(true)) => "true".to_string(),
        _ => String::new(),
    }
}

/// `Number(text) || 0` for the `since` parameter.
fn since_param(text: Option<&str>) -> f64 {
    let text = text.unwrap_or("").trim();
    // JavaScript's radix prefixes (unsigned only: "-0x10" is NaN there).
    for (prefix, radix) in [("0x", 16), ("0X", 16), ("0o", 8), ("0O", 8), ("0b", 2), ("0B", 2)] {
        if let Some(digits) = text.strip_prefix(prefix) {
            let plain = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_alphanumeric());
            return if plain { u64::from_str_radix(digits, radix).map(|n| n as f64).unwrap_or(0.0) } else { 0.0 };
        }
    }
    // Rust also parses "inf" and "nan" spellings JavaScript does not.
    if text.bytes().any(|b| b.is_ascii_alphabetic() && b != b'e' && b != b'E') {
        return match text {
            "Infinity" | "+Infinity" => f64::INFINITY,
            "-Infinity" => f64::NEG_INFINITY,
            _ => 0.0,
        };
    }
    text.parse::<f64>().ok().filter(|n| !n.is_nan()).unwrap_or(0.0)
}

fn empty(code: StatusCode) -> Response {
    code.into_response()
}

fn send_json(code: StatusCode, value: &impl serde::Serialize) -> Response {
    let body = serde_json::to_string(value).expect("serialize response");
    (code, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}

/// 503 while an update handover is under way, saying so (BT-002 FR-32):
/// the page does not count it as a failure of the server.
fn updating() -> Response {
    send_json(StatusCode::SERVICE_UNAVAILABLE, &json!({ "updating": true }))
}

fn html(code: StatusCode, body: impl Into<Body>) -> Response {
    (code, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], body.into()).into_response()
}

fn tray_available(state: &AppState) -> bool {
    state.cfg.tray_enabled && cfg!(any(windows, target_os = "macos")) && !crate::tray::switched_off()
}

/// The token gate (Issues #240, #241; the page is [`crate::gate::page`]).
/// Its form is sent with POST to `/auth`: the token is in no address, so
/// in no history. What the page was asked for — `session`, `perf`,
/// everything but the token — goes along in `next`, and the page is
/// opened with it. `refused`: a token was given, and it was not the one.
fn token_form(state: &AppState, query: Option<&str>, refused: bool) -> String {
    crate::gate::page(&crate::gate::Gate {
        next: crate::gate::carried(query),
        refused,
        config_path: state.config_path.as_ref().map(|path| path.display().to_string()),
        tray: tray_available(state),
        command: crate::gate::COMMAND_COPIES,
    })
}

/// `POST /auth`: the gate's form. The right token: the browser is given
/// its cookie and sent to the page it asked for. Another one: the gate
/// again, saying so.
async fn gate_answer(state: &AppState, req: Request) -> Response {
    let Ok(bytes) = axum::body::to_bytes(req.into_body(), MAX_BODY_BYTES).await else {
        return empty(StatusCode::PAYLOAD_TOO_LARGE);
    };
    let field = |name: &str| form_urlencoded::parse(&bytes).find(|(k, _)| k == name).map(|(_, v)| v.into_owned());
    let next = field("next").unwrap_or_default();
    if !authorized(&state.cfg, None, field("token").as_deref()) {
        return not_stored(html(StatusCode::UNAUTHORIZED, token_form(state, Some(&next), true)));
    }
    let to = crate::gate::page_address(&next);
    not_stored(with_cookie(state, (StatusCode::SEE_OTHER, [(header::LOCATION, to)]).into_response()))
}

/// `<prefix><id><suffix>` → the decoded id (one path segment).
fn path_id(path: &str, prefix: &str, suffix: &str) -> Option<String> {
    let raw = path.strip_prefix(prefix)?.strip_suffix(suffix)?;
    if raw.is_empty() || raw.contains('/') {
        return None;
    }
    // A path segment is percent-decoded and nothing else: `+` and `&` are
    // literal there (form decoding would split the id at `&`).
    crate::osc7::percent_decode(raw).filter(|id| !id.is_empty())
}

/// The answer to a change of the row of tabs that was not made.
fn row_refused(why: MoveError) -> Response {
    match why {
        MoveError::NoSuchTab | MoveError::NoSuchGroup => empty(StatusCode::NOT_FOUND),
        MoveError::NoSuchPlace => send_json(StatusCode::CONFLICT, &json!({ "error": "the tab to move in front of is not there" })),
        MoveError::Conflict => send_json(StatusCode::CONFLICT, &json!({ "error": "that place is not in that group, or the group is the default group" })),
        MoveError::Invalid => empty(StatusCode::BAD_REQUEST),
        MoveError::Updating => updating(),
    }
}

/// `/sessions/<id>` → the decoded id.
fn session_path_id(path: &str) -> Option<String> {
    path_id(path, "/sessions/", "")
}

/// BT-006 FR-11 item 23. Only these operations have a page equivalent.
/// In particular, sharing an id prefix must not expose takeover, kill,
/// group confirmation/close, or profile management to an agent.
fn shared_agent_path<'a>(method: &Method, path: &'a str) -> Option<&'a str> {
    let page = path.strip_prefix("/api/")?;
    let mut parts = page.split('/');
    let resource = parts.next()?;
    let id = parts.next();
    let action = parts.next();
    if id == Some("") || parts.next().is_some() { return None; }
    match (method.as_str(), resource, id, action) {
        ("GET", "groups" | "past-sessions" | "profiles", None, None)
        | ("POST", "groups", None, None)
        | ("PATCH", "groups" | "sessions", Some(_), None)
        | ("DELETE", "groups", Some(_), None)
        | ("POST", "groups", Some(_), Some("move" | "ungroup"))
        | ("POST", "sessions", Some(_), Some("move" | "close"))
        | ("GET", "sessions", Some(_), Some("history.txt"))
        | ("GET", "past-sessions", Some(_), Some("preview"))
        | ("POST", "past-sessions", Some(_), Some("reopen")) => path.strip_prefix("/api"),
        _ => None,
    }
}

/// An empty request uses the safe default. Do not let a typo or two
/// conflicting instructions silently select a destructive operation.
async fn agent_close(req: Request, query: Option<&str>) -> Option<Close> {
    // Deserialize directly so duplicate fields cannot overwrite each
    // other. Serde also accepts positional arrays for structs, which the
    // API does not allow.
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Options {
        #[serde(default)]
        close_running: bool,
    }
    let body = json_bytes(req).await?;
    if !body.trim_ascii_start().starts_with(b"{") { return None; }
    let Options { close_running } = serde_json::from_slice(&body).ok()?;
    let mut unless = form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .filter(|(key, _)| key == "unless");
    if let Some((_, value)) = unless.next() {
        if close_running || value != "running" || unless.next().is_some() { return None; }
    }
    Some(Close::Api { close_running })
}

/// Every request but the WebSocket upgrade. The answer is made by
/// [`answer`]; before it goes, what the request's body still holds is read
/// out ([`read_out`]).
///
/// Many answers are made by the head alone — not authorized, no such
/// path, not ready yet, an update under way (a candidate on trial answers
/// 503 to nearly everything) — and a client may well send a body with
/// such a request, after the head, in a packet of its own. Answered and
/// closed with that body unread or still on its way, the connection is
/// reset under the client: it then gets an error instead of the answer
/// (seen on macOS as "Connection reset by peer", on Windows as an aborted
/// connection with no byte of the answer).
async fn http(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let asked = crate::applog::debug_on().then(|| asked_for(&state, &parts));
    let body = Arc::new(std::sync::Mutex::new(body));
    let response = answer(state, Request::from_parts(parts, Body::new(SharedBody(body.clone())))).await;
    match asked {
        Some(Some((from, asked))) => crate::log_debug!("http: {asked} -> {} in {} ms", response.status().as_u16(), from.elapsed().as_millis()),
        Some(None) => strangers_request(),
        None => {}
    }
    // (The handler is done with the request: nobody else holds the body.
    // If somebody did, it is theirs to read.)
    if let Ok(body) = Arc::try_unwrap(body) {
        let mut body = body.into_inner().unwrap_or_else(|poisoned| poisoned.into_inner());
        use axum::body::HttpBody;
        if !body.is_end_stream() {
            read_out(&mut body).await;
        }
    }
    response
}

/// A request as the log says it, and when it came; `None` for one without
/// the token. (The path alone: a query can carry the token, or words
/// searched for.)
fn asked_for(state: &AppState, parts: &axum::http::request::Parts) -> Option<(std::time::Instant, String)> {
    let path = parts.uri.path();
    is_authorized(state, &parts.method, path, &parts.headers, parts.uri.query(), false)
        .then(|| (std::time::Instant::now(), format!("{:.16} {}", parts.method.as_str(), crate::applog::clipped(path, 200))))
}

/// Requests without the token are only counted, and the count is a line
/// once a minute at the most: who has no token must not be able to push
/// the other lines out of the log.
fn strangers_request() {
    static SEEN: std::sync::Mutex<(u64, Option<std::time::Instant>)> = std::sync::Mutex::new((0, None));
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    seen.0 += 1;
    if seen.1.is_none_or(|said| said.elapsed() >= Duration::from_secs(60)) {
        crate::log_debug!("http: {} requests without the token since the last such line", seen.0);
        *seen = (0, Some(std::time::Instant::now()));
    }
}

async fn answer(state: Arc<AppState>, req: Request) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().map(str::to_string);
    let query = query.as_deref();
    let authed = is_authorized(&state, &method, &path, req.headers(), query, false);
    let auth_header = authorization(req.headers()).map(str::to_string);
    let operation_key = req.headers().get("x-bt-operation-key").map(|h| h.to_str().unwrap_or_default().to_owned());
    let unless_running = query_param(query, "unless").as_deref() == Some("running");
    // Not before the restore at start has been executed (after the token
    // check: an unauthorized caller learns nothing about the state).
    let not_ready = || empty(StatusCode::SERVICE_UNAVAILABLE);

    // A candidate on trial (BT-002 FR-20): which version it is, and its
    // ready report. Everything else is 503 — saying that an update is
    // under way, so that a page keeps its session id and asks again.
    if state.on_trial() {
        if !authed {
            return empty(StatusCode::UNAUTHORIZED);
        }
        if method == Method::GET && path == "/version" {
            return send_json(StatusCode::OK, &VersionInfo { name: "browser-terminal", version: state.version, pid: std::process::id() });
        }
        if method == Method::GET && path == crate::update::handover::TRIAL_ROUTE {
            if let Some(trial) = &state.trial {
                return send_json(StatusCode::OK, &trial.report);
            }
        }
        return updating();
    }

    // Never dispatch to the coordinator or updater during a hold. Keep
    // the ordinary gate, page and version routes (and their auth rules).
    if let Some(sessions) = state.pending.sessions() {
        let page = method == Method::GET && matches!(path.as_str(), "/" | "/version");
        let gate = method == Method::POST && path == crate::gate::GATE_ROUTE;
        if !page && !gate {
            if path.starts_with("/api/") && !state.cfg.api_enabled {
                return empty(StatusCode::NOT_FOUND);
            }
            if !authed {
                return empty(StatusCode::UNAUTHORIZED);
            }
            if method == Method::GET && path == "/sessions" {
                let mut response = not_stored(send_json(StatusCode::OK, &sessions));
                // Also signal a hold with zero recoverable names.
                response.headers_mut().insert("x-bt-restore-pending", header::HeaderValue::from_static("1"));
                return response;
            }
            return not_ready();
        }
    }

    // ---- Updates (BT-002 FR-11): the host is asked, the host does it ----
    if path.starts_with("/update/") {
        if !authed {
            return empty(StatusCode::UNAUTHORIZED);
        }
        use crate::update::resident;
        let host = state.update.as_ref();
        if method == Method::GET && path == "/update/status" {
            return send_json(StatusCode::OK, &resident::status(host.map(|host| &**host)).await);
        }
        if method == Method::POST && (path == "/update/check" || path == "/update/apply" || path == "/update/cancel") {
            let Some(host) = host else {
                return send_json(StatusCode::CONFLICT, &json!({ "state": "error", "error": "not an installed copy: there is nothing to update" }));
            };
            if !state.ready() {
                return not_ready();
            }
            let (code, answer) = if path == "/update/check" {
                resident::check(host, &state.cfg).await
            } else if path == "/update/cancel" {
                resident::cancel(host, &state.coordinator).await
            } else {
                let Some(body) = read_json_body(req).await else { return empty(StatusCode::BAD_REQUEST) };
                // The requesting CLI may run inside a shell that apply itself
                // stops. Losing the HTTP connection must not cancel the final
                // save, host notification or rollback (Issue #253).
                let (host, cfg, coordinator) = (host.clone(), state.cfg.clone(), state.coordinator.clone());
                tokio::spawn(async move { resident::apply(&host, &cfg, &coordinator, &body).await })
                    .await
                    .unwrap_or_else(|err| {
                        crate::log_warn!("update: apply task failed: {err}");
                        (500, json!({ "state": "error", "error": "update task failed" }))
                    })
            };
            return send_json(StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), &answer);
        }
        return empty(StatusCode::NOT_FOUND);
    }

    // ---- An explicit restart (BT-006 FR-30): the host is asked ----
    if path == crate::update::restart::ROUTE {
        use crate::update::restart;
        if !authed {
            return empty(StatusCode::UNAUTHORIZED);
        }
        if method == Method::GET {
            return send_json(StatusCode::OK, &restart::status(state.update.as_deref()));
        }
        if method != Method::POST {
            return empty(StatusCode::NOT_FOUND);
        }
        if !state.ready() {
            return not_ready();
        }
        // As for an update: whoever asked may be gone before it is done.
        let (host, coordinator) = (state.update.clone(), state.coordinator.clone());
        let (code, answer) = tokio::spawn(async move { restart::restart(host, &coordinator).await })
            .await
            .unwrap_or_else(|_| (500, json!({ "state": "failed", "error": "the restart failed" })));
        return send_json(StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), &answer);
    }

    // POST /auth — the gate's form (before the token check: it is the check).
    if method == Method::POST && path == crate::gate::GATE_ROUTE {
        return gate_answer(&state, req).await;
    }

    // GET / — the UI page (or the token form, with 401, when unauthorized)
    if method == Method::GET && path == "/" {
        if !authed {
            // (A token in the address that is not the one: said.)
            return not_stored(html(StatusCode::UNAUTHORIZED, token_form(&state, query, query_param(query, "token").is_some())));
        }
        return match state.ui.load() {
            // Let in: this browser is, from now on (Issue #240). The page
            // is shown in no other site's frame — its cookie would let a
            // page that frames it show the terminal under its own buttons.
            Ok(page) => {
                let mut page = with_cookie(&state, html(StatusCode::OK, page));
                page.headers_mut().insert(header::CONTENT_SECURITY_POLICY, axum::http::HeaderValue::from_static("frame-ancestors 'self'"));
                page
            }
            Err(e) => {
                crate::log_warn!("cannot read the UI page: {e}");
                empty(StatusCode::INTERNAL_SERVER_ERROR)
            }
        };
    }

    if (method == Method::GET && path == "/profiles/manage")
        || (method == Method::POST && matches!(path.as_str(), "/profiles" | "/profiles/delete" | "/profiles/reveal" | "/profiles/start" | "/profiles/restart"))
    {
        use crate::profiles::Error;
        if !authed { return empty(StatusCode::UNAUTHORIZED); }
        if !state.ready() { return not_ready(); }
        let body = if method == Method::POST {
            let Some(body) = read_json_body(req).await else { return empty(StatusCode::BAD_REQUEST) };
            body
        } else { Value::Null };
        return match state.coordinator.manage(path, body, operation_key).await {
            Ok(value) => {
                let mut response = send_json(StatusCode::OK, &value);
                response.headers_mut().insert("cache-control", "no-store".parse().unwrap());
                response
            }
            Err(Error::DuplicateName) => send_json(StatusCode::CONFLICT, &json!({"error":"duplicate_name"})),
            Err(Error::Conflict) => empty(StatusCode::CONFLICT),
            Err(Error::Invalid) => empty(StatusCode::BAD_REQUEST),
            Err(Error::Unavailable) => not_ready(),
            Err(Error::Missing) => empty(StatusCode::FORBIDDEN),
        };
    }

    // Authentication above used the original path (no page cookies for
    // /api). Keep the agent origin for lock checks and audit records.
    let api = path.starts_with("/api/");
    let path = if let Some(page) = shared_agent_path(&method, &path) {
        if let Some(code) = api_guard(&state, authed) { return empty(code); }
        page.to_owned()
    } else {
        path
    };

    // The profiles a tab can be opened with (BT-003 FR-70): their names,
    // in the order of the config. What they start is not said.
    if method == Method::GET && path == "/profiles" {
        if !authed {
            return empty(StatusCode::UNAUTHORIZED);
        }
        let names = state.coordinator.profiles().await;
        return send_json(StatusCode::OK, &names.iter().map(|name| json!({ "name": name })).collect::<Vec<_>>());
    }
    if method == Method::GET && path == "/sessions" {
        if !authed {
            return empty(StatusCode::UNAUTHORIZED);
        }
        if !state.ready() {
            return not_ready();
        }
        let mut response = match state.coordinator.page_list().await {
            Some(sessions) => send_json(StatusCode::OK, &sessions),
            None => updating(),
        };
        if tray_available(&state) {
            response.headers_mut().insert("x-bt-tray", header::HeaderValue::from_static("1"));
        }
        return response;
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

    // POST /sessions/:id/move — move a tab (BT-003 FR-60). The body is
    // { before: string | null }: the id of the tab it comes in front of,
    // or null (or nothing) for the end. Answers the list as it is then.
    // 404: the session has no tab. 409: the tab named by `before` is not
    // there — the tabs are not what the caller saw, and nothing is moved.
    if method == Method::POST {
        if let Some(id) = path_id(&path, "/sessions/", "/move") {
            if !authed {
                return empty(StatusCode::UNAUTHORIZED);
            }
            if !state.ready() {
                return not_ready();
            }
            let Some(body) = read_json_body(req).await else { return empty(StatusCode::BAD_REQUEST) };
            let Some(body) = body.as_object() else { return empty(StatusCode::BAD_REQUEST) };
            let before = match body.get("before") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => return empty(StatusCode::BAD_REQUEST),
            };
            // `group` (BT-003 FR-65): the group the tab is to be in —
            // null: none. Not said (a caller that knows no groups): the
            // group the place lies inside of.
            let into = match body.get("group") {
                None => crate::tabs::Into::AsPlaced,
                Some(Value::Null) => crate::tabs::Into::None,
                Some(Value::String(s)) => crate::tabs::Into::Group(s.clone()),
                Some(_) => return empty(StatusCode::BAD_REQUEST),
            };
            return match state.coordinator.move_tab(id, before, into).await {
                Ok(list) => send_json(StatusCode::OK, &list),
                Err(why) => row_refused(why),
            };
        }
    }

    // POST /sessions/:id/active — a person chose the tab in a page: its
    // group remembers it as the one looked at last (BT-003 FR-84; UI-facing).
    // 404: the session has no tab.
    if method == Method::POST {
        if let Some(id) = path_id(&path, "/sessions/", "/active") {
            if !authed {
                return empty(StatusCode::UNAUTHORIZED);
            }
            if !state.ready() {
                return not_ready();
            }
            return match state.coordinator.activate(id).await {
                Ok(()) => send_json(StatusCode::OK, &json!({ "ok": true })),
                Err(why) => row_refused(why),
            };
        }
    }

    // The groups of tabs (BT-003 FR-63 to FR-65, FR-83).
    //   GET    /groups           the groups, in their order (the default group among them)
    //   POST   /groups           {sessions?, name?, color?} → the new group
    //   PATCH  /groups/:id       {name?, color?, collapsed?} → the group
    //   DELETE /groups/:id       empty only; preview + close or ungroup for populated groups
    //   POST   /groups/:id/move  {before_group} (or {before}: a tab of that group) → the list of sessions
    // 404: no such group (or, creating one, a session without a tab).
    // 409: the place is gone; the default group is not deleted. 400: not a
    // name, a colour or a list of tabs.
    if path == "/groups" || path.starts_with("/groups/") {
        use crate::coordinator::group_close::{Operation, Refusal};
        let preview = path_id(&path, "/groups/", "/delete-preview").filter(|_| method == Method::GET);
        let close = path_id(&path, "/groups/", "/close").filter(|_| method == Method::POST);
        let ungroup = path_id(&path, "/groups/", "/ungroup").filter(|_| method == Method::POST);
        let moved = path_id(&path, "/groups/", "/move");
        let one = path_id(&path, "/groups/", "");
        let known = (path == "/groups" && (method == Method::GET || method == Method::POST))
            || preview.is_some() || close.is_some() || ungroup.is_some()
            || (moved.is_some() && method == Method::POST)
            || (one.is_some() && (method == Method::PATCH || method == Method::DELETE));
        if known {
            if !authed {
                return empty(StatusCode::UNAUTHORIZED);
            }
            if !state.ready() {
                return not_ready();
            }
            if preview.is_some() || close.is_some() || ungroup.is_some() || method == Method::DELETE {
                let (id, op) = if let Some(id) = preview {
                    (id, Operation::Preview)
                } else if let Some(id) = ungroup {
                    (id, Operation::Ungroup)
                } else if let Some(id) = close {
                    #[derive(serde::Deserialize)]
                    struct CloseGroup {
                        #[serde(default)]
                        confirmation: String,
                        #[serde(default)]
                        keys: std::collections::HashMap<String, String>,
                    }
                    let Some(body) = read_json_body(req).await else { return empty(StatusCode::BAD_REQUEST) };
                    let Ok(CloseGroup { confirmation, keys }) = serde_json::from_value(body) else { return empty(StatusCode::BAD_REQUEST) };
                    (id, Operation::Close { confirmation, keys })
                } else {
                    (one.unwrap_or_default(), Operation::DeleteEmpty)
                };
                let conflict = |body: Value| send_json(StatusCode::CONFLICT, &body);
                return match state.coordinator.group_action(id, op).await {
                    Ok(data) => not_stored(send_json(StatusCode::OK, &data)),
                    Err(Refusal::Row(MoveError::Conflict)) => conflict(json!({"code":"default_group"})),
                    Err(Refusal::Row(why)) => row_refused(why),
                    Err(Refusal::Required(count)) => conflict(json!({"code":"confirmation_required","count":count})),
                    Err(Refusal::Stale) => conflict(json!({"code":"confirmation_stale"})),
                    Err(Refusal::Restarting(ids)) => conflict(json!({"code":"restarting","sessions":ids})),
                    Err(Refusal::Locked(ids)) => conflict(json!({"code":"locked","sessions":ids})),
                };
            }
            if method == Method::GET {
                return send_json(StatusCode::OK, &state.coordinator.groups().await);
            }
            let Some(body) = read_json_body(req).await else { return empty(StatusCode::BAD_REQUEST) };
            let Some(body) = body.as_object() else { return empty(StatusCode::BAD_REQUEST) };
            // A string, or not there (null counts as not there).
            let text = |key: &str| -> Result<Option<String>, ()> {
                match body.get(key) {
                    None | Some(Value::Null) => Ok(None),
                    Some(Value::String(s)) => Ok(Some(s.clone())),
                    Some(_) => Err(()),
                }
            };
            if let Some(id) = moved {
                let (Ok(before), Ok(before_group)) = (text("before"), text("before_group")) else { return empty(StatusCode::BAD_REQUEST) };
                return match state.coordinator.move_group(id, before, before_group).await {
                    Ok(list) => send_json(StatusCode::OK, &list),
                    Err(why) => row_refused(why),
                };
            }
            let (Ok(name), Ok(color)) = (text("name"), text("color")) else { return empty(StatusCode::BAD_REQUEST) };
            if let Some(id) = one {
                let collapsed = match body.get("collapsed") {
                    None | Some(Value::Null) => None,
                    Some(Value::Bool(b)) => Some(*b),
                    Some(_) => return empty(StatusCode::BAD_REQUEST),
                };
                return match state.coordinator.edit_group(id, name, color, collapsed).await {
                    Ok(group) => send_json(StatusCode::OK, &group),
                    Err(why) => row_refused(why),
                };
            }
            // (No tabs said: an empty group — Issue #258.)
            let sessions: Option<Vec<String>> = match body.get("sessions") {
                None | Some(Value::Null) => Some(Vec::new()),
                Some(list) => list.as_array().and_then(|list| list.iter().map(|s| s.as_str().map(str::to_string)).collect()),
            };
            let Some(sessions) = sessions else { return empty(StatusCode::BAD_REQUEST) };
            return match state.coordinator.create_group(name.unwrap_or_default(), color, sessions).await {
                Ok(group) => send_json(StatusCode::OK, &group),
                Err(why) => row_refused(why),
            };
        }
    }

    // BT-010. The agent surface deliberately has no takeover route.
    let prefix = if api { "/api/sessions/" } else { "/sessions/" };
    let takeover = !api && path.ends_with("/takeover");
    if let Some(id) = path_id(&path, prefix, if takeover { "/takeover" } else { "/lock" }) {
        if api {
            if let Some(code) = api_guard(&state, authed) { return empty(code); }
        } else if !authed {
            return empty(StatusCode::UNAUTHORIZED);
        }
        if !state.ready() { return not_ready(); }
        let action = if method == Method::DELETE && !takeover {
            Action::Release { api }
        } else if method == Method::POST {
            let Some(body) = read_json_body(req).await else { return empty(StatusCode::BAD_REQUEST) };
            let field = |name: &str| body.get(name).and_then(Value::as_str).and_then(crate::restore::sanitize_user_name);
            let Some(owner) = field("owner") else { return empty(StatusCode::BAD_REQUEST) };
            if takeover {
                let (Some(reason), Some(revision)) = (field("reason"), field("revision")) else { return empty(StatusCode::BAD_REQUEST) };
                Action::Takeover { owner, reason, revision }
            } else {
                Action::Acquire { owner, api }
            }
        } else {
            return empty(StatusCode::NOT_FOUND);
        };
        return action_response(state.coordinator.act(id, operation_key, action).await);
    }

    if let Some(id) = session_path_id(&path) {
        // DELETE /sessions/:id — kill a session (UI-facing)
        if method == Method::DELETE {
            if !authed {
                return empty(StatusCode::UNAUTHORIZED);
            }
            if !state.ready() {
                return not_ready();
            }
            if state.coordinator.updating() {
                return updating();
            }
            return action_response(state.coordinator.act(id, operation_key, Action::Kill(unless_running)).await);
        }

        // PATCH /sessions/:id — edit a session.
        // Name and subtitle can be edited independently. Null or blank clears a field.
        // With `pinned` (true | false) and `color` (a colour's name |
        // null) the tab is pinned or unpinned, and given a colour of its
        // own or none (BT-003 FR-77, FR-78; BT-006 FR-11, item 18). A body
        // with one of them and no `name` leaves the name as it is.
        if method == Method::PATCH {
            if !authed {
                return empty(StatusCode::UNAUTHORIZED);
            }
            if !state.ready() {
                return not_ready();
            }
            if !state.coordinator.list().await.iter().any(|s| s.id == id) {
                return empty(StatusCode::NOT_FOUND);
            }
            let Some(body) = read_json_body(req).await else { return empty(StatusCode::BAD_REQUEST) };
            let Some(body) = body.as_object() else { return empty(StatusCode::BAD_REQUEST) };
            let name = match body.get("name") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => return empty(StatusCode::BAD_REQUEST),
            };
            let subtitle = match body.get("subtitle") {
                None => None,
                Some(Value::Null) => Some(None),
                Some(Value::String(s)) => Some(Some(s.clone())),
                Some(_) => return empty(StatusCode::BAD_REQUEST),
            };
            let pinned = match body.get("pinned") {
                None => None,
                Some(Value::Bool(on)) => Some(*on),
                Some(_) => return empty(StatusCode::BAD_REQUEST),
            };
            let color = match body.get("color") {
                None => None,
                Some(Value::Null) => Some(None),
                Some(Value::String(c)) if crate::tabs::COLORS.contains(&c.as_str()) => Some(Some(c.clone())),
                Some(_) => return empty(StatusCode::BAD_REQUEST),
            };
            let marks = pinned.is_some() || color.is_some();
            // (The name first: the answer of what comes last is the tab as it is then.)
            let mut answer = None;
            // Through `/api`, a body that names nothing this route edits (`{}`,
            // a misspelt field) is a mistake and changes nothing (BT-006
            // FR-11, item 23; Issue #292): `{"name": null}` clears the name.
            if api && !marks && subtitle.is_none() && !body.contains_key("name") {
                return empty(StatusCode::BAD_REQUEST);
            }
            // The page's own route keeps the legacy empty-body rename. A subtitle alone leaves the name intact.
            let name = (body.contains_key("name") || (!marks && subtitle.is_none())).then_some(name);
            if name.is_some() || subtitle.is_some() {
                match state.coordinator.act(id.clone(), operation_key, Action::Rename { name, subtitle, api }).await {
                    Ok(Outcome::Info(info)) => answer = Some(info),
                    result => return action_response(result),
                }
            }
            if marks {
                match state.coordinator.mark_tab(id, pinned, color).await {
                    Ok(info) => answer = Some(info),
                    Err(why) => return row_refused(why),
                }
            }
            return match answer {
                Some(info) => send_json(StatusCode::OK, &info),
                None => empty(StatusCode::NOT_FOUND),
            };
        }
    }

    // POST /perf — the page's performance snapshots (it sends them only
    // with ?perf=1). Each one is appended as a JSON line to perf.log in
    // the config directory (BT-006 FR-15), stamped with the server's
    // clock. No session is involved: it answers before the restore too.
    if method == Method::POST && path == "/perf" {
        if !authed {
            return empty(StatusCode::UNAUTHORIZED);
        }
        // A declared length over the limit is refused, and so is a body
        // that turns out longer than it said (or said nothing).
        //
        // Refused — but what the client is still sending is taken off the
        // connection first (`too_large`): an answer sent while the client
        // is still sending, on a connection that is then closed with the
        // rest unread, reaches the client as a reset connection instead
        // of the 413 (one time in some dozens for a body just over the
        // limit, most times for a larger one). The Node server reads the
        // rest as well.
        let declared = req
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let mut body = req.into_body();
        if declared > MAX_PERF_BODY_BYTES as u64 {
            return too_large(&mut body).await;
        }
        let mut bytes = Vec::new();
        while let Some(data) = next_data(&mut body).await {
            // A body that ends in an error (the client went away halfway)
            // is refused like one that is too long, as before.
            let Ok(data) = data else { return empty(StatusCode::PAYLOAD_TOO_LARGE) };
            bytes.extend_from_slice(&data);
            if bytes.len() > MAX_PERF_BODY_BYTES {
                return too_large(&mut body).await;
            }
        }
        let body = if bytes.is_empty() { Some(json!({})) } else { serde_json::from_slice(&bytes).ok() };
        let Some(Value::Object(body)) = body else {
            return empty(StatusCode::BAD_REQUEST);
        };
        let line = perf_line(&crate::coordinator::now_rfc3339(), &body);
        return match &state.perf {
            Some(log) if log.append(line).await => send_json(StatusCode::OK, &json!({ "ok": true })),
            _ => empty(StatusCode::INTERNAL_SERVER_ERROR),
        };
    }

    // Files dropped on a tab (BT-003 FR-75): written into the directory
    // the session is in.
    //   POST /sessions/<id>/upload-check   {"names": [...]} -> where they
    //     would go, which of them are there already, which are no names
    //   POST /sessions/<id>/upload?name=<name>[&replace=1][&dir=<the
    //     directory the question was answered for>]   the file
    if method == Method::POST {
        let check = path_id(&path, "/sessions/", "/upload-check");
        let upload = path_id(&path, "/sessions/", "/upload");
        if let Some(id) = check.clone().or(upload.clone()) {
            if !authed {
                return empty(StatusCode::UNAUTHORIZED);
            }
            if !state.ready() {
                return not_ready();
            }
            let Some(session) = state.coordinator.list().await.into_iter().find(|s| s.id == id) else { return empty(StatusCode::NOT_FOUND) };
            let dir = std::path::PathBuf::from(&session.cwd);
            if check.is_some() {
                let Some(body) = read_json_body(req).await else { return empty(StatusCode::BAD_REQUEST) };
                let names: Vec<String> = match body.get("names").and_then(Value::as_array) {
                    Some(names) if names.len() <= 1000 && names.iter().all(Value::is_string) => names.iter().filter_map(Value::as_str).map(str::to_string).collect(),
                    _ => return empty(StatusCode::BAD_REQUEST),
                };
                let cwd = session.cwd.clone();
                let Ok((exists, invalid, there)) = tokio::task::spawn_blocking(move || {
                    let (exists, invalid) = crate::upload::check(&dir, &names);
                    (exists, invalid, dir.is_dir())
                })
                .await
                else {
                    return empty(StatusCode::INTERNAL_SERVER_ERROR);
                };
                return send_json(StatusCode::OK, &json!({ "dir": cwd, "there": there, "exists": exists, "invalid": invalid, "max": crate::upload::UPLOAD_MAX }));
            }
            return upload_file(&state, session, query, req).await;
        }
    }

    // GET /sessions/<id>/images/<n> — an image a program of the session
    // showed (BT-003 FR-80): the file as the program gave it, of one of
    // the kinds that are shown.
    if method == Method::GET {
        let asked = path.strip_prefix("/sessions/").and_then(|rest| rest.split_once("/images/"));
        if let Some((session, image)) = asked.filter(|(session, image)| !session.is_empty() && !session.contains('/') && !image.contains('/')) {
            if !authed {
                return empty(StatusCode::UNAUTHORIZED);
            }
            let Some(session) = crate::osc7::percent_decode(session) else { return empty(StatusCode::NOT_FOUND) };
            let Ok(image) = image.parse::<u64>() else { return empty(StatusCode::NOT_FOUND) };
            let Some(image) = state.coordinator.image(session, image).await else { return empty(StatusCode::NOT_FOUND) };
            return (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, image.kind.mime()),
                    // (It is what a program wrote: read as that kind of image and as nothing else.)
                    (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                    // (A number is one image for good: a page need not ask twice.)
                    (header::CACHE_CONTROL, "private, max-age=3600"),
                ],
                Bytes::from(image.bytes.as_ref().clone()),
            )
                .into_response();
        }
    }

    // GET /sessions/<id>/history.txt — the session's whole history as
    // plain text, to be saved as a file (Issue #140): streamed from the
    // store, not held in memory, however long it is.
    if method == Method::GET {
        if let Some(id) = path_id(&path, "/sessions/", "/history.txt") {
            if !authed {
                return empty(StatusCode::UNAUTHORIZED);
            }
            if !state.ready() {
                return not_ready();
            }
            // (`?tail=<bytes>`: the end of it only, for a page to read: Issue #183.)
            let tail = match query_param(query, "tail") {
                None => None,
                Some(v) => match v.parse::<usize>() {
                    Ok(n) if n > 0 => Some(n.min(TAIL_BYTES_MAX)),
                    _ => return empty(StatusCode::BAD_REQUEST),
                },
            };
            return history_text(&state, id, tail).await;
        }
    }

    // GET /sessions/<id>/history?before=<offset>&max=<bytes> — an older
    // part of an open tab's history, from the store (Issue #140): the
    // part that ends at the stream offset `before`. A page asks for it
    // when its user wants to see what lies in front of the replay.
    if method == Method::GET {
        if let Some(id) = path_id(&path, "/sessions/", "/history") {
            if !authed {
                return empty(StatusCode::UNAUTHORIZED);
            }
            if !state.ready() {
                return not_ready();
            }
            let number = |name: &str| query_param(query, name).and_then(|v| v.parse::<u64>().ok());
            let Some(before) = number("before") else { return empty(StatusCode::BAD_REQUEST) };
            let max = number("max").unwrap_or(OLDER_BYTES).clamp(1, OLDER_BYTES_MAX);
            return older(&state, id, before, max).await;
        }
    }

    // ---- Past sessions (BT-003 FR-30) ----
    // Closed tabs: kept, listed here, never restored on their own. Like
    // every route that shows or touches sessions: the token first, then
    // 503 until the restore at start has been executed.
    let past_route = if method == Method::GET && path == "/past-sessions" {
        Some(PastRoute::List)
    } else if method == Method::GET {
        path_id(&path, "/past-sessions/", "/preview").map(PastRoute::Preview)
    } else if method == Method::POST {
        path_id(&path, "/sessions/", "/close")
            .map(PastRoute::Close)
            .or_else(|| path_id(&path, "/past-sessions/", "/reopen").map(PastRoute::Reopen))
    } else if method == Method::DELETE {
        path_id(&path, "/past-sessions/", "").map(PastRoute::Delete)
    } else {
        None
    };
    if let Some(route) = past_route {
        if !authed {
            return empty(StatusCode::UNAUTHORIZED);
        }
        if !state.ready() {
            return not_ready();
        }
        return match route {
            PastRoute::List => send_json(StatusCode::OK, &state.coordinator.list_past().await),
            // The last lines of a past session, without opening it.
            PastRoute::Preview(id) => past_preview(&state, id).await,
            PastRoute::Close(id) => {
                let mode = if api {
                    let Some(mode) = agent_close(req, query).await else { return empty(StatusCode::BAD_REQUEST) };
                    mode
                } else {
                    Close::Ui { unless_running }
                };
                action_response(state.coordinator.act(id, operation_key, Action::Close(mode)).await)
            }
            PastRoute::Reopen(id) => action_response(state.coordinator.act(id, operation_key, Action::Reopen { api }).await),
            PastRoute::Delete(id) => action_response(state.coordinator.act(id, operation_key, Action::DeletePast).await),
        };
    }

    // ---- Agent API (only when api_enabled = true) ----

    if method == Method::GET && path == "/api/sessions" {
        if let Some(code) = api_guard(&state, authed) {
            return empty(code);
        }
        return send_json(StatusCode::OK, &state.coordinator.list().await);
    }

    // The two POST routes read their body first, as the Node server does:
    // a malformed body is 400 even while the API is disabled, and the
    // token may come in the body (`token`) — but not in the query string.
    if method == Method::POST && (path == "/api/sessions" || path == "/api/exec") {
        let Some(body) = read_json_body(req).await else { return empty(StatusCode::BAD_REQUEST) };
        // `null` has no fields to read: the Node server answers 500.
        if body.is_null() {
            return empty(StatusCode::INTERNAL_SERVER_ERROR);
        }
        let body_token = body.get("token").and_then(Value::as_str);
        if let Some(code) = api_guard(&state, authorized(&state.cfg, auth_header.as_deref(), body_token)) {
            return empty(code);
        }

        // POST /api/sessions — create a session without attaching to it
        if path == "/api/sessions" {
            let name = Some(js_text(body.get("name"))).filter(|n| !n.is_empty());
            let Ok(profile) = crate::profiles::runtime::parse(&body) else { return empty(StatusCode::BAD_REQUEST) };
            // (The session whose directory it starts in: its id, a string.
            // BT-003 FR-73.)
            let cwd_of = body.get("cwd_of").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
            if state.coordinator.updating() {
                return updating();
            }
            // (The group its tab is to be in — Issue #258; not said: the
            // default group. A string — an empty one too, which names a
            // group that is not there; anything else names none.)
            let group = body.get("group").and_then(Value::as_str).map(str::to_string);
            let subtitle = match body.get("subtitle") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => return empty(StatusCode::BAD_REQUEST),
            };
            return match state.coordinator.create(name, subtitle, profile, cwd_of, group).await {
                Ok(info) => send_json(StatusCode::OK, &info),
                // The asker named a group that is not there.
                Err(message) if message.starts_with(crate::coordinator::NO_SUCH_GROUP) => send_json(StatusCode::NOT_FOUND, &json!({ "error": message })),
                // The asker named a profile the config does not have, or a
                // session that is not there.
                Err(message) if message.starts_with(crate::coordinator::NO_SUCH_PROFILE) || message.starts_with(crate::coordinator::NO_SUCH_SESSION) => {
                    send_json(StatusCode::BAD_REQUEST, &json!({ "error": message }))
                }
                Err(message) => send_json(StatusCode::INTERNAL_SERVER_ERROR, &json!({ "error": message })),
            };
        }

        // POST /api/exec — type a command line (and Enter) into a session
        let required = |field: &str| body.get(field).and_then(Value::as_str).filter(|s| !s.is_empty());
        let (Some(id), Some(expected), Some(name)) = (required("session"), required("expected_session"), required("expected_name")) else {
            return send_json(StatusCode::BAD_REQUEST, &json!({ "error": "session, expected_session and expected_name are required" }));
        };
        return match state.coordinator.exec(id.into(), expected.into(), name.into(), body.get("expected_assignment").cloned(), js_text(body.get("command")), operation_key).await {
            ExecOutcome::Locked => action_response(Err(Denied::Locked)),
            ExecOutcome::TargetMismatch => send_json(StatusCode::CONFLICT, &json!({ "error": "session target mismatch" })),
            ExecOutcome::NoSuchSession => empty(StatusCode::NOT_FOUND),
            ExecOutcome::Updating => updating(),
            ExecOutcome::Held(why) => send_json(StatusCode::CONFLICT, &json!({ "error": "input is held", "code": "terminal_state", "reason": why })),
            ExecOutcome::Exited => send_json(StatusCode::GONE, &json!({ "error": "session has exited" })),
            ExecOutcome::Sent { session, seq } => {
                send_json(StatusCode::OK, &ExecReply { ok: true, session: &session, seq })
            }
        };
    }

    // GET /api/transcript?session=<id>&since=<seq> — the output as plain
    // text, after entry `since`
    // The commands of a session, by the shell's marks (BT-003 FR-71).
    if method == Method::GET && path == "/api/commands" {
        if let Some(code) = api_guard(&state, authed) {
            return empty(code);
        }
        let Some(session) = query_param(query, "session").filter(|id| !id.is_empty()) else {
            return empty(StatusCode::NOT_FOUND);
        };
        // (`since`: a whole number; anything else is 0 — all of them.)
        let since = query_param(query, "since").and_then(|s| s.trim().parse::<u64>().ok()).unwrap_or(0);
        return match state.coordinator.commands(session, since).await {
            Some(view) => send_json(StatusCode::OK, &view),
            None => empty(StatusCode::NOT_FOUND),
        };
    }

    if method == Method::GET && path == "/api/transcript" {
        if let Some(code) = api_guard(&state, authed) {
            return empty(code);
        }
        let Some(session) = query_param(query, "session").filter(|id| !id.is_empty()) else {
            return empty(StatusCode::NOT_FOUND);
        };
        let since = since_param(query_param(query, "since").as_deref());
        return match state.coordinator.transcript(session, since).await {
            Some(view) => send_json(StatusCode::OK, &view),
            None => empty(StatusCode::NOT_FOUND),
        };
    }

    empty(StatusCode::NOT_FOUND)
}

/// A body that is made while it is sent: the pieces come from a task
/// that reads them from disk, and no more of them wait here than the
/// channel holds.
struct PiecesBody(tokio::sync::mpsc::Receiver<Bytes>);

impl axum::body::HttpBody for PiecesBody {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Bytes>, Self::Error>>> {
        self.0.poll_recv(cx).map(|piece| piece.map(|bytes| Ok(http_body::Frame::data(bytes))))
    }
}

/// The name a history is saved under, from the tab's name: its letters
/// and digits, `-`, `_`, `.` and spaces (as `-`); anything else is left
/// out. An empty one is "session".
fn history_file_name(name: &str) -> String {
    let mut stem: String = name.chars().filter_map(|c| if c.is_alphanumeric() || matches!(c, '-' | '_' | '.') { Some(c) } else if c == ' ' { Some('-') } else { None }).take(80).collect();
    stem = stem.trim_matches(|c| c == '.' || c == '-').to_string();
    format!("{}-history.txt", if stem.is_empty() { "session" } else { &stem })
}

/// `Content-Disposition: attachment` with `name`: plain for a client
/// that reads only ASCII, and as UTF-8 (RFC 5987) for the others.
fn attachment(name: &str) -> String {
    let ascii: String = name.chars().map(|c| if c.is_ascii() { c } else { '_' }).collect();
    let mut encoded = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') {
            encoded.push(b as char);
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

/// The answer of `GET /sessions/<id>/history.txt`: the whole history of
/// the session as plain text ([`crate::plain`]) — the earlier pieces,
/// the history file, and what memory holds behind it — as a file to be
/// saved. Where output was not saved, a line says how much.
///
/// 404: no such session. 503: the store does not hold yet what memory
/// has let go (a save is under way) — asked again, it will.
///
/// With `tail` (`?tail=<bytes>`; Issue #183): the end of that text only —
/// no more bytes than `tail`, from the start of a line (from the start of
/// a character, when the last line alone is longer) — for a page that
/// reads it. It is not a file to save, and `X-BT-History-Cut` says whether
/// text in front of it was left out (`1`) or this is all there is (`0`).
/// The history is read as for the whole text; what is kept is the end.
/// `POST /sessions/<id>/upload`: the request's body is written, as it
/// comes, to the file `name` in the directory the session is in (BT-003
/// FR-75). It is not held in memory, and it is in its place only when all
/// of it has come.
async fn upload_file(state: &AppState, session: crate::coordinator::SessionInfo, query: Option<&str>, req: Request) -> Response {
    use crate::upload::{Refusal, Upload, UPLOAD_MAX};
    let refused = |refusal: &Refusal| {
        let code = match refusal {
            Refusal::Name => StatusCode::BAD_REQUEST,
            Refusal::Exists | Refusal::IsDirectory | Refusal::NoDirectory => StatusCode::CONFLICT,
            Refusal::TooBig => StatusCode::PAYLOAD_TOO_LARGE,
            Refusal::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let message = if let Refusal::Io(message) = refusal { message.as_str() } else { "" };
        send_json(code, &json!({ "error": refusal.word(), "message": message }))
    };
    let Some(name) = query_param(query, "name") else { return refused(&Refusal::Name) };
    let replace = query_param(query, "replace").as_deref() == Some("1");
    // The directory the page asked about (and showed, with "replace?"):
    // the session is somewhere else now — nothing is written there. The
    // page asks again.
    if query_param(query, "dir").is_some_and(|dir| dir != session.cwd) {
        return send_json(StatusCode::CONFLICT, &json!({ "error": "moved", "message": "", "dir": session.cwd }));
    }
    let declared = req.headers().get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > UPLOAD_MAX) {
        return refused(&Refusal::TooBig);
    }
    // The file is written on a thread of its own: `Some` is a piece of it,
    // `None` its end. Without the end (the sender went away) it is dropped.
    let (pieces, mut coming) = tokio::sync::mpsc::channel::<Option<Bytes>>(8);
    let dir = std::path::PathBuf::from(&session.cwd);
    let file_name = name.clone();
    let writer = tokio::task::spawn_blocking(move || -> Result<u64, Refusal> {
        let mut upload = Upload::begin(&dir, &file_name, replace, UPLOAD_MAX)?;
        loop {
            match coming.blocking_recv() {
                Some(Some(piece)) => upload.write(&piece)?,
                Some(None) => return upload.finish(),
                None => return Err(Refusal::Io("the upload was cut off".into())),
            }
        }
    });
    let mut body = req.into_body();
    let mut writer = writer;
    // (The writer is watched while the body comes: one that has given up
    // — the file is there, it is too big, it cannot be written — is
    // answered at once, not when the sender sends more or ends.)
    let mut over = None;
    loop {
        tokio::select! {
            biased;
            done = &mut writer => {
                over = Some(done);
                break;
            }
            next = next_data(&mut body) => match next {
                // (The writer has given up: what it says is the answer.)
                Some(Ok(piece)) => {
                    if pieces.send(Some(piece)).await.is_err() {
                        break;
                    }
                }
                Some(Err(_)) => break,
                None => {
                    let _ = pieces.send(None).await;
                    break;
                }
            },
        }
    }
    drop(pieces);
    let done = match over {
        Some(done) => done,
        None => writer.await,
    };
    match done {
        Ok(Ok(bytes)) => {
            if let Some(audit) = &state.audit {
                audit.record(&session.name, "upload", &format!("{name} ({bytes} bytes) into {}", session.cwd));
            }
            send_json(StatusCode::OK, &json!({ "name": name, "dir": session.cwd, "bytes": bytes }))
        }
        Ok(Err(refusal)) => refused(&refusal),
        Err(_) => refused(&Refusal::Io("the writer stopped".into())),
    }
}

async fn history_text(state: &AppState, id: String, tail: Option<usize>) -> Response {
    use crate::split::{read_whole, OlderError, Whole};
    for attempt in 0..20 {
        let Some(view) = state.coordinator.whole(id.clone()).await else { return empty(StatusCode::NOT_FOUND) };
        let name = history_file_name(&view.name);
        let (pieces, body) = tokio::sync::mpsc::channel::<Bytes>(4);
        // (Whether the answer began; if not, whether asking again helps.)
        // (Ok: whether text was left out in front — the end of a history only.)
        let (began, begun) = tokio::sync::oneshot::channel::<Result<bool, bool>>();
        let session = id.clone();
        tokio::task::spawn_blocking(move || {
            let mut began = Some(began);
            // (The sizes the terminal had: what the store's marks say,
            // then what this run knows — the same sizes, where both do.)
            let mut sizes = view.history.as_deref().map(|dir| crate::split::read_sizes(dir, &session)).unwrap_or_default();
            sizes.extend_from_slice(&view.sizes);
            sizes.sort_by_key(|&(at, _)| at);
            let mut plain = crate::plain::PlainHistory::new(sizes, view.size);
            let mut text = String::new();
            let mut end = TextEnd::new(tail.unwrap_or(0));
            let read = read_whole(view.history.as_deref(), &session, (view.memory_from, &view.memory), |part| {
                // (The first piece: the file and memory meet, and the
                // answer is a 200. The end of a history is answered
                // when all of it has been read.)
                if tail.is_none() {
                    if let Some(began) = began.take() {
                        let _ = began.send(Ok(false));
                    }
                }
                match part {
                    Whole::Bytes(at, bytes) => plain.feed(at, bytes, &mut text),
                    Whole::Gap(n) => plain.note(&format!("[browser-terminal: {n} bytes of output are not in the store here]"), &mut text),
                }
                if tail.is_some() {
                    end.push(&mut text);
                    // (Nobody waits for the answer any more — the page
                    // closed its view: the history is read no further.)
                    return !pieces.is_closed();
                }
                text.is_empty() || pieces.blocking_send(Bytes::from(std::mem::take(&mut text))).is_ok()
            });
            match read {
                Ok(()) if tail.is_some() => {
                    plain.finish(&mut text);
                    end.push(&mut text);
                    let (text, cut) = end.finish();
                    if let Some(began) = began.take() {
                        let _ = began.send(Ok(cut));
                    }
                    if !text.is_empty() {
                        let _ = pieces.blocking_send(Bytes::from(text));
                    }
                }
                Ok(()) => {
                    if let Some(began) = began.take() {
                        let _ = began.send(Ok(false)); // an empty history
                    }
                    plain.finish(&mut text);
                    if !text.is_empty() {
                        let _ = pieces.blocking_send(Bytes::from(text));
                    }
                }
                Err(e) => {
                    let again = matches!(e, OlderError::NotYet);
                    if !again {
                        crate::log_warn!("history of {session}: {e:?}");
                    }
                    // (Nothing was sent: the answer says so. After the
                    // first piece the body just ends.)
                    if let Some(began) = began.take() {
                        let _ = began.send(Err(again));
                    }
                }
            }
        });
        match begun.await {
            Ok(Ok(cut)) if tail.is_some() => {
                return (
                    StatusCode::OK,
                    [
                        (header::CONTENT_TYPE, "text/plain; charset=utf-8".to_string()),
                        (header::HeaderName::from_static("x-bt-history-cut"), if cut { "1" } else { "0" }.to_string()),
                        (header::CACHE_CONTROL, "no-store".to_string()),
                    ],
                    Body::new(PiecesBody(body)),
                )
                    .into_response();
            }
            Ok(Ok(_)) => {
                return (
                    StatusCode::OK,
                    [
                        (header::CONTENT_TYPE, "text/plain; charset=utf-8".to_string()),
                        (header::CONTENT_DISPOSITION, attachment(&name)),
                        (header::CACHE_CONTROL, "no-store".to_string()),
                    ],
                    Body::new(PiecesBody(body)),
                )
                    .into_response();
            }
            Ok(Err(true)) if attempt < 19 => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
            Ok(Err(true)) => break,
            _ => return empty(StatusCode::INTERNAL_SERVER_ERROR),
        }
    }
    (StatusCode::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, "1")]).into_response()
}

/// The most text `history.txt?tail=` gives.
const TAIL_BYTES_MAX: usize = 4 * 1024 * 1024;

/// The end of a text that is made piece by piece: no more than `max`
/// bytes of it are kept (and, while it is made, no more than twice that).
struct TextEnd {
    max: usize,
    kept: String,
    cut: bool,
    /// Whether what is kept begins where a line begins (known where text
    /// was let go: the byte in front of it was the end of a line).
    at_line: bool,
}

impl TextEnd {
    fn new(max: usize) -> Self {
        TextEnd { max, kept: String::new(), cut: false, at_line: false }
    }

    /// The next piece (taken out of `text`).
    fn push(&mut self, text: &mut String) {
        self.kept.push_str(text);
        text.clear();
        if self.kept.len() > self.max.saturating_mul(2) {
            self.trim();
        }
    }

    /// Lets go of what is more than `max` bytes from the end (down to
    /// the start of a character).
    fn trim(&mut self) {
        if self.kept.len() <= self.max {
            return;
        }
        let mut from = self.kept.len() - self.max;
        while !self.kept.is_char_boundary(from) {
            from += 1;
        }
        // (`from` is 1 at the least: more than `max` is kept.)
        self.at_line = self.kept.as_bytes()[from - 1] == b'\n';
        self.kept.drain(..from);
        self.cut = true;
    }

    /// The end, and whether text in front of it was left out. Cut text
    /// begins where a line begins — unless what is kept is within one line.
    fn finish(mut self) -> (String, bool) {
        self.trim();
        if self.cut && !self.at_line {
            if let Some(at) = self.kept.find('\n') {
                if at + 1 < self.kept.len() {
                    self.kept.drain(..=at);
                }
            }
        }
        (self.kept, self.cut)
    }
}

/// How much of a history one answer of `/sessions/<id>/history` holds
/// when the page does not say, and the most it may ask for.
const OLDER_BYTES: u64 = 1024 * 1024;
const OLDER_BYTES_MAX: u64 = 16 * 1024 * 1024;

/// The answer of `GET /sessions/<id>/history`: the bytes, and where
/// they begin (`X-BT-History-From`: what to ask for next ends there),
/// where they end (`X-BT-History-To`), and whether the store holds
/// anything older (`X-BT-History-More`: `1` or `0`).
///
/// 404: no such session, or it has no history in a store. 410: nothing
/// older than `before` is held. 409: the history does not reach as far
/// as `before`. 503: the store does not hold yet what memory has let go
/// (a save is under way) — asked again, it will.
async fn older(state: &AppState, id: String, before: u64, max: u64) -> Response {
    use crate::split::{read_older, OlderError};
    // (A save that is under way is over in a moment.)
    for attempt in 0..20 {
        let Some(view) = state.coordinator.older(id.clone(), before).await else { return empty(StatusCode::NOT_FOUND) };
        let session = id.clone();
        let read = tokio::task::spawn_blocking(move || read_older(&view.history, &session, before, max, view.cap, (view.memory_from, &view.memory))).await;
        return match read {
            Ok(Ok(part)) => {
                let mut response = (
                    StatusCode::OK,
                    [
                        (header::CONTENT_TYPE, "application/octet-stream".to_string()),
                        (header::CACHE_CONTROL, "no-store".to_string()),
                        (header::HeaderName::from_static("x-bt-history-from"), part.from.to_string()),
                        (header::HeaderName::from_static("x-bt-history-to"), before.to_string()),
                        (header::HeaderName::from_static("x-bt-history-more"), if part.more { "1" } else { "0" }.to_string()),
                    ],
                    part.bytes,
                )
                    .into_response();
                // What was asked for ends where a stretch begins that was
                // not kept: its range, and no bytes.
                if let Some((from, to)) = part.gap {
                    if let Ok(value) = header::HeaderValue::from_str(&format!("{from}-{to}")) {
                        response.headers_mut().insert(header::HeaderName::from_static("x-bt-history-gap"), value);
                    }
                }
                response
            }
            // (No file yet: a tab that was opened again from a past
            // session has that session's file from its first save on,
            // which is written at once.)
            Ok(Err(OlderError::NotYet | OlderError::NoFile)) if attempt < 19 => {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                continue;
            }
            Ok(Err(OlderError::NotYet)) => (StatusCode::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, "1")]).into_response(),
            Ok(Err(OlderError::NoFile)) => empty(StatusCode::NOT_FOUND),
            Ok(Err(OlderError::Gone)) => empty(StatusCode::GONE),
            Ok(Err(OlderError::NotAPlace)) => empty(StatusCode::CONFLICT),
            Ok(Err(OlderError::Io(e))) => {
                crate::log_warn!("history of {id}: {e}");
                empty(StatusCode::INTERNAL_SERVER_ERROR)
            }
            Err(_) => empty(StatusCode::INTERNAL_SERVER_ERROR),
        };
    }
    empty(StatusCode::SERVICE_UNAVAILABLE)
}

/// The answer of `GET /past-sessions/<id>/preview` (BT-003 FR-58): the
/// last lines of the session's history that are not blank, as text
/// ([`crate::preview`]) — `{"lines":[…]}`, the oldest first. The history
/// is read (its end only) and made into text off the coordinator.
///
/// 404: no such past session. 500: its history could not be read.
async fn past_preview(state: &AppState, id: String) -> Response {
    let Some(source) = state.coordinator.past_preview(id.clone()).await else { return empty(StatusCode::NOT_FOUND) };
    match tokio::task::spawn_blocking(move || crate::preview::lines(&source)).await {
        Ok(Ok(lines)) => {
            let mut response = send_json(StatusCode::OK, &json!({ "lines": lines }));
            response.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
            response
        }
        Ok(Err(e)) => {
            crate::log_warn!("preview of {id}: {e}");
            empty(StatusCode::INTERNAL_SERVER_ERROR)
        }
        Err(_) => empty(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

enum PastRoute {
    List,
    Preview(String),
    Close(String),
    Reopen(String),
    Delete(String),
}

/// The answer of `/api/exec` (field order is the wire order).
#[derive(serde::Serialize)]
struct ExecReply<'a> {
    ok: bool,
    session: &'a str,
    seq: u64,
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
    if !is_authorized(&state, &Method::GET, uri.path(), &headers, uri.query(), true) {
        if crate::applog::debug_on() {
            strangers_request();
        }
        return (StatusCode::UNAUTHORIZED, [(header::CONNECTION, "close")]).into_response();
    }
    // No attach before the restore at start has been executed: the client
    // keeps its session id and retries (never `no_such_session` for a
    // session that is about to come back).
    if !state.ready() {
        return (StatusCode::SERVICE_UNAVAILABLE, [(header::CONNECTION, "close")]).into_response();
    }
    let session = query_param(uri.query(), "session");
    let name = query_param(uri.query(), "name").filter(|n| !n.is_empty());
    let mut choice = json!({});
    for key in ["profile", "profile_id", "profile_source", "env", "unset"] {
        if let Some(value) = query_param(uri.query(), key) { choice[key] = Value::String(value); }
    }
    let profile = crate::profiles::runtime::parse(&choice).unwrap_or(Some(crate::profiles::runtime::Choice::Invalid));
    let cwd_of = query_param(uri.query(), "cwd_of").filter(|s| !s.is_empty());
    let target = match session.as_deref() {
        None | Some("") | Some("new") => {
            // (The group its tab is to be in: Issue #258.)
            let group = query_param(uri.query(), "group").filter(|g| !g.is_empty());
            AttachTarget::New { name, profile, cwd_of, group }
        }
        Some(id) => AttachTarget::Existing(id.to_string()),
    };
    let coordinator = state.coordinator.clone();
    let audit = state.audit.clone();
    let backlog = state.backlog.clone();
    let resumable = state.resumable.clone();
    let resume = ResumeRequest::from_query(uri.query());
    // Counted from here: the connection exists before its task first runs.
    let open = state.sockets.enter();
    crate::log_debug!("ws: a page connected ({} connections)", state.sockets.open());
    upgrade.on_upgrade(move |socket| async move {
        serve_socket(socket, coordinator, target, audit, backlog, resumable, resume).await;
        drop(open);
        crate::log_debug!("ws: a connection ended ({} connections)", state.sockets.open());
    })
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
    Keyed { data: Vec<u8>, auto: bool, asked: Option<i64>, also: Vec<String>, keys: std::collections::HashMap<String, String>, assignments: Option<std::collections::HashMap<String, Value>>, cast_revisions: Option<std::collections::HashMap<String, String>> },
    /// Input the page sent on its own — an answer to a query of the
    /// program, a focus report (`"auto": true`; BT-006 FR-11, item 21).
    /// An answer says what it answers (`"asked"`).
    Answer { data: Vec<u8>, asked: Option<i64> },
    /// Input that goes to the connection's session and, the same bytes,
    /// to the other sessions it names (BT-006 FR-11, item 17).
    InputAlso { data: Vec<u8>, also: Vec<String> },
    Resize { cols: u16, rows: u16 },
    /// The page has every frame up to this number (FR-26).
    Ack(u64),
    /// What the page has made of the terminal state it was sent, and the
    /// person's wish to reset it (BT-009 FR-52).
    TerminalState { case: u64, state: String },
    TerminalReset { key: Option<String> },
    /// A well-formed control message that asks for nothing (unknown type,
    /// input without a string, resize with unusable numbers).
    Ignored,
}

/// How many other sessions one input can name.
const CAST_MAX: usize = 32;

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
                        Some(data) => {
                            // "also": ids of other sessions, each once, CAST_MAX at the most.
                            let mut also: Vec<String> = Vec::new();
                            for id in ctrl.get("also").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
                                if !id.is_empty() && also.len() < CAST_MAX && !also.iter().any(|a| a == id) {
                                    also.push(id.to_string());
                                }
                            }
                            let data = data.as_bytes().to_vec();
                            let auto = ctrl.get("auto").and_then(Value::as_bool) == Some(true);
                            let asked = if auto { ctrl.get("asked").and_then(Value::as_i64) } else { None };
                            if ctrl.get("keys").is_some() || ctrl.get("assignments").is_some() || ctrl.get("cast_revisions").is_some() {
                                let cast_revisions = ctrl.get("cast_revisions").map(|a| serde_json::from_value(a.clone()).unwrap_or_default());
                                let assignments = ctrl.get("assignments").map(|a| serde_json::from_value(a.clone()).unwrap_or_default());
                                let keys = ctrl.get("keys").and_then(Value::as_object).into_iter().flatten().filter_map(|(id, value)| Some((id.clone(), value.as_str()?.to_owned()))).collect();
                                if auto { also.clear(); }
                                ClientFrame::Keyed { data, auto, asked, also, keys, assignments, cast_revisions }
                            } else if auto {
                                // (Never to other sessions: nobody typed it.)
                                ClientFrame::Answer { data, asked }
                            } else if also.is_empty() {
                                ClientFrame::Input(data)
                            } else {
                                ClientFrame::InputAlso { data, also }
                            }
                        }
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
                    "ack" => match ctrl.get("seq").and_then(Value::as_u64) {
                        Some(seq) => ClientFrame::Ack(seq),
                        None => ClientFrame::Ignored,
                    },
                    "terminal_state" => match (ctrl.get("case").and_then(Value::as_u64), ctrl.get("state")) {
                        (Some(case), Some(state)) => ClientFrame::TerminalState { case, state: state.to_string() },
                        _ => ClientFrame::Ignored,
                    },
                    "terminal_reset" => ClientFrame::TerminalReset { key: ctrl.get("key").and_then(Value::as_str).map(str::to_owned) },
                    _ => ClientFrame::Ignored,
                };
            }
        }
    }
    // Plain text frame: treat as raw input.
    ClientFrame::Input(text.as_bytes().to_vec())
}

/// What a page asked for with `client=` (and `since=`) on `/ws`: a
/// numbered stream that a later connection can go on with (FR-26).
#[derive(Debug, Clone, PartialEq)]
pub struct ResumeRequest {
    /// The id the page chose for itself.
    pub client: String,
    /// The number of the last frame the page has, when it wants to go on
    /// where it was.
    pub since: Option<u64>,
}

impl ResumeRequest {
    fn from_query(query: Option<&str>) -> Option<Self> {
        let client = query_param(query, "client").filter(|id| valid_client_id(id))?;
        let since = query_param(query, "since").and_then(|n| n.parse::<u64>().ok());
        Some(ResumeRequest { client, since })
    }
}

/// How a connection ended.
enum End {
    /// The page closed it, or the server did (`Close` was queued): the
    /// client is done with this session.
    Closed,
    /// It broke: the page did not say goodbye.
    Broken,
    /// The client was given up on (see `stalled` below).
    Stalled,
    /// A newer connection of the same page asked for the client.
    HandedOver(tokio::sync::oneshot::Sender<Parked>),
}

/// The next request of a newer connection for this connection's client.
async fn handover_request(registration: &mut Option<Registration>) -> tokio::sync::oneshot::Sender<Parked> {
    match registration {
        Some(registration) => match registration.handover.recv().await {
            Some(reply) => reply,
            // The id is no longer this connection's: nobody will ask.
            None => std::future::pending().await,
        },
        None => std::future::pending().await,
    }
}

#[allow(clippy::too_many_arguments)]
async fn serve_socket(
    mut socket: WebSocket,
    coordinator: Coordinator,
    target: AttachTarget,
    audit: Option<AuditLog>,
    backlog: BacklogDir,
    resumable: Resumable,
    resume: Option<ResumeRequest>,
) {
    // What this connection is typing, for the audit log: completed lines
    // of TEXT-frame input (binary frames are not recorded — BT-006 FR-9).
    let lines = audit.map(|_| Arc::new(std::sync::Mutex::new(LineAudit::default())));
    let detach = {
        let coordinator = coordinator.clone();
        move |parked: &Parked| coordinator.detach(parked.session.clone(), parked.client)
    };
    // A page that was here before, and says how far it got: go on from
    // there with the client its last connection left behind.
    let mut taken = None;
    if let (Some(ResumeRequest { client, since: Some(since) }), AttachTarget::Existing(session)) = (&resume, &target) {
        taken = resumable.take(client, session, *since, &detach).await;
        if let Some((parked, _)) = &taken {
            if !coordinator.still_attached(parked.session.clone(), parked.client).await {
                taken = None;
            }
        }
    }
    let mut registration = resume.as_ref().map(|r| resumable.register(&r.client, &detach));
    // Frames to send again (sent on the last connection, never
    // acknowledged), before anything new.
    let mut resend: VecDeque<Outbound> = VecDeque::new();
    let (attached, mut outbound, overflow, closing, mut unacked, from) = match taken {
        Some((parked, again)) => {
            resend.extend(again);
            let from = parked.unacked.acked();
            // (It is looking at its tab again: BT-003 FR-68.)
            coordinator.viewing(parked.session.clone(), parked.client, true);
            let attached = Attached { session: parked.session, name: parked.name, client: parked.client };
            (Some(attached), parked.outbound, parked.overflow, parked.closing, parked.unacked, from)
        }
        None => {
            let (tx, outbound) = client_channel_in(&backlog, MAX_CLIENT_BACKLOG_BYTES);
            let overflow = outbound.overflow_signal();
            let closing = outbound.closing_signal();
            // The coordinator queues hello / replay / replay_end (or the
            // error and the close) on `tx` before it answers, so they are
            // the first things this loop forwards, in that order.
            let attached = coordinator.attach(target, tx).await;
            (attached, outbound, overflow, closing, Unacked::default(), 0)
        }
    };
    // Set when the coordinator queues `Close`: by when the rest of the
    // queue must have been delivered.
    let mut deadline: Option<tokio::time::Instant> = None;
    let mut end = End::Broken;
    // A numbered stream starts by saying where it starts: 0 for a new
    // attach (the hello is frame 1), the page's own number when it goes on.
    // This frame itself has no number.
    let announced = match &registration {
        Some(_) => {
            let frame = Message::Text(format!(r#"{{"type":"stream","from":{from}}}"#).into());
            matches!(tokio::time::timeout(CLOSE_FRAME_TIMEOUT, socket.send(frame)).await, Ok(Ok(())))
        }
        None => true,
    };
    loop {
        if !announced {
            break; // the connection was gone before its first frame
        }
        let numbered = registration.is_some();
        tokio::select! {
            // This client was given up on: what waits for it could not be
            // kept (its backlog file failed). Drop it.
            _ = overflow.raised() => { end = End::Stalled; break }
            _ = closing.raised(), if deadline.is_none() => {
                deadline = Some(tokio::time::Instant::now() + CLOSING_GRACE);
            }
            _ = at(deadline) => { end = End::Stalled; break }
            reply = handover_request(&mut registration) => { end = End::HandedOver(reply); break }
            // Nothing more is sent ahead of the page's acknowledgements
            // than the limit: the rest waits in the queue (FR-25).
            out = async {
                match resend.pop_front() {
                    Some(frame) => (Some(frame), true),
                    None => (outbound.recv().await, false),
                }
            }, if !numbered || !resend.is_empty() || unacked.has_room() => {
                let (out, again) = out;
                let Some(out) = out.filter(|out| *out != Outbound::Close) else { end = End::Closed; break };
                if numbered && !again {
                    // Kept until the page says it has it: a frame handed to
                    // a connection that breaks may never arrive.
                    unacked.push(out.clone());
                }
                let message = match out {
                    Outbound::Text(text) => Message::Text(text.into()),
                    Outbound::Binary(bytes) => Message::Binary(Bytes::from(bytes)),
                    Outbound::Close => unreachable!("filtered above"),
                };
                // A send to a client that stopped reading can wait forever.
                // What ends it — the failure signal, the deadline that
                // starts when its session is deleted, a newer connection of
                // the same page — is watched here too: this loop does not
                // get back to its own select while the send is pending.
                let send = socket.send(message);
                tokio::pin!(send);
                let sent = loop {
                    tokio::select! {
                        sent = &mut send => break sent.is_ok(),
                        _ = overflow.raised() => { end = End::Stalled; break false }
                        _ = closing.raised(), if deadline.is_none() => {
                            deadline = Some(tokio::time::Instant::now() + CLOSING_GRACE);
                        }
                        _ = at(deadline) => { end = End::Stalled; break false }
                        reply = handover_request(&mut registration) => { end = End::HandedOver(reply); break false }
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
                    Message::Text(text) => {
                        let mut input = match parse_text_frame(text.as_str()) {
                            ClientFrame::Input(data) => WsInput { data, ..Default::default() },
                            ClientFrame::Answer { data, asked } => WsInput { data, auto: true, asked, ..Default::default() },
                            ClientFrame::InputAlso { data, also } => WsInput { data, also, ..Default::default() },
                            ClientFrame::Keyed { data, auto, asked, also, keys, assignments, cast_revisions } => WsInput { data, auto, asked, also, keys, assignments, cast_revisions, lines: None },
                            ClientFrame::Resize { cols, rows } => { coordinator.resize(attached.session.clone(), cols, rows); continue; }
                            ClientFrame::Ack(seq) => { unacked.ack(seq); continue; }
                            ClientFrame::TerminalState { case, state } => { coordinator.terminal_answer(attached, case, state); continue; }
                            ClientFrame::TerminalReset { key } => { coordinator.terminal_reset(attached, key); continue; }
                            ClientFrame::Ignored => continue,
                        };
                        input.lines = lines.clone();
                        coordinator.ws_input(attached, input);
                    }
                    Message::Binary(data) => {
                        let data = String::from_utf8_lossy(&data).into_owned().into_bytes();
                        coordinator.ws_input(attached, WsInput { data, ..Default::default() });
                    }
                    Message::Close(_) => { end = End::Closed; break }
                    Message::Ping(_) | Message::Pong(_) => {}
                }
            }
        }
    }
    // What becomes of the client. A connection that broke — and only
    // that: not one the page closed, not one whose session is closing,
    // not a client that was given up on — leaves it behind for the page's
    // next connection, still attached to its session (FR-26).
    let leave_behind = |attached: Attached| Parked {
        session: attached.session,
        name: attached.name,
        client: attached.client,
        outbound,
        overflow,
        closing,
        unacked,
    };
    match (end, attached, registration) {
        (End::HandedOver(reply), Some(attached), _) => {
            if let Err(parked) = reply.send(leave_behind(attached)) {
                detach(&parked); // the connection that asked is gone already
            }
        }
        (End::Broken, Some(attached), Some(registration)) if deadline.is_none() => {
            // Its place is kept, but it is not looking (BT-003 FR-68).
            coordinator.viewing(attached.session.clone(), attached.client, false);
            if let Some(parked) = registration.park(leave_behind(attached), detach.clone()) {
                detach(&parked); // the page has attached anew meanwhile
            }
        }
        (end, attached, registration) => {
            if let Some(registration) = registration {
                registration.end();
            }
            if let Some(attached) = attached {
                coordinator.detach(attached.session, attached.client);
            }
            // Say goodbye, but never wait on it for long: a peer that
            // stopped reading must not keep this task, its queue and its
            // socket alive. Dropping the socket closes the connection
            // either way.
            if !matches!(end, End::Stalled) {
                let _ = tokio::time::timeout(CLOSE_FRAME_TIMEOUT, socket.send(Message::Close(None))).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    mod agent_api { include!("server/agent_api_tests.rs"); }

    use super::*;

    /// The name a history is saved under is made of the tab's name: what
    /// a file name may not hold is left out, and it is never empty.
    #[test]
    fn the_end_of_a_text_is_kept_from_the_start_of_a_line() {
        let end_of = |pieces: &[&str], max: usize| {
            let mut end = TextEnd::new(max);
            for piece in pieces {
                let mut piece = piece.to_string();
                end.push(&mut piece);
                assert!(piece.is_empty());
                assert!(end.kept.len() <= max * 2 + piece.len().max(8), "{} kept", end.kept.len());
            }
            end.finish()
        };
        // All of it fits: nothing is left out.
        assert_eq!(end_of(&["one\n", "two\n"], 8), ("one\ntwo\n".to_string(), false));
        assert_eq!(end_of(&[], 8), (String::new(), false));
        // The cut falls inside a line: from the next line on.
        assert_eq!(end_of(&["one\ntwo\nthree\n"], 8), ("three\n".to_string(), true));
        assert_eq!(end_of(&["one\n", "two\n", "three\n", "four\n"], 8), ("four\n".to_string(), true));
        // The cut falls where a line begins: that line is whole, and kept.
        assert_eq!(end_of(&["one\ntwo\nthree\n"], 10), ("two\nthree\n".to_string(), true));
        // …also when text was let go on the way (more than twice what is
        // kept had come): the line the cut fell in front of is kept.
        assert_eq!(end_of(&["junkjunk\none\ntwo\n"], 8), ("one\ntwo\n".to_string(), true));
        assert_eq!(end_of(&["junkjunk\n", "one\ntwo\n"], 8), ("one\ntwo\n".to_string(), true));
        assert_eq!(end_of(&["junkjunkjunk\n", "one\n", "two\n", "six\n"], 8), ("two\nsix\n".to_string(), true));
        // (The cut falls inside the line "…jone": from the line after it.)
        assert_eq!(end_of(&["junkjunkjunkjunkj", "one\ntwo\n"], 9), ("two\n".to_string(), true));
        // One line longer than what is kept: its end, from a whole character.
        assert_eq!(end_of(&["aaaaaaaaaaaaaaaaaaaa"], 8), ("aaaaaaaa".to_string(), true));
        assert_eq!(end_of(&["ああああ"], 4), ("あ".to_string(), true));
        assert_eq!(end_of(&["x\nあああああ\n"], 8), ("ああ\n".to_string(), true));
        // Many pieces: only the end is held on the way.
        let pieces: Vec<String> = (0..1000).map(|n| format!("line {n}\n")).collect();
        let refs: Vec<&str> = pieces.iter().map(String::as_str).collect();
        let (text, cut) = end_of(&refs, 64);
        assert!(cut && text.len() <= 64 && text.starts_with("line 99") && text.ends_with("line 999\n"), "{text:?}");
    }

    #[test]
    fn a_history_is_saved_under_the_tabs_name() {
        assert_eq!(history_file_name("shell-1"), "shell-1-history.txt");
        assert_eq!(history_file_name("my build: /src \"x\" <1>"), "my-build-src-x-1-history.txt");
        assert_eq!(history_file_name("ビルド 1"), "ビルド-1-history.txt");
        assert_eq!(history_file_name("../..\\secret"), "secret-history.txt");
        assert_eq!(history_file_name("\r\n: ?"), "session-history.txt");
        assert_eq!(history_file_name(&"x".repeat(300)).len(), 80 + "-history.txt".len());
        // Nothing in the header's value that ends it or begins another.
        let value = attachment(&history_file_name("a\"b\r\nc;d é"));
        assert_eq!(value, "attachment; filename=\"abcd-_-history.txt\"; filename*=UTF-8''abcd-%C3%A9-history.txt");
    }
    use crate::coordinator::CoreConfig;
    use crate::disk::DiskQueue;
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
            // No process of the machine the tests run on: a close looks
            // at the processes for a session nothing was typed into
            // (BT-003 FR-82), and pid 1 has children on Linux and macOS.
            0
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

    #[tokio::test]
    async fn the_end_of_the_server_can_wait_for_the_open_connections() {
        let sockets = Sockets::default();
        // None open: nothing to wait for.
        tokio::time::timeout(Duration::from_secs(5), sockets.drained()).await.expect("no connection");
        let first = sockets.enter();
        let second = sockets.enter();
        assert_eq!(sockets.open(), 2);
        assert!(tokio::time::timeout(Duration::from_millis(50), sockets.drained()).await.is_err());
        drop(first);
        assert!(tokio::time::timeout(Duration::from_millis(50), sockets.drained()).await.is_err(), "one is still open");
        // The last one ends while somebody waits.
        let waiter = tokio::spawn({
            let sockets = sockets.clone();
            async move { sockets.drained().await }
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        drop(second);
        tokio::time::timeout(Duration::from_secs(5), waiter).await.expect("drained").unwrap();
        assert_eq!(sockets.open(), 0);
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
            CoreConfig { profiles_path: None, profiles: Default::default(),
                shell: ShellCommand { program: "shell".into(), args: Vec::new() },
                scrollback_cap: 2 * REPLAY,
                machine: "test".into(),
                home: std::env::temp_dir(),
                store: None,
                audit: None,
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
                api_enabled: false,
                persist_sessions: false,
                audit_log: None,
                update_channel: None,
                tray_enabled: true,
                profiles: Vec::new(),
                experiments: Vec::new(),
            },
            coordinator: coordinator.clone(),
            ui: UiSource::Embedded,
            version: "test",
            ready: Arc::new(AtomicBool::new(true)),
            audit: None,
            perf: None,
            backlog: BacklogDir::temporary(),
            sockets: Sockets::default(),
            resumable: Resumable::default(),
            pending: Arc::default(),
            trial: None,
            update: None,
            config_path: None,
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router(state)).await });

        // A session whose scrollback is REPLAY bytes, with nobody attached.
        let (tx, first) = crate::coordinator::client_channel();
        let attached = coordinator.attach(AttachTarget::New { name: None, profile: None, cwd_of: None, group: None }, tx).await.expect("session");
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
        assert!(coordinator.act(attached.session, None, Action::Kill(false)).await.is_ok());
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

    /// A server on a free port with a quiet backend. `ready` is the
    /// restore-executed flag, as `main` holds it.
    struct TestServer {
        addr: std::net::SocketAddr,
        ready: Arc<AtomicBool>,
        backend: Arc<QuietBackend>,
        dir: PathBuf,
    }

    async fn test_server(api_enabled: bool, ready: bool) -> TestServer {
        let backend = Arc::new(QuietBackend::default());
        let coordinator = Coordinator::start(
            CoreConfig { profiles_path: None, profiles: Default::default(),
                shell: ShellCommand { program: "shell".into(), args: Vec::new() },
                scrollback_cap: 4096,
                machine: "test".into(),
                home: std::env::temp_dir(),
                store: None,
                audit: None,
            },
            backend.clone(),
        );
        let ready = Arc::new(AtomicBool::new(ready));
        let dir = std::env::temp_dir().join(format!("bt-server-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = Arc::new(AppState {
            cfg: Config {
                port: 0,
                token: "t".into(),
                bind: "127.0.0.1".into(),
                machine_label: None,
                shell: None,
                scrollback_bytes: 4096,
                api_enabled,
                persist_sessions: false,
                audit_log: None,
                update_channel: None,
                tray_enabled: true,
                profiles: Vec::new(),
                experiments: Vec::new(),
            },
            coordinator,
            ui: UiSource::Embedded,
            version: "test",
            ready: ready.clone(),
            audit: None,
            perf: Some(PerfLog::in_dir(&dir, DiskQueue::start())),
            backlog: BacklogDir::temporary(),
            sockets: Sockets::default(),
            resumable: Resumable::default(),
            pending: Arc::default(),
            trial: None,
            update: None,
            config_path: Some(dir.join("config.toml")),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router(state)).await });
        TestServer { addr, ready, backend, dir }
    }

    impl TestServer {
        /// One request; the status and the body. `head` is extra header
        /// lines ("Name: value\r\n" each).
        async fn request(&self, method: &str, path: &str, head: &str, body: &str) -> (u16, String) {
            let (status, _, body) = self.exchange(method, path, head, body).await;
            (status, body)
        }
        /// One request; the status, the answer's head and its body.
        async fn exchange(&self, method: &str, path: &str, head: &str, body: &str) -> (u16, String, String) {
            let addr = self.addr;
            let request = format!(
                "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n{head}Content-Length: {}\r\n\r\n{body}",
                body.len()
            );
            tokio::task::spawn_blocking(move || {
                let mut stream = std::net::TcpStream::connect(addr).unwrap();
                // A server that refuses a request by its head (a body over
                // the limit) answers and closes without reading the rest:
                // the write may then fail, and the read may end in a reset
                // after the answer (macOS) instead of a clean end.
                let _ = stream.write_all(request.as_bytes());
                let mut response = Vec::new();
                let mut buf = [0u8; 8192];
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => response.extend_from_slice(&buf[..n]),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) if !response.is_empty() => break,
                        Err(e) => panic!("no answer to {:?}: {e}", request.lines().next()),
                    }
                }
                let response = String::from_utf8(response).expect("UTF-8 response");
                let status = response.split(' ').nth(1).and_then(|code| code.parse().ok()).expect("status line");
                let (head, body) = response.split_once("\r\n\r\n").map(|(head, body)| (head.to_string(), body.to_string())).unwrap_or_default();
                (status, format!("{head}\r\n"), body)
            })
            .await
            .unwrap()
        }
        async fn get(&self, path: &str) -> (u16, String) {
            self.request("GET", path, "Authorization: Bearer t\r\n", "").await
        }
        async fn post(&self, path: &str, body: &str) -> (u16, String) {
            self.request("POST", path, "Authorization: Bearer t\r\n", body).await
        }
        async fn status(&self, method: &str, path: &str, head: &str, body: &str) -> u16 {
            self.request(method, path, head, body).await.0
        }
        /// The status a WebSocket upgrade of `path` is answered with.
        async fn upgrade(&self, path: &str) -> u16 {
            let addr = self.addr;
            let request = format!(
                "GET {path} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                 Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
            );
            tokio::task::spawn_blocking(move || {
                let mut stream = std::net::TcpStream::connect(addr).unwrap();
                stream.write_all(request.as_bytes()).unwrap();
                // "HTTP/1.1 NNN": an accepted socket stays open, so only
                // the start of the status line is read.
                let mut line = [0u8; 12];
                stream.read_exact(&mut line).unwrap();
                String::from_utf8_lossy(&line[9..]).parse().expect("status code")
            })
            .await
            .unwrap()
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sessions_answer_503_until_the_restore_has_been_executed() {
        let server = test_server(true, false).await;
        // What does not involve sessions answers from the start.
        assert_eq!(server.get("/version").await.0, 200);
        assert_eq!(server.get("/").await.0, 200);
        // Everything that shows or touches sessions waits: 503, never a
        // 200 with the still-empty list, never a new shell.
        assert_eq!(server.get("/sessions").await, (503, String::new()));
        assert_eq!(server.status("DELETE", "/sessions/abc", "Authorization: Bearer t\r\n", "").await, 503);
        assert_eq!(server.status("PATCH", "/sessions/abc", "Authorization: Bearer t\r\n", r#"{"name":"x"}"#).await, 503);
        assert_eq!(server.upgrade("/ws?token=t&session=new").await, 503);
        assert_eq!(server.upgrade("/ws?token=t&session=abc").await, 503);
        assert_eq!(server.get("/api/sessions").await.0, 503);
        assert_eq!(server.post("/api/sessions", "{}").await.0, 503);
        assert_eq!(server.post("/api/exec", r#"{"session":"abc","command":"x"}"#).await.0, 503);
        assert_eq!(server.get("/api/transcript?session=abc").await.0, 503);
        assert_eq!(server.get("/past-sessions").await, (503, String::new()));
        assert_eq!(server.post("/sessions/abc/close", "").await.0, 503);
        assert_eq!(server.post("/past-sessions/abc/reopen", "").await.0, 503);
        assert_eq!(server.get("/past-sessions/abc/preview").await, (503, String::new()));
        assert_eq!(server.status("DELETE", "/past-sessions/abc", "Authorization: Bearer t\r
", "").await, 503);
        assert!(server.backend.0.lock().unwrap().is_empty(), "no shell was started");
        // The token still comes first: an unauthorized caller gets 401.
        assert_eq!(server.status("GET", "/sessions", "", "").await, 401);
        assert_eq!(server.upgrade("/ws?session=new").await, 401);

        server.ready.store(true, Ordering::Release);
        assert_eq!(server.get("/sessions").await, (200, "[]".to_string()));
        assert_eq!(server.status("DELETE", "/sessions/abc", "Authorization: Bearer t\r\n", "").await, 404);
        assert_eq!(server.upgrade("/ws?token=t&session=new").await, 101);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_agent_api_is_404_while_disabled() {
        let server = test_server(false, true).await;
        assert_eq!(server.get("/api/sessions").await, (404, String::new()));
        assert_eq!(server.get("/api/transcript?session=abc").await.0, 404);
        assert_eq!(server.post("/api/sessions", "{}").await.0, 404);
        assert_eq!(server.post("/api/exec", r#"{"session":"abc","command":"x"}"#).await.0, 404);
        // Disabled outranks the token: no token is 404 as well …
        assert_eq!(server.status("GET", "/api/sessions", "", "").await, 404);
        // … and a body that is not JSON is 400 before either is looked at.
        assert_eq!(server.post("/api/sessions", "{not json").await.0, 400);
        assert_eq!(server.post("/api/exec", "{not json").await.0, 400);
        assert!(server.backend.0.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn perf_snapshots_are_appended_to_the_config_directory() {
        // Before the restore as well: no session is involved.
        let server = test_server(false, false).await;
        let log = server.dir.join("perf.log");
        let auth = "Authorization: Bearer t\r\n";

        // The token first, whatever the body.
        assert_eq!(server.status("POST", "/perf", "", r#"{"kind":"bt-perf"}"#).await, 401);
        assert_eq!(server.status("POST", "/perf?token=wrong", "", "{}").await, 401);
        assert!(!log.exists());

        // The page's way: the token in the query string.
        assert_eq!(
            server.request("POST", "/perf?token=t", "", r#"{"kind":"bt-perf","n":1}"#).await,
            (200, r#"{"ok":true}"#.to_string())
        );
        assert_eq!(server.post("/perf", r#"{"z":1,"a":"日本語"}"#).await.0, 200);
        // An empty body is an empty snapshot (readJsonBody).
        assert_eq!(server.post("/perf", "").await.0, 200);

        // What is not a JSON object is refused and writes nothing.
        for bad in ["[1,2,3]", "42", "null", "\"text\"", "true", "{", "{\"a\":1}x", "\u{feff}{}"] {
            assert_eq!(server.post("/perf", bad).await.0, 400, "{bad}");
        }
        // Over 64 KiB: refused.
        let big = format!(r#"{{"pad":"{}"}}"#, "x".repeat(70 * 1024));
        assert_eq!(server.post("/perf", &big).await.0, 413);
        // Exactly at the limit is fine.
        let fits = format!(r#"{{"pad":"{}"}}"#, "x".repeat(64 * 1024 - 10));
        assert_eq!(fits.len(), 64 * 1024);
        assert_eq!(server.post("/perf", &fits).await.0, 200);
        // Other methods are not this route.
        assert_eq!(server.status("GET", "/perf", auth, "").await, 404);
        assert_eq!(server.status("DELETE", "/perf", auth, "").await, 404);

        let text = std::fs::read_to_string(&log).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4, "{text}");
        assert!(text.ends_with('\n'));
        let stamp = |line: &str| {
            let rest = line.strip_prefix("{\"server_ts\":\"").expect("the stamp comes first");
            let (ts, rest) = rest.split_once('"').unwrap();
            chrono::DateTime::parse_from_rfc3339(ts).expect("RFC 3339");
            rest.to_string()
        };
        assert_eq!(stamp(lines[0]), r#","kind":"bt-perf","n":1}"#);
        assert_eq!(stamp(lines[1]), r#","z":1,"a":"日本語"}"#);
        assert_eq!(stamp(lines[2]), "}");
        assert!(stamp(lines[3]).starts_with(r#","pad":"xxx"#));
        // No shell was started for any of it.
        assert!(server.backend.0.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn perf_answers_500_when_the_log_cannot_be_written() {
        let server = test_server(false, true).await;
        // A directory where the file should be: appends fail.
        std::fs::create_dir_all(server.dir.join("perf.log")).unwrap();
        assert_eq!(server.post("/perf", r#"{"kind":"bt-perf"}"#).await.0, 500);
        // The checks before the write are unchanged.
        assert_eq!(server.status("POST", "/perf", "", "{}").await, 401);
        assert_eq!(server.post("/perf", "[]").await.0, 400);
        // It recovers once the file can be written.
        std::fs::remove_dir(server.dir.join("perf.log")).unwrap();
        assert_eq!(server.post("/perf", r#"{"kind":"bt-perf"}"#).await.0, 200);
        // The server itself is unharmed.
        assert_eq!(server.get("/sessions").await.0, 200);
    }

    /// A request whose body comes after its head — in a second packet, as
    /// a client that writes the two one after the other sends it — and
    /// that is answered by its head alone (not authorized, no such path,
    /// not ready yet, an update under way): the answer arrives whole and
    /// the connection ends cleanly. Answered and closed with the body
    /// still on its way, the body meets a closed socket, the client gets a
    /// reset, and on some systems (macOS) that costs it the answer it had
    /// not read yet (`update_e2e`: "Connection reset by peer").
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_answer_by_the_head_alone_waits_for_the_body_that_is_on_its_way() {
        async fn late_body(addr: std::net::SocketAddr, method: &'static str, path: &'static str, head: &'static str) -> Result<u16, String> {
            tokio::task::spawn_blocking(move || {
                let body = "{\"name\":\"x\",\"command\":\"dir\"}";
                let mut stream = std::net::TcpStream::connect(addr).unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
                write!(stream, "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n{head}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len())
                    .map_err(|e| format!("{method} {path}: the head was not taken: {e}"))?;
                // The server has the head, and time to answer it.
                std::thread::sleep(Duration::from_millis(300));
                stream.write_all(body.as_bytes()).map_err(|e| format!("{method} {path}: the body was not taken: {e}"))?;
                // (A reset, if the body met a closed socket, is here by now.)
                std::thread::sleep(Duration::from_millis(200));
                let mut response = Vec::new();
                let mut buf = [0u8; 8192];
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => response.extend_from_slice(&buf[..n]),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(e) => return Err(format!("{method} {path}: the connection did not end cleanly after {} bytes of answer: {e}", response.len())),
                    }
                }
                let response = String::from_utf8_lossy(&response).to_string();
                response.split(' ').nth(1).and_then(|code| code.parse().ok()).ok_or_else(|| format!("{method} {path}: no answer: {response:?}"))
            })
            .await
            .unwrap()
        }
        const AUTH: &str = "Authorization: Bearer t\r\n";
        // Not ready yet: everything but /version is 503 by its head.
        let starting = test_server(true, false).await;
        for (method, path) in [("GET", "/sessions"), ("POST", "/api/exec"), ("DELETE", "/sessions/abc"), ("PATCH", "/sessions/abc")] {
            assert_eq!(late_body(starting.addr, method, path, AUTH).await, Ok(503), "{method} {path} (not ready)");
        }
        let server = test_server(true, true).await;
        // Not authorized.
        assert_eq!(late_body(server.addr, "POST", "/sessions/abc/close", "").await, Ok(401));
        assert_eq!(late_body(server.addr, "PATCH", "/sessions/abc", "Authorization: Bearer wrong\r\n").await, Ok(401));
        // A request that has no use for a body, and gets one.
        assert_eq!(late_body(server.addr, "GET", "/sessions", AUTH).await, Ok(200));
        assert_eq!(late_body(server.addr, "GET", "/version", AUTH).await, Ok(200));
        assert_eq!(late_body(server.addr, "GET", "/no/such/path", AUTH).await, Ok(404));
        assert_eq!(late_body(server.addr, "DELETE", "/sessions/nobody", AUTH).await, Ok(404));
        // (One that reads its body is as it was.)
        assert_eq!(late_body(server.addr, "PATCH", "/sessions/nobody", AUTH).await, Ok(404));
    }

    /// A body that never comes does not hold the answer back for long.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_answer_by_the_head_alone_does_not_wait_long_for_a_body_that_does_not_come() {
        let server = test_server(true, false).await;
        let addr = server.addr;
        let (status, took) = tokio::task::spawn_blocking(move || {
            let mut stream = std::net::TcpStream::connect(addr).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            let started = std::time::Instant::now();
            write!(stream, "DELETE /sessions/abc HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAuthorization: Bearer t\r\nContent-Length: 500\r\n\r\n{{\"half\":").unwrap();
            // (The connection is not closed under a request that is not
            // whole: the answer is read as far as its head.)
            let mut response = Vec::new();
            let mut buf = [0u8; 1024];
            while !response.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(n) if n > 0 => response.extend_from_slice(&buf[..n]),
                    _ => break,
                }
            }
            let response = String::from_utf8_lossy(&response).to_string();
            (response.split(' ').nth(1).and_then(|code| code.parse::<u16>().ok()), started.elapsed())
        })
        .await
        .unwrap();
        assert_eq!(status, Some(503));
        assert!(took < REFUSED_BODY_READ + Duration::from_secs(3), "answered after {took:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_perf_body_that_lies_about_its_length_or_stops_halfway_is_not_written() {
        let server = test_server(false, true).await;
        let addr = server.addr;
        let log = server.dir.join("perf.log");
        // Declares 100 bytes, sends 10, and goes away.
        tokio::task::spawn_blocking(move || {
            let mut stream = std::net::TcpStream::connect(addr).unwrap();
            write!(
                stream,
                "POST /perf?token=t HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 100\r\n\r\n{{\"kind\":1,"
            )
            .unwrap();
            stream.shutdown(std::net::Shutdown::Both).unwrap();
        })
        .await
        .unwrap();
        // No declared length, chunked, more than the limit.
        let status = tokio::task::spawn_blocking(move || {
            let mut stream = std::net::TcpStream::connect(addr).unwrap();
            write!(stream, "POST /perf?token=t HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n")
                .unwrap();
            // Exactly one byte past the limit and then nothing more: the
            // server has read all of it when it answers, so its close
            // cannot become a reset that costs the client the answer.
            let chunk = "y".repeat(16 * 1024);
            for _ in 0..4 {
                write!(stream, "{:x}\r\n{chunk}\r\n", chunk.len()).unwrap();
            }
            stream.write_all(b"1\r\ny\r\n").unwrap();
            let mut response = String::new();
            let _ = stream.read_to_string(&mut response);
            response.split(' ').nth(1).and_then(|code| code.parse::<u16>().ok())
        })
        .await
        .unwrap();
        assert_eq!(status, Some(413));
        // The server still answers, and nothing was written.
        assert_eq!(server.post("/perf", "{}").await.0, 200);
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_subtitles_are_optional_sanitized_and_independent() {
        let server = test_server(true, true).await;
        let auth = "Authorization: Bearer t\r\n";
        let created: Value = serde_json::from_str(&server.post("/api/sessions", r#"{"name":"gwt","subtitle":"  #8121\u0007 主担当  "}"#).await.1).unwrap();
        assert_eq!(created["name"], "gwt");
        assert_eq!(created["subtitle"], "#8121 主担当");
        let path = format!("/sessions/{}", created["id"].as_str().unwrap());
        let list: Value = serde_json::from_str(&server.get("/api/sessions").await.1).unwrap();
        assert_eq!(list[0]["subtitle"], created["subtitle"]);
        let renamed: Value = serde_json::from_str(&server.request("PATCH", &path, auth, r#"{"name":"Project"}"#).await.1).unwrap();
        assert_eq!(renamed["subtitle"], created["subtitle"]);
        let patch = json!({"subtitle": "あ".repeat(70)}).to_string();
        let changed: Value = serde_json::from_str(&server.request("PATCH", &path, auth, &patch).await.1).unwrap();
        assert_eq!(changed["subtitle"], "あ".repeat(64));
        assert_eq!(changed["user_name"], "Project");
        assert_eq!(server.request("PATCH", &path, auth, r#"{"subtitle":42}"#).await.0, 400);
        let clear: Value = serde_json::from_str(&server.request("PATCH", &path, auth, r#"{"subtitle":" "}"#).await.1).unwrap();
        assert_eq!(clear.get("subtitle"), Some(&Value::Null));
        assert_eq!(clear["user_name"], "Project");
        for body in ["{}", r#"{"subtitle":""}"#] {
            let info: Value = serde_json::from_str(&server.post("/api/sessions", body).await.1).unwrap();
            assert_eq!(info.get("subtitle"), Some(&Value::Null));
        }
        assert_eq!(server.post("/api/sessions", r#"{"subtitle":false}"#).await.0, 400);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_lock_protects_live_and_past_actions() {
        let s = test_server(true, true).await;
        let item: Value = serde_json::from_str(&s.post("/api/sessions", "{}").await.1).unwrap();
        let id = item["id"].as_str().unwrap();
        let tab = format!("/sessions/{id}");
        let acquire = format!("/api{tab}/lock");
        let take = format!("{tab}/takeover");
        let auth = "Authorization: Bearer t\r\n";
        let owner = r#"{"owner":"line A"}"#;
        assert_eq!(s.status("POST", &acquire, "", owner).await, 401);
        let (status, body) = s.post(&acquire, owner).await;
        assert_eq!(status, 200);
        let issued: Value = serde_json::from_str(&body).unwrap();
        let key = issued["key"].as_str().unwrap();
        let header = format!("{auth}X-BT-Operation-Key: {key}\r\n");
        let list = s.get("/api/sessions").await.1;
        assert!(!list.contains(key) && !list.contains("key_hash"));
        let info: Value = serde_json::from_str(&list).unwrap();
        let lock = &info[0]["lock"];
        assert_eq!(lock["owner"], "line A");
        assert_eq!(s.post(&acquire, owner).await.0, 409);
        assert_eq!(s.status("DELETE", &acquire, auth, "").await, 409);
        assert_eq!(s.status("DELETE", &tab, auth, "").await, 409);
        assert_eq!(s.post(&format!("{tab}/close"), "").await.0, 409);
        assert_eq!(s.status("PATCH", &tab, auth, r#"{"subtitle":"other"}"#).await, 409);
        assert_eq!(s.status("PATCH", &tab, &header, r#"{"name":"mine"}"#).await, 200);
        let group = s.post("/groups", r#"{"name":"next"}"#).await.1;
        let group: Value = serde_json::from_str(&group).unwrap();
        assert_eq!(s.post(&format!("{tab}/move"), &json!({"group":group["id"],"before":null}).to_string()).await.0, 200);
        let change = json!({"owner":"human","reason":"review","revision":lock["revision"]}).to_string();
        assert_eq!(s.post(&format!("/api{take}"), &change).await.0, 404);
        let (status, body) = s.post(&take, &change).await;
        assert_eq!(status, 200);
        assert_eq!(s.post(&take, &change).await.0, 409, "stale confirmation");
        assert_eq!(s.status("DELETE", &tab, &header, "").await, 409);
        let new: Value = serde_json::from_str(&body).unwrap();
        let current = format!("{auth}X-BT-Operation-Key: {}\r\n", new["key"].as_str().unwrap());
        assert_eq!(s.status("POST", &format!("{tab}/close"), &current, "").await, 200);
        let past = format!("/past-sessions/{id}");
        assert_eq!(s.status("DELETE", &past, auth, "").await, 409);
        assert_eq!(s.post(&format!("{past}/reopen"), "").await.0, 409);
        let (status, body) = s.request("POST", &format!("{past}/reopen"), &current, "").await;
        assert_eq!(status, 200);
        let live: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(live["lock"]["owner"], "human");
        let next = format!("/sessions/{}", live["id"].as_str().unwrap());
        assert_eq!(s.status("DELETE", &next, auth, "").await, 409);
        assert_eq!(s.status("DELETE", &format!("{next}/lock"), &current, "").await, 200);
        assert_eq!(s.status("DELETE", &next, auth, "").await, 200);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exec_requires_the_expected_id_and_current_display_name() {
        let server = test_server(true, true).await;
        let create = || async {
            let body = server.post("/api/sessions", r#"{"name":"work"}"#).await.1;
            serde_json::from_str::<Value>(&body).unwrap()["id"].as_str().unwrap().to_owned()
        };
        let id = create().await;
        let other = create().await;
        let valid = json!({"session":id, "expected_session":id, "expected_name":"work", "command":"echo target"});
        for field in ["expected_session", "expected_name", "session"] {
            let mut body = valid.clone();
            body.as_object_mut().unwrap().remove(field);
            assert_eq!(server.post("/api/exec", &body.to_string()).await.0, 400, "{field}");
            for bad in [json!(null), json!(42), json!("")] {
                body[field] = bad;
                assert_eq!(server.post("/api/exec", &body.to_string()).await.0, 400, "{field}");
            }
        }
        let mut wrong = valid.clone();
        wrong["expected_session"] = json!(other);
        assert_eq!(server.post("/api/exec", &wrong.to_string()).await.0, 409);
        assert_eq!(server.post("/api/exec", &valid.to_string()).await.0, 200);
        let mut renamed = valid.clone();
        for name in ["Build", "Review"] {
            let change = json!({"name":name}).to_string();
            assert_eq!(server.request("PATCH", &format!("/sessions/{id}"), "Authorization: Bearer t\r\n", &change).await.0, 200);
            assert_eq!(server.post("/api/exec", &valid.to_string()).await.0, 409);
            assert_eq!(server.post("/api/exec", &renamed.to_string()).await.0, 409);
            renamed["expected_name"] = json!(name);
            assert_eq!(server.post("/api/exec", &renamed.to_string()).await.0, 200);
        }
        assert_eq!(server.request("DELETE", &format!("/sessions/{id}"), "Authorization: Bearer t\r\n", "").await.0, 200);
        let list: Value = serde_json::from_str(&server.get("/sessions").await.1).unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1);
        assert_eq!(list[0]["id"], other);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_agent_api_creates_types_and_reads_back() {
        let server = test_server(true, true).await;
        // The token: a header, or `token` in a POST body — a POST does not
        // take it from the query string; a GET does.
        assert_eq!(server.status("GET", "/api/sessions", "", "").await, 401);
        assert_eq!(server.status("GET", "/api/sessions?token=t", "", "").await, 200);
        assert_eq!(server.status("POST", "/api/sessions?token=t", "", "{}").await, 401);
        assert_eq!(server.status("POST", "/api/exec", "", r#"{"token":"wrong","session":"x"}"#).await, 401);
        assert_eq!(server.post("/api/sessions", "null").await.0, 500);
        assert!(server.backend.0.lock().unwrap().is_empty(), "nothing was created so far");

        let (status, body) = server.request("POST", "/api/sessions", "", r#"{"token":"t","name":"agent"}"#).await;
        assert_eq!(status, 200);
        let info: Value = serde_json::from_str(&body).unwrap();
        let id = info["id"].as_str().unwrap().to_string();
        assert_eq!(
            body,
            format!(
                r#"{{"id":"{id}","name":"agent","user_name":null,"subtitle":null,"created_at":{},"alive":true,"cwd":{},"unseen":false,"bell":false,"profile":null,"title":"","pinned":false,"color":null,"group":"default","profile_ref":null,"launch_revision":null,"assignment":0,"profile_pending":false,"run":{}}}"#,
                info["created_at"], info["cwd"], info["run"]
            )
        );
        assert_eq!(server.get("/api/sessions").await.1, format!("[{body}]"));

        // Type a command with nobody attached; read what it printed.
        let emit = |bytes: &[u8]| (server.backend.0.lock().unwrap()[0])(PtyEvent::Output(bytes.to_vec()));
        emit(b"PS> ");
        let exec = format!(r#"{{"session":"{id}","expected_session":"{id}","expected_name":"agent","command":"echo hi"}}"#);
        assert_eq!(server.post("/api/exec", &exec).await, (200, format!(r#"{{"ok":true,"session":"{id}","seq":1}}"#)));
        emit(b"echo hi\r\n\x1b[32mhi\x1b[0m\r\n");
        assert_eq!(
            server.get(&format!("/api/transcript?session={id}&since=1")).await,
            (200, format!(r#"{{"session":"{id}","name":"agent","seq":2,"alive":true,"text":"echo hi\r\nhi\r\n"}}"#))
        );
        let (_, all) = server.get(&format!("/api/transcript?session={id}")).await;
        assert!(all.contains(r#""text":"PS> echo hi\r\nhi\r\n""#), "{all}");
        let (_, none) = server.get(&format!("/api/transcript?session={id}&since=abc")).await;
        assert_eq!(none, all, "an unusable `since` reads from the start");

        assert_eq!(server.post("/api/exec", r#"{"session":"nope","expected_session":"nope","expected_name":"missing","command":"x"}"#).await.0, 404);
        assert_eq!(server.get("/api/transcript?session=nope").await.0, 404);
        assert_eq!(server.get("/api/transcript").await.0, 404);
        // The commands (BT-003 FR-71): none are known of a shell that says no marks.
        assert_eq!(
            server.get(&format!("/api/commands?session={id}")).await,
            (200, format!(r#"{{"session":"{id}","name":"agent","alive":true,"integrated":false,"commands":[]}}"#))
        );
        assert_eq!(server.get(&format!("/api/commands?session={id}&since=x")).await.0, 200);
        assert_eq!(server.get("/api/commands").await.0, 404);
        assert_eq!(server.get("/api/commands?session=nope").await.0, 404);

        // A shell that exits closes its tab (BT-003 FR-32): the session is
        // a past session from then on. Nothing can be typed into it (404;
        // 410 is for an open tab without a shell), but its kept history is
        // still read (BT-006 FR-23, Issue #82).
        (server.backend.0.lock().unwrap()[0])(PtyEvent::Exited);
        assert_eq!(server.post("/api/exec", &exec).await.0, 404);
        let (status, body) = server.get(&format!("/api/transcript?session={id}&since=2")).await;
        assert_eq!(status, 200);
        assert!(
            body.starts_with(&format!(
                r#"{{"session":"{id}","name":"agent","seq":3,"alive":false,"text":"PS> echo hi\r\nhi\r\n"#
            )),
            "{body}"
        );
        let (_, past) = server.get("/past-sessions").await;
        assert!(past.contains(&format!(r#""id":"{id}""#)), "{past}");
        // Deleted for good: no such session anywhere.
        assert_eq!(server.status("DELETE", &format!("/past-sessions/{id}"), "Authorization: Bearer t
", "").await, 200);
        assert_eq!(server.get(&format!("/api/transcript?session={id}")).await.0, 404);
    }

    #[test]
    fn api_values_are_read_the_way_javascript_reads_them() {
        assert_eq!(js_text(Some(&json!("ls -la"))), "ls -la");
        assert_eq!(js_text(Some(&json!(42))), "42");
        assert_eq!(js_text(Some(&json!(1.0))), "1");
        assert_eq!(js_text(Some(&json!(1.5))), "1.5");
        assert_eq!(since_param(Some("0x10")), 16.0);
        assert_eq!(since_param(Some("0b11")), 3.0);
        assert_eq!(since_param(Some("-0x10")), 0.0);
        assert_eq!(since_param(Some("0xzz")), 0.0);
        assert_eq!(js_text(Some(&json!(true))), "true");
        for falsy in [json!(null), json!(false), json!(0), json!("")] {
            assert_eq!(js_text(Some(&falsy)), "", "{falsy}");
        }
        assert_eq!(js_text(None), "");
        assert_eq!(since_param(None), 0.0);
        assert_eq!(since_param(Some("")), 0.0);
        assert_eq!(since_param(Some(" 12 ")), 12.0);
        assert_eq!(since_param(Some("1e2")), 100.0);
        assert_eq!(since_param(Some("abc")), 0.0);
        assert_eq!(since_param(Some("nan")), 0.0);
        assert_eq!(since_param(Some("inf")), 0.0);
        assert_eq!(since_param(Some("Infinity")), f64::INFINITY);
    }

    #[test]
    fn input_can_name_other_sessions_that_get_it_too() {
        let also = |ids: &[&str]| ids.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            parse_text_frame(r#"{"type":"input","data":"ls\r","also":["b","c"]}"#),
            ClientFrame::InputAlso { data: b"ls\r".to_vec(), also: also(&["b", "c"]) }
        );
        // Named once each; what is no id is left out; none left: plain input.
        assert_eq!(
            parse_text_frame(r#"{"type":"input","data":"x","also":["b",5,"","b",null,"c"]}"#),
            ClientFrame::InputAlso { data: b"x".to_vec(), also: also(&["b", "c"]) }
        );
        for plain in [r#"{"type":"input","data":"x","also":[]}"#, r#"{"type":"input","data":"x","also":"b"}"#, r#"{"type":"input","data":"x","also":[7]}"#] {
            assert_eq!(parse_text_frame(plain), ClientFrame::Input(b"x".to_vec()), "{plain}");
        }
        // No more than CAST_MAX others.
        let many: Vec<String> = (0..CAST_MAX + 9).map(|i| format!("\"s{i}\"")).collect();
        match parse_text_frame(&format!(r#"{{"type":"input","data":"x","also":[{}]}}"#, many.join(","))) {
            ClientFrame::InputAlso { also, .. } => assert_eq!((also.len(), also[0].as_str()), (CAST_MAX, "s0")),
            other => panic!("{other:?}"),
        }
        // Without data it asks for nothing, whoever is named.
        assert_eq!(parse_text_frame(r#"{"type":"input","also":["b"]}"#), ClientFrame::Ignored);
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_tab_is_moved_with_post_sessions_id_move() {
        // BT-003 FR-60.
        let server = test_server(true, true).await;
        assert_eq!(server.status("POST", "/sessions/abc/move", "", "{}").await, 401, "the token first");
        let mut ids = Vec::new();
        for _ in 0..3 {
            let info: Value = serde_json::from_str(&server.post("/api/sessions", "{}").await.1).unwrap();
            ids.push(info["id"].as_str().unwrap().to_string());
        }
        let listed = |body: &str| -> Vec<String> {
            let list: Value = serde_json::from_str(body).unwrap();
            list.as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap().to_string()).collect()
        };
        let (a, b, c) = (ids[0].clone(), ids[1].clone(), ids[2].clone());
        assert_eq!(listed(&server.get("/sessions").await.1), [a.clone(), b.clone(), c.clone()]);

        // In front of another tab: the answer is the list, as /sessions
        // gives it from now on.
        let (code, body) = server.post(&format!("/sessions/{c}/move"), &format!(r#"{{"before":"{a}"}}"#)).await;
        assert_eq!((code, listed(&body)), (200, vec![c.clone(), a.clone(), b.clone()]));
        assert_eq!(server.get("/sessions").await.1, body);
        // To the end: null, or no body at all.
        let (code, body) = server.post(&format!("/sessions/{c}/move"), r#"{"before":null}"#).await;
        assert_eq!((code, listed(&body)), (200, vec![a.clone(), b.clone(), c.clone()]));
        let (code, body) = server.post(&format!("/sessions/{a}/move"), "").await;
        assert_eq!((code, listed(&body)), (200, vec![b.clone(), c.clone(), a.clone()]));

        // A session without a tab; a place that is not there; a body
        // that says neither. Nothing is moved.
        assert_eq!(server.post("/sessions/nope/move", r#"{"before":null}"#).await.0, 404);
        assert_eq!(server.post(&format!("/sessions/{a}/move"), r#"{"before":"nope"}"#).await.0, 409);
        assert_eq!(server.post(&format!("/sessions/{a}/move"), r#"{"before":7}"#).await.0, 400);
        assert_eq!(server.post(&format!("/sessions/{a}/move"), "[]").await.0, 400);
        assert_eq!(server.post(&format!("/sessions/{a}/move"), "{").await.0, 400);
        assert_eq!(listed(&server.get("/sessions").await.1), [b, c, a]);

        // Not before the restore at start has been executed.
        let starting = test_server(true, false).await;
        assert_eq!(starting.post("/sessions/abc/move", "{}").await.0, 503);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_tab_is_pinned_and_coloured_over_http() {
        // BT-003 FR-77, FR-78; BT-006 FR-11, item 18.
        let server = test_server(true, true).await;
        let auth = "Authorization: Bearer t\r\n";
        let mut ids = Vec::new();
        for _ in 0..3 {
            let info: Value = serde_json::from_str(&server.post("/api/sessions", "{}").await.1).unwrap();
            ids.push(info["id"].as_str().unwrap().to_string());
        }
        let (a, b, c) = (ids[0].clone(), ids[1].clone(), ids[2].clone());
        let patch = |id: &str, body: &str| {
            let (path, body) = (format!("/sessions/{id}"), body.to_string());
            let server = &server;
            async move { server.request("PATCH", &path, auth, &body).await }
        };
        let marks = |body: &str| -> Vec<(String, bool, Option<String>, Option<String>)> {
            let list: Value = serde_json::from_str(body).unwrap();
            list.as_array()
                .unwrap()
                .iter()
                .map(|s| (s["id"].as_str().unwrap().to_string(), s["pinned"].as_bool().unwrap(), s["color"].as_str().map(str::to_string), s["user_name"].as_str().map(str::to_string)))
                .collect()
        };
        assert_eq!(patch(&a, r#"{"name":"first"}"#).await.0, 200);
        // Pinned: the answer is the tab; it stands first; its name is what it was.
        let (code, body) = patch(&c, r#"{"pinned":true}"#).await;
        let info: Value = serde_json::from_str(&body).unwrap();
        assert_eq!((code, info["id"].as_str(), info["pinned"].as_bool(), info["color"].is_null()), (200, Some(c.as_str()), Some(true), true));
        let (code, body) = patch(&a, r#"{"color":"red"}"#).await;
        let info: Value = serde_json::from_str(&body).unwrap();
        assert_eq!((code, info["color"].as_str(), info["user_name"].as_str()), (200, Some("red"), Some("first")));
        assert_eq!(
            marks(&server.get("/sessions").await.1),
            [(c.clone(), true, None, None), (a.clone(), false, Some("red".into()), Some("first".into())), (b.clone(), false, None, None)]
        );
        // With a name, in one request; a colour taken away; unpinned.
        assert_eq!(patch(&b, r#"{"name":"second","pinned":true,"color":"grey"}"#).await.0, 200);
        assert_eq!(patch(&a, r#"{"color":null}"#).await.0, 200);
        assert_eq!(patch(&c, r#"{"pinned":false}"#).await.0, 200);
        assert_eq!(
            marks(&server.get("/sessions").await.1),
            [(b.clone(), true, Some("grey".into()), Some("second".into())), (c.clone(), false, None, None), (a.clone(), false, None, Some("first".into()))]
        );
        // A body without them is a rename, as it always was: without a name, the name goes.
        assert_eq!(patch(&a, "{}").await.0, 200);
        assert_eq!(marks(&server.get("/sessions").await.1)[2], (a.clone(), false, None, None));
        // What is no pin and no colour is refused, and changes nothing — the name neither.
        for body in [r#"{"pinned":"yes"}"#, r#"{"pinned":null}"#, r#"{"color":"mauve"}"#, r#"{"color":7}"#, r#"{"name":"x","pinned":1}"#, r#"{"name":"x","color":""}"#] {
            assert_eq!(patch(&b, body).await.0, 400, "{body}");
        }
        assert_eq!(marks(&server.get("/sessions").await.1)[0], (b.clone(), true, Some("grey".into()), Some("second".into())));
        assert_eq!(patch("nope", r#"{"pinned":true}"#).await.0, 404);
        assert_eq!(server.status("PATCH", &format!("/sessions/{a}"), "", r#"{"pinned":true}"#).await, 401);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_upload_that_is_refused_is_answered_while_its_body_is_still_coming() {
        // (PR #228, review.) The file is there and is not to be replaced:
        // the answer does not wait for a sender that keeps the connection
        // and sends no more.
        let server = test_server(true, true).await;
        let info: Value = serde_json::from_str(&server.post("/api/sessions", "{}").await.1).unwrap();
        let (id, dir) = (info["id"].as_str().unwrap().to_string(), std::path::PathBuf::from(info["cwd"].as_str().unwrap()));
        let name = format!("bt-upload-early-{}.txt", std::process::id());
        std::fs::write(dir.join(&name), "old").unwrap();
        let addr = server.addr;
        let path = format!("/sessions/{id}/upload?name={name}");
        let answer = tokio::task::spawn_blocking(move || {
            let mut stream = std::net::TcpStream::connect(addr).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            // A hundred bytes are said, ten are sent — and no more.
            write!(stream, "POST {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer t\r\nContent-Type: application/octet-stream\r\nContent-Length: 100\r\n\r\n0123456789").unwrap();
            let mut buf = [0u8; 1024];
            match stream.read(&mut buf) {
                Ok(n) => String::from_utf8_lossy(&buf[..n]).to_string(),
                Err(e) => format!("no answer: {e}"),
            }
        })
        .await
        .unwrap();
        let kept = std::fs::read_to_string(dir.join(&name)).unwrap();
        let _ = std::fs::remove_file(dir.join(&name));
        assert!(answer.starts_with("HTTP/1.1 409"), "{answer}");
        assert!(answer.contains(r#""error":"exists""#), "{answer}");
        assert_eq!(kept, "old");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_upload_says_the_directory_it_is_for_and_is_refused_when_the_session_is_elsewhere() {
        // (PR #228, review.) What the user agreed to replace is a file of
        // the directory that was shown: BT-003 FR-75.
        let server = test_server(true, true).await;
        let auth = "Authorization: Bearer t\r\n";
        let info: Value = serde_json::from_str(&server.post("/api/sessions", "{}").await.1).unwrap();
        let (id, cwd) = (info["id"].as_str().unwrap().to_string(), info["cwd"].as_str().unwrap().to_string());
        let dir = std::path::PathBuf::from(&cwd);
        let name = format!("bt-upload-dir-{}.txt", std::process::id());
        std::fs::write(dir.join(&name), "old").unwrap();
        let enc = |s: &str| s.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect::<String>();
        // Another directory than the session is in: nothing is written.
        let (code, body) = server.request("POST", &format!("/sessions/{id}/upload?name={name}&replace=1&dir={}", enc("/somewhere/else")), auth, "new").await;
        let kept = std::fs::read_to_string(dir.join(&name)).unwrap();
        // The one it is in: written. Without `dir`: as before.
        let (code_same, _) = server.request("POST", &format!("/sessions/{id}/upload?name={name}&replace=1&dir={}", enc(&cwd)), auth, "new").await;
        let written = std::fs::read_to_string(dir.join(&name)).unwrap();
        let (code_none, _) = server.request("POST", &format!("/sessions/{id}/upload?name={name}&replace=1"), auth, "newer").await;
        let last = std::fs::read_to_string(dir.join(&name)).unwrap();
        let _ = std::fs::remove_file(dir.join(&name));
        assert_eq!((code, kept.as_str()), (409, "old"), "{body}");
        let said: Value = serde_json::from_str(&body).unwrap();
        assert_eq!((said["error"].as_str(), said["dir"].as_str()), (Some("moved"), Some(cwd.as_str())));
        assert_eq!((code_same, written.as_str(), code_none, last.as_str()), (200, "new", 200, "newer"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn group_delete_requires_a_fresh_confirmation() {
        let server = test_server(true, true).await;
        let auth = "Authorization: Bearer t\r\n";
        let parse = |s: String| serde_json::from_str::<Value>(&s).unwrap();
        let a = parse(server.post("/api/sessions", "{}").await.1);
        let g = parse(server.post("/groups", &json!({"name":"batch","sessions":[a["id"]]}).to_string()).await.1);
        let base = format!("/groups/{}", g["id"].as_str().unwrap());
        let preview = format!("{base}/delete-preview");
        let close = format!("{base}/close");
        server.ready.store(false, Ordering::Release);
        assert_eq!(server.get(&preview).await.0, 503);
        assert_eq!(server.post(&close, "{}").await.0, 503);
        server.ready.store(true, Ordering::Release);
        let (status, head, body) = server.exchange("GET", &preview, auth, "").await;
        assert_eq!(status, 200);
        assert!(head.to_lowercase().contains("cache-control: no-store"));
        let ticket = parse(body);
        assert_eq!(ticket["sessions"], json!([a["id"]]));
        assert_eq!(ticket["running"], 0);
        assert_eq!(ticket["name"], "batch");
        for path in ["close", "ungroup"] {
            assert_eq!(parse(server.post(&format!("/groups/default/{path}"), "{}").await.1)["code"], "default_group");
        }
        let _ = server.post("/api/sessions", &json!({"group":g["id"]}).to_string()).await;
        for body in [json!({}), json!({"confirmation": ticket["confirmation"]})] {
            let (status, why) = server.post(&close, &body.to_string()).await;
            assert_eq!(status, 409);
            assert_eq!(parse(why), json!({"code":"confirmation_stale"}));
        }
        let locked = a["id"].as_str().unwrap();
        let key = parse(server.post(&format!("/api/sessions/{locked}/lock"), r#"{"owner":"agent"}"#).await.1)["key"].clone();
        let stale = parse(server.get(&preview).await.1);
        let (status, why) = server.post(&close, &json!({"confirmation":stale["confirmation"]}).to_string()).await;
        assert_eq!(status, 409);
        assert_eq!(parse(why), json!({"code":"locked","sessions":[locked]}));
        let submit = |ticket: &Value| json!({"confirmation":ticket["confirmation"],"keys":{(locked):key}}).to_string();
        assert_eq!(parse(server.post(&close, &submit(&stale)).await.1)["code"], "confirmation_stale");
        let fresh = parse(server.get(&preview).await.1);
        assert_eq!(fresh["sessions"].as_array().unwrap().len(), 2);
        let body = submit(&fresh);
        let (first, second) = tokio::join!(server.post(&close, &body), server.post(&close, &body));
        let mut replies = [first, second];
        replies.sort_by_key(|r| r.0);
        assert_eq!(replies[0], (200, r#"{"ok":true}"#.to_string()));
        assert_eq!(replies[1].0, 404); // common checks precede token validation

        assert_eq!(server.get(&preview).await.0, 404);
        assert_eq!(server.get("/sessions").await.1, "[]");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tabs_are_grouped_over_http() {
        // BT-003 FR-63 to FR-65.
        let server = test_server(true, true).await;
        let auth = "Authorization: Bearer t\r\n";
        for (method, path) in [("GET", "/groups"), ("POST", "/groups"), ("PATCH", "/groups/abc"), ("DELETE", "/groups/abc"), ("POST", "/groups/abc/move"), ("GET", "/groups/abc/delete-preview"), ("POST", "/groups/abc/close"), ("POST", "/groups/abc/ungroup"), ("POST", "/sessions/abc/active")] {
            assert_eq!(server.status(method, path, "", "{}").await, 401, "{method} {path}: the token first");
        }
        let mut ids = Vec::new();
        for _ in 0..4 {
            let info: Value = serde_json::from_str(&server.post("/api/sessions", "{}").await.1).unwrap();
            ids.push(info["id"].as_str().unwrap().to_string());
        }
        let (a, b, c, d) = (ids[0].clone(), ids[1].clone(), ids[2].clone(), ids[3].clone());
        let listed = |body: &str| -> Vec<String> {
            let list: Value = serde_json::from_str(body).unwrap();
            list.as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap().to_string()).collect()
        };
        // Every tab is in a group (Issue #258): the default group is always there.
        let default = |sessions: &[&String]| {
            let ids: Vec<String> = sessions.iter().map(|s| format!("\"{s}\"")).collect();
            format!(r#"{{"id":"default","name":"General","color":"grey","collapsed":false,"sessions":[{}],"last_active":null}}"#, ids.join(","))
        };
        assert_eq!(server.get("/groups").await, (200, format!("[{}]", default(&[&a, &b, &c, &d]))));

        // A new group of two tabs: behind the group the first of them was in.
        let (code, body) = server.post("/groups", &format!(r#"{{"name":" build ","sessions":["{c}","{a}"]}}"#)).await;
        let group: Value = serde_json::from_str(&body).unwrap();
        let g = group["id"].as_str().unwrap().to_string();
        assert_eq!(code, 200);
        assert_eq!(body, format!(r#"{{"id":"{g}","name":"build","color":"blue","collapsed":false,"sessions":["{a}","{c}"],"last_active":null}}"#));
        assert_eq!(server.get("/groups").await.1, format!("[{},{body}]", default(&[&b, &d])));
        // (The sessions are listed group after group, and each says its group.)
        let sessions: Value = serde_json::from_str(&server.get("/sessions").await.1).unwrap();
        let said: Vec<(String, String)> = sessions.as_array().unwrap().iter().map(|s| (s["id"].as_str().unwrap().to_string(), s["group"].as_str().unwrap().to_string())).collect();
        assert_eq!(said, [(b.clone(), "default".to_string()), (d.clone(), "default".to_string()), (a.clone(), g.clone()), (c.clone(), g.clone())]);

        // Its name, its colour, its folding.
        assert_eq!(server.status("PATCH", &format!("/groups/{g}"), auth, r#"{"name":"api","color":"red","collapsed":true}"#).await, 200);
        let now: Value = serde_json::from_str(&server.get("/groups").await.1).unwrap();
        assert_eq!((now[1]["name"].as_str(), now[1]["color"].as_str(), now[1]["collapsed"].as_bool()), (Some("api"), Some("red"), Some(true)));
        assert_eq!(server.status("PATCH", &format!("/groups/{g}"), auth, r#"{"color":"mauve"}"#).await, 400);
        assert_eq!(server.status("PATCH", &format!("/groups/{g}"), auth, r#"{"collapsed":"yes"}"#).await, 400);
        assert_eq!(server.status("PATCH", "/groups/nope", auth, r#"{"name":"n"}"#).await, 404);

        // A tab into the group, and into the default group again (null:
        // that one); a place that is not in the group that is named is
        // refused, and nothing moves.
        let (code, body) = server.post(&format!("/sessions/{d}/move"), &format!(r#"{{"before":"{c}","group":"{g}"}}"#)).await;
        assert_eq!((code, listed(&body)), (200, vec![b.clone(), a.clone(), d.clone(), c.clone()]));
        assert_eq!(server.post(&format!("/sessions/{b}/move"), &format!(r#"{{"before":"{c}","group":null}}"#)).await.0, 409);
        assert_eq!(server.post(&format!("/sessions/{b}/move"), &format!(r#"{{"before":null,"group":"{g}"}}"#)).await.0, 200, "behind its last tab");
        assert_eq!(server.post(&format!("/sessions/{b}/move"), r#"{"before":null,"group":"nope"}"#).await.0, 404);
        assert_eq!(server.post(&format!("/sessions/{b}/move"), r#"{"before":null,"group":7}"#).await.0, 400);
        let (code, body) = server.post(&format!("/sessions/{d}/move"), r#"{"before":null,"group":null}"#).await;
        assert_eq!((code, listed(&body)), (200, vec![d.clone(), a.clone(), c.clone(), b.clone()]));
        let now: Value = serde_json::from_str(&server.get("/groups").await.1).unwrap();
        assert_eq!((&now[0]["sessions"], &now[1]["sessions"]), (&json!([d]), &json!([a, c, b])));

        // The group, whole: to in front of another — named by one of its
        // tabs, or by its id — or to the end.
        let (code, body) = server.post(&format!("/groups/{g}/move"), &format!(r#"{{"before":"{d}"}}"#)).await;
        assert_eq!((code, listed(&body)), (200, vec![a.clone(), c.clone(), b.clone(), d.clone()]));
        let (code, body) = server.post(&format!("/groups/{g}/move"), "{}").await;
        assert_eq!((code, listed(&body)), (200, vec![d.clone(), a.clone(), c.clone(), b.clone()]));
        let (code, body) = server.post(&format!("/groups/{g}/move"), r#"{"before_group":"default"}"#).await;
        assert_eq!((code, listed(&body)), (200, vec![a.clone(), c.clone(), b.clone(), d.clone()]));
        assert_eq!(server.post(&format!("/groups/{g}/move"), r#"{"before":"nope"}"#).await.0, 409);
        assert_eq!(server.post(&format!("/groups/{g}/move"), r#"{"before_group":"nope"}"#).await.0, 409);
        assert_eq!(server.post(&format!("/groups/{g}/move"), r#"{"before_group":7}"#).await.0, 400);
        assert_eq!(server.post("/groups/nope/move", "{}").await.0, 404);

        // A group of no tab: an empty one, the last. It is deleted as any other.
        let (code, body) = server.post("/groups", r#"{"name":"later"}"#).await;
        let empty: Value = serde_json::from_str(&body).unwrap();
        assert_eq!((code, empty["name"].as_str(), &empty["sessions"]), (200, Some("later"), &json!([])));
        let (code, body) = server.post("/groups", r#"{"sessions":[]}"#).await;
        let other: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(code, 200);
        let now: Value = serde_json::from_str(&server.get("/groups").await.1).unwrap();
        assert_eq!(now.as_array().unwrap().iter().map(|g| g["id"].as_str().unwrap()).collect::<Vec<_>>(), [g.as_str(), "default", empty["id"].as_str().unwrap(), other["id"].as_str().unwrap()]);
        for id in [&empty["id"], &other["id"]] {
            assert_eq!(server.status("DELETE", &format!("/groups/{}", id.as_str().unwrap()), auth, "").await, 200);
        }
        // What cannot be a group.
        assert_eq!(server.post("/groups", r#"{"sessions":"all"}"#).await.0, 400);
        assert_eq!(server.post("/groups", r#"{"sessions":[7]}"#).await.0, 400);
        assert_eq!(server.post("/groups", r#"{"sessions":["nope"]}"#).await.0, 404);
        assert_eq!(server.post("/groups", &format!(r#"{{"sessions":["{d}"],"color":"mauve"}}"#)).await.0, 400);

        // The tab a person chose in a page: its group remembers it.
        assert_eq!(server.post(&format!("/sessions/{c}/active"), "").await, (200, r#"{"ok":true}"#.to_string()));
        assert_eq!(server.post("/sessions/nope/active", "").await.0, 404);
        let now: Value = serde_json::from_str(&server.get("/groups").await.1).unwrap();
        assert_eq!((&now[0]["last_active"], &now[1]["last_active"]), (&json!(c), &Value::Null));

        // The agent API makes a session in the group it names — or, naming
        // none, in the default group; no group remembers it for that.
        let (code, body) = server.post("/api/sessions", &format!(r#"{{"group":"{g}"}}"#)).await;
        let made: Value = serde_json::from_str(&body).unwrap();
        let e = made["id"].as_str().unwrap().to_string();
        assert_eq!((code, made["group"].as_str()), (200, Some(g.as_str())));
        let (code, body) = server.post("/api/sessions", r#"{"group":"nope"}"#).await;
        assert_eq!((code, body.as_str()), (404, r#"{"error":"no such group: nope"}"#));
        // (A group named by an empty string is one that is not there — not the default group.)
        assert_eq!(server.post("/api/sessions", r#"{"group":""}"#).await, (404, r#"{"error":"no such group: "}"#.to_string()));
        let now: Value = serde_json::from_str(&server.get("/groups").await.1).unwrap();
        assert_eq!((&now[0]["sessions"], &now[0]["last_active"]), (&json!([a, c, b, e]), &json!(c)));

        let path = format!("/groups/{g}");
        let (status, refused) = server.request("DELETE", &path, auth, "").await;
        assert_eq!(status, 409);
        assert_eq!(serde_json::from_str::<Value>(&refused).unwrap(), json!({"code":"confirmation_required","count":4}));
        assert_eq!(serde_json::from_str::<Value>(&server.get("/groups").await.1).unwrap(), now);
        assert_eq!(server.post(&format!("{path}/ungroup"), "").await.0, 200);
        assert_eq!(server.status("DELETE", &format!("/groups/{g}"), auth, "").await, 404);
        assert_eq!(server.status("DELETE", "/groups/default", auth, "").await, 409);
        assert_eq!(server.get("/groups").await.1, format!("[{}]", default(&[&d, &a, &c, &b, &e])));
        assert_eq!(listed(&server.get("/sessions").await.1), [d, a, c, b, e]);

        // Not before the restore at start has been executed.
        let starting = test_server(true, false).await;
        assert_eq!(starting.get("/groups").await.0, 503);
        assert_eq!(starting.post("/sessions/abc/active", "").await.0, 503);
        assert_eq!(starting.post("/groups", "{}").await.0, 503);
    }

    #[tokio::test]
    async fn a_closed_tab_is_a_past_session_until_it_is_reopened_or_deleted() {
        let server = test_server(true, true).await;
        let auth = "Authorization: Bearer t\r
";
        // The token first, on every route.
        assert_eq!(server.status("GET", "/past-sessions", "", "").await, 401);
        assert_eq!(server.status("POST", "/sessions/abc/close", "", "").await, 401);
        assert_eq!(server.status("POST", "/past-sessions/abc/reopen", "", "").await, 401);
        assert_eq!(server.status("GET", "/past-sessions/abc/preview", "", "").await, 401);
        assert_eq!(server.status("DELETE", "/past-sessions/abc", "", "").await, 401);
        // Nothing closed yet; unknown ids are 404.
        assert_eq!(server.get("/past-sessions").await, (200, format!(r#"{{"retention_days":90,"sessions":[]}}"#)));
        assert_eq!(server.post("/sessions/nope/close", "").await.0, 404);
        assert_eq!(server.post("/sessions/nope/close?unless=running", "").await.0, 404);
        assert_eq!(server.post("/past-sessions/nope/reopen", "").await.0, 404);
        assert_eq!(server.status("DELETE", "/past-sessions/nope", auth, "").await, 404);

        let (_, body) = server.post("/api/sessions", r#"{"name":"work"}"#).await;
        let info: Value = serde_json::from_str(&body).unwrap();
        let id = info["id"].as_str().unwrap().to_string();
        // (A command went into it: a session nothing was typed into is
        // not kept — BT-003 FR-82.)
        assert_eq!(server.post("/api/exec", &format!(r#"{{"session":"{id}","expected_session":"{id}","expected_name":"work","command":"echo kept"}}"#)).await.0, 200);
        (server.backend.0.lock().unwrap()[0])(PtyEvent::Output(b"kept\r
".to_vec()));

        // Close: gone from the sessions, listed as a past session.
        assert_eq!(server.post(&format!("/sessions/{id}/close"), "").await, (200, r#"{"ok":true}"#.to_string()));
        assert_eq!(server.get("/sessions").await, (200, "[]".to_string()));
        assert_eq!(server.post(&format!("/sessions/{id}/close"), "").await.0, 404, "closing twice");
        let (_, body) = server.get("/past-sessions").await;
        let past: Value = serde_json::from_str(&body).unwrap();
        let entry = &past["sessions"][0];
        // The exact wire text: field order included; no scrollback in it.
        assert_eq!(
            body,
            format!(
                r#"{{"retention_days":90,"sessions":[{{"id":"{id}","name":"work","user_name":null,"created_at":{},"last_active_at":{},"closed_at":{},"cwd":{},"bytes":6}}]}}"#,
                info["created_at"], entry["last_active_at"], entry["closed_at"], info["cwd"]
            )
        );
        assert!(entry["last_active_at"].is_string() && entry["closed_at"].is_string(), "{body}");

        // Reopen: a new tab under a new id, with the name and creation time.
        let (status, body) = server.post(&format!("/past-sessions/{id}/reopen"), "").await;
        assert_eq!(status, 200);
        let reopened: Value = serde_json::from_str(&body).unwrap();
        let new_id = reopened["id"].as_str().unwrap().to_string();
        assert_ne!(new_id, id);
        assert_eq!((&reopened["name"], &reopened["created_at"], &reopened["alive"]), (&info["name"], &info["created_at"], &json!(true)));
        assert_eq!(server.get("/sessions").await.1, format!("[{body}]"));
        assert_eq!(server.get("/past-sessions").await.1, format!(r#"{{"retention_days":90,"sessions":[]}}"#));
        assert_eq!(server.post(&format!("/past-sessions/{id}/reopen"), "").await.0, 404, "reopening twice");
        assert_eq!(server.backend.0.lock().unwrap().len(), 2, "a fresh shell");

        // Delete: only a past session can be deleted here.
        assert_eq!(server.status("DELETE", &format!("/past-sessions/{new_id}"), auth, "").await, 404, "an open tab");
        assert_eq!(server.post(&format!("/sessions/{new_id}/close"), "").await.0, 200);
        assert_eq!(server.status("DELETE", &format!("/past-sessions/{new_id}"), auth, "").await, 200);
        assert_eq!(server.get("/past-sessions").await.1, format!(r#"{{"retention_days":90,"sessions":[]}}"#));
        assert_eq!(server.get("/sessions").await.1, "[]");
    }

    /// BT-003 FR-58: the last lines of a past session, without opening
    /// it — as text, whatever the session wrote.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_tab_nothing_was_typed_into_is_not_a_past_session_when_it_is_closed() {
        // BT-003 FR-82 (Issue #248), over HTTP: the close answers as any
        // close, and the session is in neither list.
        let server = test_server(true, true).await;
        let (_, body) = server.post("/api/sessions", "{}").await;
        let id = serde_json::from_str::<Value>(&body).unwrap()["id"].as_str().unwrap().to_string();
        (server.backend.0.lock().unwrap()[0])(PtyEvent::Output(b"PS> ".to_vec()));
        assert_eq!(server.post(&format!("/sessions/{id}/close"), "").await, (200, r#"{"ok":true}"#.to_string()));
        assert_eq!(server.get("/sessions").await, (200, "[]".to_string()));
        assert_eq!(server.get("/past-sessions").await, (200, r#"{"retention_days":90,"sessions":[]}"#.to_string()));
        assert_eq!(server.post(&format!("/past-sessions/{id}/reopen"), "").await.0, 404);
    }

    #[test]
    fn a_frame_the_page_sent_on_its_own_is_read_as_an_answer() {
        // BT-006 FR-11, item 21.
        assert!(matches!(parse_text_frame(r#"{"type":"input","data":"\u001b[?1;2c","auto":true}"#), ClientFrame::Answer { data, asked: None } if data == b"\x1b[?1;2c"));
        assert!(matches!(parse_text_frame(r#"{"type":"input","data":"x","auto":true,"asked":-7}"#), ClientFrame::Answer { asked: Some(-7), .. }));
        assert!(matches!(parse_text_frame(r#"{"type":"input","data":"x","auto":true,"asked":"7"}"#), ClientFrame::Answer { asked: None, .. }));
        // (What is typed answers nothing, whatever the frame says.)
        assert!(matches!(parse_text_frame(r#"{"type":"input","data":"x","asked":7}"#), ClientFrame::Input(_)));
        // Never to other sessions, whatever the frame names.
        assert!(matches!(parse_text_frame(r#"{"type":"input","data":"x","auto":true,"also":["abc"]}"#), ClientFrame::Answer { .. }));
        // Anything else is input, as it was.
        for frame in [r#"{"type":"input","data":"x"}"#, r#"{"type":"input","data":"x","auto":false}"#, r#"{"type":"input","data":"x","auto":"yes"}"#, "x"] {
            assert!(matches!(parse_text_frame(frame), ClientFrame::Input(data) if data == b"x"), "{frame}");
        }
    }

    #[tokio::test]
    async fn a_past_session_has_a_preview_of_its_last_lines() {
        let server = test_server(true, true).await;
        let auth = "Authorization: Bearer t\r\n";
        // The token first; an id that is no past session is 404 — an
        // open tab's too. Only GET is the preview.
        assert_eq!(server.status("GET", "/past-sessions/nope/preview", "", "").await, 401);
        assert_eq!(server.status("GET", "/past-sessions/nope/preview?token=wrong", "", "").await, 401);
        assert_eq!(server.get("/past-sessions/nope/preview").await, (404, String::new()));
        let open = || async {
            let (_, body) = server.post("/api/sessions", "{}").await;
            serde_json::from_str::<Value>(&body).unwrap()["id"].as_str().unwrap().to_string()
        };
        let id = open().await;
        assert_eq!(server.get(&format!("/past-sessions/{id}/preview")).await.0, 404, "an open tab");
        // (A command went into it: BT-003 FR-82.)
        assert_eq!(server.post("/api/exec", &format!(r#"{{"session":"{id}","expected_session":"{id}","expected_name":"shell-1","command":"echo one"}}"#)).await.0, 200);

        let mut output = b"PS> echo one\r\none\r\n\r\n".to_vec();
        for n in 2..=7 {
            output.extend_from_slice(format!("line {n}\r\n").as_bytes());
        }
        output.extend_from_slice(b"<b onclick=\"x()\">\x1b[31m&amp;\x1b[0m</b> \"q\"\r\nPS> ");
        (server.backend.0.lock().unwrap()[0])(PtyEvent::Output(output));
        assert_eq!(server.post(&format!("/sessions/{id}/close"), "").await.0, 200);

        // The exact wire text: six lines, the oldest first, as JSON.
        let (status, body) = server.get(&format!("/past-sessions/{id}/preview")).await;
        assert_eq!(status, 200);
        assert_eq!(body, r#"{"lines":["line 4","line 5","line 6","line 7","<b onclick=\"x()\">&amp;</b> \"q\"","PS>"]}"#);
        // The token in the query string, as the page sends it; and asked
        // again, the same (nothing was opened, nothing has changed).
        assert_eq!(server.status("GET", &format!("/past-sessions/{id}/preview?token=t"), "", "").await, 200);
        assert_eq!(server.get(&format!("/past-sessions/{id}/preview")).await.1, body);
        assert!(server.get("/past-sessions").await.1.contains(&format!(r#""id":"{id}""#)), "still a past session");
        assert_eq!(server.get("/sessions").await.1, "[]", "and not a tab");
        assert_eq!(server.status("POST", &format!("/past-sessions/{id}/preview"), auth, "").await, 404);

        // A session that wrote nothing: no lines. (A command went into
        // it, or it would not be kept: BT-003 FR-82.)
        let quiet = open().await;
        assert_eq!(server.post("/api/exec", &format!(r#"{{"session":"{quiet}","expected_session":"{quiet}","expected_name":"shell-2","command":"true"}}"#)).await.0, 200);
        assert_eq!(server.post(&format!("/sessions/{quiet}/close"), "").await.0, 200);
        assert_eq!(server.get(&format!("/past-sessions/{quiet}/preview")).await, (200, r#"{"lines":[]}"#.to_string()));

        // Deleted: no preview any more.
        assert_eq!(server.status("DELETE", &format!("/past-sessions/{id}"), auth, "").await, 200);
        assert_eq!(server.get(&format!("/past-sessions/{id}/preview")).await.0, 404);
    }

    #[test]
    fn past_session_ids_come_from_the_path() {
        assert_eq!(path_id("/sessions/abc12345/close", "/sessions/", "/close").as_deref(), Some("abc12345"));
        assert_eq!(path_id("/past-sessions/a%20b/reopen", "/past-sessions/", "/reopen").as_deref(), Some("a b"));
        assert_eq!(path_id("/past-sessions/abc", "/past-sessions/", "").as_deref(), Some("abc"));
        assert_eq!(path_id("/past-sessions/abc/preview", "/past-sessions/", "/preview").as_deref(), Some("abc"));
        assert_eq!(path_id("/past-sessions/abc/preview", "/past-sessions/", "/reopen"), None);
        assert_eq!(path_id("/sessions//close", "/sessions/", "/close"), None);
        assert_eq!(path_id("/sessions/a/b/close", "/sessions/", "/close"), None);
        assert_eq!(path_id("/sessions/close", "/sessions/", "/close"), None);
        assert_eq!(path_id("/past-sessions/abc/reopen", "/past-sessions/", ""), None);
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

    /// Issues #240, #241: the gate over HTTP — what was asked for goes
    /// along, the config's path of this server is said, and no token is.
    #[tokio::test]
    async fn the_gate_carries_what_was_asked_for_and_says_where_the_token_is() {
        let server = test_server(false, true).await;
        let (status, head, gate) = server.exchange("GET", "/?session=abc&perf=1&token=s3cret", "", "").await;
        assert_eq!(status, 401);
        assert!(head.to_ascii_lowercase().contains("cache-control: no-store"), "{head}");
        assert!(gate.contains("Access token required."));
        assert!(gate.contains("<form method=\"POST\" action=\"/auth\">"));
        assert!(gate.contains("name=\"next\" value=\"session=abc&amp;perf=1\""), "{gate}");
        assert!(gate.contains("That token did not match."));
        assert!(!gate.contains("s3cret"));
        // The config file of this server, as it is here — and not what
        // it holds (the test config's token is "t": the path has no such word).
        let path = crate::gate::html_text(&server.dir.join("config.toml").display().to_string());
        assert!(gate.contains(&format!("<code class=\"path\">{path}</code>")), "{gate}");
        assert!(!gate.contains("\"t\"") && !gate.contains(">t<"));
        // What was asked for is text in the page, whatever it holds.
        let (_, _, odd) = server.exchange("GET", "/?session=%22%3E%3Cscript%3Ealert(1)%3C/script%3E", "", "").await;
        assert!(!odd.contains("<script>alert"), "{odd}");
    }

    /// Issue #240: let in once with the token, the browser is given a
    /// cookie; with it, its own page is let in — and nobody else's.
    #[tokio::test]
    async fn a_browser_let_in_once_is_let_in_with_its_cookie() {
        let server = test_server(true, true).await;
        let port = 0; // (the test config's)
        let cookie = format!("Cookie: {}={}\r\n", crate::gate::cookie_name(port), crate::gate::cookie_value("t"));
        let own = format!("{cookie}Origin: http://{}\r\n", server.addr);

        // No token: the gate, and no cookie.
        let (status, head, body) = server.exchange("GET", "/?session=abc", "", "").await;
        assert_eq!(status, 401);
        assert!(!head.to_ascii_lowercase().contains("set-cookie"), "{head}");
        assert!(body.contains("name=\"next\" value=\"session=abc\""), "{body}");
        assert!(!body.contains("did not match"));
        // A wrong token in the address: said, and no cookie.
        let (status, head, body) = server.exchange("GET", "/?token=wrong", "", "").await;
        assert_eq!(status, 401);
        assert!(!head.to_ascii_lowercase().contains("set-cookie"));
        assert!(body.contains("That token did not match.") && !body.contains("wrong"));

        // The token in the address: the page, and the cookie — which is
        // not the token, and which the page cannot read.
        let (status, head, _) = server.exchange("GET", "/?token=t", "", "").await;
        assert_eq!(status, 200);
        let set = head.lines().find(|line| line.to_ascii_lowercase().starts_with("set-cookie:")).expect("a cookie").to_string();
        assert!(set.contains(&format!("{}={}", crate::gate::cookie_name(port), crate::gate::cookie_value("t"))), "{set}");
        assert!(set.contains("HttpOnly") && set.contains("SameSite=Lax") && set.contains("Max-Age="), "{set}");
        assert!(head.to_ascii_lowercase().contains("content-security-policy: frame-ancestors 'self'"), "{head}");

        // The gate's form: the right token gives the cookie and the page
        // that was asked for; the token is in no address.
        let form = "Content-Type: application/x-www-form-urlencoded\r\n";
        let (status, head, _) = server.exchange("POST", "/auth", form, "next=session%3Dabc%26perf%3D1%26token%3Dx&token=t").await;
        assert_eq!(status, 303);
        assert!(head.contains("\r\nlocation: /?session=abc&perf=1\r\n") || head.contains("\r\nLocation: /?session=abc&perf=1\r\n"), "{head}");
        assert!(head.to_ascii_lowercase().contains("set-cookie: bt_auth_"), "{head}");
        assert!(head.to_ascii_lowercase().contains("cache-control: no-store"), "{head}");
        // Another one: the gate again, saying so, with what was asked for.
        let (status, head, body) = server.exchange("POST", "/auth", form, "next=session%3Dabc&token=nope").await;
        assert_eq!(status, 401);
        assert!(!head.to_ascii_lowercase().contains("set-cookie"));
        assert!(body.contains("That token did not match.") && body.contains("value=\"session=abc\"") && !body.contains("nope"), "{body}");
        assert_eq!(server.exchange("POST", "/auth", form, "").await.0, 401);

        // With the cookie: the page (a reload, a new tab), its requests.
        assert_eq!(server.status("GET", "/", &cookie, "").await, 200);
        assert_eq!(server.status("GET", "/?session=abc", &format!("{cookie}Sec-Fetch-Site: none\r\nSec-Fetch-Mode: navigate\r\n"), "").await, 200);
        assert_eq!(server.status("GET", "/sessions", &format!("{cookie}Sec-Fetch-Site: same-origin\r\n"), "").await, 200);
        assert_eq!(server.status("PATCH", "/sessions/none", &own, r#"{"name":"x"}"#).await, 404);
        // Not another site's page with this browser's cookie …
        assert_eq!(server.status("GET", "/sessions", &format!("{cookie}Sec-Fetch-Site: cross-site\r\nSec-Fetch-Mode: no-cors\r\n"), "").await, 401);
        assert_eq!(server.status("PATCH", "/sessions/none", &format!("{cookie}Origin: http://evil.example\r\n"), r#"{"name":"x"}"#).await, 401);
        assert_eq!(server.status("DELETE", "/sessions/none", &cookie, "").await, 401);
        // … not the agent API, which is asked with the token as before …
        assert_eq!(server.status("GET", "/api/sessions", &own, "").await, 401);
        assert_eq!(server.status("GET", "/api/sessions", "Authorization: Bearer t\r\n", "").await, 200);
        // … and not the cookie of another token (the config's was changed).
        let old = format!("Cookie: {}={}\r\n", crate::gate::cookie_name(port), crate::gate::cookie_value("before"));
        assert_eq!(server.status("GET", "/", &old, "").await, 401);
        assert_eq!(server.status("GET", "/sessions", &old, "").await, 401);
        // The token is let in from anywhere, as it was.
        assert_eq!(server.status("PATCH", "/sessions/none?token=t", "Origin: http://evil.example\r\n", r#"{"name":"x"}"#).await, 404);
    }

    #[test]
    fn the_embedded_page_is_the_repo_page() {
        let on_disk = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../src/ui.html")).unwrap();
        assert_eq!(UiSource::Embedded.load().unwrap(), on_disk);
        assert_eq!(UiSource::default_for_build().load().unwrap(), on_disk);
    }
}
