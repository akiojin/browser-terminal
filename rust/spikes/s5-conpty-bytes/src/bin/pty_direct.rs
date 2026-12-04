//! pty-direct <session> <out-prefix> [--flags N] [--answer-dsr]: the fixed
//! session on ConPTY called directly (kernel32 CreatePseudoConsole with an
//! input and an output pipe). Creation flags default to 0; `--flags` exists
//! so that single flags can be isolated (1 = PSEUDOCONSOLE_INHERIT_CURSOR,
//! 2 = RESIZE_QUIRK, 4 = WIN32_INPUT_MODE).

use s5::Pty;
use std::ffi::c_void;
use std::fs::File;
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::FromRawHandle;

type Handle = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct Coord {
    x: i16,
    y: i16,
}

#[repr(C)]
struct StartupInfoW {
    cb: u32,
    reserved: *mut u16,
    desktop: *mut u16,
    title: *mut u16,
    x: u32,
    y: u32,
    x_size: u32,
    y_size: u32,
    x_chars: u32,
    y_chars: u32,
    fill: u32,
    flags: u32,
    show_window: u16,
    cb_reserved2: u16,
    reserved2: *mut u8,
    std_input: Handle,
    std_output: Handle,
    std_error: Handle,
}

#[repr(C)]
struct StartupInfoExW {
    info: StartupInfoW,
    attribute_list: *mut c_void,
}

#[repr(C)]
struct ProcessInformation {
    process: Handle,
    thread: Handle,
    pid: u32,
    tid: u32,
}

#[link(name = "kernel32")]
extern "system" {
    fn CreatePipe(read: *mut Handle, write: *mut Handle, attrs: *mut c_void, size: u32) -> i32;
    fn CreatePseudoConsole(size: Coord, input: Handle, output: Handle, flags: u32, hpc: *mut Handle) -> i32;
    fn ResizePseudoConsole(hpc: Handle, size: Coord) -> i32;
    fn ClosePseudoConsole(hpc: Handle);
    fn InitializeProcThreadAttributeList(list: *mut c_void, count: u32, flags: u32, size: *mut usize) -> i32;
    fn UpdateProcThreadAttribute(list: *mut c_void, flags: u32, attribute: usize, value: *mut c_void, size: usize, prev: *mut c_void, ret: *mut usize) -> i32;
    fn CreateProcessW(app: *const u16, cmd: *mut u16, pa: *mut c_void, ta: *mut c_void, inherit: i32, flags: u32, env: *mut c_void, cwd: *const u16, si: *mut StartupInfoW, pi: *mut ProcessInformation) -> i32;
    fn WaitForSingleObject(h: Handle, ms: u32) -> u32;
    fn GetExitCodeProcess(h: Handle, code: *mut u32) -> i32;
    fn TerminateProcess(h: Handle, code: u32) -> i32;
    fn CloseHandle(h: Handle) -> i32;
}

const PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE: usize = 0x0002_0016;
const EXTENDED_STARTUPINFO_PRESENT: u32 = 0x0008_0000;
const STARTF_USESTDHANDLES: u32 = 0x100;

struct Direct {
    hpc: Handle,
    input: Option<File>,
    process: Handle,
    pid: u32,
    flags: u32,
}

fn check(ok: bool, what: &str) {
    if !ok {
        panic!("{what} failed: {}", std::io::Error::last_os_error());
    }
}

impl Pty for Direct {
    fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.input.as_mut().expect("input pipe").write_all(bytes)
    }
    fn resize(&mut self, cols: u16, rows: u16) -> std::io::Result<()> {
        let hr = unsafe { ResizePseudoConsole(self.hpc, Coord { x: cols as i16, y: rows as i16 }) };
        if hr == 0 { Ok(()) } else { Err(std::io::Error::other(format!("ResizePseudoConsole hresult={hr:#x}"))) }
    }
    fn try_exit(&mut self) -> Option<u32> {
        unsafe {
            if WaitForSingleObject(self.process, 0) != 0 {
                return None;
            }
            let mut code = 0u32;
            GetExitCodeProcess(self.process, &mut code);
            Some(code)
        }
    }
    fn close(&mut self) {
        self.input = None;
        if !self.hpc.is_null() {
            unsafe { ClosePseudoConsole(self.hpc) };
            self.hpc = std::ptr::null_mut();
        }
    }
    fn kill(&mut self) {
        unsafe { TerminateProcess(self.process, 1) };
    }
    fn pid(&self) -> u32 {
        self.pid
    }
    fn facts(&self) -> String {
        format!("direct kernel32 CreatePseudoConsole, dwFlags={:#x}; STARTF_USESTDHANDLES with invalid std handles; bInheritHandles=FALSE", self.flags)
    }
}

