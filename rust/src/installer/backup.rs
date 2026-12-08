//! A copy of the store outside the config directory (BT-007 FR-10, 3;
//! FR-18): `sessions.json` and its `.bak`, as they are, before the Node
//! version is stopped — and before going back to it.
//!
//! The copy goes into a directory of its own that this call creates: an
//! earlier copy is never written over, and nothing is written into the
//! config directory (FR-17).

use crate::store;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub enum BackupError {
    /// The place for the copy is the config directory or below it.
    InsideConfigDir(PathBuf),
    /// The place for the copy is there already and holds something.
    Occupied(PathBuf),
    Io { what: &'static str, path: PathBuf, error: io::Error },
    /// The copy does not read back as the original — the original was
    /// written meanwhile, or the copy went wrong.
    Differs(PathBuf),
}

impl std::fmt::Display for BackupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BackupError::InsideConfigDir(path) => write!(f, "{} is inside the config directory; the copy has to be kept outside of it", path.display()),
            BackupError::Occupied(path) => write!(f, "{} exists and is not empty; an earlier copy is not written over", path.display()),
            BackupError::Io { what, path, error } => write!(f, "{what} {}: {error}", path.display()),
            BackupError::Differs(path) => write!(f, "the copy {} is not what the store holds (was the store written meanwhile?)", path.display()),
        }
    }
}

/// What was copied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backup {
    pub dir: PathBuf,
    /// The copies, by file name. Empty: there was no store to copy.
    pub files: Vec<String>,
}

/// `path` with everything that exists of it resolved (links, case, short
/// names) and its `..` taken out, so that two spellings of one place
/// compare equal — also where the place, or a directory on the way to it,
/// does not exist yet.
fn resolved(path: &Path) -> io::Result<PathBuf> {
    use std::path::Component;
    let mut real = PathBuf::new();
    for component in std::path::absolute(path)?.components() {
        match component {
            Component::ParentDir => {
                real.pop();
            }
            Component::CurDir => {}
            Component::Normal(name) => {
                real.push(name);
                // As far as it exists, the system says what it really is.
                if let Ok(found) = fs::canonicalize(&real) {
                    real = found;
                }
            }
            root => real.push(root),
        }
    }
    Ok(real)
}

fn same_bytes(a: &Path, b: &Path) -> io::Result<bool> {
    let (mut a, mut b) = (fs::File::open(a)?, fs::File::open(b)?);
    if a.metadata()?.len() != b.metadata()?.len() {
        return Ok(false);
    }
    let (mut x, mut y) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    loop {
        let n = a.read(&mut x)?;
        if n == 0 {
            return Ok(b.read(&mut y)? == 0);
        }
        b.read_exact(&mut y[..n])?;
        if x[..n] != y[..n] {
            return Ok(false);
        }
    }
}

/// Copy the store of `config_dir` and its `.bak` into the new directory
/// `into`. Each copy is flushed and read back against its original.
pub fn take(config_dir: &Path, into: &Path) -> Result<Backup, BackupError> {
    let io = |what: &'static str, path: &Path| {
        let path = path.to_path_buf();
        move |error| BackupError::Io { what, path, error }
    };
    let config_real = resolved(config_dir).map_err(io("cannot resolve", config_dir))?;
    let into_real = resolved(into).map_err(io("cannot resolve", into))?;
    if into_real.starts_with(&config_real) {
        return Err(BackupError::InsideConfigDir(into.to_path_buf()));
    }
    match fs::read_dir(into) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return Err(BackupError::Occupied(into.to_path_buf()));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir_all(into).map_err(io("cannot create", into))?,
        Err(e) => return Err(io("cannot look into", into)(e)),
    }

    let store = store::store_path(config_dir);
    let mut files = Vec::new();
    for original in [store.clone(), store::backup_path(&store)] {
        if !original.is_file() {
            continue;
        }
        let name = original.file_name().expect("the store has a name").to_owned();
        let copy = into.join(&name);
        fs::copy(&original, &copy).map_err(io("cannot copy", &original))?;
        // (Flushing takes a handle that may write.)
        fs::OpenOptions::new().write(true).open(&copy).and_then(|file| file.sync_all()).map_err(io("cannot flush", &copy))?;
        if !same_bytes(&original, &copy).map_err(io("cannot read back", &copy))? {
            return Err(BackupError::Differs(copy));
        }
        files.push(name.to_string_lossy().into_owned());
    }
    Ok(Backup { dir: into.to_path_buf(), files })
}

