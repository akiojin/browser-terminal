//! The resident host's side of "apply an update" (BT-002 FR-11, FR-14,
//! FR-15; BT-004): what the local endpoint does. The command line and the
//! page ask; everything is decided and done here, in the host.
//!
//! Open tabs are no reason not to apply (Issue #129; BT-004 version 2).
//! `apply` finds and stages the new version, and then, by what it is
//! asked for:
//!
//! * `"mode": "apply"` — the ordinary way. If something runs in a session
//!   the update is announced first: every page is told, and for the
//!   length of the notice it can be cancelled. Then — or at once, if
//!   nothing runs — the sessions are saved, their shells end, and the
//!   host is told to hand over. The tabs come back as open tabs.
//! * `"mode": "now"` — at once, without the notice.
//! * no mode — the confirmation, for whoever wants one: the answer is
//!   what there is to confirm, as a ticket; given the ticket back, the
//!   update is applied if the sessions are still those it lists.
//!
//! Whichever way: the release is verified when it is staged, the final
//! save comes before any shell ends, and the new version is tried,
//! confirmed and — if it fails — gone back from as ever.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bt_install::selection::Slot;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use super::check::{self, Checked};
use super::journal::{Journal, Phase, Run, ServiceOutcome, UpdateOutcome};
use super::manifest::{Channel, Installed, Offer, STORE_FORMAT};
use super::stage::{self, still_matches, Staged};
use super::version::Version;
use super::{build, now_ms};
use crate::config::Config;
use crate::coordinator::{Coordinator, HandoverStep};
use crate::guard::{Ticket, Token, FINAL_SAVE_FAILED};

/// What the host is asked to do once the sessions are saved and ended.
#[derive(Debug, Clone)]
pub struct HandoverRequest {
    pub staged: Staged,
    pub run_id: String,
    pub to_version: String,
}

/// Why the host is asked to leave.
#[derive(Debug, Clone)]
pub enum Handover {
    Update(HandoverRequest),
    /// To another process of the same version ([`super::restart`]).
    Restart,
}

/// The update endpoints' view of the host.
pub struct UpdateHost {
    pub install: PathBuf,
    pub slot: Slot,
    /// This process holds the install's host lock. One that does not
    /// (another instance of the same install is the host) applies nothing.
    pub is_host: bool,
    /// The compatibility level of the launcher this product was started
    /// through, if it was.
    pub launcher_compat: Option<u64>,
    pub handover: mpsc::Sender<Handover>,
    /// Why the last explicit restart did not happen.
    pub restart_failed: Mutex<Option<String>>,
    /// One apply at a time.
    busy: tokio::sync::Mutex<()>,
    /// What the last apply staged, for the call that brings the ticket.
    staged: Mutex<Option<(Offer, Staged)>>,
    /// The channel chosen while running (the tray's "Developer mode"), in
    /// place of the one the config had at the start.
    channel: Mutex<Option<Channel>>,
    /// The update that is announced and not applied yet.
    announced: Mutex<Option<Announced>>,
    /// What [`UpdateHost::notice`] hands out.
    notice: tokio::sync::watch::Sender<Option<Notice>>,
    /// The server stops and its sessions go on: nothing is applied to them.
    stopping: std::sync::atomic::AtomicBool,
}

/// An update that is announced: applied when the notice is over, unless
/// it is cancelled first.
#[derive(Debug, Clone)]
struct Announced {
    /// Which announcement this is: one that was cancelled and one made
    /// after it are not the same.
    serial: u64,
    version: String,
    due: Instant,
    /// Some program ends with it (BT-004 FR-28).
    ends: bool,
}

/// What is announced, for whoever shows it (the tray).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub version: String,
    /// The length of the notice, in seconds.
    pub seconds: u64,
}

/// How long an update is announced before it is applied (BT-004 FR-23).
pub const NOTICE: Duration = Duration::from_secs(30);

/// Debug builds: `BT_DEBUG_UPDATE_NOTICE_MS` is the length of the notice.
fn notice_length() -> Duration {
    let debug = if cfg!(debug_assertions) { std::env::var("BT_DEBUG_UPDATE_NOTICE_MS").ok().and_then(|ms| ms.parse().ok()) } else { None };
    debug.map(Duration::from_millis).unwrap_or(NOTICE)
}

