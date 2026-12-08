//! The Node version, from outside (BT-007 FR-6): the installer changes
//! nothing of it and uses only the commands it already has —
//! `node <tree>/src/tray.js status | stop | start | autostart [on|off]`,
//! each with `--config <file>`.
//!
//! What `status` prints (the Node version at the tag `node-final`):
//!
//! ```text
//! config: <path> (present)            or (not created yet)
//! version: v0.4.0
//! server: running (port 17337)        or stopped, or unknown
//! autostart: off                      or tray, or server
//! ```
//!
//! and possibly more lines after these (an update that is offered, how the
//! last update went), which are not read.
//!
//! **`autostart:` is not proof of a Node registration.** On Windows the
//! Node version takes any value named `browser-terminal` under the user's
//! `Run` key for its own — also the one that names the Rust entry
//! (`autostart::VALUE_NAME` is the same name, on purpose). So the line is
//! read before the switch only; whether a Node registration is left
//! (FR-9 step 6, AC-14) is found out by looking at the registrations
//! themselves. For the same reason the Node version's `autostart off` is
//! run before the fixed entry is registered, never after: it would remove
//! the entry's registration.

use std::ffi::OsString;
use std::path::PathBuf;

/// The Node version's command-line program, inside its tree.
pub const CLI: &str = "src/tray.js";

/// A command of the Node version's CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    Status,
    Stop,
    Start,
    AutostartOff,
    AutostartOn,
}

impl Verb {
    fn words(self) -> &'static [&'static str] {
        match self {
            Verb::Status => &["status"],
            Verb::Stop => &["stop"],
            Verb::Start => &["start"],
            Verb::AutostartOff => &["autostart", "off"],
            Verb::AutostartOn => &["autostart", "on"],
        }
    }
}

/// Where the Node version is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeInstall {
    /// The `node` program.
    pub node: PathBuf,
    /// The tree (the git clone): `<tree>/src/tray.js`.
    pub tree: PathBuf,
    /// The config file both versions use.
    pub config: PathBuf,
}

impl NodeInstall {
    pub fn cli(&self) -> PathBuf {
        self.tree.join(CLI)
    }

