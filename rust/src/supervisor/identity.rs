//! What a recovery record is good for (BT-003 FR-87): this data directory,
//! and this start of the computer. A PTY survives neither a restart nor a
//! copy of the directory to another place, and a process id can come back.
use sha2::{Digest, Sha256};
use std::{io, path::Path};
#[cfg(unix)]
use uuid::Uuid;

fn digest(kind: &str, value: &[u8]) -> [u8; 16] {
    let hash = Sha256::new()
        .chain_update(kind)
        .chain_update([0])
        .chain_update(value)
        .finalize();
    hash[..16].try_into().unwrap()
}

/// `dir` is the resolved data directory (`supervisor::data_dir`).
pub fn area(dir: &Path) -> [u8; 16] {
    digest("bt data directory", dir.as_os_str().as_encoded_bytes())
}

/// Differs after every start of the computer. Where the system does not
/// tell, no seat may be kept.
pub fn boot() -> io::Result<[u8; 16]> {
    let id = system()?;
    if id.is_empty() {
        return Err(io::Error::other("the system does not name its start"));
    }
    Ok(digest("bt system start", &id))
}

#[cfg(target_os = "linux")]
fn system() -> io::Result<Vec<u8>> {
    let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    uuid(&id)
}

#[cfg(target_os = "macos")]
fn system() -> io::Result<Vec<u8>> {
    let mut text = [0u8; 64];
    let mut size = text.len();
    // SAFETY: a nul-terminated name, and a buffer of the length given.
    let done = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            text.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if done != 0 {
        return Err(io::Error::last_os_error());
    }
    let text = text[..size].split(|&b| b == 0).next().unwrap_or_default();
    uuid(&String::from_utf8_lossy(text))
}

/// Windows counts its starts here. (The time of the start is no use: it
/// moves when the clock is set.)
#[cfg(windows)]
fn system() -> io::Result<Vec<u8>> {
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD,
    };
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let key = wide(
        r"SYSTEM\CurrentControlSet\Control\Session Manager\Memory Management\PrefetchParameters",
    );
    let name = wide("BootId");
    let (mut count, mut size) = (0u32, 4u32);
    // SAFETY: nul-terminated names, and four bytes for a DWORD.
    let error = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut count as *mut u32).cast(),
            &mut size,
        )
    };
    if error != 0 {
        return Err(io::Error::from_raw_os_error(error as i32));
    }
    Ok(count.to_le_bytes().into())
}

#[cfg(unix)]
fn uuid(text: &str) -> io::Result<Vec<u8>> {
    let id = Uuid::parse_str(text.trim()).map_err(io::Error::other)?;
    if id.is_nil() {
        return Err(io::Error::other("the system does not name its start"));
    }
    Ok(id.as_bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_start_of_the_computer_and_a_directory_have_names_that_last() {
        let boot = boot().unwrap();
        assert_eq!(super::boot().unwrap(), boot);
        assert_ne!(boot, [0; 16]);
        assert_eq!(area(Path::new("/a")), area(Path::new("/a")));
        assert_ne!(area(Path::new("/a")), area(Path::new("/b")));
        // Another process is told the same.
        #[cfg(target_os = "macos")]
        {
            let said = std::process::Command::new("/usr/sbin/sysctl")
                .args(["-n", "kern.bootsessionuuid"])
                .output()
                .unwrap();
            let said = uuid(&String::from_utf8_lossy(&said.stdout)).unwrap();
            assert_eq!(digest("bt system start", &said), boot);
        }
    }
}
