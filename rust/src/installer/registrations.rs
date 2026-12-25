//! What is registered for the login (BT-007 FR-9 step 6, AC-6, AC-14):
//! looked at directly, in every form the Node version can have used —
//! not asked of the Node version, whose `status` takes the Rust entry's
//! registration for its own (see [`super::node`]).
//!
//! Windows, the Node version's forms:
//!
//! * the scheduled task `browser-terminal` (at logon, `wscript.exe` with
//!   the wrapper script);
//! * the value `browser-terminal` under the user's `Run` key — the
//!   fallback where the task could not be created. The Rust entry is
//!   registered under this very value, so what the value HOLDS decides:
//!   this install's entry is the entry's registration, anything else
//!   counts as the Node version's (it is what the Node version's
//!   `autostart off` removes) — but for the Rust product itself: another
//!   install's entry, or a loose copy of the product.
//!
//! macOS, the Node version's forms — LaunchAgents of the user, two labels:
//!
//! * `com.browser-terminal` (it starts the app, `tray.js`; older: the
//!   server). The Rust entry is registered under this very label, so —
//!   as with the `Run` value — what the agent NAMES decides: this
//!   install's entry is the entry's registration, anything else counts
//!   as the Node version's (it is what its `autostart off` removes);
//! * `com.akiojin.browser-terminal` (the older registration of
//!   `server.js`), which the Node version's `autostart off` does not
//!   know. Left where it is, it would start the Node server at the next
//!   login, next to the Rust version. [`set_aside_server_agent`] takes
//!   it out of the directory the system reads — the one thing here that
//!   changes anything.
//!
//! Only files ending in `.plist` are agents: a copy somebody renamed
//! (`….plist.disabled`) is not read by the system and not counted here.
//!
//! Linux: not implemented yet.

use crate::autostart::{self, Place};
use bt_install::layout;
use std::path::Path;

/// The Node version's scheduled task.
pub const NODE_TASK: &str = "browser-terminal";