/// The message every page gets while an update is announced, and the one
/// that takes it back. `ends`: whether running programs end with it.
fn notice_msg(version: &str, seconds: u64, ends: bool) -> String {
    json!({ "type": "update-notice", "version": version, "seconds": seconds, "ends": ends }).to_string()
}
pub const NOTICE_OVER_MSG: &str = r#"{"type":"update-cancelled"}"#;

const STOPPING: &str = "the server is stopping";

/// Every launcher shipped so far is compatibility level 1.
pub const LAUNCHER_COMPAT: u64 = 1;

impl UpdateHost {
    pub fn new(install: PathBuf, slot: Slot, is_host: bool, launcher_compat: Option<u64>, handover: mpsc::Sender<Handover>) -> UpdateHost {
        UpdateHost {
            install,
            slot,
            is_host,
            launcher_compat,
            handover,
            restart_failed: Mutex::new(None),
            busy: tokio::sync::Mutex::new(()),
            staged: Mutex::new(None),
            channel: Mutex::new(None),
            announced: Mutex::new(None),
            notice: tokio::sync::watch::channel(None).0,
            stopping: Default::default(),
        }
    }

    fn stops(&self) -> bool {
        self.stopping.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The server is about to stop, and its sessions go on (BT-005 FR-19):
    /// what is announced is taken back, and what is being prepared is not
    /// applied. `false`: it does not stop after all.
    pub fn stopping(&self, coordinator: &Coordinator, stops: bool) {
        self.stopping.store(stops, std::sync::atomic::Ordering::SeqCst);
        if let Some(version) = stops.then(|| self.withdraw(coordinator)).flatten() {
            crate::log_info!("update: v{version} was announced and is not applied: the server stops");
        }
    }

    /// For a restart: nobody applies an update, or has announced one.
    pub(super) fn alone(&self, coordinator: &Coordinator) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        let one = self.busy.try_lock().ok()?;
        (!coordinator.updating() && self.announced.lock().unwrap().is_none()).then_some(one)
    }

    /// The update that is announced, as it changes.
    pub fn notice(&self) -> tokio::sync::watch::Receiver<Option<Notice>> {
        self.notice.subscribe()
    }

    /// Say that `version` is applied after `length`. Which announcement it is;
    /// `None`: the server stops, and nothing is announced.
    fn announce(&self, coordinator: &Coordinator, version: &str, length: Duration, ends: bool) -> Option<u64> {
        static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let serial = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let seconds = length.as_secs_f64().ceil() as u64;
        // (All of it before whoever takes it back can.)
        let mut announced = self.announced.lock().unwrap();
        if self.stops() {
            return None;
        }
        *announced = Some(Announced { serial, version: version.to_string(), due: Instant::now() + length, ends });
        self.notice.send_replace(Some(Notice { version: version.to_string(), seconds }));
        coordinator.tell_pages(notice_msg(version, seconds, ends));
        Some(serial)
    }

    /// Take the announcement back, if there is one. Returns its version.
    fn withdraw(&self, coordinator: &Coordinator) -> Option<String> {
        let announced = self.announced.lock().unwrap().take()?;
        self.notice.send_replace(None);
        coordinator.tell_pages(NOTICE_OVER_MSG.to_string());
        Some(announced.version)
    }

    /// From now on, ask this channel.
    pub fn set_channel(&self, channel: Channel) {
        *self.channel.lock().unwrap() = Some(channel);
    }

    fn installed(&self, cfg: &Config) -> Result<Installed<'static>, String> {
        let version = Version::parse(build::version()).ok_or_else(|| format!("this build's version {:?} is not a release version", build::version()))?;
        Ok(Installed {
            version,
            channel: self.channel.lock().unwrap().unwrap_or_else(|| build::channel(cfg.update_channel.as_deref())),
            target: build::TARGET,
            launcher_compat: self.launcher_compat,
            store_format: STORE_FORMAT,
        })
    }
}

fn stamp() -> String {
    now_ms().to_string()
}

/// A ticket as the endpoint shows it.
pub fn ticket_json(ticket: &Ticket) -> Value {
    json!({
        "token": ticket.token(),
        "persist": ticket.persist,
        "needs_confirmation": ticket.needs_confirmation(),
        "sessions": ticket.sessions.iter().map(|s| json!({ "id": s.id, "name": s.name, "alive": s.alive, "cwd_tracked": s.cwd_tracked, "busy": s.busy })).collect::<Vec<_>>(),
        "lines": ticket.confirmation(),
    })
}

