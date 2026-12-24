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

use super::upgrade;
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
    match upgrade::refusal(version, installer, file) {
        None => Ok(Lift::Up),
        Some(why) => Err(why),
    }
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
            assert!(why.contains(says) && why.ends_with("Nothing was changed."), "{why}");
        }
    }

    /// As for every state of the Rust version (FR-26).
    #[test]
    fn what_is_said_about_a_loose_copy_names_it_and_does_not_send_to_the_node_version() {
        let file = Path::new("/x y/browser-terminal");
        for said in [has_to_be_registered(file), inside_its_session(file)] {
            assert!(said.contains("/x y/browser-terminal") && said.contains("Nothing was changed."), "{said}");
            assert!(!said.contains("Node") && !said.contains("--from-node"), "{said}");
        }
        assert!(is_not_the_node_version(file).contains("without --from-node"));
    }
}
