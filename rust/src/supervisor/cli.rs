//! `browser-terminal supervisor …` — the sessions that are kept apart from
//! the server, seen and ended while it does not run (BT-006 FR-30).
//!
//! * `supervisor list` — which there are, and what is known of each.
//!   Changes nothing.
//! * `supervisor stop <id>` — end one. The key of a locked session is asked
//!   for on the terminal, never taken from the command line.
//! * `supervisor quit` — end them all, after a confirmation.
//! * `--config <path>` — the config of the product whose sessions are meant.
//!
//! None of them starts the server, or a shell.

use std::path::PathBuf;

pub const EXIT_FAILED: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
/// `list`: something could not be confirmed. It is shown as that.
pub const EXIT_UNSURE: i32 = 3;

pub type Answer = (Vec<String>, i32);

#[derive(Debug, PartialEq, Eq)]
enum Verb {
    List,
    Stop(String),
    Quit,
}

#[derive(Debug, PartialEq, Eq)]
struct Command {
    verb: Verb,
    config: Option<PathBuf>,
}

const USAGE: &str = "supervisor needs a command: list, stop <id> or quit, and takes --config <path>";

/// What is not understood is not repeated: it can be a key.
fn parse(args: &[String]) -> Result<Command, String> {
    let mut it = args.iter();
    let verb = match it.next().map(String::as_str) {
        Some("list") => Verb::List,
        Some("quit") => Verb::Quit,
        Some("stop") => {
            let seat = it.next().filter(|id| id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit()));
            Verb::Stop(seat.ok_or("stop needs the id of one session: eight hex digits, as `supervisor list` shows them")?.to_ascii_lowercase())
        }
        _ => return Err(USAGE.into()),
    };
    let mut config = None;
    while let Some(flag) = it.next() {
        if flag != "--config" {
            return Err(format!("unknown argument. {USAGE}. The key of a locked session is asked for, and never given here"));
        }
        config = Some(it.next().ok_or("--config needs a value")?.into());
    }
    Ok(Command { verb, config })
}

fn run(command: Command) -> Answer {
    // Asking never creates a config.
    let path = command.config.unwrap_or_else(crate::config::default_config_path);
    let failed = |why: String| (vec![why], EXIT_FAILED);
    let loaded = match crate::config::load_existing(&path) {
        Ok(loaded) => loaded,
        Err(e) => return failed(format!("cannot read the config {}: {}", path.display(), e.without_content())),
    };
    let area = match super::data_dir(&loaded.dir) {
        Ok(area) => area,
        Err(why) => return failed(why),
    };
    #[cfg(any(windows, target_os = "macos"))]
    return match command.verb {
        Verb::List => super::operate::list(&loaded.cfg, &area),
        Verb::Stop(seat) => super::operate::stop(&loaded.cfg, &area, &seat),
        Verb::Quit => super::operate::quit(&loaded.cfg, &area),
    };
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (command.verb, area);
        failed("on this system no session is kept apart from the server".into())
    }
}

/// See `operate::quit_after`.
pub fn quit_after(cfg: &crate::config::Config, area: &std::path::Path) -> Answer {
    // The comparison's seat has a folder of its own.
    #[cfg(all(feature = "supervisor-lab", debug_assertions, any(windows, target_os = "macos")))]
    let area = &match std::env::var("BT_DEBUG_SUPERVISOR_RUN").map(|run| area.join(run)) {
        Ok(run) if run.join("product-holder").is_file() => run,
        _ => area.to_path_buf(),
    };
    #[cfg(any(windows, target_os = "macos"))]
    return super::operate::quit_after(cfg, area);
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (cfg, area);
        (vec!["no session is kept apart from the server".into()], 0)
    }
}

/// `supervisor …` as the first argument: answer it and exit.
pub fn answer_supervisor_command() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) != Some("supervisor") {
        return;
    }
    let (lines, code) = match parse(&args[1..]) {
        Ok(command) => run(command),
        Err(usage) => (vec![usage], EXIT_USAGE),
    };
    for line in lines {
        if code == 0 || code == EXIT_UNSURE {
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

    #[test]
    fn a_key_on_the_command_line_is_refused_and_not_repeated() {
        assert_eq!(parse(&args("list")), Ok(Command { verb: Verb::List, config: None }));
        assert_eq!(
            parse(&args("stop A1000001 --config c.toml")),
            Ok(Command { verb: Verb::Stop("a1000001".into()), config: Some("c.toml".into()) })
        );
        for bad in ["", "stop", "stop s3cret", "stop a1000001 s3cret", "stop a1000001 --key s3cret", "s3cret", "quit s3cret", "list --config", "stop ../../../"] {
            let said = parse(&args(bad)).unwrap_err();
            assert!(!said.contains("s3cret"), "{bad}: {said}");
        }
    }
}
