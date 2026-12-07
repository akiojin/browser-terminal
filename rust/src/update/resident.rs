//! The resident host's side of "apply an update" (BT-002 FR-11, FR-14,
//! FR-15; BT-004): what the local endpoint does. The command line and the
//! page ask; everything is decided and done here, in the host.
//!
//! `apply` is asked twice. The first time it finds and stages the new
//! version and answers with what there is to confirm — the sessions that
//! would end, as a ticket. The second time it is given the ticket back;
//! if the sessions are still those, they are saved and ended, and the
//! host is told to hand over.

use std::path::PathBuf;
use std::sync::Mutex;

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
    pub handover: mpsc::Sender<HandoverRequest>,
    /// One apply at a time.
    busy: tokio::sync::Mutex<()>,
    /// What the last apply staged, for the call that brings the ticket.
    staged: Mutex<Option<(Offer, Staged)>>,
    /// The channel chosen while running (the tray's "Developer mode"), in
    /// place of the one the config had at the start.
    channel: Mutex<Option<Channel>>,
}

/// Every launcher shipped so far is compatibility level 1.
pub const LAUNCHER_COMPAT: u64 = 1;

impl UpdateHost {
    pub fn new(install: PathBuf, slot: Slot, is_host: bool, launcher_compat: Option<u64>, handover: mpsc::Sender<HandoverRequest>) -> UpdateHost {
        UpdateHost { install, slot, is_host, launcher_compat, handover, busy: tokio::sync::Mutex::new(()), staged: Mutex::new(None), channel: Mutex::new(None) }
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
        "sessions": ticket.sessions.iter().map(|s| json!({ "id": s.id, "name": s.name, "alive": s.alive, "cwd_tracked": s.cwd_tracked })).collect::<Vec<_>>(),
        "lines": ticket.confirmation(),
    })
}

/// `GET /update/status`.
pub async fn status(host: Option<&UpdateHost>) -> Value {
    let Some(host) = host else {
        return json!({ "version": build::version(), "installed": false });
    };
    let install = host.install.clone();
    let latest = tokio::task::spawn_blocking(move || {
        let journal = Journal::open(&install, &stamp()).ok()?;
        let run = journal.latest()?;
        let headline = run.headline(now_ms());
        Some(json!({ "run_id": run.run_id, "from": run.from_version, "to": run.to_version, "headline": headline.text, "level": format!("{:?}", headline.level) }))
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

/// `POST /update/apply`. The body: `{}` to begin; then
/// `{"version": …, "ticket": …}` — and `"accept_store_format": true` where
/// the answer said `fallback_stops` — to go on.
pub async fn apply(host: &UpdateHost, cfg: &Config, coordinator: &Coordinator, body: &Value) -> (u16, Value) {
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

    // What was staged for this version by the call before, if it is still
    // there, untouched; otherwise: check, and stage.
    let kept = host.staged.lock().unwrap().clone().filter(|(offer, _)| wanted == Some(offer.version.to_string().as_str()));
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
    // Going on needs the ticket, the version it was for — and, where the
    // way back to the previous version ends, the consent to exactly that.
    let consent = !offer.fallback_stops || body.get("accept_store_format") == Some(&Value::Bool(true));
    let Some(token) = ticket.filter(|_| consent && wanted == Some(version.as_str())) else {
        return confirm(&current, false);
    };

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
        return (500, json!({ "state": "error", "error": "the update record could not be written; nothing was changed" }));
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

    match coordinator.update_proceed(token).await {
        HandoverStep::Reconfirm(fresh) => {
            let _ = close_run(UpdateOutcome::Skipped, "the sessions changed while the confirmation was shown").await;
            confirm(&fresh, true)
        }
        HandoverStep::AlreadyUnderWay => {
            let _ = close_run(UpdateOutcome::Skipped, "another update was already under way").await;
            (409, json!({ "state": "busy", "error": BUSY }))
        }
        HandoverStep::FinalSaveFailed => {
            let _ = close_run(UpdateOutcome::Failed, FINAL_SAVE_FAILED).await;
            (200, json!({ "state": "failed", "version": version, "error": FINAL_SAVE_FAILED }))
        }
        HandoverStep::Saved => {
            *host.staged.lock().unwrap() = None;
            let request = HandoverRequest { staged, run_id: run_id.clone(), to_version: version.clone() };
            if host.handover.send(request).await.is_err() {
                coordinator.update_resume().await;
                let _ = close_run(UpdateOutcome::Failed, "the host is stopping").await;
                return (503, json!({ "state": "error", "error": "the server is stopping" }));
            }
            (202, json!({ "state": "handing_over", "version": version, "run_id": run_id }))
        }
    }
}