#[cfg(test)]
mod tests {
    use super::super::testing::Scratch;
    use super::*;

    fn config_with_store(root: &Path) -> PathBuf {
        let config = root.join("設定 dir");
        fs::create_dir_all(&config).unwrap();
        fs::write(config.join("config.toml"), "port = 1\n").unwrap();
        fs::write(config.join("sessions.json"), br#"{"version":1,"sessions":[{"id":"s1"}]}"#).unwrap();
        fs::write(config.join("sessions.json.bak"), br#"{"version":1,"sessions":[]}"#).unwrap();
        config
    }

    fn listing(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut found: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap())
            .map(|entry| (entry.file_name().to_string_lossy().into_owned(), fs::read(entry.path()).unwrap_or_default()))
            .collect();
        found.sort();
        found
    }

    #[test]
    fn the_store_and_its_bak_are_copied_byte_for_byte_and_nothing_else_is() {
        let root = Scratch::new("backup");
        let config = config_with_store(root.path());
        let before = listing(&config);
        let into = root.path().join("控え").join("before-stop");

        let backup = take(&config, &into).unwrap();
        assert_eq!(backup.files, ["sessions.json", "sessions.json.bak"]);
        assert_eq!(
            listing(&into),
            [
                ("sessions.json".to_string(), fs::read(config.join("sessions.json")).unwrap()),
                ("sessions.json.bak".to_string(), fs::read(config.join("sessions.json.bak")).unwrap()),
            ]
        );
        assert_eq!(listing(&config), before, "the config directory is as it was");
    }

    #[test]
    fn a_store_without_bak_and_no_store_at_all_are_both_fine() {
        let root = Scratch::new("backup-partial");
        let config = config_with_store(root.path());
        fs::remove_file(config.join("sessions.json.bak")).unwrap();
        assert_eq!(take(&config, &root.path().join("one")).unwrap().files, ["sessions.json"]);
        fs::remove_file(config.join("sessions.json")).unwrap();
        let none = take(&config, &root.path().join("none")).unwrap();
        assert!(none.files.is_empty());
        assert!(listing(&none.dir).is_empty());
    }

    #[test]
    fn a_place_inside_the_config_directory_is_refused_however_it_is_spelled() {
        let root = Scratch::new("backup-inside");
        let config = config_with_store(root.path());
        let before = listing(&config);
        for inside in [config.clone(), config.join("backup"), config.join("a").join("..").join("b"), root.path().join("x").join("..").join("設定 dir").join("c")] {
            let refused = take(&config, &inside).unwrap_err();
            assert!(matches!(refused, BackupError::InsideConfigDir(_)), "{inside:?}: {refused}");
        }
        assert_eq!(listing(&config), before);
        // A sibling whose name merely begins like the config directory's is outside.
        take(&config, &root.path().join("設定 dir 2")).unwrap();
    }

    /// A link into the config directory is the config directory.
    #[cfg(unix)]
    #[test]
    fn a_link_into_the_config_directory_is_refused() {
        let root = Scratch::new("backup-link");
        let config = config_with_store(root.path());
        let link = root.path().join("elsewhere");
        std::os::unix::fs::symlink(&config, &link).unwrap();
        let refused = take(&config, &link.join("copy")).unwrap_err();
        assert!(matches!(refused, BackupError::InsideConfigDir(_)), "{refused}");
    }

    #[test]
    fn an_earlier_copy_is_never_written_over() {
        let root = Scratch::new("backup-twice");
        let config = config_with_store(root.path());
        let into = root.path().join("keep");
        take(&config, &into).unwrap();
        let first = listing(&into);
        fs::write(config.join("sessions.json"), b"{\"version\":1,\"sessions\":[],\"later\":true}").unwrap();
        let refused = take(&config, &into).unwrap_err();
        assert!(matches!(refused, BackupError::Occupied(_)), "{refused}");
        assert_eq!(listing(&into), first);
        // An empty directory that is already there is taken.
        let empty = root.path().join("empty");
        fs::create_dir_all(&empty).unwrap();
        assert_eq!(take(&config, &empty).unwrap().files.len(), 2);
    }
}
