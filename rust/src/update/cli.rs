//! `browser-terminal update …` — the command line asks, the running
//! product does (BT-002 FR-11, FR-12; BT-004 FR-17 – FR-19).
//!
//! * `update status` — what runs, and how the last update went.
//! * `update check` — what the channel offers.
//! * `update apply` — find and stage the new version. If sessions are
//!   alive it lists them with a ticket and ends with exit code
//!   [`EXIT_CONFIRM`]; nothing was ended.
//! * `update apply --end-sessions <ticket>` — go on, ending exactly the
//!   sessions the ticket was for. An old ticket lists them again. There is
//!   no `--force`.
//! * `--accept-store-format` — the consent an update needs after which the
//!   previous version cannot read the sessions any more.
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

/// `update apply` found live sessions: they are listed with a ticket, and
/// nothing was ended.
pub const EXIT_CONFIRM: i32 = 3;
/// The update was not applied.
pub const EXIT_FAILED: i32 = 1;
pub const EXIT_USAGE: i32 = 2;

#[derive(Debug, PartialEq, Eq)]
enum Verb {
    Status,
    Check,
    Apply,
}

#[derive(Debug, PartialEq, Eq)]
struct Command {
    verb: Verb,
    config: Option<PathBuf>,
    ticket: Option<String>,
    accept_store_format: bool,
}

const NO_FORCE: &str =
    "there is no --force: `update apply` lists the sessions and a ticket; `update apply --end-sessions <ticket>` goes on";

fn parse(args: &[String]) -> Result<Command, String> {
    let mut it = args.iter();
    let verb = match it.next().map(String::as_str) {
        Some("status") => Verb::Status,
        Some("check") => Verb::Check,
        Some("apply") => Verb::Apply,
        Some(other) => return Err(format!("unknown update command: {other}")),
        None => return Err("update needs a command: status, check or apply".to_string()),
    };
    let mut command = Command { verb, config: None, ticket: None, accept_store_format: false };
    while let Some(flag) = it.next() {
        let mut value = || it.next().cloned().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--config" => command.config = Some(value()?.into()),
            "--end-sessions" if command.verb == Verb::Apply => command.ticket = Some(value()?),
            "--accept-store-format" if command.verb == Verb::Apply => command.accept_store_format = true,
            // Said on purpose: ending sessions takes the ticket that
            // names them.
            "--force" | "-f" => return Err(NO_FORCE.to_string()),
            other => return Err(format!("unknown argument: {other}")),
        }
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
                lines.push("not an installed copy: updates do not apply".to_string());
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
            (vec![format!("updating to v{version}: the sessions are saved and the new version is taking over")], 0)
        }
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
                lines.push(
                    "After this update the previous version cannot read the sessions any more: there is no way back with the sessions intact."
                        .to_string(),
                );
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
        let line = "no product is running, and this is not an installed copy: there is nothing to update";
        return (vec![line.to_string()], EXIT_FAILED);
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

fn run(command: &Command) -> (Vec<String>, i32) {
    let cfg_path = command.config.clone().unwrap_or_else(config::default_config_path);
    // Asking never creates a config.
    let cfg = match config::load_existing(&cfg_path) {
        Ok(loaded) => loaded.cfg,
        Err(e) => return (vec![format!("cannot read the config {}: {e}", cfg_path.display())], EXIT_FAILED),
    };
    let own_session = std::env::var(crate::coordinator::SESSION_ID_ENV).ok();
    let own_session = own_session.as_deref();
    let (method, path, body, timeout) = match command.verb {
        Verb::Status => ("GET", "/update/status", None, Duration::from_secs(10)),
        Verb::Check => ("POST", "/update/check", Some(json!({})), Duration::from_secs(120)),
        Verb::Apply => ("POST", "/update/apply", Some(json!({})), Duration::from_secs(600)),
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
    // There is something to confirm. Without live sessions there is no
    // question to ask (BT-004 FR-14): the ticket goes straight back. With
    // live sessions, only a ticket given on the command line goes on.
    let needs_confirmation = answer.pointer("/ticket/needs_confirmation") != Some(&Value::Bool(false));
    let ticket = match (&command.ticket, needs_confirmation) {
        (Some(ticket), _) => ticket.clone(),
        (None, false) => text(&answer["ticket"], "token"),
        (None, true) => return report(&command.verb, first.status, &answer, own_session),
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

    /// BT-004 FR-17, FR-18.
    #[test]
    fn apply_takes_a_ticket_and_there_is_no_force() {
        assert_eq!(parse(&args("apply")), Ok(Command { verb: Verb::Apply, config: None, ticket: None, accept_store_format: false }));
        assert_eq!(
            parse(&args("apply --end-sessions boot.7 --accept-store-format --config c.toml")),
            Ok(Command { verb: Verb::Apply, config: Some("c.toml".into()), ticket: Some("boot.7".into()), accept_store_format: true })
        );
        for forced in ["apply --force", "apply -f", "check --force"] {
            assert!(parse(&args(forced)).unwrap_err().contains("there is no --force"), "{forced}");
        }
        for bad in ["", "install", "apply --end-sessions", "status --end-sessions t", "check --accept-store-format", "apply extra"] {
            assert!(parse(&args(bad)).is_err(), "{bad}");
        }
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
    }
}
