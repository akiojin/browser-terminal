//! One thread for everything the server writes to the config directory
//! (the session store, the audit log).
//!
//! File I/O blocks, so none of it runs on the async runtime or inside the
//! coordinator: callers hand a job to the [`DiskQueue`] and go on. Jobs run
//! one at a time, in the order they were queued — two appends to the audit
//! log cannot interleave, and a later snapshot of the store is never
//! overwritten by an earlier one.

use std::sync::mpsc;

type Job = Box<dyn FnOnce() + Send + 'static>;

/// The handle on the disk thread. Cheap to clone. The thread ends when the
/// last handle is dropped.
#[derive(Clone)]
pub struct DiskQueue {
    tx: mpsc::Sender<Job>,
}

impl std::fmt::Debug for DiskQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DiskQueue")
    }
}

impl DiskQueue {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("disk-writer".into())
            .spawn(move || {
                for job in rx {
                    job();
                }
            })
            .expect("spawn disk writer thread");
        DiskQueue { tx }
    }

    /// Queue a job. Never blocks.
    pub fn run(&self, job: impl FnOnce() + Send + 'static) {
        let _ = self.tx.send(Box::new(job));
    }

    /// Wait until everything queued so far has been done. BLOCKS: call it
    /// from a plain thread (or `spawn_blocking`), never from async code.
    pub fn flush(&self) {
        let (done, wait) = mpsc::channel::<()>();
        self.run(move || {
            let _ = done.send(());
        });
        let _ = wait.recv();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn jobs_run_in_order_and_flush_waits_for_them() {
        let disk = DiskQueue::start();
        let seen = Arc::new(Mutex::new(Vec::new()));
        for n in 0..100 {
            let seen = seen.clone();
            disk.clone().run(move || {
                if n == 0 {
                    std::thread::sleep(std::time::Duration::from_millis(30));
                }
                seen.lock().unwrap().push(n);
            });
        }
        disk.flush();
        assert_eq!(*seen.lock().unwrap(), (0..100).collect::<Vec<_>>());
    }
}
