use super::{require, Endpoint, AFTER_FAILURE, HOLDER_WAITS, HOST_WAITS};
use std::{
    fs,
    io::{self, Read},
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle},
    ptr::null_mut,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, LocalFree, ERROR_NO_DATA, ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE,
    },
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SDDL_REVISION_1,
        },
        GetTokenInformation, TokenLogonSid, SECURITY_ATTRIBUTES, TOKEN_GROUPS, TOKEN_QUERY,
    },
    Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX},
    System::{
        Pipes::*,
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

/// A synchronous pipe cannot time out by itself. Every read and write of a
/// limited link is watched (`limit`).
pub struct Link {
    file: fs::File,
    waits: Option<Duration>,
}
impl Link {
    fn limited<T>(&mut self, act: impl FnOnce(&mut fs::File) -> io::Result<T>) -> io::Result<T> {
        let Some(waits) = self.waits else {
            return act(&mut self.file);
        };
        let watched = limit::watch(waits)?;
        let result = act(&mut self.file);
        match (watched.expired(), result) {
            (true, Err(_)) => Err(io::ErrorKind::TimedOut.into()),
            (_, result) => result,
        }
    }
}
impl io::Read for Link {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.limited(|file| file.read(buf))
    }
}
impl io::Write for Link {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.limited(|file| file.write(buf))
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Ends a synchronous call that takes too long. One thread for the process
/// watches all of them, and only while there are any.
mod limit {
    use std::{
        collections::HashMap,
        io,
        sync::{Condvar, Mutex, OnceLock},
        time::{Duration, Instant},
    };
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::{
            Threading::{GetCurrentThreadId, OpenThread, THREAD_TERMINATE},
            IO::CancelSynchronousIo,
        },
    };

    struct Call {
        thread: isize,
        until: Instant,
        expired: bool,
    }
    #[derive(Default)]
    struct Calls {
        now: Mutex<HashMap<u32, Call>>,
        changed: Condvar,
    }
    fn calls() -> io::Result<&'static Calls> {
        static CALLS: OnceLock<Calls> = OnceLock::new();
        static WATCHER: OnceLock<bool> = OnceLock::new();
        let calls = CALLS.get_or_init(Calls::default);
        let watching = *WATCHER.get_or_init(|| {
            std::thread::Builder::new()
                .name("pipe-limits".into())
                .spawn(move || run(calls))
                .is_ok()
        });
        if watching {
            Ok(calls)
        } else {
            Err(io::Error::other("no thread for pipe limits"))
        }
    }

    fn run(calls: &Calls) {
        let mut now = calls.now.lock().unwrap();
        loop {
            let at = Instant::now();
            for call in now.values_mut().filter(|c| c.until <= at) {
                call.expired = true;
                // The call may not have reached the kernel yet: again soon,
                // until the thread says that it is back.
                call.until = at + Duration::from_millis(50);
                // SAFETY: the handle is open until the entry is removed,
                // which takes the lock held here. So does the thread before
                // it goes on: nothing but this call can be cancelled.
                unsafe { CancelSynchronousIo(call.thread as HANDLE) };
            }
            now = match now.values().map(|c| c.until).min() {
                Some(next) => {
                    let wait = next.saturating_duration_since(Instant::now());
                    calls.changed.wait_timeout(now, wait).unwrap().0
                }
                None => calls.changed.wait(now).unwrap(),
            };
        }
    }

    pub struct Watched(&'static Calls, u32);
    pub fn watch(waits: Duration) -> io::Result<Watched> {
        let calls = calls()?;
        // SAFETY: plain calls about the current thread.
        let (id, thread) = unsafe {
            let id = GetCurrentThreadId();
            (id, OpenThread(THREAD_TERMINATE, 0, id))
        };
        if thread.is_null() {
            return Err(io::Error::last_os_error());
        }
        let call = Call {
            thread: thread as isize,
            until: Instant::now() + waits,
            expired: false,
        };
        calls.now.lock().unwrap().insert(id, call);
        calls.changed.notify_one();
        Ok(Watched(calls, id))
    }
    impl Watched {
        pub fn expired(&self) -> bool {
            self.0.now.lock().unwrap()[&self.1].expired
        }
    }
    impl Drop for Watched {
        fn drop(&mut self) {
            if let Some(call) = self.0.now.lock().unwrap().remove(&self.1) {
                // SAFETY: opened by `watch`, and nobody else has it now.
                unsafe { CloseHandle(call.thread as HANDLE) };
            }
        }
    }
}
fn pipe(endpoint: Endpoint) -> String {
    format!(r"\\.\pipe\{endpoint}")
}

