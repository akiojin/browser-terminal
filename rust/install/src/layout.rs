//! The install layout (BT-001) and the launcher-to-product contract.
//!
//! ```text
//! <install>/bt(.exe)                         console launcher
//! <install>/btw.exe                          Windows only: GUI-subsystem launcher
//! <install>/slots/{a,b,c}/browser-terminal(.exe)
//! <install>/selection                        the selection record
//! <install>/launcher.log                     launch traces, append-only
//! ```

use crate::selection::Slot;
use std::path::{Path, PathBuf};

pub const SLOTS_DIR: &str = "slots";
pub const LAUNCHER_LOG: &str = "launcher.log";

/// The product's file name inside a slot.
pub const PRODUCT_FILE: &str = if cfg!(windows) { "browser-terminal.exe" } else { "browser-terminal" };

/// The entry binaries of an install, in the order they are replaced: the
/// GUI entry first. It spawns and leaves, so its old file can be removed at
/// once; the console entry is usually the one the replace command runs
/// through, and its old file stays until that process ends.
pub const ENTRY_FILES: &[&str] = if cfg!(windows) { &["btw.exe", "bt.exe"] } else { &["bt"] };

/// Set by the launcher for the product it starts.
pub mod env {
    /// The launcher's version.
    pub const LAUNCHER_VERSION: &str = "BT_LAUNCHER_VERSION";
    /// Which entry started the product: `bt` or `btw`.
    pub const LAUNCHER_ENTRY: &str = "BT_LAUNCHER_ENTRY";
    /// The id of this launch; the same id is in `launcher.log`.
    pub const LAUNCH_ID: &str = "BT_LAUNCH_ID";
    /// The slot the product was started from.
    pub const LAUNCH_SLOT: &str = "BT_LAUNCH_SLOT";
    /// Why this slot: `confirmed`, or `previous:confirmed-refused:os_error=<n>`
    /// when the operating system refused to create the confirmed version.
    pub const LAUNCH_REASON: &str = "BT_LAUNCH_REASON";
}

/// The `LAUNCH_REASON` of a normal start.
pub const REASON_CONFIRMED: &str = "confirmed";
/// The prefix of the `LAUNCH_REASON` of a start from the previous generation.
pub const REASON_PREVIOUS_PREFIX: &str = "previous:";

/// The launcher's own exit codes. Every other code is the product's,
/// passed through unchanged.
pub mod exit {
    /// The selection record is missing, unreadable or malformed (or the
    /// launcher could not find its own directory). Nothing was started.
    pub const NO_SELECTION: i32 = 125;
    /// The operating system refused to create every version the record
    /// allows. Nothing was started.
    pub const NOTHING_STARTED: i32 = 126;
}

/// The product argument that makes it answer "the launch works" and exit,
/// without starting anything: `--launch-probe <report file>`. The launcher
/// interprets no arguments, so checking an entry means starting the product
/// through it; this is the harmless way to do that.
pub const PROBE_ARG: &str = "--launch-probe";

pub fn product_path(install: &Path, slot: Slot) -> PathBuf {
    install.join(SLOTS_DIR).join(slot.name()).join(PRODUCT_FILE)
}

/// The install directory and slot a product binary at `exe` belongs to:
/// `<install>/slots/<slot>/<file>`. `None` for a binary anywhere else (a
/// development build, a copy on the desktop).
pub fn install_of_product(exe: &Path) -> Option<(PathBuf, Slot)> {
    let slot_dir = exe.parent()?;
    let slot = Slot::from_name(slot_dir.file_name()?.to_str()?)?;
    let slots = slot_dir.parent()?;
    if slots.file_name()? != SLOTS_DIR {
        return None;
    }
    Some((slots.parent()?.to_path_buf(), slot))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_product_in_a_slot_knows_its_install() {
        let install = Path::new("some").join("インストール先");
        for slot in Slot::ALL {
            let exe = product_path(&install, slot);
            assert_eq!(install_of_product(&exe), Some((install.clone(), slot)));
        }
    }

    #[test]
    fn a_product_anywhere_else_has_no_install() {
        for exe in ["browser-terminal.exe", "target/debug/browser-terminal.exe", "x/slots/d/bt", "x/other/a/bt", "slots/a"] {
            assert_eq!(install_of_product(Path::new(exe)), None, "{exe}");
        }
    }

    #[test]
    fn the_gui_entry_exists_on_windows_only() {
        assert_eq!(ENTRY_FILES.contains(&"btw.exe"), cfg!(windows));
        assert_eq!(ENTRY_FILES.len(), if cfg!(windows) { 2 } else { 1 });
    }
}
