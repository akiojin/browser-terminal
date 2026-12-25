//! A loose copy of the Rust product: its single file, in no install, which
//! the login starts directly (BT-007 FR-30 – FR-32, Issue #249). Decisions
//! and wording only — what is done about it is in [`super::run`].
//!
//! Such a copy came about by hand (the product's file put in the place of
//! an older one). It has no slot, so it applies no updates, and no fixed
//! entry. The installer moves it into an install: the copy's own version
//! goes into a slot first and is the version before — the way back —, and
//! from there it is an install that is brought up like any other. The file
//! itself is neither changed nor removed.
//!
//! What counts as such a copy is decided without starting it: it is the
//! whole of what is registered under the product's name for the login, it
//! has the product's file name, and it holds what every build of the
//! product holds ([`super::registrations::loose_registered`]). Only a file
//! that passed all that is asked for its version, with `--launch-probe`,
//! and only where it does not serve already and say it itself.

use super::upgrade::{self, Direction};
use crate::autostart;
use bt_install::layout;
use std::path::Path;

/// How a loose copy goes into the install.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lift {
    /// An older version: it is placed, and brought up to this one.
    Up,
    /// This very program: it is placed, and served from there.
    Same,
}

/// Whether the loose copy `file` of version `version` is moved by an
/// installer of version `installer`. `same`: the two are the same bytes.
/// `Err`: why not — never down, and not over another build of the version.
pub fn lift(file: &Path, version: &str, installer: &str, same: bool) -> Result<Lift, String> {
    if same {
        return Ok(Lift::Same);
    }
    let why = match upgrade::direction(version, installer) {
        Direction::Up => return Ok(Lift::Up),
        Direction::Down => format!("newer than this installer ({installer})"),
        Direction::Same => "another build of this installer's version".to_string(),
        Direction::Unknown => format!("which cannot be compared with this installer's ({installer})"),
    };
    Err(format!(
        "the login starts a loose copy of browser-terminal, version {version} ({}), {why}: it is not replaced. Nothing was changed. \
         To move it into an install as it is, use its own installer: \"{}\" install",
        file.display(),
        file.display()
    ))
}

/// `--no-autostart`: the login would go on starting the loose copy, an
/// older version, next to the install.
pub fn has_to_be_registered(file: &Path) -> String {
    format!(
        "the login starts a loose copy of browser-terminal ({}). Moving it into an install ends with the install registered in its place; \
         run the installer without --no-autostart. Nothing was changed.",
        file.display()
    )
}

/// The installer runs in a terminal of the very server it would stop.
pub fn inside_its_session(file: &Path) -> String {
    format!(
        "this terminal belongs to the browser-terminal that would be stopped ({}): stopping it would end the installer half way. \
         Run the same command in a terminal outside browser-terminal. Nothing was changed.\n\
         このターミナルは、停止する browser-terminal のセッションです。bt の外のローカルターミナルから同じコマンドを実行してください。",
        file.display()
    )
}

/// What the login starts is the product, in a form the fixed entry cannot
/// take the place of.
pub fn unmovable(command: &str) -> String {
    format!(
        "the login starts the Rust version of browser-terminal as `{command}`. The installer takes over only a registration that is the path of one loose \
         file named {}, run at load, and nothing else. Quit that browser-terminal, take this registration ({:?}) away, and run the installer again without \
         --from-node; it then registers its own entry, or says how to where an install is there already. Nothing was changed.",
        layout::PRODUCT_FILE,
        autostart::VALUE_NAME
    )
}

/// The login starts a loose copy, and a registration of the Node version is
/// there as well: moved now, the next login would start both.
pub fn beside_the_node_version(file: &Path, node: &[String]) -> String {
    let how = if cfg!(windows) { "delete that task (`schtasks /delete /tn browser-terminal`)" } else { "move that file out of the LaunchAgents directory" };
    format!(
        "the login starts a loose copy of the Rust version ({}) and the Node version as well: {}. Take the Node version's registration away first — {how} — and \
         end its server if it runs; then run the installer without --from-node. Nothing was changed.",
        file.display(),
        node.join("; ")
    )
}

