//! A key, typed on the terminal and shown nowhere (BT-006 FR-30). Only a
//! terminal will do: what is piped in was written down somewhere first.
use std::fs::File;
#[cfg(unix)]
use std::io::Write;
use std::io::{self, Read};

/// `Err`: there is no terminal, or the input was given up. The caller then
/// refuses what the key was for.
pub fn read(prompt: &str) -> io::Result<String> {
    let mut terminal = Quiet::open()?;
    terminal.show(prompt)?;
    let typed = line(&mut terminal.input);
    let _ = terminal.show("\r\n");
    typed
}

/// Byte by byte: the terminal edits nothing while it is quiet.
fn line(input: &mut impl Read) -> io::Result<String> {
    let mut typed = Vec::new();
    let mut byte = [0];
    loop {
        if input.read(&mut byte)? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        match byte[0] {
            b'\r' | b'\n' => break,
            // Ctrl+C, Ctrl+D, Ctrl+Z.
            3 | 4 | 26 => return Err(io::ErrorKind::Interrupted.into()),
            8 | 127 => {
                typed.pop();
            }
            b if b.is_ascii_graphic() && typed.len() < 256 => typed.push(b),
            _ => {}
        }
    }
    String::from_utf8(typed)
        .ok()
        .filter(|key| !key.is_empty())
        .ok_or_else(|| io::Error::other("nothing was typed"))
}

/// The terminal of this process, without an echo until it is dropped.
struct Quiet {
    input: File,
    #[cfg(windows)]
    output: File,
    before: Mode,
    #[cfg(unix)]
    _signals: Signals,
}

/// While the terminal is quiet, a request to end this process only ends the
/// reading: whoever dies here leaves a terminal behind that shows nothing.
#[cfg(unix)]
struct Signals([(libc::c_int, libc::sigaction); 3]);
#[cfg(unix)]
impl Signals {
    fn hold() -> Self {
        extern "C" fn nothing(_: libc::c_int) {}
        Self([libc::SIGTERM, libc::SIGHUP, libc::SIGINT].map(|signal| {
            // SAFETY: complete actions, and a handler that does nothing.
            // Without SA_RESTART the read under way comes back.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                let mut before: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = nothing as extern "C" fn(libc::c_int) as libc::sighandler_t;
                libc::sigemptyset(&mut action.sa_mask);
                libc::sigaction(signal, &action, &mut before);
                (signal, before)
            }
        }))
    }
}
#[cfg(unix)]
impl Drop for Signals {
    fn drop(&mut self) {
        for (signal, before) in &self.0 {
            // SAFETY: the action that was there before.
            unsafe { libc::sigaction(*signal, before, std::ptr::null_mut()) };
        }
    }
}

#[cfg(unix)]
type Mode = libc::termios;
#[cfg(windows)]
type Mode = u32;

impl Quiet {
    #[cfg(unix)]
    fn open() -> io::Result<Self> {
        use std::os::fd::AsRawFd;
        let input = File::options().read(true).write(true).open("/dev/tty")?;
        let mut before = std::mem::MaybeUninit::uninit();
        // SAFETY: a live descriptor and a buffer that the call fills.
        let before = unsafe {
            if libc::tcgetattr(input.as_raw_fd(), before.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            before.assume_init()
        };
        let mut quiet = before;
        // Ctrl+C comes as a byte: a signal would leave the terminal silent.
        quiet.c_lflag &= !(libc::ECHO | libc::ECHONL | libc::ICANON | libc::ISIG);
        quiet.c_cc[libc::VMIN] = 1;
        quiet.c_cc[libc::VTIME] = 0;
        let quiet_now = Self { input, before, _signals: Signals::hold() };
        quiet_now.set(&quiet)?;
        Ok(quiet_now)
    }
    #[cfg(unix)]
    fn set(&self, mode: &Mode) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        // SAFETY: a live descriptor and a complete termios. FLUSH: what was
        // typed before the prompt is no answer to it.
        if unsafe { libc::tcsetattr(self.input.as_raw_fd(), libc::TCSAFLUSH, mode) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(unix)]
    fn show(&mut self, text: &str) -> io::Result<()> {
        self.input.write_all(text.as_bytes())
    }

    #[cfg(windows)]
    fn open() -> io::Result<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Console::{FlushConsoleInputBuffer, GetConsoleMode};
        let open = |name| File::options().read(true).write(true).open(name);
        let (input, output) = (open("CONIN$")?, open("CONOUT$")?);
        let mut before = 0;
        // SAFETY: a live console handle and a local.
        unsafe {
            if GetConsoleMode(input.as_raw_handle(), &mut before) == 0 {
                return Err(io::Error::last_os_error());
            }
            FlushConsoleInputBuffer(input.as_raw_handle());
        }
        let quiet = Self {
            input,
            output,
            before,
        };
        use windows_sys::Win32::System::Console::{
            ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
        };
        quiet.set(&(before & !(ENABLE_ECHO_INPUT | ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT)))?;
        Ok(quiet)
    }
    #[cfg(windows)]
    fn set(&self, mode: &Mode) -> io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        // SAFETY: a live console handle.
        if unsafe {
            windows_sys::Win32::System::Console::SetConsoleMode(self.input.as_raw_handle(), *mode)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(windows)]
    fn show(&mut self, text: &str) -> io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        // As text: bytes would be read in the console's own code page.
        let text: Vec<u16> = text.encode_utf16().collect();
        let mut written = 0;
        // SAFETY: a live console handle, and a buffer with its length.
        let ok = unsafe {
            windows_sys::Win32::System::Console::WriteConsoleW(
                self.output.as_raw_handle(),
                text.as_ptr().cast(),
                text.len() as u32,
                &mut written,
                std::ptr::null(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for Quiet {
    fn drop(&mut self) {
        let _ = self.set(&self.before);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_one_line_and_giving_up_is_no_key() {
        let typed = |bytes: &[u8]| line(&mut &bytes[..]);
        assert_eq!(typed(b"abx\x7fc\rrest").unwrap(), "abc");
        assert_eq!(typed(b" a\tb\x1b \n").unwrap(), "ab");
        for none in [&b"\r"[..], b"", b"abc", b"abc\x03\r", b"abc\x04\r"] {
            assert!(typed(none).is_err(), "{none:?}");
        }
    }
}
