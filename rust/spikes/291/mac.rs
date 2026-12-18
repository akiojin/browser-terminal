use super::*;
use std::os::{
    fd::AsRawFd,
    unix::{
        fs::DirBuilderExt,
        net::{UnixListener, UnixStream},
    },
};

pub type Link = UnixStream;

// macOS sockaddr_un has just 104 bytes. Use a private, atomically created
// directory even when the actual install is deep under /var/folders.
fn folder(run: Uuid, i: usize) -> PathBuf {
    PathBuf::from(format!("/tmp/bt291-{run}-{i}"))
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

pub fn connect(run: Uuid, i: usize, pid: u32) -> io::Result<Link> {
    let link = UnixStream::connect(folder(run, i).join("socket"))?;
    require(peer(&link)? == pid, "unexpected holder")?;
    Ok(link)
}

pub fn serve(run: Uuid, i: usize, mut session: impl FnMut(&mut Link, u32)) -> io::Result<()> {
    let path = folder(run, i);
    fs::DirBuilder::new().mode(0o700).create(&path)?;
    let listener = UnixListener::bind(path.join("socket"))?;
    for link in listener.incoming() {
        let mut link = link?;
        link.set_read_timeout(Some(Duration::from_secs(3)))?;
        link.set_write_timeout(Some(Duration::from_secs(3)))?;
        if let Ok(pid) = peer(&link) {
            session(&mut link, pid);
        }
    }
    Ok(())
}
pub fn cleanup(run: Uuid, i: usize) {
    let path = folder(run, i);
    let _ = fs::remove_file(path.join("socket"));
    let _ = fs::remove_dir(path);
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
