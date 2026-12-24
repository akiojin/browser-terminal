use super::{require, Endpoint};
use std::os::{
    fd::AsRawFd,
    unix::{
        fs::DirBuilderExt,
        net::{UnixListener, UnixStream},
    },
};
use std::{fs, io};
use std::{path::PathBuf, time::Duration};

pub type Link = UnixStream;

// macOS sockaddr_un has just 104 bytes. Use a private, atomically created
// directory even when the actual install is deep under /var/folders.
fn folder(endpoint: Endpoint) -> PathBuf {
    PathBuf::from(format!("/tmp/{endpoint}"))
}

fn peer(link: &Link) -> io::Result<u32> {
    let mut pid: libc::pid_t = 0;
    let mut size = std::mem::size_of_val(&pid) as libc::socklen_t;
    // SAFETY: a live socket and a pid-sized output buffer.
    if unsafe {
        libc::getsockopt(
            link.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast(),
            &mut size,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    require(pid > 0, "missing peer pid")?;
    Ok(pid as u32)
}

pub fn connect(endpoint: Endpoint, pid: u32) -> io::Result<Link> {
    let link = UnixStream::connect(folder(endpoint).join("socket"))?;
    require(peer(&link)? == pid, "unexpected holder")?;
    if matches!(endpoint, Endpoint::Seat(_)) {
        link.set_read_timeout(Some(Duration::from_secs(10)))?;
        link.set_write_timeout(Some(Duration::from_secs(10)))?;
    }
    Ok(link)
}

pub fn serve(
    endpoint: Endpoint,
    mut session: impl FnMut(&mut Link, u32) -> bool,
) -> io::Result<()> {
    let path = folder(endpoint);
    fs::DirBuilder::new().mode(0o700).create(&path)?;
    let listener = UnixListener::bind(path.join("socket"))?;
    for link in listener.incoming() {
        let mut link = link?;
        // A candidate can exit immediately after connecting. A closed
        // peer must not end the listener or its retained PTY.
        if link.set_read_timeout(Some(Duration::from_secs(3))).is_err()
            || link
                .set_write_timeout(Some(Duration::from_secs(3)))
                .is_err()
        {
            continue;
        }
        if let Ok(pid) = peer(&link) {
            if session(&mut link, pid) {
                return Ok(());
            }
        }
    }
    Ok(())
}
pub fn cleanup(endpoint: Endpoint) {
    let path = folder(endpoint);
    let _ = fs::remove_file(path.join("socket"));
    let _ = fs::remove_dir(path);
}