/// The login starts a loose copy, and something else has the port — whatever
/// it is, it has to go first. `who`: its pid and file, if it says one.
pub fn port_is_taken(file: &Path, address: &str, who: Option<(u32, Option<&Path>)>) -> String {
    let who = who.map(|(pid, image)| format!(", pid {pid}{}", image.map(|image| format!(", running from {}", image.display())).unwrap_or_default())).unwrap_or_default();
    format!(
        "something else than the copy of browser-terminal the login starts ({}) answers on the configured port ({address}{who}). \
         Stop it first, and run the installer again. Nothing was changed.",
        file.display()
    )
}

/// The loose copy does not answer, and a product is alive that has the data.
pub fn alive_without_serving(file: &Path, why: &str) -> String {
    format!(
        "a browser-terminal is running but does not answer on the configured port (its server is stopped, or the config was changed), and the new version \
         could not start next to it: {why} The login starts {}. Quit what runs — the tray menu's Quit — and run the installer again. Nothing was changed.",
        file.display()
    )
}

/// A copy of the Rust version serves that the login does not start, on a
/// machine of the Node version: it is in the way of a first install and of the
/// switch alike.
pub fn quit_it_first(version: &str, pid: u32, image: &Path) -> String {
    format!(
        "a copy of the Rust version of browser-terminal, {version} (pid {pid}), serves on the configured port, and it is not what the login starts: it runs \
         from {}. Quit it first — the tray menu's Quit — and run the same command again. Nothing was changed.",
        image.display()
    )
}

/// An install is in the directory already, and the loose copy that serves —
/// or that nothing serves for — is not a version it could go back to.
pub fn another_install(file: &Path, dir: &Path) -> String {
    format!(
        "the login starts a loose copy of browser-terminal ({}), and there is an install in {} already which does not hold that copy: brought up there, a \
         failure could not go back to it. Name a directory without an install with --dir; the copy is moved into an install of its own there. Nothing was changed.",
        file.display(),
        dir.display()
    )
}

/// The switch from the Node version was asked for, and the login starts a
/// loose copy of the Rust version.
pub fn is_not_the_node_version(file: &Path) -> String {
    format!(
        "the login starts a loose copy of the Rust version ({}), not the Node version: run the installer without --from-node. Nothing was changed.",
        file.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_loose_copy_is_lifted_up_or_as_it_is_and_never_down() {
        let file = Path::new("/x/browser-terminal");
        assert_eq!(lift(file, "0.5.4", "0.5.7", false), Ok(Lift::Up));
        assert_eq!(lift(file, "0.5.4", "0.5.6-rc.4", false), Ok(Lift::Up));
        // The loose file run as its own installer.
        assert_eq!(lift(file, "0.5.7", "0.5.7", true), Ok(Lift::Same));
        for (version, says) in [("0.5.8", "newer"), ("0.5.7", "another build"), ("what", "cannot be compared")] {
            let why = lift(file, version, "0.5.7", false).unwrap_err();
            assert!(why.contains(says) && why.contains("Nothing was changed.") && why.ends_with("\"/x/browser-terminal\" install"), "{why}");
        }
    }

    /// As for every state of the Rust version (FR-26).
    #[test]
    fn what_is_said_about_a_loose_copy_names_it_and_does_not_send_to_the_node_version() {
        let file = Path::new("/x y/browser-terminal");
        for said in [has_to_be_registered(file), inside_its_session(file), port_is_taken(file, "127.0.0.1:1", None), alive_without_serving(file, "PID 1."), another_install(file, Path::new("/an install"))] {
            assert!(said.contains("/x y/browser-terminal") && said.contains("Nothing was changed."), "{said}");
            assert!(!said.contains("Node") && !said.contains("--from-node"), "{said}");
        }
        // Where the Node version is named, never as the way out.
        for said in [is_not_the_node_version(file), unmovable("/x y/browser-terminal --config z"), beside_the_node_version(file, &["the agent".into()])] {
            assert!(said.contains("/x y/browser-terminal") && said.contains("without --from-node") && said.contains("Nothing was changed."), "{said}");
        }
    }
}