    /// The program and its arguments for `verb`. The config file is
    /// always named: without it the Node version falls back to the
    /// default one, which may be another install's.
    pub fn command(&self, verb: Verb) -> (PathBuf, Vec<OsString>) {
        let mut args: Vec<OsString> = vec![self.cli().into()];
        args.extend(verb.words().iter().map(OsString::from));
        args.push("--config".into());
        args.push(self.config.clone().into());
        (self.node.clone(), args)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Server {
    Running,
    Stopped,
    /// The Node version could not tell (its config does not load).
    Unknown,
}

/// What the Node version registered for the login, as it says itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Autostart {
    Off,
    /// The registration starts the app (`tray.js`).
    Tray,
    /// The older registration that starts `server.js`.
    Server,
}

impl Autostart {
    pub fn registered(self) -> bool {
        self != Autostart::Off
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub config_present: bool,
    /// Without the leading `v`.
    pub version: String,
    pub server: Server,
    pub port: u16,
    pub autostart: Autostart,
}

/// Read the output of `status`. `Err` names the line that is missing or
/// not understood: the installer then changes nothing (FR-9 step 1) —
/// it does not guess at a Node version it cannot read.
pub fn parse_status(output: &str) -> Result<Status, String> {
    let field = |name: &str| -> Result<&str, String> {
        let prefix = format!("{name}: ");
        output
            .lines()
            .find_map(|line| line.trim_end().strip_prefix(prefix.as_str()))
            .ok_or_else(|| format!("the Node version's status has no `{name}:` line"))
    };
    let not_understood = |name: &str, value: &str| format!("the Node version's status says `{name}: {value}`, which is not understood");

    let config = field("config")?;
    let config_present = if config.ends_with(" (present)") {
        true
    } else if config.ends_with(" (not created yet)") {
        false
    } else {
        // (The line holds a path and nothing secret.)
        return Err(not_understood("config", config));
    };

    let version = field("version")?;
    let version = version.strip_prefix('v').filter(|v| !v.is_empty()).ok_or_else(|| not_understood("version", version))?.to_string();

    let server_line = field("server")?;
    let (state, port) = server_line
        .strip_suffix(')')
        .and_then(|line| line.split_once(" (port "))
        .ok_or_else(|| not_understood("server", server_line))?;
    let server = match state {
        "running" => Server::Running,
        "stopped" => Server::Stopped,
        "unknown" => Server::Unknown,
        _ => return Err(not_understood("server", server_line)),
    };
    let port: u16 = port.parse().map_err(|_| not_understood("server", server_line))?;

    let autostart_line = field("autostart")?;
    let autostart = match autostart_line {
        "off" => Autostart::Off,
        "tray" => Autostart::Tray,
        "server" => Autostart::Server,
        _ => return Err(not_understood("autostart", autostart_line)),
    };
    Ok(Status { config_present, version, server, port, autostart })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const RUNNING: &str = "config: C:\\Users\\x y\\AppData\\Roaming\\browser-terminal\\config.toml (present)\r\nversion: v0.4.0\r\nserver: running (port 17337)\r\nautostart: tray\r\n";

    #[test]
    fn a_running_registered_node_version_is_read() {
        assert_eq!(
            parse_status(RUNNING).unwrap(),
            Status { config_present: true, version: "0.4.0".into(), server: Server::Running, port: 17337, autostart: Autostart::Tray }
        );
    }

    #[test]
    fn a_stopped_unregistered_one_and_the_lines_after_are_read() {
        let text = "config: /home/u/.config/browser-terminal/config.toml (not created yet)\nversion: v0.4.0-rc.3\nserver: stopped (port 8080)\nautostart: off\n\
                    update: v0.4.1 available (node src/tray.js update apply)\nlast update: v0.4.0 applied 3 days ago\n";
        let status = parse_status(text).unwrap();
        assert_eq!(
            status,
            Status { config_present: false, version: "0.4.0-rc.3".into(), server: Server::Stopped, port: 8080, autostart: Autostart::Off }
        );
        assert!(!status.autostart.registered());
        assert_eq!(parse_status(&text.replace("stopped", "unknown").replace("off", "server")).unwrap().server, Server::Unknown);
    }

    #[test]
    fn what_is_missing_or_not_understood_is_named_and_nothing_is_guessed() {
        for name in ["config", "version", "server", "autostart"] {
            let without: String = RUNNING.lines().filter(|line| !line.starts_with(name)).map(|line| format!("{line}\n")).collect();
            assert_eq!(parse_status(&without).unwrap_err(), format!("the Node version's status has no `{name}:` line"));
        }
        for (from, to) in [
            ("server: running (port 17337)", "server: starting (port 17337)"),
            ("server: running (port 17337)", "server: running"),
            ("server: running (port 17337)", "server: running (port 99999)"),
            ("autostart: tray", "autostart: on"),
            ("version: v0.4.0", "version: 0.4.0"),
            ("(present)", "(broken)"),
        ] {
            let error = parse_status(&RUNNING.replace(from, to)).unwrap_err();
            assert!(error.ends_with("which is not understood"), "{to}: {error}");
        }
        assert!(parse_status("").is_err());
        // An error printed before the lines does not stand in for them.
        assert!(parse_status("warning: config: x (present)\n").is_err());
    }

    #[test]
    fn every_command_names_the_cli_in_the_tree_and_the_config_file() {
        let node = NodeInstall { node: "C:/Program Files/nodejs/node.exe".into(), tree: "D:/src/browser terminal".into(), config: "D:/設定/config.toml".into() };
        let (program, args) = node.command(Verb::AutostartOff);
        assert_eq!(program, PathBuf::from("C:/Program Files/nodejs/node.exe"));
        let expected: Vec<OsString> =
            vec![Path::new("D:/src/browser terminal").join("src/tray.js").into(), "autostart".into(), "off".into(), "--config".into(), "D:/設定/config.toml".into()];
        assert_eq!(args, expected);
        for (verb, words) in [(Verb::Status, vec!["status"]), (Verb::Stop, vec!["stop"]), (Verb::Start, vec!["start"]), (Verb::AutostartOn, vec!["autostart", "on"])] {
            let (_, args) = node.command(verb);
            assert_eq!(args[1..args.len() - 2], words.iter().map(OsString::from).collect::<Vec<_>>()[..]);
            assert_eq!(args[args.len() - 2], OsString::from("--config"));
        }
    }
}
