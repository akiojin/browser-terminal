//! That a process under a debugger is told from the others (macOS; BT-003
//! FR-90, the audit of #405).
//!
//! It forks without starting a program, and the child holds a copy of every
//! open file until it is killed: a test binary of its own, with nothing else
//! in it.
#![cfg(target_os = "macos")]

use browser_terminal::pty::unix::traced;

#[test]
fn a_traced_process_is_told() {
    let mut said = [0; 2];
    // SAFETY: the child calls nothing but the system before it is killed.
    let pid = unsafe {
        assert_eq!(libc::pipe(said.as_mut_ptr()), 0);
        let pid = libc::fork();
        if pid == 0 {
            let done = libc::ptrace(libc::PT_TRACE_ME, 0, std::ptr::null_mut(), 0) == 0;
            libc::write(said[1], (&done as *const bool).cast(), 1);
            loop {
                libc::pause();
            }
        }
        pid
    };
    assert!(pid > 0);
    let mut done = 0u8;
    let mut status = 0;
    // SAFETY: a buffer of the size given; the child of this test.
    let seen = unsafe {
        assert_eq!(libc::read(said[0], (&mut done as *mut u8).cast(), 1), 1);
        let seen = traced(pid);
        libc::kill(pid, libc::SIGKILL);
        // (A traced one is heard of also when it only stops.)
        while libc::waitpid(pid, &mut status, 0) == pid && libc::WIFSTOPPED(status) {
            libc::kill(pid, libc::SIGKILL);
        }
        libc::close(said[0]);
        libc::close(said[1]);
        seen
    };
    assert_eq!(done, 1, "this system lets nobody be traced");
    assert_eq!(seen, Some(true));
    assert_eq!(traced(std::process::id() as libc::pid_t), Some(false));
}
