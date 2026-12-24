use super::{require, Endpoint, AFTER_FAILURE, HOLDER_WAITS, HOST_WAITS};
use std::os::{
    fd::AsRawFd,
    unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, FileTypeExt, MetadataExt},
        net::{UnixListener, UnixStream},
    },
};
use std::path::{Path, PathBuf};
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

/// How often a listener sees to its place in /tmp.
const LOOKS: Duration = Duration::from_secs(60);

/// It is asked whether somebody is there before it is waited for, and whoever
/// was can be gone again: it must not wait for the next one then.
fn listen(place: &Path) -> io::Result<(UnixListener, (u64, u64))> {
    let socket = place.join("socket");
    let from = UnixListener::bind(&socket)?;
    from.set_nonblocking(true)?;
    let there = fs::symlink_metadata(socket)?;
    Ok((from, (there.dev(), there.ino())))
}

pub struct Listener {
    from: UnixListener,
    /// Which socket that is, on disk.
    own: (u64, u64),
    place: PathBuf,
    looks: Duration,
}
impl Listener {
    /// Fails if anybody else has the place already.
    pub fn bind(endpoint: Endpoint) -> io::Result<Self> {
        let place = folder(endpoint);
        fs::DirBuilder::new().mode(0o700).create(&place)?;
        let (from, own) = listen(&place)?;
        Ok(Self {
            from,
            own,
            place,
            looks: LOOKS,
        })
    }
    /// A holder may run for weeks, and what is not used for some days goes from
    /// /tmp. Then no host would find it any more, so it shows that it is there,
    /// and comes back if it is not.
    fn stay(&mut self) -> io::Result<()> {
        let socket = self.place.join("socket");
        let there = fs::symlink_metadata(&socket);
        if there.is_ok_and(|there| (there.dev(), there.ino()) == self.own) {
            for path in [&socket, &self.place] {
                let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
                // SAFETY: a path with its end; no times: now.
                unsafe { libc::utimes(path.as_ptr(), std::ptr::null()) };
            }
            return Ok(());
        }
        match fs::DirBuilder::new().mode(0o700).create(&self.place) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let place = fs::symlink_metadata(&self.place)?;
                // SAFETY: it has no preconditions.
                let mine = place.uid() == unsafe { libc::geteuid() };
                let private = place.is_dir() && place.mode() & 0o077 == 0;
                require(mine && private, "its place belongs to somebody else")?;
            }
            made => made?,
        }
        // (Something else that has its name is not in the way for ever.)
        if fs::symlink_metadata(&socket).is_ok_and(|there| there.file_type().is_socket()) {
            fs::remove_file(&socket)?;
        }
        (self.from, self.own) = listen(&self.place)?;
        Ok(())
    }
    /// Whether somebody comes before it is time to look.
    fn somebody(&self) -> bool {
        let mut poll = libc::pollfd {
            fd: self.from.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let waits = self.looks.as_millis() as libc::c_int;
        // SAFETY: one descriptor, open as long as `self` is. (An error is left
        // to the accept that follows.)
        unsafe { libc::poll(&mut poll, 1, waits) != 0 }
    }
    pub fn serve(mut self, mut session: impl FnMut(&mut Link, u32) -> bool) {
        loop {
            if !self.somebody() {
                let _ = self.stay();
                continue;
            }
            let Ok((mut link, _)) = self.from.accept() else {
                std::thread::sleep(AFTER_FAILURE);
                continue;
            };
            // (macOS hands that on to the connection.)
            if link.set_nonblocking(false).is_err() {
                continue;
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Something cleans /tmp while a holder is there.
    #[test]
    fn a_listener_that_lost_its_place_comes_back() {
        let endpoint = Endpoint::Seat(uuid::Uuid::new_v4());
        let mut listener = Listener::bind(endpoint).unwrap();
        listener.looks = Duration::from_millis(20);
        let done = std::thread::spawn(move || listener.serve(|_, _| true));
        let me = std::process::id();
        let place = folder(endpoint);
        let there = || UnixStream::connect(place.join("socket")).is_ok();
        let comes = || {
            let until = std::time::Instant::now() + Duration::from_secs(10);
            while !place.join("socket").exists() && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        // The socket alone, and all of it.
        fs::remove_file(place.join("socket")).unwrap();
        assert!(!there());
        comes();
        cleanup(endpoint);
        comes();
        let mode = fs::metadata(&place).unwrap().mode();
        assert_eq!(mode & 0o777, 0o700);
        // It is not taken for old.
        let old = fs::metadata(&place).unwrap().mtime_nsec();
        std::thread::sleep(Duration::from_millis(100));
        assert_ne!(fs::metadata(&place).unwrap().mtime_nsec(), old);
        connect(endpoint, me).unwrap();
        done.join().unwrap();
        cleanup(endpoint);
        // Another socket under its name is not taken for its own.
        let mut listener = Listener::bind(endpoint).unwrap();
        fs::remove_file(place.join("socket")).unwrap();
        drop(UnixListener::bind(place.join("socket")).unwrap());
        assert!(!there());
        listener.stay().unwrap();
        assert!(there());
        cleanup(endpoint);
        // Somebody else's place is left alone.
        let mut listener = Listener::bind(endpoint).unwrap();
        cleanup(endpoint);
        fs::DirBuilder::new().mode(0o755).create(&place).unwrap();
        assert!(listener.stay().is_err());
        assert!(!place.join("socket").exists());
        fs::remove_dir(&place).unwrap();
    }
}