// The logon SID, not the user's persistent SID. Never fall back to a
// default or user-wide DACL when this token cannot supply a logon SID.
fn logon_sid() -> io::Result<String> {
    // SAFETY: GetTokenInformation returns TOKEN_GROUPS and its backing SID
    // in aligned storage kept alive through the conversion. LocalFree owns
    // the resulting wide string.
    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut n = 0;
        GetTokenInformation(token, TokenLogonSid, null_mut(), 0, &mut n);
        let mut data = vec![0u64; (n as usize).div_ceil(8)];
        let ok = GetTokenInformation(token, TokenLogonSid, data.as_mut_ptr().cast(), n, &mut n);
        let err = io::Error::last_os_error();
        CloseHandle(token);
        if ok == 0 {
            return Err(err);
        }
        require(n as usize >= size_of::<TOKEN_GROUPS>(), "no logon SID")?;
        let groups = &*data.as_ptr().cast::<TOKEN_GROUPS>();
        require(groups.GroupCount == 1, "expected one logon SID")?;
        let mut text = null_mut();
        if ConvertSidToStringSidW(groups.Groups[0].Sid, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut len = 0;
        while *text.add(len) != 0 {
            len += 1
        }
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text.cast());
        Ok(sid)
    }
}

pub fn connect(endpoint: Endpoint, pid: u32) -> io::Result<Link> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(pipe(endpoint))?;
    let mut actual = 0;
    // SAFETY: a live client handle and writable PID.
    let ok = unsafe { GetNamedPipeServerProcessId(file.as_raw_handle(), &mut actual) };
    require(ok != 0 && pid == actual, "unexpected pipe server")?;
    Ok(Link {
        file,
        waits: endpoint.limited().then_some(HOST_WAITS),
    })
}

/// The next byte, when it comes. `None`: not within `waits`. Without `waits`
/// it is waited for as long as the peer is there.
pub fn first_byte(link: &mut Link, waits: Option<Duration>) -> io::Result<Option<u8>> {
    let limit = std::mem::replace(&mut link.waits, waits);
    let mut byte = [0];
    let read = link.read_exact(&mut byte);
    link.waits = limit;
    match read {
        Ok(()) => Ok(Some(byte[0])),
        Err(e) if e.kind() == io::ErrorKind::TimedOut => Ok(None),
        Err(e) => Err(e),
    }
}

/// The one instance of the pipe, for one peer after the other.
pub struct Listener(Link);
impl Listener {
    /// Fails if anybody else has the name already.
    pub fn bind(endpoint: Endpoint) -> io::Result<Self> {
        let name: Vec<_> = pipe(endpoint).encode_utf16().chain([0]).collect();
        let dacl: Vec<_> = format!("D:P(A;;GA;;;{})", logon_sid()?)
            .encode_utf16()
            .chain([0])
            .collect();
        // SAFETY: nul-terminated strings and live local buffers. The descriptor
        // is needed only for CreateNamedPipeW. File then owns the pipe handle.
        let file = unsafe {
            let mut sd = null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                dacl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let sa = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            };
            let h = CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_REJECT_REMOTE_CLIENTS,
                1,
                131072,
                4096,
                1000,
                &sa,
            );
            let err = io::Error::last_os_error();
            LocalFree(sd);
            if h == INVALID_HANDLE_VALUE {
                return Err(err);
            }
            fs::File::from_raw_handle(h)
        };
        // A peer that connects and says nothing would keep the writer out
        // for as long as it lives (#358).
        Ok(Self(Link {
            file,
            waits: endpoint.limited().then_some(HOLDER_WAITS),
        }))
    }
    pub fn serve(mut self, mut session: impl FnMut(&mut Link, u32) -> bool) {
        let h = self.0.file.as_raw_handle();
        loop {
            // SAFETY: the pipe is open for as long as `self`.
            let err = unsafe { ConnectNamedPipe(h, null_mut()) == 0 }
                .then(|| io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32);
            let connected = matches!(err, None | Some(ERROR_PIPE_CONNECTED));
            let mut peer = 0;
            // SAFETY: as above, and a writable PID.
            if connected && unsafe { GetNamedPipeClientProcessId(h, &mut peer) } != 0 {
                if session(&mut self.0, peer) {
                    return;
                }
            }
            // SAFETY: as above.
            unsafe { DisconnectNamedPipe(h) };
            // ERROR_NO_DATA: a peer that was gone before it was taken in.
            if !connected && err != Some(ERROR_NO_DATA) {
                std::thread::sleep(AFTER_FAILURE);
            }
        }
    }
}