fn spawn(cols: u16, rows: u16, flags: u32) -> (Box<dyn Pty>, Box<dyn std::io::Read + Send>) {
    unsafe {
        let (mut in_read, mut in_write, mut out_read, mut out_write): (Handle, Handle, Handle, Handle) =
            (std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut());
        check(CreatePipe(&mut in_read, &mut in_write, std::ptr::null_mut(), 0) != 0, "CreatePipe(input)");
        check(CreatePipe(&mut out_read, &mut out_write, std::ptr::null_mut(), 0) != 0, "CreatePipe(output)");
        let mut hpc: Handle = std::ptr::null_mut();
        let hr = CreatePseudoConsole(Coord { x: cols as i16, y: rows as i16 }, in_read, out_write, flags, &mut hpc);
        assert_eq!(hr, 0, "CreatePseudoConsole hresult={hr:#x}");
        // The pseudoconsole holds its own references to these two ends.
        CloseHandle(in_read);
        CloseHandle(out_write);

        let mut size = 0usize;
        InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size);
        let mut list = vec![0u64; size / 8 + 1];
        let list_ptr = list.as_mut_ptr() as *mut c_void;
        check(InitializeProcThreadAttributeList(list_ptr, 1, 0, &mut size) != 0, "InitializeProcThreadAttributeList");
        check(
            UpdateProcThreadAttribute(list_ptr, 0, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, hpc, std::mem::size_of::<Handle>(), std::ptr::null_mut(), std::ptr::null_mut()) != 0,
            "UpdateProcThreadAttribute",
        );
        let mut si: StartupInfoExW = std::mem::zeroed();
        si.info.cb = std::mem::size_of::<StartupInfoExW>() as u32;
        // Same as portable-pty: keep the child off any std handles this
        // (possibly redirected) harness process has.
        si.info.flags = STARTF_USESTDHANDLES;
        si.info.std_input = -1isize as Handle;
        si.info.std_output = -1isize as Handle;
        si.info.std_error = -1isize as Handle;
        si.attribute_list = list_ptr;
        let mut cmd: Vec<u16> = std::ffi::OsStr::new("pwsh.exe -NoProfile").encode_wide().chain(Some(0)).collect();
        let mut pi: ProcessInformation = std::mem::zeroed();
        check(
            CreateProcessW(std::ptr::null(), cmd.as_mut_ptr(), std::ptr::null_mut(), std::ptr::null_mut(), 0, EXTENDED_STARTUPINFO_PRESENT, std::ptr::null_mut(), std::ptr::null(), &mut si.info, &mut pi) != 0,
            "CreateProcessW",
        );
        CloseHandle(pi.thread);
        std::mem::forget(list); // must outlive the process creation; the spike exits soon after
        let direct = Direct { hpc, input: Some(File::from_raw_handle(in_write)), process: pi.process, pid: pi.pid, flags };
        (Box::new(direct), Box::new(File::from_raw_handle(out_read)))
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let answer = a.iter().any(|x| x == "--answer-dsr");
    let flags: u32 = a.iter().position(|x| x == "--flags").and_then(|i| a.get(i + 1)).and_then(|v| v.parse().ok()).unwrap_or(0);
    let name = if flags == 0 { "pty-direct".to_string() } else { format!("pty-direct-flags{flags}") };
    s5::run(&name, &a[1], &a[2], answer, |cols, rows| spawn(cols, rows, flags));
}