/// `GET /update/status`.
pub async fn status(host: Option<&UpdateHost>) -> Value {
    let Some(host) = host else {
        return json!({ "version": build::version(), "installed": false, "reason": crate::install::why_this_is_not_installed() });
    };
    let install = host.install.clone();
    let latest = tokio::task::spawn_blocking(move || {
        let journal = Journal::open(&install, &stamp()).ok()?;
        let run = journal.latest()?;
        let headline = run.headline(now_ms());
        Some(json!({ "run_id": run.run_id, "from": run.from_version, "to": run.to_version, "phase": run.phase, "headline": headline.text, "level": format!("{:?}", headline.level) }))
    })
    .await
    .ok()
    .flatten();
    json!({ "version": build::version(), "installed": true, "slot": host.slot.name(), "host": host.is_host, "latest": latest })
}

async fn checked(host: &UpdateHost, cfg: &Config) -> Result<Checked, String> {
    let installed = host.installed(cfg)?;
    tokio::task::spawn_blocking(move || check::check(&build::fetcher(), &build::api_base(), &installed, &build::trusted_keys()))
        .await
        .map_err(|e| e.to_string())?
}

fn checked_json(checked: &Checked) -> Value {
    match checked {
        Checked::NothingPublished => json!({ "state": "up_to_date", "version": build::version() }),
        Checked::UpToDate { offered } => json!({ "state": "up_to_date", "version": build::version(), "offered": offered.to_string() }),
        Checked::Available { offer, .. } => json!({ "state": "available", "version": offer.version.to_string(), "fallback_stops": offer.fallback_stops }),
        Checked::Refused { version, why } => json!({ "state": "refused", "version": version.to_string(), "error": why.to_string() }),
    }
}

/// `POST /update/check`: what the channel offers. Changes nothing.
pub async fn check(host: &UpdateHost, cfg: &Config) -> (u16, Value) {
    match checked(host, cfg).await {
        Ok(checked) => (200, checked_json(&checked)),
        Err(why) => (502, json!({ "state": "error", "error": why })),
    }
}

const BUSY: &str = "an update is already being applied";

/// How `apply` is asked to go on.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Mode {
    /// Say what there is to confirm — or, with the ticket, go on if the
    /// sessions are still those.
    Confirm(Option<Token>),
    /// Apply; announce it first if something runs in a session.
    Apply,
    /// Apply at once.
    Now,
}

