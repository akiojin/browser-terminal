use super::*;
use browser_terminal::supervisor::holder::transport::{self, Endpoint};
pub use transport::Link;
pub fn connect(run: Uuid, i: usize, pid: u32) -> io::Result<Link> {
    transport::connect(Endpoint::Comparison(run, i), pid)
}
pub fn serve(run: Uuid, i: usize, mut session: impl FnMut(&mut Link, u32)) -> io::Result<()> {
    transport::serve(Endpoint::Comparison(run, i), |link, pid| {
        session(link, pid);
        false
    })
}
use std::mem::{size_of, zeroed};
use windows_sys::Win32::System::{
    // (The `K32` name is the one kernel32 has: psapi.dll is not needed.)
    ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
    Threading::{GetCurrentProcess, GetProcessHandleCount},
};

pub fn resources() -> io::Result<(u64, u32)> {
    // SAFETY: the current process pseudo handle, counters of the specified size.
    unsafe {
        let mut counters: PROCESS_MEMORY_COUNTERS = zeroed();
        let size = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        let mut handles = 0;
        if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) == 0
            || GetProcessHandleCount(GetCurrentProcess(), &mut handles) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok((counters.WorkingSetSize as u64, handles))
    }
}
