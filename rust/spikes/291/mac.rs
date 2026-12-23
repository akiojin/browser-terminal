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
pub fn cleanup(run: Uuid, i: usize) {
    transport::cleanup(Endpoint::Comparison(run, i));
}

pub fn resources() -> io::Result<(u64, u32)> {
    let pid = std::process::id() as i32;
    // SAFETY: libproc fills two fixed-size buffers, lengths given in bytes.
    unsafe {
        let mut task: libc::proc_taskinfo = std::mem::zeroed();
        let bytes = std::mem::size_of_val(&task) as i32;
        let mut fds: [libc::proc_fdinfo; 1024] = std::mem::zeroed();
        let cap = std::mem::size_of_val(&fds) as i32;
        let n = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            (&mut task as *mut libc::proc_taskinfo).cast(),
            bytes,
        );
        let used = libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), cap);
        require(
            n == bytes && used > 0 && used < cap,
            "incomplete libproc sample",
        )?;
        Ok((
            task.pti_resident_size,
            (used / libc::PROC_PIDLISTFD_SIZE) as u32,
        ))
    }
}