/// `POST /update/apply`. The body: `{"mode": "apply"}` or
/// `{"mode": "now"}` — with `"own_session"`, the session the request is
/// made from, if it is made from one —, or `{}` for what there is to
/// confirm and then `{"version": …, "ticket": …}` to go on with exactly
/// that. `"accept_store_format": true` where the answer said
/// `fallback_stops` — on the normal ways. `"mode": "now"` is the forced
/// way: asking for it is the consent (BT-002 FR-15, version 3), and the
/// answer says so (`"fallback_stops": true`, `"store_format_consent":
/// "implied"`).
pub async fn apply(host: &Arc<UpdateHost>, cfg: &Config, coordinator: &Coordinator, body: &Value) -> (u16, Value) {
    if !host.is_host {
        return (409, json!({ "state": "error", "error": "another running instance of this install is its host; ask that one" }));
    }
    let Ok(_one) = host.busy.try_lock() else {
        return (409, json!({ "state": "busy", "error": BUSY }));
    };
    if coordinator.updating() {
        return (409, json!({ "state": "busy", "error": BUSY }));
    }
    let wanted = body.get("version").and_then(Value::as_str);
    let ticket = match body.get("ticket") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => match Token::parse(text) {
            Some(token) => Some(token),
            None => return (400, json!({ "state": "error", "error": "that is not a ticket" })),
        },
        Some(_) => return (400, json!({ "state": "error", "error": "that is not a ticket" })),
    };
    let mode = match body.get("mode") {
        None | Some(Value::Null) => Mode::Confirm(ticket),
        Some(Value::String(mode)) if mode == "apply" && ticket.is_none() => Mode::Apply,
        Some(Value::String(mode)) if mode == "now" && ticket.is_none() => Mode::Now,
        Some(_) => return (400, json!({ "state": "error", "error": "the mode is \"apply\" or \"now\", and neither takes a ticket" })),
    };
    let own_session = body.get("own_session").and_then(Value::as_str);

    // What was staged by a call before, if it is still there, untouched —
    // for the version named, or, where the mode names none, whatever is
    // announced; otherwise: check, and stage.
    let announced = host.announced.lock().unwrap().clone();
    let kept = host.staged.lock().unwrap().clone().filter(|(offer, _)| {
        let version = offer.version.to_string();
        wanted == Some(version.as_str()) || (wanted.is_none() && announced.as_ref().is_some_and(|a| a.version == version))
    });
    let kept = match kept {
        Some((offer, staged)) => {
            let (path, size, sha256) = (staged.path.clone(), staged.size, staged.sha256.clone());
            let intact = tokio::task::spawn_blocking(move || still_matches(&path, size, &sha256).unwrap_or(false)).await.unwrap_or(false);
            intact.then_some((offer, staged))
        }
        None => None,
    };
    let (offer, staged) = match kept {
        Some(kept) => kept,
        None => {
            // What was announced is not what is applied any more.
            host.withdraw(coordinator);
            let (offer, url) = match checked(host, cfg).await {
                Ok(Checked::Available { offer, url }) => (offer, url),
                Ok(other) => return (200, checked_json(&other)),
                Err(why) => return (502, json!({ "state": "error", "error": why })),
            };
            let (install, artifact) = (host.install.clone(), offer.artifact.clone());
            let staged = tokio::task::spawn_blocking(move || stage::stage(&install, &artifact, &url, &build::fetcher(), &|_| true)).await;
            match staged {
                Ok(Ok(staged)) => {
                    *host.staged.lock().unwrap() = Some((offer.clone(), staged.clone()));
                    (offer, staged)
                }
                Ok(Err(why)) => return (200, json!({ "state": "failed", "version": offer.version.to_string(), "error": format!("not staged: {why}") })),
                Err(e) => return (500, json!({ "state": "error", "error": e.to_string() })),
            }
        }
    };
    let version = offer.version.to_string();
    let confirm = |ticket: &Ticket, changed: bool| {
        (200, json!({ "state": "confirm", "version": version, "fallback_stops": offer.fallback_stops, "changed": changed, "ticket": ticket_json(ticket) }))
    };
    let Some(current) = coordinator.update_ticket().await else {
        return (503, json!({ "state": "error", "error": "the server is stopping" }));
    };
    // Where the way back to the previous version ends, going on needs the
    // consent to exactly that (BT-002 FR-15): it is not about the
    // sessions. On the normal ways it is asked for. The forced way — "at
    // once" — is that consent (version 3, 2026-12-09): it goes on, and
    // says what was not asked.
    let consent = !offer.fallback_stops || body.get("accept_store_format") == Some(&Value::Bool(true));
    let implied = matches!(mode, Mode::Now) && !consent;
    let token = match mode {
        Mode::Confirm(token) => match token.filter(|_| consent && wanted == Some(version.as_str())) {
            Some(token) => Some(token),
            None => return confirm(&current, false),
        },
        Mode::Apply if !consent => {
            return (200, json!({ "state": "needs_consent", "version": version, "fallback_stops": true }));
        }
        Mode::Now => None,
        Mode::Apply => {
            let busy: Vec<Value> = current.busy(own_session).iter().map(|s| json!({ "id": s.id, "name": s.name })).collect();
            let announced = host.announced.lock().unwrap().clone().filter(|a| a.version == version);
            if let Some(announced) = announced {
                // Announced already: asked again, it is still that notice.
                let left = announced.due.saturating_duration_since(Instant::now()).as_secs_f64().ceil() as u64;
                return (200, json!({ "state": "announced", "version": version, "seconds": left, "busy": busy, "ends": announced.ends, "already": true }));
            }
            if !busy.is_empty() {
                let ends = current.alive().any(|s| !s.kept);
                let length = notice_length();
                let seconds = length.as_secs_f64().ceil() as u64;
                let Some(serial) = host.announce(coordinator, &version, length, ends) else {
                    return (503, json!({ "state": "error", "error": STOPPING }));
                };
                tokio::spawn(apply_when_due(host.clone(), coordinator.clone(), serial));
                return (200, json!({ "state": "announced", "version": version, "seconds": seconds, "busy": busy, "ends": ends }));
            }
            None
        }
    };
    // Applied now: an announcement is over. (The pages are told that the
    // update is under way by the handover itself.)
    if host.announced.lock().unwrap().take().is_some() {
        host.notice.send_replace(None);
    }
    let (code, mut answer) = go(host, coordinator, &version, staged, token).await.unwrap_or_else(|fresh| confirm(&fresh, true));
    if implied && code == 202 {
        crate::log_warn!("{}", implied_consent_line(&version));
        if let Some(fields) = answer.as_object_mut() {
            fields.insert("fallback_stops".into(), Value::Bool(true));
            fields.insert("store_format_consent".into(), Value::String("implied".into()));
        }
    }
    (code, answer)
}

