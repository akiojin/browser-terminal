//! Jobs (Windows): the one found, and the one owned.
//!
//! Spike S2 showed that whether a process sits in a Job is not a constant
//! of the machine, and that a Job with KILL_ON_JOB_CLOSE and no breakaway
//! takes every process in it down when its owner goes — whatever recipe
//! started them (Issue #68). Two consequences live here:
//!
//! * [`ambient`] — the Job this process was *started in*, measured before
//!   the product makes one of its own. It goes into the Ready report: a
//!   candidate held in somebody else's kill-on-close Job is not confirmed.
//! * [`OwnJob`] — the Job the product creates and holds itself. What has
//!   to end with the host is put in it on purpose; nothing relies on a Job
//!   that happens to be around.

use super::verdict::JobReport;

/// The Job this process is in right now. Call it first thing: once the
/// process is in a Job of its own, that one answers instead.
#[cfg(windows)]
pub fn ambient() -> JobReport {
    use std::mem::{size_of, zeroed};
    use windows_sys::Win32::System::JobObjects::{IsProcessInJob, JobObjectExtendedLimitInformation, QueryInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: calls on the current process's pseudo-handle with pointers
    // to locals of the documented types and sizes.
    unsafe {
        let mut in_job = 0;
        if IsProcessInJob(GetCurrentProcess(), std::ptr::null_mut(), &mut in_job) == 0 {
            // It cannot even be asked: taken for a Job of unknown limits.
            return JobReport { in_job: true, limit_flags: None, owned: false };
        }
        if in_job == 0 {
            return JobReport::NONE;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
        let asked = QueryInformationJobObject(
            std::ptr::null_mut(),
            JobObjectExtendedLimitInformation,
            (&mut info as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            std::ptr::null_mut(),
        );
        let limit_flags = (asked != 0).then_some(info.BasicLimitInformation.LimitFlags);
        JobReport { in_job: true, limit_flags, owned: false }
    }
}

#[cfg(not(windows))]
pub fn ambient() -> JobReport {
    JobReport::NONE
}

/// A Job this process created and holds. While the handle lives, the Job
/// lives; when the process ends — however — the handle closes and, with
/// `KILL_ON_JOB_CLOSE`, everything still in the Job ends with it.
#[cfg(windows)]
#[derive(Debug)]
pub struct OwnJob(windows_sys::Win32::Foundation::HANDLE);

// SAFETY: a Job handle may be used from any thread.
#[cfg(windows)]
unsafe impl Send for OwnJob {}
#[cfg(windows)]
unsafe impl Sync for OwnJob {}

#[cfg(windows)]
impl OwnJob {
    /// An unnamed Job, its handle not inheritable, with exactly
    /// `limit_flags`.
    pub fn create(limit_flags: u32) -> std::io::Result<OwnJob> {
        use std::mem::{size_of, zeroed};
        use windows_sys::Win32::System::JobObjects::{CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION};
        // SAFETY: as in `ambient`; the handle is owned by the returned value.
        unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let job = OwnJob(handle);
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
            info.BasicLimitInformation.LimitFlags = limit_flags;
            let set = SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if set == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(job)
        }
    }

    /// Put the process behind `process_handle` into this Job.
    pub fn assign(&self, process_handle: windows_sys::Win32::Foundation::HANDLE) -> std::io::Result<()> {
        // SAFETY: both handles are valid for the duration of the call.
        let ok = unsafe { windows_sys::Win32::System::JobObjects::AssignProcessToJobObject(self.0, process_handle) };
        if ok == 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
    }

    /// Put this process into the Job.
    pub fn assign_current(&self) -> std::io::Result<()> {
        // SAFETY: the pseudo-handle of the current process is always valid.
        self.assign(unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() })
    }

    /// End everything that is in it, the Jobs inside it included. The system
    /// may take a moment over it.
    pub fn terminate(&self) -> std::io::Result<()> {
        // SAFETY: the handle is owned by this value.
        let ok = unsafe { windows_sys::Win32::System::JobObjects::TerminateJobObject(self.0, 1) };
        if ok == 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
    }

    /// How many processes in it still run.
    pub fn running(&self) -> std::io::Result<u32> {
        use std::mem::{size_of, zeroed};
        use windows_sys::Win32::System::JobObjects::{JobObjectBasicAccountingInformation, QueryInformationJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION};
        // SAFETY: a local of the documented type and size.
        unsafe {
            let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = zeroed();
            let ok = QueryInformationJobObject(
                self.0,
                JobObjectBasicAccountingInformation,
                (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            );
            if ok == 0 { Err(std::io::Error::last_os_error()) } else { Ok(info.ActiveProcesses) }
        }
    }

    /// Whether the process behind `process_handle` is in this Job.
    pub fn contains(&self, process_handle: windows_sys::Win32::Foundation::HANDLE) -> bool {
        let mut in_job = 0;
        // SAFETY: valid handles, pointer to a local.
        let ok = unsafe { windows_sys::Win32::System::JobObjects::IsProcessInJob(process_handle, self.0, &mut in_job) };
        ok != 0 && in_job != 0
    }

    #[cfg(all(feature = "supervisor-lab", debug_assertions))]
    pub(crate) fn comparison_number(&self) -> usize {
        self.0 as usize
    }

    /// The FR-18 observer needs positive evidence of non-membership too.
    /// A failed query cannot be counted as a process outside the test Job.
    #[cfg(all(feature = "supervisor-lab", debug_assertions))]
    pub fn comparison_membership(&self, process_handle: windows_sys::Win32::Foundation::HANDLE) -> std::io::Result<bool> {
        let mut in_job = 0;
        // SAFETY: the caller keeps the process handle open for this query.
        let ok = unsafe { windows_sys::Win32::System::JobObjects::IsProcessInJob(process_handle, self.0, &mut in_job) };
        if ok == 0 { Err(std::io::Error::last_os_error()) } else { Ok(in_job != 0) }
    }
}

/// The product's own Job (spike S2): created by this process, holding
/// this process and whatever it starts from here on — the shells and
/// their consoles. It ends them when the process ends, however it ends;
/// no session outlives the host that owned it. The next version is not
/// started as a child but through the mediator, outside of it.
///
/// Call it after [`ambient`] has been measured. `Err`: this process could
/// not be put into a Job of its own (it sits in one that does not allow
/// nesting); the product runs without.
#[cfg(windows)]
pub fn own_the_process() -> std::io::Result<OwnJob> {
    let job = OwnJob::create(super::verdict::JOB_KILL_ON_CLOSE)?;
    job.assign_current()?;
    Ok(job)
}

#[cfg(windows)]
impl Drop for OwnJob {
    fn drop(&mut self) {
        // SAFETY: the handle is owned and closed once.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::super::verdict::{JOB_BREAKAWAY_OK, JOB_KILL_ON_CLOSE};
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::windows::io::AsRawHandle;
    use std::process::{Child, Command, Stdio};

    /// Not a test of its own: the child side. Run as a child process, it
    /// waits for a line, then prints the Job it finds itself in.
    #[test]
    fn child_reports_its_ambient_job() {
        if std::env::var("BT_TEST_JOB_CHILD").is_err() {
            return;
        }
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).unwrap();
        let job = ambient();
        println!("\nJOB in_job={} flags={:?} dies={}", job.in_job, job.limit_flags, job.dies_with_a_foreign_job());
        // Stay until told to go (or until the Job takes this process).
        std::io::stdin().read_line(&mut line).unwrap();
    }

    struct Kid {
        child: Child,
        out: BufReader<std::process::ChildStdout>,
    }

    fn kid() -> Kid {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "update::job::tests::child_reports_its_ambient_job", "--nocapture", "--test-threads=1"])
            .env("BT_TEST_JOB_CHILD", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        Kid { child, out }
    }

    impl Kid {
        fn handle(&self) -> windows_sys::Win32::Foundation::HANDLE {
            self.child.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE
        }

        /// Tell the child to look, and read what it found.
        fn ask(&mut self) -> String {
            self.child.stdin.as_mut().unwrap().write_all(b"look
").unwrap();
            loop {
                let mut line = String::new();
                assert_ne!(self.out.read_line(&mut line).unwrap(), 0, "the child ended without a report");
                if line.starts_with("JOB ") {
                    return line.trim_end().to_string();
                }
            }
        }

        /// Whether the child ends within a few seconds — without being
        /// told anything (its input stays open).
        fn ends_by_itself(&mut self) -> bool {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                if self.child.try_wait().unwrap().is_some() {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            false
        }

        /// Tell the child to go, and wait for it.
        fn dismiss(mut self) -> bool {
            self.child.stdin.as_mut().unwrap().write_all(b"go
").unwrap();
            let mut rest = String::new();
            let _ = std::io::Read::read_to_string(&mut self.out, &mut rest);
            self.child.wait().unwrap().success()
        }
    }

    /// The S2 r3 situation, made here: a process put into a Job that
    /// kills on close and allows no breakaway sees exactly that, and is
    /// taken down when the Job's only handle closes.
    #[test]
    fn a_process_in_a_kill_on_close_job_sees_it_and_dies_with_it() {
        let job = OwnJob::create(JOB_KILL_ON_CLOSE).unwrap();
        let mut kid = kid();
        assert!(!job.contains(kid.handle()));
        job.assign(kid.handle()).unwrap();
        assert!(job.contains(kid.handle()));
        assert_eq!(kid.ask(), format!("JOB in_job=true flags=Some({JOB_KILL_ON_CLOSE}) dies=true"));

        // While the Job is held the child stays…
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(kid.child.try_wait().unwrap().is_none());
        // …and when the owner lets go, it ends, though nobody told it to.
        drop(job);
        assert!(kid.ends_by_itself());
    }

    #[test]
    fn a_job_that_does_not_kill_on_close_lets_its_processes_live() {
        let job = OwnJob::create(0).unwrap();
        let mut kid = kid();
        job.assign(kid.handle()).unwrap();
        assert_eq!(kid.ask(), "JOB in_job=true flags=Some(0) dies=false");
        drop(job);
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(kid.child.try_wait().unwrap().is_none());
        assert!(kid.dismiss());
    }

    /// Kill-on-close with breakaway allowed: a way out exists, so it is
    /// not reported as fatal.
    #[test]
    fn a_job_that_allows_breakaway_is_not_reported_as_fatal() {
        let flags = JOB_KILL_ON_CLOSE | JOB_BREAKAWAY_OK;
        let job = OwnJob::create(flags).unwrap();
        let mut kid = kid();
        job.assign(kid.handle()).unwrap();
        assert_eq!(kid.ask(), format!("JOB in_job=true flags=Some({flags}) dies=false"));
        assert!(kid.dismiss());
    }

    /// A child inherits its parent's Job — which is why the Job a process
    /// is started in says something about the one who started it.
    #[test]
    fn the_ambient_job_is_measured_not_assumed() {
        let here = ambient();
        let mut kid = kid();
        let report = kid.ask();
        assert!(report.starts_with(&format!("JOB in_job={} flags={:?}", here.in_job, here.limit_flags)), "{report} vs {here:?}");
        assert!(kid.dismiss());
    }
}
