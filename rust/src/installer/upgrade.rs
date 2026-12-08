//! An install of another version: what the installer finds, and what it
//! says (BT-007 FR-19 – FR-25, Issue #127). Decisions and wording only —
//! what is done about them is in [`super::run`].
//!
//! The installer is a version of the product. Where an install of another
//! version is, it brings that install up to its own: the product goes
//! into a free slot, the selection record is replaced as an update's
//! commit replaces it, the version that runs is stopped — with the user's
//! consent, if it serves — and the new one is started through the fixed
//! entry. It never takes an install down, and it never ends a process
//! that is not this install's product.

use crate::update::version::Version;
use bt_install::layout;
use bt_install::selection::Slot;
use std::path::Path;

/// This installer's version against the installed one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// The installer is newer: the install is brought up.
    Up,
    /// The same version in another file (another build of it).
    Same,
    /// The installed version is newer.
    Down,
    /// One of the two is not a version.
    Unknown,
}

pub fn direction(installed: &str, installer: &str) -> Direction {
    match (Version::parse(installed), Version::parse(installer)) {
        (Some(installed), Some(installer)) => match installer.cmp(&installed) {
            std::cmp::Ordering::Greater => Direction::Up,
            std::cmp::Ordering::Equal => Direction::Same,
            std::cmp::Ordering::Less => Direction::Down,
        },
        _ => Direction::Unknown,
    }
}

/// The slot of `install` the program file `image` is the product of;
/// `None` for a file anywhere else. Both are resolved first (links, case,
/// short names), so two spellings of one place compare equal. `image` is
/// what the SYSTEM says a process runs from: this is how "the product of
/// this install" is told from everything else that may answer on a port —
/// the Node version, another install's product, a stranger that says
/// "browser-terminal".
pub fn slot_of(image: &Path, install: &Path) -> Option<Slot> {
    let image = std::fs::canonicalize(image).ok()?;
    let install = std::fs::canonicalize(install).ok()?;
    let (of, slot) = layout::install_of_product(&image)?;
    (of == install && image.file_name()? == layout::PRODUCT_FILE).then_some(slot)
}

/// Why an install is not brought up, when the versions say so. `None`:
/// it is.
pub fn refusal(installed: &str, installer: &str, install: &Path) -> Option<String> {
    let nothing = "Nothing was changed.";
    let here = install.display();
    match direction(installed, installer) {
        Direction::Up => None,
        Direction::Down => Some(format!(
            "version {installed} is installed in {here}, and it is newer than this installer ({installer}): an installer does not take an install down. {nothing}"
        )),
        Direction::Same => Some(format!(
            "version {installed} is installed in {here} already, from another file than this installer's (another build of the same version); it is not replaced. {nothing}"
        )),
        Direction::Unknown => Some(format!(
            "what is installed in {here} calls itself version {installed:?}, which cannot be compared with this installer's {installer}; it is not replaced. {nothing}"
        )),
    }
}

/// Something answers on the configured port, and it is not a product of
/// the Rust version at all (it names no process of its own).
pub fn stranger(address: &str) -> String {
    format!(
        "something that is not the Rust version of browser-terminal answers on the configured port ({address}). \
         If it is the Node version, switch from it with --from-node <its tree>; anything else has to give up the port first. Nothing was changed."
    )
}

/// A Rust product answers on the configured port, and it is not the
/// product of the install in `install`.
pub fn elsewhere(version: &str, pid: u32, image: Option<&Path>, install: &Path) -> String {
    let from = image.map(|image| format!("it runs from {}", image.display())).unwrap_or_else(|| "where it runs from cannot be seen".to_string());
    format!(
        "browser-terminal {version} (pid {pid}) serves on the configured port, and it is not the product of the install in {}: {from}. \
         It belongs to another install or is a copy run by hand; name its install with --dir, or stop it first. Nothing was changed.",
        install.display()
    )
}

/// The login starts the fixed entry of another install than `install`.
pub fn registered_elsewhere(entry: &Path, install: &Path) -> String {
    format!(
        "the login starts browser-terminal from another install ({}), not from {}. Name that install with --dir, or turn its start at login off first \
         (its tray menu, or `autostart off`). Nothing was changed.",
        entry.display(),
        install.display()
    )
}

