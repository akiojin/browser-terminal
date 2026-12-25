//! Step 2 of the switch, and the whole of a first install (BT-007 FR-9;
//! BT-001): the entries, the product in slot `a`, the selection record.
//! Files only — nothing is started but the launch probe, which starts
//! nothing itself.
//!
//! The order is: the product, the entries, and the selection record
//! LAST. A record that is there therefore says "this install was placed
//! completely once"; a placement that was cut off left none, and is
//! simply done again. Each file is written under another name, flushed,
//! and renamed into place.
//!
//! An install that is there already is not changed by [`place`]: its
//! entries are `--replace-launcher`'s. It is accepted as "already placed"
//! when its confirmed slot holds this very product (the installer was run
//! again); one that holds another product is [`PlaceError::Occupied`],
//! which the installer answers by bringing the install up (BT-007 FR-19):
//! [`place_beside`] puts this product into a free slot — never into a slot
//! the record names — and the record is replaced by the installer, as an
//! update's commit replaces it.

use crate::install::ProbeReport;
use crate::launcher_swap::Probe;
use bt_install::layout::{self, ENTRY_FILES};
use bt_install::selection::{self, ReadError, Selection, Slot};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

pub struct Placement<'a> {
    pub install: &'a Path,
    /// The product binary to place.
    pub product: &'a Path,
    /// The directory holding the entry binaries (`layout::ENTRY_FILES`).
    pub launchers: &'a Path,
    /// Starts the product through an entry in probe mode
    /// (`install::probe_entry`).
    pub probe: Probe<'a>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placed {
    /// `false`: the install was there, complete, with this product.
    pub fresh: bool,
    pub slot: Slot,
    /// What each entry answered when the product was started through it.
    pub entries: Vec<(String, ProbeReport)>,
}

#[derive(Debug)]
pub enum PlaceError {
    /// Something the installer was given is not there.
    Missing(PathBuf),
    /// An install with another product is here.
    Occupied { confirmed: Slot },
    /// A selection record is here that cannot be used; it is left alone.
    BadSelection(String),
    /// An update is being staged into the free slots right now.
    Busy,
    Io { what: &'static str, path: PathBuf, error: io::Error },
    /// The files are in place, but this entry does not start the product
    /// from the slot. Nothing is taken away again: the files are what a
    /// run of the installer puts there, and running it again checks anew.
    EntryFails { entry: String, why: String },
}

impl std::fmt::Display for PlaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PlaceError::Missing(path) => write!(f, "{} is not there", path.display()),
            PlaceError::Occupied { confirmed } => write!(f, "an install with another version is already here (slot {confirmed})"),
            PlaceError::BadSelection(why) => write!(f, "the selection record here cannot be used ({why}); it was left as it is"),
            PlaceError::Busy => f.write_str("an update is being fetched into this install right now; run the installer again when that is over"),
            PlaceError::Io { what, path, error } => write!(f, "{what} {}: {error}", path.display()),
            PlaceError::EntryFails { entry, why } => write!(f, "the entry {entry} does not start the product: {why}"),
        }
    }
}

pub fn same_bytes(a: &Path, b: &Path) -> io::Result<bool> {
    let (mut a, mut b) = (fs::File::open(a)?, fs::File::open(b)?);
    if a.metadata()?.len() != b.metadata()?.len() {
        return Ok(false);
    }
    let (mut x, mut y) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    loop {
        let n = a.read(&mut x)?;
        if n == 0 {
            return Ok(true);
        }
        b.read_exact(&mut y[..n])?;
        if x[..n] != y[..n] {
            return Ok(false);
        }
    }
}

/// Copy `from` to `to`: complete and flushed, or not there under that
/// name at all.
fn put(from: &Path, to: &Path) -> io::Result<()> {
    let mut name = to.file_name().ok_or_else(|| io::Error::other("no file name"))?.to_owned();
    name.push(format!(".placing.{}", std::process::id()));
    let temp = to.with_file_name(name);
    let done = (|| {
        // (Copies the permission bits too: the product stays executable.)
        fs::copy(from, &temp)?;
        fs::OpenOptions::new().write(true).open(&temp)?.sync_all()?;
        fs::rename(&temp, to)
    })();
    if done.is_err() {
        let _ = fs::remove_file(&temp);
    }
    done
}

