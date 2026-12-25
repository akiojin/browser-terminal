//! That a process under a debugger is told from the others (macOS; BT-003
//! FR-90, the audit of #405).
//!
//! It forks without starting a program, and the child holds a copy of every
//! open file until it ends: a test binary of its own, with nothing else in it.
//!
//! The child ends by itself. A signal to a traced process, and that may go for
//! SIGKILL too, can stop it for its debugger in place of ending it: whoever
//! waits for its end then waits for ever.
#![cfg(target_os = "macos")]

use browser_terminal::pty::unix::traced;
use std::time::{Duration, Instant};

#[test]
fn a_traced_process_is_told() {
    let (mut said, mut over) = ([0; 2], [0; 2]);
    // SAFETY: the child calls nothing but the system, and leaves with `_exit`.
    let pid = unsafe {
        assert_eq!(libc::pipe(said.as_mut_ptr()), 0);
        assert_eq!(libc::pipe(over.as_mut_ptr()), 0);
        let pid = libc::fork();
        if pid == 0 {
            // (Nobody waits for the end of this one's output, and the end of
            // the test is told to it, however that comes.)
            for fd in [0, 1, 2, said[0], over[1]] {
                libc::close(fd);
            }
            let done = libc::ptrace(libc::PT_TRACE_ME, 0, std::ptr::null_mut(), 0) == 0;
            libc::write(said[1], (&done as *const bool).cast(), 1);
            let mut end = 0u8;
            libc::read(over[0], (&mut end as *mut u8).cast(), 1);
            libc::_exit(0);
        }
        libc::close(said[1]);
        libc::close(over[0]);
        pid
    };
    assert!(pid > 0);
    let mut done = 0u8;
    // SAFETY: a buffer of the size given.
    let heard = unsafe { libc::read(said[0], (&mut done as *mut u8).cast(), 1) };
    let seen = traced(pid);
    // SAFETY: this test's own pipe.
    unsafe { libc::close(over[1]) };
    let until = Instant::now() + Duration::from_secs(20);
    let mut status = 0;
    // SAFETY: the child of this test.
    while unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } == 0 {
        assert!(Instant::now() < until, "the traced process does not end");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(libc::WIFEXITED(status), "it did not end by itself: {status:#x}");
    assert_eq!((heard, done), (1, 1), "this system lets nobody be traced");
    assert_eq!(seen, Some(true));
    assert_eq!(traced(std::process::id() as libc::pid_t), Some(false));
}
