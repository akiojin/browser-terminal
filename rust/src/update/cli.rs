//! `browser-terminal update …` — the command line asks, the running
//! product does (BT-002 FR-11, FR-12; BT-004 FR-17 – FR-19).
//!
//! * `update status` — what runs, and how the last update went.
//! * `update check` — what the channel offers.
//! * `update apply` — find, stage and apply the new version. Open tabs
//!   are no reason not to (Issue #129): they come back as open tabs. If
//!   something runs in a session, the update is announced first and
//!   applied when the notice is over — `update cancel` stops it.
//! * `update apply --now` — the same, at once: no notice.
//! * `update cancel` — take back an update that is announced.
//! * `update apply --confirm` — for whoever wants to confirm first: find
//!   and stage, list the sessions with a ticket, and end with exit code
//!   [`EXIT_CONFIRM`]; nothing was ended. `update apply --end-sessions
//!   <ticket>` then goes on if the sessions are still the ones listed.
//! * `--accept-store-format` — the consent an update needs after which the
//!   previous version cannot read the sessions any more. `--now` does not
//!   need it: asking for the update at once is that consent, and what was
//!   not asked is said (BT-002 FR-15, version 3).
//! * `--config <path>` — the config of the product to ask.
//!
//! With no product running, `apply` stages the new version and stops
//! there: nothing is started, nothing is selected.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{json, Value};

use super::check::{self, Checked};
use super::manifest::{Installed, STORE_FORMAT};
use super::version::Version;
use super::{build, local, stage};
use crate::config::{self, Config};

#[cfg(any(windows, target_os = "macos"))]
mod kept;

/// `update apply --confirm`: the sessions are listed with a ticket, and
/// nothing was ended. Also: the update needs a consent that was not given.
pub const EXIT_CONFIRM: i32 = 3;
/// The update was not applied.
pub const EXIT_FAILED: i32 = 1;
pub const EXIT_USAGE: i32 = 2;

const NO_WAY_BACK: &str = "After this update the previous version cannot read the sessions any more: there is no way back with the sessions intact.";

#[derive(Debug, PartialEq, Eq)]
enum Verb {
    Status,
    Check,
    Apply,
    Cancel,
    Rollback,
}

#[derive(Debug, PartialEq, Eq)]
struct Command {
    verb: Verb,
    config: Option<PathBuf>,
    ticket: Option<String>,
    accept_store_format: bool,
    /// `--now`: without the notice.
    now: bool,
    /// `--confirm`: list the sessions with a ticket, apply nothing.
    confirm: bool,
}

/// `--force` is not a word here: nothing is forced past the verification
/// of the release or the final save. What applies at once is `--now`.
const NO_FORCE: &str = "there is no --force: `update apply --now` applies at once, without the notice";