/// What the product prints when an update that raises the store's format
/// is applied on the forced way.
fn implied_consent_line(version: &str) -> String {
    format!("update: v{version} raises the store's format: the version before cannot read the sessions any more. Applied at once, as asked: the consent was not asked for")
}

/// The end of a notice: apply what was announced, if it still is.
async fn apply_when_due(host: Arc<UpdateHost>, coordinator: Coordinator, serial: u64) {
    let still = |host: &UpdateHost| host.announced.lock().unwrap().clone().filter(|a| a.serial == serial);
    loop {
        let Some(announced) = still(&host) else { return };
        let left = announced.due.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        // Said again every few seconds: a page that attached meanwhile
        // hears of it too.
        tokio::time::sleep(left.min(Duration::from_secs(5))).await;
        if let Some(announced) = still(&host) {
            let left = announced.due.saturating_duration_since(Instant::now());
            if !left.is_zero() {
                coordinator.tell_pages(notice_msg(&announced.version, left.as_secs_f64().ceil() as u64, announced.ends));
            }
        }
    }
    // One apply at a time: a request that is being answered goes first.
    let _one = host.busy.lock().await;
    let Some(announced) = still(&host) else { return };
    *host.announced.lock().unwrap() = None;
    host.notice.send_replace(None);
    let staged = host.staged.lock().unwrap().clone().filter(|(offer, _)| offer.version.to_string() == announced.version);
    let staged = match staged {
        Some((_, staged)) => {
            let (path, size, sha256) = (staged.path.clone(), staged.size, staged.sha256.clone());
            let intact = tokio::task::spawn_blocking(move || still_matches(&path, size, &sha256).unwrap_or(false)).await.unwrap_or(false);
            intact.then_some(staged)
        }
        None => None,
    };
    let applied = match staged {
        Some(staged) if !coordinator.updating() => go(&host, &coordinator, &announced.version, staged, None).await.ok(),
        _ => None,
    };
    if !applied.is_some_and(|(code, _)| code == 202) {
        // Not applied after all (it is on record why): the notice is over.
        crate::log_warn!("update: v{} was announced and is not applied", announced.version);
        coordinator.tell_pages(NOTICE_OVER_MSG.to_string());
    }
}

/// `POST /update/cancel`: take back the update that is announced.
pub async fn cancel(host: &UpdateHost, coordinator: &Coordinator) -> (u16, Value) {
    // An apply that is being answered — the end of the notice among them
    // — is not cancelled any more.
    let Ok(_one) = host.busy.try_lock() else {
        return (409, json!({ "state": "busy", "error": BUSY }));
    };
    if coordinator.updating() {
        return (409, json!({ "state": "busy", "error": BUSY }));
    }
    match host.withdraw(coordinator) {
        Some(version) => (200, json!({ "state": "cancelled", "version": version })),
        None => (200, json!({ "state": "nothing_announced" })),
    }
}

