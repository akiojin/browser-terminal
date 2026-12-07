//! The installer's pieces against real binaries (BT-007 FR-9).
//!
//! Step 2 — the placement — with the launcher built from this tree, the
//! product binary of this build, and the real launch probe: after it,
//! every entry starts the product from the slot the record names.

use browser_terminal::install::{probe_entry, PROBE_TIMEOUT};
use browser_terminal::installer::place::{place, PlaceError, Placement};
use bt_install::layout::{self, ENTRY_FILES};
use bt_install::selection::{self, Slot};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

const PRODUCT: &str = env!("CARGO_BIN_EXE_browser-terminal");
const LAUNCHER_VERSION: &str = "L1-test";

/// The directory holding the entry binaries (the build `launcher_e2e`
/// uses too: next to the directory the product was built into).
fn launchers() -> &'static Path {
    static BUILD: OnceLock<PathBuf> = OnceLock::new();
    BUILD.get_or_init(|| {
        let target = Path::new(PRODUCT).parent().unwrap().parent().unwrap().join("launcher-test-builds").join(LAUNCHER_VERSION);
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let built = Command::new(cargo)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args(["build", "--quiet", "-p", "bt-launcher", "--bin", "bt", "--bin", "btw", "--target-dir"])
            .arg(&target)
            .env("BT_LAUNCHER_BUILD_VERSION", LAUNCHER_VERSION)
            .output()
            .expect("run cargo to build the launcher");
        assert!(built.status.success(), "building the launcher failed:\n{}", String::from_utf8_lossy(&built.stderr));
        target.join("debug")
    })
}

/// A directory of this test's own; the name holds a space and Japanese.
struct Scratch(PathBuf);

impl Scratch {
    fn new(what: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("bt 導入 e2e {what}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn files(dir: &Path) -> Vec<String> {
    fn walk(dir: &Path, base: &Path, into: &mut Vec<String>) {
        for entry in fs::read_dir(dir).unwrap().map(|entry| entry.unwrap()) {
            if entry.path().is_dir() {
                walk(&entry.path(), base, into);
            } else {
                into.push(entry.path().strip_prefix(base).unwrap().to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut found = Vec::new();
    walk(dir, dir, &mut found);
    found.sort();
    found
}

#[test]
fn a_placed_install_starts_the_product_through_every_entry() {
    let scratch = Scratch::new("place");
    let install = scratch.0.join("the install");
    let probe = |entry: &Path| probe_entry(entry, PROBE_TIMEOUT);
    let placement = Placement { install: &install, product: Path::new(PRODUCT), launchers: launchers(), probe: &probe };

    let placed = place(&placement).unwrap_or_else(|e| panic!("{e}"));
    assert!(placed.fresh);
    assert_eq!(placed.slot, Slot::A);
    assert_eq!(placed.entries.len(), ENTRY_FILES.len());
    for (entry, report) in &placed.entries {
        let launch = report.launch.as_ref().expect("started through a launcher");
        assert_eq!(report.product_version, browser_terminal::VERSION, "{entry}");
        assert_eq!(launch.launcher_version, LAUNCHER_VERSION, "{entry}");
        assert_eq!((launch.slot.as_str(), launch.reason.as_str()), ("a", "confirmed"), "{entry}");
        assert_eq!(Some(launch.entry.as_str()), Path::new(entry).file_stem().and_then(|s| s.to_str()));
    }
    assert_eq!(selection::read(&install).unwrap().to_string(), "a/-");
    assert_eq!(fs::read(layout::product_path(&install, Slot::A)).unwrap(), fs::read(PRODUCT).unwrap());

    // The files of an install, the launcher's log of the probes, and
    // nothing else: no config, no store, no update record was created.
    let mut expected: Vec<String> = ENTRY_FILES.iter().map(|entry| entry.to_string()).collect();
    expected.extend(["launcher.log".to_string(), "selection".to_string(), format!("slots/a/{}", layout::PRODUCT_FILE)]);
    expected.sort();
    assert_eq!(files(&install), expected);

    // Run again: found placed, the entries checked anew.
    let again = place(&placement).unwrap_or_else(|e| panic!("{e}"));
    assert!(!again.fresh);
    assert_eq!(again.entries.len(), ENTRY_FILES.len());
    assert_eq!(files(&install), expected);
}

#[test]
fn something_that_is_not_a_launcher_fails_the_placement_with_the_entrys_name() {
    let scratch = Scratch::new("not-a-launcher");
    let not_launchers = scratch.0.join("launchers");
    fs::create_dir_all(&not_launchers).unwrap();
    for entry in ENTRY_FILES {
        fs::write(not_launchers.join(entry), b"not a program").unwrap();
    }
    let install = scratch.0.join("the install");
    let probe = |entry: &Path| probe_entry(entry, PROBE_TIMEOUT);
    let failed = place(&Placement { install: &install, product: Path::new(PRODUCT), launchers: &not_launchers, probe: &probe }).unwrap_err();
    assert!(matches!(&failed, PlaceError::EntryFails { entry, .. } if entry == ENTRY_FILES[0]), "{failed}");
}