/// A product of this install is alive and does not answer on the port.
pub fn alive_without_serving(install: &Path) -> String {
    format!(
        "a browser-terminal of the install in {} is running but does not answer on the configured port (its server is stopped, or it is just starting). \
         Quit it — the tray menu's Quit — and run the installer again. Nothing was changed.",
        install.display()
    )
}

/// An update is on trial in this install right now.
pub fn on_trial(install: &Path) -> String {
    format!("an update is being applied in {} right now; run the installer again when that is over. Nothing was changed.", install.display())
}

#[cfg(test)]
mod tests {
    use super::super::testing::Scratch;
    use super::*;

    #[test]
    fn an_installer_brings_an_install_up_and_never_down() {
        assert_eq!(direction("0.5.0", "0.5.1"), Direction::Up);
        assert_eq!(direction("0.5.1-rc.1", "0.5.1"), Direction::Up);
        assert_eq!(direction("0.5.1-rc.1", "0.5.1-rc.2"), Direction::Up);
        assert_eq!(direction("0.5.1", "0.5.1"), Direction::Same);
        assert_eq!(direction("0.5.2", "0.5.1"), Direction::Down);
        assert_eq!(direction("0.5.1", "0.5.1-rc.2"), Direction::Down);
        assert_eq!(direction("something", "0.5.1"), Direction::Unknown);
        assert_eq!(direction("", "0.5.1"), Direction::Unknown);
    }

    /// Issue #127: none of what the installer says about an install of
    /// the Rust version sends the user to the Node version.
    #[test]
    fn what_is_said_about_a_rust_install_does_not_name_the_node_version() {
        let install = Path::new("the install");
        assert_eq!(refusal("0.5.0", "0.5.1", install), None);
        let said = [
            refusal("0.5.2", "0.5.1", install).unwrap(),
            refusal("0.5.1", "0.5.1", install).unwrap(),
            refusal("?", "0.5.1", install).unwrap(),
            elsewhere("0.5.0", 42, Some(Path::new("somewhere/browser-terminal")), install),
            elsewhere("0.5.0", 42, None, install),
            alive_without_serving(install),
            registered_elsewhere(Path::new("elsewhere/btw.exe"), install),
            on_trial(install),
        ];
        for line in &said {
            assert!(!line.contains("Node") && !line.contains("--from-node") && !line.contains("update apply"), "{line}");
            assert!(line.ends_with("Nothing was changed."), "{line}");
        }
        assert!(said[0].contains("version 0.5.2") && said[0].contains("newer"), "{}", said[0]);
        assert!(said[3].contains("pid 42") && said[3].contains("somewhere"), "{}", said[3]);
        // Only where nothing says that it is the Rust version is the Node
        // version named — as one possibility.
        let unknown = stranger("127.0.0.1:17337");
        assert!(unknown.contains("If it is the Node version") && unknown.contains("--from-node") && unknown.contains("127.0.0.1:17337"), "{unknown}");
    }

    #[test]
    fn only_a_product_file_in_a_slot_of_this_install_is_this_installs() {
        let root = Scratch::new("upgrade");
        let install = root.path().join("the install");
        let other = root.path().join("another install");
        for dir in [&install, &other] {
            for slot in [Slot::A, Slot::B] {
                let file = layout::product_path(dir, slot);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(&file, b"product").unwrap();
            }
        }
        assert_eq!(slot_of(&layout::product_path(&install, Slot::A), &install), Some(Slot::A));
        assert_eq!(slot_of(&layout::product_path(&install, Slot::B), &install), Some(Slot::B));
        // Another spelling of the same place.
        let spelled = install.join("slots").join("..").join("slots").join("b").join(layout::PRODUCT_FILE);
        assert_eq!(slot_of(&spelled, &install), Some(Slot::B));
        // Another install's product, a file that is not there, a file
        // that is not the product, a file outside the slots.
        assert_eq!(slot_of(&layout::product_path(&other, Slot::A), &install), None);
        assert_eq!(slot_of(&layout::product_path(&install, Slot::C), &install), None);
        let stray = layout::product_path(&install, Slot::A).with_file_name("node.exe");
        std::fs::write(&stray, b"x").unwrap();
        assert_eq!(slot_of(&stray, &install), None);
        std::fs::write(install.join(layout::PRODUCT_FILE), b"x").unwrap();
        assert_eq!(slot_of(&install.join(layout::PRODUCT_FILE), &install), None);
    }
}
