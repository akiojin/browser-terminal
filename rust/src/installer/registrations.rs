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
//!   `autostart off` removes).
//!
//! Nothing is changed here. Other systems: not implemented yet.

use crate::autostart::{self, Place};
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
}

impl Found {
    pub fn node_registered(&self) -> bool {
        !self.node.is_empty()
    }
}

/// What the value under the `Run` key means.
fn of_run_value(status: autostart::Status, found: &mut Found) {
    match status {
        autostart::Status::Off => {}
        autostart::Status::On => found.entry = true,
        autostart::Status::Other(value) => found.node.push(format!("the Run value {:?} holds {value}", autostart::VALUE_NAME)),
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

/// What is registered, seen from `install`.
pub fn inspect(place: &Place, install: &Path, task: &str) -> Result<Found, String> {
    #[cfg(windows)]
    {
        let mut found = Found::default();
        if task_exists(task)? {
            found.node.push(format!("the scheduled task {task:?}"));
        }
        of_run_value(autostart::status(place, install)?, &mut found);
        Ok(found)
    }
    #[cfg(not(windows))]
    {
        let _ = (place, install, task, of_run_value as fn(autostart::Status, &mut Found));
        Err("looking at the registrations for the login is not implemented on this system yet".to_string())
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
        assert_eq!(fixture.inspect(), Found { node: vec![], entry: true });

        // Another install's entry is not this one's.
        registry::write(&fixture.place, r#""C:\elsewhere\btw.exe""#).unwrap();
        let other = fixture.inspect();
        assert!(other.node_registered() && !other.entry, "{other:?}");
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