/// Place the install, or find it placed. See the module documentation.
pub fn place(placement: &Placement) -> Result<Placed, PlaceError> {
    let Placement { install, product, launchers, probe } = *placement;
    let io = |what: &'static str, path: &Path| {
        let path = path.to_path_buf();
        move |error| PlaceError::Io { what, path, error }
    };
    for given in std::iter::once(product.to_path_buf()).chain(ENTRY_FILES.iter().map(|entry| launchers.join(entry))) {
        if !given.is_file() {
            return Err(PlaceError::Missing(given));
        }
    }

    let (fresh, slot) = match selection::read(install) {
        Ok(found) => {
            let slot = found.confirmed();
            let there = layout::product_path(install, slot);
            if !there.is_file() || !same_bytes(product, &there).map_err(io("cannot compare with", &there))? {
                return Err(PlaceError::Occupied { confirmed: slot });
            }
            // An entry that went missing is put back; one that is there
            // is not replaced here.
            for entry in ENTRY_FILES {
                let to = install.join(entry);
                if !to.is_file() {
                    put(&launchers.join(entry), &to).map_err(io("cannot place", &to))?;
                }
            }
            (false, slot)
        }
        Err(ReadError::NoRecord) => {
            let slot = Slot::A;
            let to = layout::product_path(install, slot);
            fs::create_dir_all(to.parent().expect("a slot has a directory")).map_err(io("cannot create the slot for", &to))?;
            put(product, &to).map_err(io("cannot place", &to))?;
            for entry in ENTRY_FILES {
                let to = install.join(entry);
                put(&launchers.join(entry), &to).map_err(io("cannot place", &to))?;
            }
            let first = Selection::new(slot, None).expect("no previous slot");
            selection::write(install, &first).map_err(|e| PlaceError::BadSelection(format!("it could not be written: {e}")))?;
            (true, slot)
        }
        Err(other) => return Err(PlaceError::BadSelection(other.to_string())),
    };

    Ok(Placed { fresh, slot, entries: probe_entries(install, slot, probe)? })
}

/// Every entry of `install` starts the product from `slot`: what each
/// answered when the product was started through it in probe mode.
pub fn probe_entries(install: &Path, slot: Slot, probe: Probe) -> Result<Vec<(String, ProbeReport)>, PlaceError> {
    let mut entries = Vec::new();
    for entry in ENTRY_FILES {
        let fails = |why: String| PlaceError::EntryFails { entry: entry.to_string(), why };
        let report = probe(&install.join(entry)).map_err(fails)?;
        match &report.launch {
            Some(launch) if launch.slot == slot.name() => {}
            Some(launch) => return Err(fails(format!("it started the product from slot {:?}, not {slot}", launch.slot))),
            None => return Err(fails("the product answered, but not through a launcher".to_string())),
        }
        entries.push((entry.to_string(), report));
    }
    Ok(entries)
}

/// The product, placed beside the one an install runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Beside {
    /// The record as it was read; the commit expects it unchanged.
    pub record: Selection,
    /// The free slot the product is in now.
    pub slot: Slot,
}

/// Put `product` into a free slot of the install — one the selection
/// record names neither as confirmed nor as previous — complete and
/// flushed, and compared with what it was copied from. Like an update's
/// staging: the record is not touched, nothing is started, and the slots
/// the record names stay as they are whatever happens here. What was in
/// the free slot (an update that was staged and never applied, what an
/// earlier run left) is removed first; a staging that is under way is not
/// disturbed ([`PlaceError::Busy`]).
pub fn place_beside(install: &Path, product: &Path) -> Result<Beside, PlaceError> {
    let io = |what: &'static str, path: &Path| {
        let path = path.to_path_buf();
        move |error| PlaceError::Io { what, path, error }
    };
    if !product.is_file() {
        return Err(PlaceError::Missing(product.to_path_buf()));
    }
    let record = selection::read(install).map_err(|e| PlaceError::BadSelection(e.to_string()))?;
    let slot = *record.free_slots().first().ok_or_else(|| PlaceError::BadSelection("it leaves no slot free".to_string()))?;
    // The updater's staging writes to free slots too: one at a time.
    let update_dir = install.join(crate::update::stage::UPDATE_DIR);
    fs::create_dir_all(&update_dir).map_err(io("cannot create", &update_dir))?;
    let lock_file = update_dir.join(crate::update::stage::STAGE_LOCK);
    let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(&lock_file).map_err(io("cannot open", &lock_file))?;
    if lock.try_lock().is_err() {
        return Err(PlaceError::Busy);
    }
    let to = layout::product_path(install, slot);
    let slot_dir = to.parent().expect("a slot has a directory");
    match fs::remove_dir_all(slot_dir) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(PlaceError::Io { what: "cannot clear the free slot", path: slot_dir.to_path_buf(), error }),
        _ => {}
    }
    fs::create_dir_all(slot_dir).map_err(io("cannot create the slot for", &to))?;
    put(product, &to).map_err(io("cannot place", &to))?;
    if !same_bytes(product, &to).map_err(io("cannot compare with", &to))? {
        let _ = fs::remove_file(&to);
        return Err(PlaceError::Io { what: "what was placed is not what was copied:", path: to, error: io::Error::other("the bytes differ") });
    }
    Ok(Beside { record, slot })
}

