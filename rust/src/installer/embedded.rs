//! The launcher's entry binaries, carried inside the product (`build.rs`
//! builds them from this tree, for this target). The product is its own
//! installer: the one file that was fetched and verified holds everything
//! an install consists of, so a release has no further asset and its
//! signed manifest nothing more to name.
//!
//! A normal update does not use these: it never touches the entries
//! (BT-001 FR-9). They are written out when an install is placed.

use bt_install::layout::ENTRY_FILES;
use std::io;
use std::path::Path;

const BT: &[u8] = include_bytes!(env!("BT_EMBED_BT"));
#[cfg(windows)]
const BTW: &[u8] = include_bytes!(env!("BT_EMBED_BTW"));

/// The bytes of the entry named `file` (one of `layout::ENTRY_FILES`).
pub fn entry(file: &str) -> Option<&'static [u8]> {
    match file {
        "bt" | "bt.exe" => Some(BT),
        #[cfg(windows)]
        "btw.exe" => Some(BTW),
        _ => None,
    }
}

/// Write every entry into `dir` (created if need be), executable.
pub fn write_into(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    for file in ENTRY_FILES {
        let bytes = entry(file).ok_or_else(|| io::Error::other(format!("this build carries no {file}")))?;
        let path = dir.join(file);
        std::fs::write(&path, bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::testing::Scratch;
    use super::*;

    #[test]
    fn every_entry_of_an_install_is_carried_and_is_a_program() {
        for file in ENTRY_FILES {
            let bytes = entry(file).unwrap_or_else(|| panic!("{file} is not carried"));
            assert!(bytes.len() > 4096, "{file}: {} bytes", bytes.len());
            let magic: &[&[u8]] = if cfg!(windows) { &[b"MZ"] } else { &[b"\x7fELF", &[0xcf, 0xfa, 0xed, 0xfe]] };
            assert!(magic.iter().any(|m| bytes.starts_with(m)), "{file} does not begin like a program");
        }
        assert_eq!(entry("slots"), None);
    }

    #[test]
    fn the_entries_are_written_out_byte_for_byte() {
        let dir = Scratch::new("embedded");
        let into = dir.path().join("new").join("launchers");
        write_into(&into).unwrap();
        let mut found: Vec<String> = std::fs::read_dir(&into).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        found.sort();
        let mut expected: Vec<String> = ENTRY_FILES.iter().map(|f| f.to_string()).collect();
        expected.sort();
        assert_eq!(found, expected);
        for file in ENTRY_FILES {
            assert_eq!(std::fs::read(into.join(file)).unwrap(), entry(file).unwrap());
        }
    }
}