/// The task to look for. A debug build can be pointed at another name
/// (`BT_DEBUG_NODE_TASK`), so that tests never depend on what the machine
/// they run on has registered.
pub fn node_task() -> String {
    std::env::var("BT_DEBUG_NODE_TASK").ok().filter(|name| cfg!(debug_assertions) && !name.is_empty()).unwrap_or_else(|| NODE_TASK.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Found {
    /// The Node version's registrations that are there, each described.
    pub node: Vec<String>,
    /// The fixed entry of this install is registered.
    pub entry: bool,
    /// The fixed entry of ANOTHER install is registered: the Rust
    /// version, somewhere else — not the Node version (Issue #127).
    pub elsewhere: Option<std::path::PathBuf>,
    /// A loose copy of the Rust product is registered: its file, in no
    /// install's slot (Issue #249; BT-007 FR-30).
    pub loose: Option<std::path::PathBuf>,
    /// The Rust product is registered in another form — with arguments, not
    /// run at load, a slot's file, a file of another name —, which the
    /// installer does not take over (FR-30): the command.
    pub unmovable: Option<String>,
}

/// The one program a registered command is, if it is an absolute path and
/// nothing else.
fn whole_program(command: &str) -> Option<&Path> {
    let command = command.trim();
    let program = command.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')).filter(|inner| !inner.contains('"')).unwrap_or(command);
    Some(Path::new(program)).filter(|path| path.is_absolute())
}

fn is_named(path: &Path, wanted: &str) -> bool {
    path.file_name().and_then(|name| name.to_str()).is_some_and(|name| if cfg!(windows) { name.eq_ignore_ascii_case(wanted) } else { name == wanted })
}

/// The loose copy of the product that what is registered starts, if it
/// starts one: the product's file and nothing else, in no slot, and a
/// build of the product by what the file holds — it is read, not started
/// ([`crate::install::is_product_file`]). A program that only has the name
/// is not one, nor is a command with arguments (the fixed entry that is to
/// take its place passes none on).
pub fn loose_registered(command: &str) -> Option<std::path::PathBuf> {
    let path = whole_program(command).filter(|path| is_named(path, layout::PRODUCT_FILE))?;
    // Where the file is, not how it is spelled: a link may lead into a slot
    // (and Windows knows a directory by any case).
    let file = std::fs::canonicalize(path).ok()?;
    (layout::install_of_product(&file).is_none() && crate::install::is_product_file(&file)).then(|| path.to_path_buf())
}

/// The product's file that a registered command starts, whatever else the
/// command says and whatever the file is called (a release's has its version
/// in the name) and wherever it is; read, not started, as above. (The line
/// does not say where a path with a space in it ends: the file that is there
/// says it.)
pub fn product_started(command: &str) -> Option<std::path::PathBuf> {
    let command = command.trim();
    let is_product = |path: &Path| path.is_absolute() && crate::install::is_product_file(path);
    if let Some(rest) = command.strip_prefix('"') {
        return rest.split('"').next().map(Path::new).filter(|path| is_product(path)).map(Path::to_path_buf);
    }
    let ends = command.match_indices(' ').map(|(at, _)| at).chain([command.len()]);
    ends.map(|end| Path::new(&command[..end])).find(|path| is_product(path)).map(Path::to_path_buf)
}

/// The fixed entry what is registered starts, if it starts one: the
/// program is named as the entry the login uses is (`btw.exe`; elsewhere
/// `bt`), and it is the whole of the command. The Node version registers
/// a script host or `node` with a script, never this.
pub fn entry_registered(command: &str) -> Option<std::path::PathBuf> {
    let path = whole_program(command)?;
    is_named(path, if cfg!(windows) { "btw.exe" } else { "bt" }).then(|| path.to_path_buf())
}

/// What is registered under the product's name and is not this install's
/// entry: another install's entry, the product itself — a loose copy, or in
/// a form that is not taken over —, or the Node version's.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
fn of_other(value: String, described: String, found: &mut Found) {
    if let Some(entry) = entry_registered(&value) {
        found.elsewhere = Some(entry);
    } else if let Some(file) = loose_registered(&value) {
        found.loose = Some(file);
    } else if product_started(&value).is_some() {
        found.unmovable = Some(value);
    } else {
        found.node.push(described);
    }
}

impl Found {
    pub fn node_registered(&self) -> bool {
        !self.node.is_empty()
    }
}

/// The login (also) starts the Node version, and the switch cannot take that
/// away: how to; empty where nothing of the Node version is registered. Where
/// the Rust version is in `install` (with its selection record, without which
/// its commands do nothing), the entry's own command replaces what is
/// under the product's name; otherwise that is taken away, and a first install
/// registers the entry. The Node version's `autostart off` is named for the
/// scheduled task alone, which only that takes away: on macOS it unloads the
/// job of that name, which may be the Rust version that serves.
pub fn way_out(found: &Found, place: &Place, install: &Path, cli: &Path) -> String {
    if !found.node_registered() {
        return String::new();
    }
    let is_task = |one: &&String| one.starts_with(TASK_IS);
    let is_older = |one: &&String| one.contains(NODE_SERVER_AGENT);
    let task = found.node.iter().any(|one| is_task(&one));
    let older = found.node.iter().any(|one| is_older(&one));
    let under_the_name = found.node.iter().any(|one| !is_task(&one) && !is_older(&one));
    let entry = install.join(super::upgrade::BT);
    let mut steps = Vec::new();
    if task {
        // (Without the Node version's tree, the system's own command.)
        steps.push(if cli.is_file() { format!("run `node \"{}\" autostart off`", cli.display()) } else { format!("run `schtasks /delete /tn {NODE_TASK}`") });
    }
    if older {
        steps.push(format!("move {NODE_SERVER_AGENT}.plist out of the LaunchAgents directory"));
    }
    if entry.is_file() && bt_install::selection::read(install).is_ok() {
        if task || !found.entry {
            steps.push(format!("run `\"{}\" autostart on`", entry.display()));
        }
    } else if under_the_name {
        steps.push(if cfg!(windows) {
            format!("run `reg delete \"HKCU\\{}\" /v {}`", place.key, place.value)
        } else {
            format!("move {}.plist out of the LaunchAgents directory", place.value)
        });
    }
    format!("The Node version is still registered for the login ({}). To take that away: {}.", found.node.join("; "), steps.join(", then "))
}

/// How a scheduled task is described in [`Found::node`].
const TASK_IS: &str = "the scheduled task";

/// What the value under the `Run` key means.
#[cfg_attr(not(windows), allow(dead_code))]
fn of_run_value(status: autostart::Status, found: &mut Found) {
    match status {
        autostart::Status::Off => {}
        autostart::Status::On => found.entry = true,
        autostart::Status::Other(value) => {
            let described = format!("the Run value {:?} holds {value}", autostart::VALUE_NAME);
            of_other(value, described, found)
        }
    }
}

#[cfg(windows)]
fn task_exists(name: &str) -> Result<bool, String> {
    use std::os::windows::process::CommandExt;
    let ran = std::process::Command::new("schtasks")
        .args(["/query", "/tn", name])
        .stdin(std::process::Stdio::null())
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output()
        .map_err(|e| format!("the scheduled tasks cannot be asked: {e}"))?;
    Ok(ran.status.success())
}

/// macOS: the label of the Node version's older agent, the one that
/// starts `server.js`.
pub const NODE_SERVER_AGENT: &str = "com.akiojin.browser-terminal";

/// The file of the older agent, in the directory `place` names.
#[cfg(target_os = "macos")]
fn server_agent_file(place: &Place) -> std::path::PathBuf {
    Path::new(&place.key).join(format!("{NODE_SERVER_AGENT}.plist"))
}

/// What is registered, seen from `install`.
pub fn inspect(place: &Place, install: &Path, task: &str) -> Result<Found, String> {
    #[cfg(windows)]
    {
        let mut found = Found::default();
        if task_exists(task)? {
            found.node.push(format!("{TASK_IS} {task:?}"));
        }
        of_run_value(autostart::status(place, install)?, &mut found);
        Ok(found)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = task;
        let mut found = Found::default();
        match autostart::status(place, install)? {
            autostart::Status::Off => {}
            autostart::Status::On => found.entry = true,
            autostart::Status::Other(program) => {
                let described = format!("the LaunchAgent {:?} starts {program}", autostart::VALUE_NAME);
                of_other(program, described, &mut found)
            }
        }
        let older = server_agent_file(place);
        match std::fs::symlink_metadata(&older) {
            Ok(_) => found.node.push(format!("the LaunchAgent {NODE_SERVER_AGENT:?} ({})", older.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{} cannot be looked at: {e}", older.display())),
        }
        Ok(found)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (place, install, task);
        Err("looking at the registrations for the login is not implemented on this system yet".to_string())
    }
}

/// macOS: take the Node version's older agent (`com.akiojin.browser-terminal`)
/// out of the directory the system reads at login, into `into` — moved,
/// not deleted. Returns where it went; `None` if there was none. Nothing
/// is asked of launchd: the agent starts nothing once its file is gone.
/// Other systems have no such registration.
pub fn set_aside_server_agent(place: &Place, into: &Path) -> Result<Option<std::path::PathBuf>, String> {
    #[cfg(target_os = "macos")]
    {
        let from = server_agent_file(place);
        if std::fs::symlink_metadata(&from).is_err() {
            return Ok(None);
        }
        std::fs::create_dir_all(into).map_err(|e| format!("{} cannot be created: {e}", into.display()))?;
        let mut to = into.join(format!("{NODE_SERVER_AGENT}.plist"));
        if to.exists() {
            // (Kept by an earlier switch.)
            to = into.join(format!("{}-{NODE_SERVER_AGENT}.plist", crate::update::now_ms()));
        }
        // (A copy and a removal where a rename cannot be: another volume.)
        std::fs::rename(&from, &to)
            .or_else(|_| std::fs::copy(&from, &to).and_then(|_| std::fs::remove_file(&from)))
            .map_err(|e| format!("{} cannot be moved to {}: {e}", from.display(), to.display()))?;
        Ok(Some(to))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (place, into);
        Ok(None)
    }
}

/// Keep what is registered under the product's name before the fixed entry
/// takes its place: a copy in `into` (macOS: the agent's file as it is — one
/// written by hand may say more than this product reads; Windows: the text of
/// the value). Returns the copy's path; `None` if nothing is registered.
pub fn keep_copy(place: &Place, into: &Path) -> Result<Option<std::path::PathBuf>, String> {
    let Some(registered) = autostart::registry::read(place)? else { return Ok(None) };
    std::fs::create_dir_all(into).map_err(|e| format!("{} cannot be created: {e}", into.display()))?;
    #[cfg(target_os = "macos")]
    let (name, bytes) = {
        let _ = registered;
        let file = autostart::registry::file(place);
        (format!("{}.plist", place.value), std::fs::read(&file).map_err(|e| format!("{} cannot be read: {e}", file.display()))?)
    };
    #[cfg(not(target_os = "macos"))]
    let (name, bytes) = (format!("{}.txt", place.value), format!("{registered}\r\n").into_bytes());
    let to = into.join(format!("{}-{name}", crate::update::now_ms()));
    std::fs::write(&to, bytes).map_err(|e| format!("{} cannot be written: {e}", to.display()))?;
    Ok(Some(to))
}

#[cfg(test)]
mod loose_tests {
    use super::super::testing::Scratch;
    use super::*;

    fn seen(command: &str) -> Found {
        let mut found = Found::default();
        of_other(command.to_string(), "described".into(), &mut found);
        found
    }

    /// Issue #249: the login starts the single binary itself. That is not
    /// the Node version — if the file is the product, not if it only has
    /// its name.
    #[test]
    fn a_registered_loose_product_is_neither_the_node_version_nor_an_entry() {
        let root = Scratch::new("loose");
        let dir = root.path().join("x y").join("browser-terminal");
        std::fs::create_dir_all(dir.join("slots").join("a")).unwrap();
        let loose = dir.join(layout::PRODUCT_FILE);
        let holds = b"\0 BT_LAUNCHER_VERSION \0 probe=ok\nproduct_version= \0";
        std::fs::write(&loose, holds).unwrap();
        let command = loose.display().to_string();
        let expected = Found { loose: Some(loose.clone()), ..Found::default() };
        assert_eq!(seen(&command), expected);
        assert_eq!(seen(&format!("\"{command}\"")), expected);
        assert!(!seen(&command).node_registered());

        // The product, but not a loose file and nothing else: with
        // arguments, not run at load, in a slot, a link into a slot. It is
        // not taken over, and not called the Node version either.
        let slotted = layout::product_path(&dir, bt_install::selection::Slot::A);
        std::fs::write(&slotted, holds).unwrap();
        let mut forms = vec![format!("{command} --config x"), format!("\"{command}\" --config \"x y\""), format!("{command} (not run at load)"), slotted.display().to_string()];
        // Under the name a release gives its file.
        let downloaded = dir.join("browser-terminal-0.5.6-macos-arm64");
        std::fs::write(&downloaded, holds).unwrap();
        forms.push(downloaded.display().to_string());
        #[cfg(unix)]
        {
            let link = root.path().join("linked").join(layout::PRODUCT_FILE);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&slotted, &link).unwrap();
            forms.push(link.display().to_string());
        }
        for form in forms {
            assert_eq!(seen(&form), Found { unmovable: Some(form.clone()), ..Found::default() }, "{form}");
        }

        // Relative, not there, another program's argument.
        for other in [
            layout::PRODUCT_FILE.to_string(),
            dir.join("missing").join(layout::PRODUCT_FILE).display().to_string(),
            format!("/opt/homebrew/bin/node {command}"),
        ] {
            assert_eq!(seen(&other), Found { node: vec!["described".into()], ..Found::default() }, "{other}");
        }
        // The name alone: somebody else's program.
        std::fs::write(&loose, b"#!/bin/sh\nexec something else\n").unwrap();
        assert_eq!(seen(&command), Found { node: vec!["described".into()], ..Found::default() });
    }
}

#[cfg(test)]
mod way_out_tests {
    use super::*;

    #[test]
    fn only_what_the_entry_does_not_replace_is_taken_away_by_other_means() {
        let root = super::super::testing::Scratch::new("way-out");
        let install = root.path();
        std::fs::write(install.join(super::super::upgrade::BT), "").unwrap();
        bt_install::selection::write(install, &bt_install::selection::Selection::new(bt_install::selection::Slot::A, None).unwrap()).unwrap();
        // (A file that is there.)
        let cli = &std::env::current_exe().unwrap();
        let place = autostart::Place { key: "the key".into(), value: "the.value".into() };
        let found = |node: &[&str], entry: bool| Found { node: node.iter().map(|one| one.to_string()).collect(), entry, ..Found::default() };
        let said = |node: &[&str], entry: bool| way_out(&found(node, entry), &place, install, cli);
        let older = format!("the LaunchAgent {NODE_SERVER_AGENT:?} (/x/y.plist)");
        assert_eq!(said(&[], false), "");
        let under_the_name = said(&["the LaunchAgent \"com.browser-terminal\" starts node"], false);
        assert!(under_the_name.contains("autostart on") && !under_the_name.contains("autostart off") && !under_the_name.contains("move "), "{under_the_name}");
        let agent = said(&[&older], true);
        assert!(agent.contains("move com.akiojin") && !agent.contains("autostart o"), "{agent}");
        // The Node version's command takes the entry's registration as well.
        let task = said(&["the scheduled task \"browser-terminal\""], true);
        assert!(task.contains("autostart off`, then run") && task.contains("autostart on"), "{task}");
        let gone = way_out(&found(&["the scheduled task \"browser-terminal\""], false), &place, install, Path::new("no/src/tray.js"));
        assert!(gone.contains("schtasks /delete /tn browser-terminal") && !gone.contains("autostart off"), "{gone}");
        // No install yet: what is under the name is taken away itself.
        let first = way_out(&found(&["the LaunchAgent \"com.browser-terminal\" starts node"], false), &place, Path::new("no install"), cli);
        assert!(first.contains(if cfg!(windows) { "reg delete \"HKCU\\the key\" /v the.value" } else { "move the.value.plist" }) && !first.contains("autostart o"), "{first}");
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_tests {
    use super::*;
    use crate::autostart::registry;

    struct Fixture {
        root: std::path::PathBuf,
        place: Place,
        install: std::path::PathBuf,
    }

    impl Fixture {
        fn new() -> Fixture {
            let root = std::env::temp_dir().join(format!("bt 登録 {}", uuid::Uuid::new_v4().simple()));
            let (agents, install) = (root.join("LaunchAgents"), root.join("the install"));
            std::fs::create_dir_all(&agents).unwrap();
            std::fs::create_dir_all(&install).unwrap();
            std::fs::write(autostart::entry(&install), b"entry").unwrap();
            Fixture { place: Place { key: agents.to_string_lossy().into_owned(), value: autostart::VALUE_NAME.to_string() }, root, install }
        }

        fn agents(&self) -> std::path::PathBuf {
            Path::new(&self.place.key).to_path_buf()
        }

        fn inspect(&self) -> Found {
            inspect(&self.place, &self.install, "no task here").unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// The Node version's agent as it writes it.
    fn node_agent(label: &str, script: &str) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n<dict>\n  <key>Label</key>\n  <string>{label}</string>\n  <key>ProgramArguments</key>\n  <array>\n    \
             <string>/opt/homebrew/bin/node</string>\n    <string>/Users/x y/tools/browser-terminal/src/{script}</string>\n  </array>\n  <key>RunAtLoad</key>\n  <true/>\n</dict>\n</plist>\n"
        )
    }

    #[test]
    fn nothing_registered_is_nothing_found() {
        let fixture = Fixture::new();
        assert_eq!(fixture.inspect(), Found::default());
        assert_eq!(set_aside_server_agent(&fixture.place, &fixture.root.join("aside")), Ok(None));
        assert!(!fixture.root.join("aside").exists());
    }

    #[test]
    fn the_agent_is_the_entrys_or_the_node_versions_by_what_it_starts() {
        let fixture = Fixture::new();
        std::fs::write(fixture.agents().join("com.browser-terminal.plist"), node_agent("com.browser-terminal", "tray.js")).unwrap();
        let found = fixture.inspect();
        assert!(found.node_registered() && !found.entry, "{found:?}");
        assert_eq!(found.node.len(), 1);
        assert!(found.node[0].contains("node"), "{found:?}");

        // This install's entry — under the same label.
        registry::remove(&fixture.place).unwrap();
        autostart::set(&fixture.place, &fixture.install, true).unwrap();
        assert_eq!(fixture.inspect(), Found { entry: true, ..Found::default() });

        // Another install's entry — the Rust version somewhere else, not
        // the Node version (Issue #127).
        registry::remove(&fixture.place).unwrap();
        let other = fixture.root.join("another install");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::copy(fixture.install.join("bt"), other.join("bt")).unwrap();
        autostart::set(&fixture.place, &other, true).unwrap();
        let found = fixture.inspect();
        assert!(!found.node_registered() && !found.entry, "{found:?}");
        assert_eq!(found.elsewhere.as_deref().and_then(|entry| entry.parent()), Some(other.as_path()), "{found:?}");
    }

    #[test]
    fn a_registered_command_is_an_entry_only_if_it_is_nothing_but_the_entry() {
        let entry = if cfg!(windows) { r"C:\Users\x y\AppData\Local\browser-terminal\btw.exe" } else { "/Users/x y/.local/share/browser-terminal/bt" };
        assert_eq!(entry_registered(entry).as_deref(), Some(Path::new(entry)));
        assert_eq!(entry_registered(&format!("\"{entry}\"")).as_deref(), Some(Path::new(entry)));
        for node in [
            r#"wscript.exe "C:\Users\x\AppData\Roaming\browser-terminal\start-browser-terminal.vbs""#,
            "/opt/homebrew/bin/node",
            "/usr/local/bin/node /Users/x/browser-terminal/src/tray.js",
            "btw.exe",
            "bt",
            "",
        ] {
            assert_eq!(entry_registered(node), None, "{node}");
        }
    }

    #[test]
    fn the_older_agent_is_a_node_registration_of_its_own_and_can_be_set_aside() {
        let fixture = Fixture::new();
        let older = fixture.agents().join("com.akiojin.browser-terminal.plist");
        let text = node_agent("com.akiojin.browser-terminal", "server.js");
        std::fs::write(&older, &text).unwrap();
        // A copy somebody renamed is no agent.
        std::fs::write(fixture.agents().join("com.browser-terminal.plist.disabled"), node_agent("com.browser-terminal", "tray.js")).unwrap();
        autostart::set(&fixture.place, &fixture.install, true).unwrap();

        let found = fixture.inspect();
        assert!(found.entry, "{found:?}");
        assert_eq!(found.node.len(), 1, "{found:?}");
        assert!(found.node[0].contains("com.akiojin.browser-terminal"), "{found:?}");

        let aside = fixture.root.join("aside");
        let moved = set_aside_server_agent(&fixture.place, &aside).unwrap().expect("there was one");
        assert_eq!(moved, aside.join("com.akiojin.browser-terminal.plist"));
        assert_eq!(std::fs::read_to_string(&moved).unwrap(), text);
        assert!(!older.exists());
        assert_eq!(fixture.inspect(), Found { entry: true, ..Found::default() });
        // The entry's agent and the renamed copy are where they were.
        assert!(fixture.agents().join("com.browser-terminal.plist").is_file());
        assert!(fixture.agents().join("com.browser-terminal.plist.disabled").is_file());
        assert_eq!(set_aside_server_agent(&fixture.place, &aside), Ok(None));
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::autostart::registry;

    struct Fixture {
        root: String,
        place: Place,
        install: std::path::PathBuf,
        task: String,
    }

    impl Fixture {
        fn new() -> Fixture {
            let id = uuid::Uuid::new_v4().simple().to_string();
            let root = format!(r"Software\browser-terminal-test-{id}");
            let install = std::env::temp_dir().join(format!("bt 登録 {id}"));
            std::fs::create_dir_all(&install).unwrap();
            std::fs::write(autostart::entry(&install), b"entry").unwrap();
            Fixture { place: Place { key: format!(r"{root}\Run"), value: autostart::VALUE_NAME.to_string() }, root, install, task: format!("browser-terminal-test-{id}") }
        }

        fn inspect(&self) -> Found {
            inspect(&self.place, &self.install, &self.task).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            registry::remove_key(&self.root);
            let _ = std::fs::remove_dir_all(&self.install);
        }
    }

    #[test]
    fn nothing_registered_is_nothing_found() {
        let fixture = Fixture::new();
        assert_eq!(fixture.inspect(), Found::default());
        assert!(!fixture.inspect().node_registered());
    }

    #[test]
    fn the_run_value_is_the_entrys_or_the_node_versions_by_what_it_holds() {
        let fixture = Fixture::new();
        // The Node version's fallback form.
        registry::write(&fixture.place, r#"wscript.exe "C:\Users\x y\AppData\Roaming\browser-terminal\start-browser-terminal.vbs""#).unwrap();
        let found = fixture.inspect();
        assert!(found.node_registered() && !found.entry, "{found:?}");
        assert!(found.node[0].contains("start-browser-terminal.vbs"), "{found:?}");

        // This install's entry — which the Node version would call its own.
        autostart::set(&fixture.place, &fixture.install, true).unwrap();
        assert_eq!(fixture.inspect(), Found { entry: true, ..Found::default() });

        // Another install's entry is not this one's.
        registry::write(&fixture.place, r#""C:\elsewhere\btw.exe""#).unwrap();
        let other = fixture.inspect();
        // (Nor the Node version's: Issue #127.)
        assert!(!other.node_registered() && !other.entry, "{other:?}");
        assert_eq!(other.elsewhere.as_deref(), Some(Path::new(r"C:\elsewhere\btw.exe")), "{other:?}");
        assert_eq!(entry_registered(r"C:\elsewhere\BTW.EXE").as_deref(), Some(Path::new(r"C:\elsewhere\BTW.EXE")));
        for node in [r#"wscript.exe "C:\x\start-browser-terminal.vbs""#, r#""C:\Program Files\nodejs\node.exe" "C:\x\src\tray.js""#, "btw.exe", ""] {
            assert_eq!(entry_registered(node), None, "{node}");
        }
    }

    #[test]
    fn the_task_looked_for_is_the_node_versions_unless_a_debug_build_is_told_otherwise() {
        assert_eq!(NODE_TASK, "browser-terminal");
        // (The variable is read at each call; this test sets none.)
        if std::env::var_os("BT_DEBUG_NODE_TASK").is_none() {
            assert_eq!(node_task(), NODE_TASK);
        }
    }
}