#[cfg(test)]
mod tests {
    use super::super::testing::Scratch;
    use super::*;
    use crate::install::LaunchInfo;
    use std::cell::RefCell;

    /// What the installer is given: a product and a directory of entries
    /// (stand-ins — the probe is a stand-in too).
    struct Given {
        root: Scratch,
    }

    impl Given {
        fn new() -> Given {
            let root = Scratch::new("place");
            fs::create_dir_all(root.path().join("launchers")).unwrap();
            fs::write(root.path().join("product-download.exe"), b"the product, version one").unwrap();
            for entry in ENTRY_FILES {
                fs::write(root.path().join("launchers").join(entry), format!("launcher {entry}")).unwrap();
            }
            Given { root }
        }

        fn product(&self) -> PathBuf {
            self.root.path().join("product-download.exe")
        }

        fn launchers(&self) -> PathBuf {
            self.root.path().join("launchers")
        }

        fn install(&self) -> PathBuf {
            self.root.path().join("the install")
        }

        fn place(&self, probe: Probe) -> Result<Placed, PlaceError> {
            place(&Placement { install: &self.install(), product: &self.product(), launchers: &self.launchers(), probe })
        }
    }

    /// A probe that answers as a working entry of an install would: from
    /// the slot the selection record names.
    fn working(entry: &Path) -> Result<ProbeReport, String> {
        let install = entry.parent().unwrap();
        let slot = selection::read(install).map_err(|e| format!("exit code 125 ({e})"))?.confirmed();
        if !layout::product_path(install, slot).is_file() || !entry.is_file() {
            return Err("it cannot be started".to_string());
        }
        let name = entry.file_stem().unwrap().to_string_lossy().into_owned();
        Ok(ProbeReport {
            product_version: "0.5.0".into(),
            launch: Some(LaunchInfo { launcher_version: "1".into(), entry: name, id: "id".into(), slot: slot.name().into(), reason: "confirmed".into() }),
            waits_for_kept: true,
        })
    }

    fn tree(dir: &Path) -> Vec<(String, Vec<u8>)> {
        fn walk(dir: &Path, base: &Path, into: &mut Vec<(String, Vec<u8>)>) {
            for entry in fs::read_dir(dir).unwrap().map(|entry| entry.unwrap()) {
                if entry.path().is_dir() {
                    walk(&entry.path(), base, into);
                } else {
                    let name = entry.path().strip_prefix(base).unwrap().to_string_lossy().replace('\\', "/");
                    into.push((name, fs::read(entry.path()).unwrap()));
                }
            }
        }
        let mut found = Vec::new();
        walk(dir, dir, &mut found);
        found.sort();
        found
    }

    #[test]
    fn a_first_placement_puts_the_entries_the_product_in_slot_a_and_the_record() {
        let given = Given::new();
        let placed = given.place(&working).unwrap();
        assert!(placed.fresh);
        assert_eq!(placed.slot, Slot::A);
        assert_eq!(placed.entries.iter().map(|(entry, _)| entry.as_str()).collect::<Vec<_>>(), ENTRY_FILES);

        let mut expected: Vec<(String, Vec<u8>)> = ENTRY_FILES.iter().map(|entry| (entry.to_string(), format!("launcher {entry}").into_bytes())).collect();
        expected.push(("selection".to_string(), b"a\n\n".to_vec()));
        expected.push((format!("slots/a/{}", layout::PRODUCT_FILE), b"the product, version one".to_vec()));
        expected.sort();
        assert_eq!(tree(&given.install()), expected, "exactly these files, and no temporary one");
    }

