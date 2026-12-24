use super::{require, Endpoint, AFTER_FAILURE, HOLDER_WAITS, HOST_WAITS};
use std::os::{
    fd::AsRawFd,
    unix::{
        fs::DirBuilderExt,
        net::{UnixListener, UnixStream},
    },
};
use std::path::PathBuf;
use std::time::Duration;
use std::{
    fs,
    io::{self, Read},
};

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
    if endpoint.limited() {
        link.set_read_timeout(Some(HOST_WAITS))?;
        link.set_write_timeout(Some(HOST_WAITS))?;
    }
    Ok(link)
}

/// The next byte, when it comes. `None`: not within `waits`. Without `waits`
/// it is waited for as long as the peer is there.
pub fn first_byte(link: &mut Link, waits: Option<Duration>) -> io::Result<Option<u8>> {
    let limit = link.read_timeout()?;
    link.set_read_timeout(waits)?;
    let mut byte = [0];
    let read = link.read_exact(&mut byte);
    link.set_read_timeout(limit)?;
    match read {
        Ok(()) => Ok(Some(byte[0])),
        // (Which of the two depends on the system.)
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

pub struct Listener(UnixListener);
impl Listener {
    /// Fails if anybody else has the place already.
    pub fn bind(endpoint: Endpoint) -> io::Result<Self> {
        let path = folder(endpoint);
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        UnixListener::bind(path.join("socket")).map(Self)
    }
    pub fn serve(self, mut session: impl FnMut(&mut Link, u32) -> bool) {
        loop {
            let Ok((mut link, _)) = self.0.accept() else {
                std::thread::sleep(AFTER_FAILURE);
                continue;
            };
            // A candidate can exit immediately after connecting. A closed
            // peer must not end the listener or its retained PTY.
            if link.set_read_timeout(Some(HOLDER_WAITS)).is_err()
                || link.set_write_timeout(Some(HOLDER_WAITS)).is_err()
            {
                continue;
            }
            if let Ok(pid) = peer(&link) {
                if session(&mut link, pid) {
                    return;
                }
            }
        }
    }
}
pub fn cleanup(endpoint: Endpoint) {
    let path = folder(endpoint);
    let _ = fs::remove_file(path.join("socket"));
    let _ = fs::remove_dir(path);
}