/// Save the sessions, end their shells, and tell the host to hand over.
/// `token`: go on only if the sessions are still the ones of that ticket
/// (`Err`: they are not — the ticket for what there is now).
async fn go(host: &UpdateHost, coordinator: &Coordinator, version: &str, staged: Staged, token: Option<Token>) -> Result<(u16, Value), Ticket> {
    let version = version.to_string();
    // The run goes on record before anything is ended (FR-39).
    let run_id = uuid::Uuid::new_v4().simple().to_string();
    let recorded = {
        let (install, run_id, slot, version) = (host.install.clone(), run_id.clone(), staged.slot, version.clone());
        tokio::task::spawn_blocking(move || {
            let mut journal = Journal::open(&install, &stamp())?;
            let mut run = Run::new(run_id, build::version(), &version, now_ms());
            run.candidate_slot = Some(slot.name().to_string());
            run.phase = Phase::Quiescing;
            journal.record(run)
        })
        .await
    };
    if !matches!(recorded, Ok(Ok(()))) {
        return Ok((500, json!({ "state": "error", "error": "the update record could not be written; nothing was changed" })));
    }
    let close_run = |outcome: UpdateOutcome, detail: &'static str| {
        let (install, run_id) = (host.install.clone(), run_id.clone());
        tokio::task::spawn_blocking(move || {
            if let Ok(mut journal) = Journal::open(&install, &stamp()) {
                let _ = journal.update(&run_id, now_ms(), |run| {
                    run.phase = Phase::Closed;
                    run.update_outcome = outcome;
                    run.service_outcome = ServiceOutcome::Running;
                    run.detail = Some(detail.to_string());
                });
            }
        })
    };

    // (Nothing is waited for between this and the question: one that comes
    // after the stop is refused there.)
    if host.stops() {
        let _ = close_run(UpdateOutcome::Skipped, "the server was stopped").await;
        return Ok((503, json!({ "state": "error", "error": STOPPING })));
    }
    match coordinator.update_proceed(token).await {
        HandoverStep::Reconfirm(fresh) => {
            let _ = close_run(UpdateOutcome::Skipped, "the sessions changed while the confirmation was shown").await;
            Err(fresh)
        }
        HandoverStep::AlreadyUnderWay => {
            let _ = close_run(UpdateOutcome::Skipped, "another update was already under way").await;
            Ok((409, json!({ "state": "busy", "error": BUSY })))
        }
        HandoverStep::FinalSaveFailed => {
            let _ = close_run(UpdateOutcome::Failed, FINAL_SAVE_FAILED).await;
            Ok((200, json!({ "state": "failed", "version": version, "error": FINAL_SAVE_FAILED })))
        }
        HandoverStep::Saved => {
            if cfg!(debug_assertions) && std::env::var_os("BT_DEBUG_UPDATE_PAUSE_SAVED").is_some() {
                crate::log_info!("update: paused after final save and shell shutdown");
                tokio::time::sleep(Duration::from_secs(6)).await;
            }
            *host.staged.lock().unwrap() = None;
            let request = HandoverRequest { staged, run_id: run_id.clone(), to_version: version.clone() };
            if host.handover.send(Handover::Update(request)).await.is_err() {
                coordinator.update_resume().await;
                let _ = close_run(UpdateOutcome::Failed, "the host is stopping").await;
                return Ok((503, json!({ "state": "error", "error": "the server is stopping" })));
            }
            Ok((202, json!({ "state": "handing_over", "version": version, "run_id": run_id })))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinator::CoreConfig;
    use bt_install::selection::Selection;

    fn coordinator(home: &std::path::Path) -> Coordinator {
        let cfg = CoreConfig {
            shell: crate::pty::shell_command(None),
            scrollback_cap: 1000,
            machine: String::new(),
            home: home.to_path_buf(),
            store: None,
            audit: None,
            profiles: vec![],
            profiles_path: None,
        };
        Coordinator::start(cfg, crate::pty::native_backend())
    }

    /// BT-005 FR-19 (Issue #400): the server stops and its sessions go on.
    /// What was announced is taken back, and what was on its way ends nothing.
    #[tokio::test]
    async fn nothing_is_applied_once_the_server_stops() {
        let dir = std::env::temp_dir().join(format!("bt-resident-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (handover, mut asked) = mpsc::channel(1);
        let host = UpdateHost::new(dir.clone(), Slot::A, true, None, handover);
        let coordinator = coordinator(&dir);
        let mut notice = host.notice();
        assert!(host.announce(&coordinator, "9.9.9", NOTICE, true).is_some());
        assert_eq!(notice.borrow_and_update().as_ref().unwrap().seconds, 30);
        host.stopping(&coordinator, true);
        // (One that was being prepared at the stop.)
        assert_eq!(host.announce(&coordinator, "9.9.9", NOTICE, true), None);
        assert!(host.announced.lock().unwrap().is_none());
        assert_eq!(*notice.borrow_and_update(), None);
        let staged = || Staged { slot: Slot::B, path: dir.join("new"), size: 1, sha256: String::new(), selection: Selection::new(Slot::A, None).unwrap() };
        let (code, answer) = go(&host, &coordinator, "9.9.9", staged(), None).await.ok().unwrap();
        assert_eq!((code, &answer["error"]), (503, &json!(STOPPING)));
        assert!(!coordinator.updating() && asked.try_recv().is_err());

        // It does not stop after all: an update is applied as before.
        host.stopping(&coordinator, false);
        let (code, _) = go(&host, &coordinator, "9.9.9", staged(), None).await.ok().unwrap();
        assert_eq!(code, 202);
        assert!(asked.try_recv().is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