    #[test]
    fn placing_again_changes_nothing_and_says_so() {
        let given = Given::new();
        given.place(&working).unwrap();
        let before = tree(&given.install());
        let again = given.place(&working).unwrap();
        assert!(!again.fresh);
        assert_eq!(again.slot, Slot::A);
        assert_eq!(tree(&given.install()), before);
    }

    #[test]
    fn the_record_is_written_last_so_a_placement_cut_off_is_done_again() {
        let given = Given::new();
        // What a kill between the files and the record leaves: files of
        // an earlier attempt — one of them cut short — and no record.
        let slot = given.install().join("slots").join("a");
        fs::create_dir_all(&slot).unwrap();
        fs::write(slot.join(layout::PRODUCT_FILE), b"the prod").unwrap();
        fs::write(given.install().join(ENTRY_FILES[0]), b"laun").unwrap();

        // The probe sees the order: when an entry is first started, the
        // record is there and the product is whole.
        let seen = RefCell::new(Vec::new());
        let install = given.install();
        let probe = |entry: &Path| {
            seen.borrow_mut().push((fs::read(install.join("selection")).ok(), fs::read(layout::product_path(&install, Slot::A)).ok()));
            working(entry)
        };
        let placed = given.place(&probe).unwrap();
        assert!(placed.fresh);
        assert!(seen.borrow().iter().all(|(record, product)| record.as_deref() == Some(b"a\n\n".as_slice())
            && product.as_deref() == Some(b"the product, version one".as_slice())));
        assert_eq!(fs::read(given.install().join(ENTRY_FILES[0])).unwrap(), format!("launcher {}", ENTRY_FILES[0]).into_bytes());
    }

    #[test]
    fn an_install_with_another_product_is_refused_and_left_as_it_is() {
        let given = Given::new();
        given.place(&working).unwrap();
        // The install has moved on: slot b is confirmed, with a newer product.
        let newer = layout::product_path(&given.install(), Slot::B);
        fs::create_dir_all(newer.parent().unwrap()).unwrap();
        fs::write(&newer, b"the product, version two").unwrap();
        selection::write(&given.install(), &Selection::new(Slot::B, Some(Slot::A)).unwrap()).unwrap();
        let before = tree(&given.install());

        let refused = given.place(&working).unwrap_err();
        assert!(matches!(refused, PlaceError::Occupied { confirmed: Slot::B }), "{refused}");
        assert_eq!(tree(&given.install()), before);

        // Run again with the product the install has now: accepted, in its slot.
        fs::write(given.product(), b"the product, version two").unwrap();
        let found = given.place(&working).unwrap();
        assert_eq!((found.fresh, found.slot), (false, Slot::B));
        assert_eq!(tree(&given.install()), before);
    }

    /// BT-007 FR-22: the product goes beside the one the install runs —
    /// into a free slot — and neither the slots the record names nor the
    /// record are touched.
    #[test]
    fn a_product_is_placed_beside_the_installed_one_into_a_free_slot() {
        let given = Given::new();
        given.place(&working).unwrap();
        let before = tree(&given.install());
        fs::write(given.product(), b"the product, version two").unwrap();

        let beside = place_beside(&given.install(), &given.product()).unwrap();
        assert_eq!((beside.record, beside.slot), (Selection::new(Slot::A, None).unwrap(), Slot::B));
        assert_eq!(fs::read(layout::product_path(&given.install(), Slot::B)).unwrap(), b"the product, version two");
        // Everything that was there is as it was (the staging lock's file is new).
        let after: Vec<_> = tree(&given.install()).into_iter().filter(|(name, _)| !name.starts_with("slots/b/") && !name.starts_with("update/")).collect();
        assert_eq!(after, before);

        // What lies in a free slot is nobody's: an update that was staged
        // and never applied is replaced, with everything beside it.
        fs::write(layout::product_path(&given.install(), Slot::B).with_file_name("left behind.part"), b"x").unwrap();
        fs::write(given.product(), b"the product, version three").unwrap();
        assert_eq!(place_beside(&given.install(), &given.product()).unwrap().slot, Slot::B);
        let slot_b: Vec<_> = tree(&given.install()).into_iter().filter(|(name, _)| name.starts_with("slots/b/")).collect();
        assert_eq!(slot_b, [(format!("slots/b/{}", layout::PRODUCT_FILE), b"the product, version three".to_vec())]);

        // With a previous version there, the one slot left is taken.
        selection::write(&given.install(), &Selection::new(Slot::B, Some(Slot::A)).unwrap()).unwrap();
        assert_eq!(place_beside(&given.install(), &given.product()).unwrap().slot, Slot::C);
        assert_eq!(fs::read(layout::product_path(&given.install(), Slot::A)).unwrap(), b"the product, version one");
    }