fn parse(args: &[String]) -> Result<Command, String> {
    let mut it = args.iter();
    let verb = match it.next().map(String::as_str) {
        Some("status") => Verb::Status,
        Some("check") => Verb::Check,
        Some("apply") => Verb::Apply,
        Some("cancel") => Verb::Cancel,
        Some("rollback") => Verb::Rollback,
        Some(other) => return Err(format!("unknown update command: {other}")),
        None => return Err("update needs a command: status, check, apply, cancel or rollback".to_string()),
    };
    let mut command = Command { verb, config: None, ticket: None, accept_store_format: false, now: false, confirm: false };
    while let Some(flag) = it.next() {
        let mut value = || it.next().cloned().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--config" => command.config = Some(value()?.into()),
            "--end-sessions" if command.verb == Verb::Apply => command.ticket = Some(value()?),
            "--accept-store-format" if command.verb == Verb::Apply => command.accept_store_format = true,
            "--now" if command.verb == Verb::Apply => command.now = true,
            "--confirm" if command.verb == Verb::Apply => command.confirm = true,
            "--force" | "-f" => return Err(NO_FORCE.to_string()),
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    // A ticket is a confirmation; `--now` asks for none.
    if command.now && (command.confirm || command.ticket.is_some()) {
        return Err("--now applies at once; it goes with neither --confirm nor --end-sessions".to_string());
    }
    Ok(command)
}

fn text(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
}

fn is_true(value: &Value, key: &str) -> bool {
    value.get(key) == Some(&Value::Bool(true))
}

/// What an answer of the host means for the command line: the lines to
/// print and the exit code. `own_session`: the session this command runs
/// in, if it runs inside one (FR-19).
fn report(verb: &Verb, status: u16, answer: &Value, own_session: Option<&str>) -> (Vec<String>, i32) {
    let state = text(answer, "state");
    let version = text(answer, "version");
    let error = text(answer, "error");
    match (verb, state.as_str()) {
        (Verb::Status, _) => {
            let mut lines = vec![format!("browser-terminal v{version}")];
            if !is_true(answer, "installed") {
                // (An older product gives no reason.)
                let reason = text(answer, "reason");
                lines.push(if reason.is_empty() { "not an installed copy: updates do not apply".to_string() } else { reason });
            }
            if let Some(latest) = answer.get("latest").filter(|l| l.is_object()) {
                lines.push(format!("last update ({} -> {}): {}", text(latest, "from"), text(latest, "to"), text(latest, "headline")));
            }
            (lines, 0)
        }
        (_, "up_to_date") => (vec![format!("v{version} is up to date")], 0),
        (_, "available") => (vec![format!("v{version} is available")], 0),
        (_, "refused") => (vec![format!("v{version} is not applied: {error}")], EXIT_FAILED),
        (_, "handing_over") => {
            let mut lines = vec![format!("updating to v{version}: the sessions are saved and the new version is taking over; the open tabs come back as open tabs")];
            // The forced way where the store's format goes up (BT-002
            // FR-15, version 3): not asked, and said.
            if is_true(answer, "fallback_stops") && text(answer, "store_format_consent") == "implied" {
                lines.push(NO_WAY_BACK.to_string());
                lines.push("It is applied at once, as asked (--now): --accept-store-format was not asked for.".to_string());
            }
            (lines, 0)
        }
        (_, "announced") => {
            let seconds = answer.get("seconds").and_then(Value::as_u64).unwrap_or_default();
            let busy: Vec<&Value> = answer.get("busy").and_then(Value::as_array).into_iter().flatten().collect();
            let mut lines = vec![if is_true(answer, "already") {
                format!("v{version} is announced already: it is applied in {seconds} seconds.")
            } else {
                format!("v{version} is staged, and announced to the open pages: it is applied in {seconds} seconds.")
            }];
            if !busy.is_empty() {
                let (n, sessions) = (busy.len(), if busy.len() == 1 { "session" } else { "sessions" });
                let then = match answer.get("ends") {
                    Some(Value::Bool(false)) => "it runs on over the update. The pages connect again by themselves:",
                    _ => "it ends with the update. Every open tab comes back as an open tab, with a fresh shell:",
                };
                lines.push(format!("Something runs in {n} {sessions}; {then}"));
                lines.extend(busy.iter().map(|session| format!("  {}  {}", text(session, "id"), text(session, "name"))));
            }
            lines.push("To stop it:        browser-terminal update cancel".to_string());
            lines.push("To apply at once:  browser-terminal update apply --now".to_string());
            (lines, 0)
        }
        (_, "cancelled") => (vec![format!("the update to v{version} is cancelled; nothing was ended (v{version} stays staged)")], 0),
        (_, "nothing_announced") => (vec!["no update is announced: there is nothing to cancel".to_string()], 0),
        (_, "needs_consent") => (
            vec![
                format!("v{version} is staged and not applied."),
                NO_WAY_BACK.to_string(),
                "Applying needs --accept-store-format.".to_string(),
            ],
            EXIT_CONFIRM,
        ),
        (_, "confirm") => {
            let ticket = answer.get("ticket").cloned().unwrap_or(Value::Null);
            let mut lines = Vec::new();
            if is_true(answer, "changed") {
                lines.push("the sessions changed since that ticket was given; nothing was ended".to_string());
            }
            lines.push(format!("v{version} is staged and ready to apply."));
            for line in ticket.get("lines").and_then(Value::as_array).into_iter().flatten() {
                lines.push(line.as_str().unwrap_or_default().to_string());
            }
            let sessions = ticket.get("sessions").and_then(Value::as_array).into_iter().flatten();
            for session in sessions.filter(|s| is_true(s, "alive")) {
                let own = own_session.is_some_and(|own| own == text(session, "id"));
                let mark = if own { "   <- this command runs in this session" } else { "" };
                lines.push(format!("  {}  {}{mark}", text(session, "id"), text(session, "name")));
                if own {
                    lines.insert(0, "WARNING: this command is running inside a session that the update will end.".to_string());
                }
            }
            let mut go_on = format!("browser-terminal update apply --end-sessions {}", text(&ticket, "token"));
            if is_true(answer, "fallback_stops") {
                lines.push(NO_WAY_BACK.to_string());
                lines.push("Applying needs --accept-store-format.".to_string());
                go_on.push_str(" --accept-store-format");
            }
            lines.push(format!("To go on: {go_on}"));
            (lines, EXIT_CONFIRM)
        }
        _ => {
            let line = if error.is_empty() {
                format!("the update was not applied (HTTP {status})")
            } else {
                format!("the update was not applied: {error}")
            };
            (vec![line], EXIT_FAILED)
        }
    }
}

fn ask(cfg: &Config, method: &str, path: &str, body: Option<&Value>, timeout: Duration) -> std::io::Result<local::Reply> {
    let body = body.map(|b| b.to_string().into_bytes());
    local::request(&local::address(&cfg.bind, cfg.port), method, path, &cfg.token, body.as_deref(), timeout)
}

/// With no product running: stage, and stop there (FR-12).
fn stage_only(cfg: &Config) -> (Vec<String>, i32) {
    let Some((install, _slot)) = crate::install::current_install() else {
        return (vec![format!("no product is running, and this is {}", crate::install::why_this_is_not_installed())], EXIT_FAILED);
    };
    let Some(version) = Version::parse(build::version()) else {
        return (vec![format!("this build's version {:?} is not a release version", build::version())], EXIT_FAILED);
    };
    let launcher_compat = crate::install::LaunchInfo::from_env().map(|_| super::resident::LAUNCHER_COMPAT);
    let installed = Installed {
        version,
        channel: build::channel(cfg.update_channel.as_deref()),
        target: build::TARGET,
        launcher_compat,
        store_format: STORE_FORMAT,
    };
    let fetcher = build::fetcher();
    match check::check(&fetcher, &build::api_base(), &installed, &build::trusted_keys()) {
        Err(why) => (vec![format!("the release service could not be asked: {why}")], EXIT_FAILED),
        Ok(Checked::NothingPublished | Checked::UpToDate { .. }) => (vec![format!("v{} is up to date", build::version())], 0),
        Ok(Checked::Refused { version, why }) => (vec![format!("v{version} is not applied: {why}")], EXIT_FAILED),
        Ok(Checked::Available { offer, url }) => match stage::stage(&install, &offer.artifact, &url, &fetcher, &|_| true) {
            Ok(staged) => (
                vec![
                    format!("v{} is staged in slot {}.", offer.version, staged.slot.name()),
                    "The product is not running: nothing was started and nothing was selected.".to_string(),
                    "Start the product and run `update apply` again to try and confirm the new version.".to_string(),
                ],
                0,
            ),
            Err(why) => (vec![format!("v{} was not staged: {why}", offer.version)], EXIT_FAILED),
        },
    }
}

fn rollback(loaded: &config::Loaded) -> Result<String, String> {
    use crate::store;
    let (install, slot) = crate::install::current_install().ok_or("rollback requires an installed copy")?;
    let busy = "stop the host and finish any update before rollback";
    let _trial = super::lock::begin_trial(&install).ok().flatten().ok_or(busy)?;
    let _host = super::lock::become_host(&install).ok().flatten().ok_or(busy)?;
    let current = bt_install::selection::read(&install).map_err(|_| "cannot read selection")?;
    if slot != current.confirmed() { return Err("run the confirmed version".into()); }
    let previous = current.previous().ok_or("no previous version")?;
    if !bt_install::layout::product_path(&install, previous).is_file() {
        return Err("previous version is missing".into());
    }
    // A different install can use this store even when both of our
    // install locks are free. Keep ownership through consent and swap.
    let dir = crate::supervisor::data_dir(&loaded.dir)?;
    let writer = std::sync::Arc::new(crate::supervisor::Writer::default());
    writer.acquire(&dir)?;
    crate::supervisor::left_behind(&dir)?;
    let reading = store::read_store(&store::store_path(&dir));
    // (Without persistence there may never have been one.)
    let none = |f: &store::LoadFailure| f.kind == store::FailureKind::Missing && !loaded.cfg.persist_sessions;
    if reading.failure.as_ref().is_some_and(|f| !none(f)) { return Err("cannot reliably count affected sessions".into()); }
    let affected = reading.bindings.values().filter(|b| b.profile_ref.is_some() || b.assignment != 0).count();
    let mut deferred = None;
    let swapped = super::permit::manual_rollback(&install, &current, affected, |warning| {
        let question = format!("Switch to slot {previous}?");
        #[cfg(any(windows, target_os = "macos"))]
        if crate::supervisor::keeps() {
            return kept::make_way(loaded, &dir, &writer, confirmed, (warning, &question)).unwrap_or_else(|why| {
                deferred = Some(why);
                false
            });
        }
        println!("{warning}");
        if !confirmed(&question, "ROLLBACK") {
            return false;
        }
        deferred = crate::supervisor::check(&dir).err();
        deferred.is_none()
    }).map_err(|e| e.to_string())?;
    if let Some(why) = deferred { return Err(why); }
    swapped.map(|_| format!("selected slot {previous}")).ok_or_else(|| "rollback cancelled".into())
}

fn confirmed(question: &str, word: &str) -> bool {
    use std::io::Write;
    print!("{question} Type {word} to confirm: ");
    let mut line = String::new();
    std::io::stdout().flush().is_ok() && std::io::stdin().read_line(&mut line).is_ok() && line.trim() == word
}

fn run(command: &Command) -> (Vec<String>, i32) {
    let cfg_path = command.config.clone().unwrap_or_else(config::default_config_path);
    // Asking never creates a config.
    let cfg = match config::load_existing(&cfg_path) {
        Ok(loaded) if command.verb == Verb::Rollback => return match rollback(&loaded) {
            Ok(message) => (vec![message], 0),
            Err(message) => (vec![message], EXIT_FAILED),
        },
        Ok(loaded) => loaded.cfg,
        Err(e) => return (vec![format!("cannot read the config {}: {e}", cfg_path.display())], EXIT_FAILED),
    };
    let own_session = std::env::var(crate::coordinator::SESSION_ID_ENV).ok();
    let own_session = own_session.as_deref();
    let (method, path, body, timeout) = match command.verb {
        Verb::Status => ("GET", "/update/status", None, Duration::from_secs(10)),
        Verb::Check => ("POST", "/update/check", Some(json!({})), Duration::from_secs(120)),
        // The confirmation, for whoever asks for one: what there is to
        // confirm first (`{}`).
        Verb::Apply if command.confirm || command.ticket.is_some() => ("POST", "/update/apply", Some(json!({})), Duration::from_secs(600)),
        Verb::Apply => {
            let mode = if command.now { "now" } else { "apply" };
            let body = json!({ "mode": mode, "own_session": own_session, "accept_store_format": command.accept_store_format });
            ("POST", "/update/apply", Some(body), Duration::from_secs(600))
        }
        Verb::Rollback => unreachable!("handled locally"),
        Verb::Cancel => ("POST", "/update/cancel", Some(json!({})), Duration::from_secs(30)),
    };
    let first = match ask(&cfg, method, path, body.as_ref(), timeout) {
        Ok(reply) => reply,
        Err(_) if command.verb == Verb::Apply => return stage_only(&cfg),
        Err(e) => return (vec![format!("no product answers at {}: {e}", local::address(&cfg.bind, cfg.port))], EXIT_FAILED),
    };
    let answer = first.json().unwrap_or(Value::Null);
    if command.verb != Verb::Apply || text(&answer, "state") != "confirm" {
        return report(&command.verb, first.status, &answer, own_session);
    }
    // `--confirm` stops here: the sessions and the ticket are listed.
    // Only a ticket given on the command line goes on.
    let Some(ticket) = command.ticket.clone() else {
        return report(&command.verb, first.status, &answer, own_session);
    };
    if is_true(&answer, "fallback_stops") && !command.accept_store_format {
        return report(&command.verb, first.status, &answer, own_session);
    }
    let body = json!({ "version": text(&answer, "version"), "ticket": ticket, "accept_store_format": command.accept_store_format });
    match ask(&cfg, "POST", "/update/apply", Some(&body), timeout) {
        Ok(reply) => report(&command.verb, reply.status, &reply.json().unwrap_or(Value::Null), own_session),
        Err(e) => (vec![format!("the product stopped answering: {e}")], EXIT_FAILED),
    }
}

/// `update …` as the first argument: answer it and exit.
pub fn answer_update_command() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) != Some("update") {
        return;
    }
    let (lines, code) = match parse(&args[1..]) {
        Ok(command) => run(&command),
        Err(usage) => (vec![usage], EXIT_USAGE),
    };
    for line in lines {
        if code == 0 || code == EXIT_CONFIRM {
            println!("{line}");
        } else {
            eprintln!("{line}");
        }
    }
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(text: &str) -> Vec<String> {
        text.split_whitespace().map(String::from).collect()
    }

    /// BT-004 FR-17, FR-18, FR-22, FR-24.
    #[test]
    fn apply_needs_no_ticket_takes_one_and_has_a_word_for_at_once() {
        let plain = Command { verb: Verb::Apply, config: None, ticket: None, accept_store_format: false, now: false, confirm: false };
        assert_eq!(parse(&args("apply")), Ok(plain));
        assert_eq!(parse(&args("apply --now")).map(|c| (c.now, c.confirm, c.ticket)), Ok((true, false, None)));
        assert_eq!(parse(&args("apply --confirm")).map(|c| (c.now, c.confirm, c.ticket)), Ok((false, true, None)));
        assert_eq!(parse(&args("cancel --config c.toml")).map(|c| (c.verb, c.config)), Ok((Verb::Cancel, Some("c.toml".into()))));
        assert_eq!(
            parse(&args("apply --end-sessions boot.7 --accept-store-format --config c.toml")),
            Ok(Command { verb: Verb::Apply, config: Some("c.toml".into()), ticket: Some("boot.7".into()), accept_store_format: true, now: false, confirm: false })
        );
        // "Force" is not the word: nothing is forced past the verification.
        for forced in ["apply --force", "apply -f", "check --force"] {
            let said = parse(&args(forced)).unwrap_err();
            assert!(said.contains("there is no --force") && said.contains("update apply --now"), "{forced}: {said}");
        }
        for bad in [
            "",
            "install",
            "apply --end-sessions",
            "status --end-sessions t",
            "check --accept-store-format",
            "apply extra",
            "check --now",
            "cancel --now",
            "apply --now --confirm",
            "apply --now --end-sessions boot.7",
        ] {
            assert!(parse(&args(bad)).is_err(), "{bad}");
        }
    }

    /// BT-004 FR-23, FR-24: what is said when an update is announced —
    /// who is concerned, how it is stopped, how it is applied at once.
    #[test]
    fn an_announced_update_says_how_to_stop_it_and_how_to_apply_it_at_once() {
        let answer = json!({ "state": "announced", "version": "0.5.2", "seconds": 30,
            "busy": [{ "id": "aaaa1111", "name": "build" }, { "id": "bbbb2222", "name": "agent" }] });
        let (lines, code) = report(&Verb::Apply, 200, &answer, None);
        let all = lines.join("\n");
        assert_eq!(code, 0, "{all}");
        assert!(all.contains("applied in 30 seconds") && all.contains("Something runs in 2 sessions"), "{all}");
        assert!(all.contains("aaaa1111  build") && all.contains("bbbb2222  agent"), "{all}");
        assert!(all.contains("browser-terminal update cancel") && all.contains("browser-terminal update apply --now"), "{all}");
        assert!(!all.contains("--end-sessions") && !all.contains("ticket"), "{all}");
        // BT-004 FR-28.
        let kept = json!({ "state": "announced", "version": "0.5.2", "seconds": 30, "ends": false, "busy": [{ "id": "aaaa1111", "name": "build" }] });
        let kept = report(&Verb::Apply, 200, &kept, None).0.join("\n");
        assert!(kept.contains("runs on over the update") && !kept.contains("fresh shell"), "{kept}");
        let again = report(&Verb::Apply, 200, &json!({ "state": "announced", "version": "0.5.2", "seconds": 12, "busy": [], "already": true }), None).0;
        assert_eq!(again[0], "v0.5.2 is announced already: it is applied in 12 seconds.");

        let line = |verb: Verb, answer: Value| {
            let (lines, code) = report(&verb, 200, &answer, None);
            (lines.join(" | "), code)
        };
        assert_eq!(
            line(Verb::Cancel, json!({ "state": "cancelled", "version": "0.5.2" })),
            ("the update to v0.5.2 is cancelled; nothing was ended (v0.5.2 stays staged)".into(), 0)
        );
        assert_eq!(line(Verb::Cancel, json!({ "state": "nothing_announced" })), ("no update is announced: there is nothing to cancel".into(), 0));
        assert_eq!(line(Verb::Cancel, json!({ "state": "busy", "error": "an update is already being applied" })).1, EXIT_FAILED);
        // BT-002 FR-15, version 3: at once, the consent is not asked for —
        // and that is said. Where the format stays, nothing is added.
        let (said, code) = line(Verb::Apply, json!({ "state": "handing_over", "version": "0.5.2", "fallback_stops": true, "store_format_consent": "implied" }));
        assert!(said.contains("there is no way back with the sessions intact") && said.contains("--accept-store-format was not asked for"), "{said}");
        assert_eq!(code, 0);
        let (said, _) = line(Verb::Apply, json!({ "state": "handing_over", "version": "0.5.2" }));
        assert!(!said.contains("no way back") && !said.contains("accept-store-format"), "{said}");
        // BT-002 FR-15: the consent that is about the way back stays.
        let (said, code) = line(Verb::Apply, json!({ "state": "needs_consent", "version": "0.5.2", "fallback_stops": true }));
        assert!(said.contains("there is no way back with the sessions intact") && said.contains("--accept-store-format"), "{said}");
        assert_eq!(code, EXIT_CONFIRM);
    }

    fn confirm(sessions: Value, fallback_stops: bool, changed: bool) -> Value {
        json!({ "state": "confirm", "version": "0.5.1", "fallback_stops": fallback_stops, "changed": changed,
            "ticket": { "token": "boot.7", "needs_confirmation": true, "sessions": sessions,
                "lines": ["2 sessions will be ended, together with every process running in them.", "Names, working directories and history are restored afterwards."] } })
    }

    /// BT-004 AC-7, AC-9, AC-10.
    #[test]
    fn live_sessions_are_listed_with_the_ticket_and_the_dedicated_exit_code() {
        let sessions = json!([
            { "id": "aaaa1111", "name": "build", "alive": true },
            { "id": "bbbb2222", "name": "logs", "alive": true },
            { "id": "cccc3333", "name": "old", "alive": false }
        ]);
        let (lines, code) = report(&Verb::Apply, 200, &confirm(sessions.clone(), false, false), None);
        assert_eq!(code, EXIT_CONFIRM);
        let all = lines.join("\n");
        assert!(all.contains("every process running in them"), "{all}");
        assert!(all.contains("aaaa1111  build") && all.contains("bbbb2222  logs") && !all.contains("cccc3333"), "{all}");
        assert_eq!(lines.last().unwrap(), "To go on: browser-terminal update apply --end-sessions boot.7");
        assert!(!all.contains("WARNING"));

        // Run inside one of those sessions: said first.
        let (lines, _) = report(&Verb::Apply, 200, &confirm(sessions.clone(), false, false), Some("bbbb2222"));
        assert!(lines[0].starts_with("WARNING: this command is running inside a session"), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("bbbb2222  logs   <- this command runs in this session")));
        // …and not for a session that is not one of them.
        let elsewhere = report(&Verb::Apply, 200, &confirm(sessions.clone(), false, false), Some("zzzz9999")).0;
        assert!(!elsewhere.join("\n").contains("WARNING"));

        // An old ticket: said, and listed again.
        let (lines, code) = report(&Verb::Apply, 200, &confirm(sessions.clone(), false, true), None);
        assert_eq!((lines[0].as_str(), code), ("the sessions changed since that ticket was given; nothing was ended", EXIT_CONFIRM));

        // BT-002 FR-15: the way back ends — disclosed, and its own consent.
        let (lines, _) = report(&Verb::Apply, 200, &confirm(sessions, true, false), None);
        let all = lines.join("\n");
        assert!(all.contains("there is no way back with the sessions intact") && all.contains("--accept-store-format"), "{all}");
        assert!(lines.last().unwrap().ends_with("--end-sessions boot.7 --accept-store-format"));
    }

    #[test]
    fn the_other_answers_read_as_sentences_with_their_exit_codes() {
        let line = |verb: Verb, status, answer: Value| {
            let (lines, code) = report(&verb, status, &answer, None);
            (lines.join(" | "), code)
        };
        assert_eq!(line(Verb::Check, 200, json!({ "state": "up_to_date", "version": "0.5.0" })), ("v0.5.0 is up to date".into(), 0));
        assert_eq!(line(Verb::Check, 200, json!({ "state": "available", "version": "0.5.1" })), ("v0.5.1 is available".into(), 0));
        assert_eq!(
            line(Verb::Apply, 200, json!({ "state": "refused", "version": "0.5.1", "error": "no signature by a key this build trusts" })),
            ("v0.5.1 is not applied: no signature by a key this build trusts".into(), EXIT_FAILED)
        );
        assert_eq!(line(Verb::Apply, 202, json!({ "state": "handing_over", "version": "0.5.1" })).1, 0);
        assert_eq!(
            line(Verb::Apply, 200, json!({ "state": "failed", "error": "failed: final save" })),
            ("the update was not applied: failed: final save".into(), EXIT_FAILED)
        );
        assert_eq!(line(Verb::Apply, 503, Value::Null), ("the update was not applied (HTTP 503)".into(), EXIT_FAILED));
        let status = json!({ "version": "0.5.1", "installed": true,
            "latest": { "from": "0.5.0", "to": "0.5.1", "headline": "update to 0.5.1 committed; service failed" } });
        assert_eq!(
            line(Verb::Status, 200, status),
            ("browser-terminal v0.5.1 | last update (0.5.0 -> 0.5.1): update to 0.5.1 committed; service failed".into(), 0)
        );
        assert!(line(Verb::Status, 200, json!({ "version": "0.5.0", "installed": false })).0.contains("not an installed copy"));
        // Issue #249: with the reason and the way out, where it is given.
        let why = crate::install::why_not_installed(std::path::Path::new("/x/browser-terminal"), None);
        assert_eq!(
            line(Verb::Status, 200, json!({ "version": "0.5.7", "installed": false, "reason": why })),
            (format!("browser-terminal v0.5.7 | {why}"), 0)
        );
        assert!(line(Verb::Check, 409, json!({ "state": "error", "error": why })).0.contains("\"/x/browser-terminal\" install"));
    }
}
