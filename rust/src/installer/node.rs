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
use std::path::{Path, PathBuf};

/// The Node version's command-line program, inside its tree.
pub const CLI: &str = "src/tray.js";

/// Whether `tree` is a Node version from before it had a command line
/// (0.2.0 and earlier, Issue #249): its version. Such a tree is the Node
/// version by its `package.json` and its server — and there is nothing in
/// it the switch could ask for its status, stop or take out of the login.
pub fn without_command_line(tree: &Path) -> Option<String> {
    if tree.join(CLI).exists() || !tree.join("src").join("server.js").is_file() {
        return None;
    }
    let package: serde_json::Value = serde_json::from_slice(&std::fs::read(tree.join("package.json")).ok()?).ok()?;
    (package["name"] == "browser-terminal").then(|| package["version"].as_str().unwrap_or("?").to_string())
}

/// What to do with such a tree: it kept no sessions, so there is nothing to
/// carry over. `registered`: what is registered for the login of the Node
/// version, described. The tree's own script takes down whatever is under
/// the product's name, so it is named only where that is this very tree's —
/// and where it is there.
pub fn no_command_line(tree: &Path, version: &str, registered: &[String]) -> String {
    let script = tree.join("scripts").join("install-service.js");
    let agent = format!("LaunchAgent {:?} starts ", crate::autostart::VALUE_NAME);
    let its_own = |described: &String| described.contains(&agent) && described.contains(&*tree.join("src").to_string_lossy());
    let how = if cfg!(not(windows)) && script.is_file() && registered.iter().any(its_own) {
        format!("run `node \"{}\" uninstall`", script.display())
    } else if registered.is_empty() {
        "end its server, if it runs".to_string()
    } else {
        format!("end its server, if it runs, and take its registration for the login away ({})", registered.join("; "))
    };
    format!(
        "{} is Node version {version}, which has no command line ({CLI}) for the switch to work with. It keeps no sessions, so nothing is lost by \
         taking it down first: {how}. Then run this installer without --from-node. Nothing was changed.",
        tree.display()
    )
}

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

    /// Issue #249: a tree without the command line is told from a directory
    /// that is no Node version at all.
    #[test]
    fn a_node_version_without_a_command_line_is_recognized_by_its_package() {
        let root = super::super::testing::Scratch::new("node-tree");
        let tree = root.path();
        assert_eq!(without_command_line(tree), None);
        std::fs::create_dir_all(tree.join("src")).unwrap();
        std::fs::write(tree.join("src").join("server.js"), "").unwrap();
        assert_eq!(without_command_line(tree), None, "no package");
        std::fs::write(tree.join("package.json"), r#"{"name":"another","version":"0.2.0"}"#).unwrap();
        assert_eq!(without_command_line(tree), None, "another package");
        std::fs::write(tree.join("package.json"), r#"{"name":"browser-terminal","version":"0.2.0"}"#).unwrap();
        assert_eq!(without_command_line(tree).as_deref(), Some("0.2.0"));
        // Its own script takes down whatever has the product's name: named
        // where it is there and that is this tree's, not otherwise.
        let own = format!("the LaunchAgent \"{}\" starts /opt/homebrew/bin/node {}", crate::autostart::VALUE_NAME, tree.join("src").join("server.js").display());
        let says = |registered: &[String]| {
            let said = no_command_line(tree, "0.2.0", registered);
            assert!(said.contains("without --from-node") && said.contains("Nothing was changed."), "{said}");
            said.contains("install-service.js")
        };
        assert!(!says(&[own.clone()]), "there is no such script");
        std::fs::create_dir_all(tree.join("scripts")).unwrap();
        std::fs::write(tree.join("scripts").join("install-service.js"), "").unwrap();
        assert_eq!(says(&[own]), cfg!(not(windows)));
        assert!(!says(&[]) && !says(&["the LaunchAgent \"x\" starts /another/tree/src/server.js".into()]));
        // With the command line it is an ordinary tree.
        std::fs::write(tree.join("src").join("tray.js"), "").unwrap();
        assert_eq!(without_command_line(tree), None);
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