    #[test]
    fn nothing_is_placed_beside_while_an_update_is_being_staged_or_without_a_record() {
        let given = Given::new();
        assert!(matches!(place_beside(&given.install(), &given.product()).unwrap_err(), PlaceError::BadSelection(_)));
        assert!(!given.install().join("slots").exists());
        given.place(&working).unwrap();
        // The updater's staging holds its lock.
        let update = given.install().join(crate::update::stage::UPDATE_DIR);
        fs::create_dir_all(&update).unwrap();
        let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(update.join(crate::update::stage::STAGE_LOCK)).unwrap();
        lock.try_lock().unwrap();
        let refused = place_beside(&given.install(), &given.product()).unwrap_err();
        assert!(matches!(refused, PlaceError::Busy), "{refused}");
        assert!(!layout::product_path(&given.install(), Slot::B).exists());
        drop(lock);
        assert_eq!(place_beside(&given.install(), &given.product()).unwrap().slot, Slot::B);
    }

    #[test]
    fn a_selection_record_that_cannot_be_used_is_left_alone() {
        let given = Given::new();
        fs::create_dir_all(given.install()).unwrap();
        fs::write(given.install().join("selection"), b"a\n").unwrap();
        let refused = given.place(&working).unwrap_err();
        assert!(matches!(refused, PlaceError::BadSelection(_)), "{refused}");
        assert_eq!(tree(&given.install()), [("selection".to_string(), b"a\n".to_vec())]);
    }

    #[test]
    fn what_is_not_given_is_named_before_anything_is_written() {
        let given = Given::new();
        fs::remove_file(given.launchers().join(ENTRY_FILES[ENTRY_FILES.len() - 1])).unwrap();
        let refused = given.place(&working).unwrap_err();
        assert!(matches!(&refused, PlaceError::Missing(path) if path.ends_with(ENTRY_FILES[ENTRY_FILES.len() - 1])), "{refused}");
        assert!(!given.install().exists());
    }

    #[test]
    fn an_entry_that_does_not_start_the_product_fails_the_placement_and_a_later_run_checks_anew() {
        let given = Given::new();
        let broken = |_: &Path| Err("it ended with exit code 126".to_string());
        let failed = given.place(&broken).unwrap_err();
        assert!(matches!(&failed, PlaceError::EntryFails { entry, why } if entry == ENTRY_FILES[0] && why == "it ended with exit code 126"), "{failed}");

        // Started from another slot than the record names: not accepted either.
        let elsewhere = |entry: &Path| {
            let mut report = working(entry)?;
            report.launch.as_mut().unwrap().slot = "c".into();
            Ok(report)
        };
        assert!(matches!(given.place(&elsewhere), Err(PlaceError::EntryFails { .. })));
        let direct = |entry: &Path| working(entry).map(|report| ProbeReport { launch: None, ..report });
        assert!(matches!(given.place(&direct), Err(PlaceError::EntryFails { .. })));

        // The same install, the probe working: found placed.
        assert!(!given.place(&working).unwrap().fresh);
    }

    #[test]
    fn an_entry_that_went_missing_is_put_back_and_one_that_is_there_is_not_replaced() {
        let given = Given::new();
        given.place(&working).unwrap();
        let last = ENTRY_FILES[ENTRY_FILES.len() - 1];
        fs::remove_file(given.install().join(last)).unwrap();
        fs::write(given.launchers().join(last), b"a newer launcher").unwrap();
        given.place(&working).unwrap();
        assert_eq!(fs::read(given.install().join(last)).unwrap(), b"a newer launcher");
        // Present: stays, although the given build differs now.
        fs::write(given.launchers().join(last), b"a still newer launcher").unwrap();
        given.place(&working).unwrap();
        assert_eq!(fs::read(given.install().join(last)).unwrap(), b"a newer launcher");
    }
}
