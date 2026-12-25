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
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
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

/// How often a place in /tmp is seen to.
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

struct Place {
    from: UnixListener,
    /// Which socket that is, on disk.
    own: (u64, u64),
    path: PathBuf,
}

pub struct Listener {
    place: Place,
    looks: Duration,
    /// Lends the place out for as long as somebody is served: for the output
    /// and the keys that is as long as the host is there. The place has to stay
    /// for the next one.
    lent: Arc<Mutex<Option<Place>>>,
}
fn held(lent: &Mutex<Option<Place>>) -> MutexGuard<'_, Option<Place>> {
    lent.lock().unwrap_or_else(|e| e.into_inner())
}
impl Listener {
    /// Fails if anybody else has the place already.
    pub fn bind(endpoint: Endpoint) -> io::Result<Self> {
        Self::that_looks(endpoint, LOOKS)
    }
    fn that_looks(endpoint: Endpoint, looks: Duration) -> io::Result<Self> {
        let lent = Arc::new(Mutex::new(None::<Place>));
        let there = Arc::downgrade(&lent);
        // (It ends when the listener has gone.)
        std::thread::Builder::new()
            .name("holder-place".into())
            .spawn(move || loop {
                std::thread::sleep(looks);
                let Some(lent) = there.upgrade() else { return };
                let mut place = held(&lent);
                if let Some(place) = place.as_mut() {
                    let _ = place.stay();
                }
            })?;
        let path = folder(endpoint);
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        let (from, own) = listen(&path)?;
        Ok(Self {
            place: Place { from, own, path },
            looks,
            lent,
        })
    }
    /// Whether somebody comes within `waits`.
    fn somebody(&self, waits: Duration) -> bool {
        let mut poll = libc::pollfd {
            fd: self.place.from.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let waits = waits.as_millis() as libc::c_int;
        // SAFETY: one descriptor, open as long as `self` is. (An error is left
        // to the accept that follows.)
        unsafe { libc::poll(&mut poll, 1, waits) != 0 }
    }
    pub fn serve(mut self, mut session: impl FnMut(&mut Link, u32) -> bool) {
        // (Also where somebody comes all the time.)
        let mut looked = Instant::now();
        loop {
            let waits = self.looks.saturating_sub(looked.elapsed());
            if waits.is_zero() || !self.somebody(waits) {
                let _ = self.place.stay();
                looked = Instant::now();
                continue;
            }
            let Ok((mut link, _)) = self.place.from.accept() else {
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
                *held(&self.lent) = Some(self.place);
                let over = session(&mut link, pid);
                let back = held(&self.lent).take();
                self.place = back.expect("nobody else takes it");
                if over {
                    return;
                }
            }
        }
    }
}
impl Place {
    /// A holder may run for weeks, and what is not used for some days goes from
    /// /tmp. Then no host would find it any more, so it shows that it is there,
    /// and comes back if it is not.
    fn stay(&mut self) -> io::Result<()> {
        let given_up = GIVEN_UP.lock().unwrap_or_else(|e| e.into_inner());
        if given_up.contains(&self.path) {
            return Ok(());
        }
        let socket = self.path.join("socket");
        let there = fs::symlink_metadata(&socket);
        if there.is_ok_and(|there| (there.dev(), there.ino()) == self.own) {
            for path in [&socket, &self.path] {
                let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
                // SAFETY: a path with its end; no times: now.
                unsafe { libc::utimes(path.as_ptr(), std::ptr::null()) };
            }
            return Ok(());
        }
        match fs::DirBuilder::new().mode(0o700).create(&self.path) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let place = fs::symlink_metadata(&self.path)?;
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
        (self.from, self.own) = listen(&self.path)?;
        Ok(())
    }
}
/// The places that this process has cleared away: nobody makes them again.
static GIVEN_UP: Mutex<Vec<PathBuf>> = Mutex::new(vec![]);

pub fn cleanup(endpoint: Endpoint) {
    let path = folder(endpoint);
    let mut given_up = GIVEN_UP.lock().unwrap_or_else(|e| e.into_inner());
    given_up.push(path.clone());
    let _ = fs::remove_file(path.join("socket"));
    let _ = fs::remove_dir(path);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const SOON: Duration = Duration::from_millis(20);

    struct Tried(Endpoint, PathBuf);
    impl Tried {
        fn new() -> Self {
            let endpoint = Endpoint::Seat(uuid::Uuid::new_v4());
            Self(endpoint, folder(endpoint))
        }
        fn listener(&self) -> Listener {
            Listener::that_looks(self.0, SOON).unwrap()
        }
        fn socket(&self) -> PathBuf {
            self.1.join("socket")
        }
        fn answers(&self) -> bool {
            UnixStream::connect(self.socket()).is_ok()
        }
        /// Comes once more, and waits until it was served: on macOS nobody is
        /// who has gone before it was looked at.
        fn ends_with_one(&self, done: std::thread::JoinHandle<()>) {
            let mut link = connect(self.0, std::process::id()).unwrap();
            let end = first_byte(&mut link, Some(Duration::from_secs(10)));
            assert!(end.is_err(), "it was not served: {end:?}");
            ends(done);
        }
        fn comes(&self) {
            let until = Instant::now() + Duration::from_secs(10);
            while !self.socket().exists() {
                assert!(Instant::now() < until, "it does not come back");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        /// Something cleans /tmp: the socket alone, and all of it.
        fn is_cleaned(&self) {
            fs::remove_file(self.socket()).unwrap();
            self.comes();
            // (It can come back in between.)
            while fs::remove_dir_all(&self.1).is_err() {}
            self.comes();
            assert_eq!(fs::metadata(&self.1).unwrap().mode() & 0o777, 0o700);
            self.gets_younger(|| ());
        }
        /// It is not taken for old, while `meanwhile` is done again and again.
        fn gets_younger(&self, mut meanwhile: impl FnMut()) {
            let made = || fs::metadata(self.socket()).unwrap().modified().unwrap();
            let old = made();
            let until = Instant::now() + Duration::from_secs(10);
            while made() == old {
                assert!(Instant::now() < until, "it is not seen to");
                meanwhile();
                std::thread::sleep(SOON / 10);
            }
        }
    }
    fn ends(done: std::thread::JoinHandle<()>) {
        let until = Instant::now() + Duration::from_secs(10);
        while !done.is_finished() {
            assert!(Instant::now() < until, "it does not end");
            std::thread::sleep(Duration::from_millis(5));
        }
        done.join().unwrap();
    }
    impl Drop for Tried {
        fn drop(&mut self) {
            cleanup(self.0);
        }
    }

    #[test]
    fn a_listener_that_lost_its_place_comes_back() {
        let tried = Tried::new();
        let listener = tried.listener();
        let done = std::thread::spawn(move || listener.serve(|_, _| true));
        tried.is_cleaned();
        tried.ends_with_one(done);
    }

    /// The same while a host is connected for days: the next one finds it.
    #[test]
    fn a_place_stays_while_somebody_is_served() {
        let tried = Tried::new();
        let listener = tried.listener();
        let done = std::thread::spawn(move || {
            let mut served = 0;
            listener.serve(|link, _| {
                served += 1;
                let _ = link.write_all(&[served]);
                // Until the host goes.
                let _ = first_byte(link, None);
                served == 3
            });
        });
        let me = std::process::id();
        let served = || {
            let mut host = connect(tried.0, me).unwrap();
            let n = first_byte(&mut host, Some(Duration::from_secs(10))).unwrap();
            (host, n)
        };
        let (first, n) = served();
        assert_eq!(n, Some(1));
        tried.is_cleaned();
        // One that comes meanwhile waits for its turn, as before.
        let mut second = connect(tried.0, me).unwrap();
        let waits = Some(SOON * 5);
        assert_eq!(first_byte(&mut second, waits).unwrap(), None);
        drop(first);
        let waits = Some(Duration::from_secs(10));
        assert_eq!(first_byte(&mut second, waits).unwrap(), Some(2));
        tried.is_cleaned();
        drop(second);
        let (third, n) = served();
        assert_eq!(n, Some(3));
        // Cleared away for good: it does not come back under anybody's hands.
        cleanup(tried.0);
        std::thread::sleep(SOON * 5);
        assert!(!tried.1.exists());
        drop(third);
        ends(done);
        assert!(!tried.1.exists());
    }

    /// A tab that prints all the time: its host asks again and again.
    #[test]
    fn a_place_stays_where_somebody_comes_all_the_time() {
        let tried = Tried::new();
        let listener = tried.listener();
        let over = Arc::new(Mutex::new(false));
        let ends = over.clone();
        let done = std::thread::spawn(move || listener.serve(|_, _| *ends.lock().unwrap()));
        let comes = || drop(connect(tried.0, std::process::id()).unwrap());
        for _ in 0..3 {
            tried.gets_younger(comes);
        }
        *over.lock().unwrap() = true;
        tried.ends_with_one(done);
    }

    #[test]
    fn a_place_is_taken_back_from_a_socket_and_not_from_somebody_else() {
        // Another socket under its name is not taken for its own.
        let tried = Tried::new();
        let mut listener = tried.listener();
        fs::remove_file(tried.socket()).unwrap();
        drop(UnixListener::bind(tried.socket()).unwrap());
        assert!(!tried.answers());
        listener.place.stay().unwrap();
        assert!(tried.answers());
        // Somebody else's place is left alone.
        fs::remove_dir_all(&tried.1).unwrap();
        fs::DirBuilder::new().mode(0o755).create(&tried.1).unwrap();
        assert!(listener.place.stay().is_err());
        assert!(!tried.socket().exists());
    }
}
