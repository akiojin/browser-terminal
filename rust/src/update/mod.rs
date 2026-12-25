//! Self-update (BT-002): an update switches what is started, it does not
//! replace a running file. A new version goes into a free slot, is started
//! on trial, judged in four stages, and confirms itself by replacing the
//! selection record.
//!
//! The pieces, each on its own:
//!
//! * [`version`] — what a version is and how versions order
//! * [`release`] — which release a channel offers
//! * [`manifest`] — the signed manifest: nothing unsigned or ill-fitting
//!   gets any further
//! * [`build`] — what this build is and whom it trusts
//! * [`check`] — the three above in order: an offer with its URL, or why not
//! * [`stage`] — the verified binary, into a free slot and nowhere else
//! * [`journal`] — the transaction record: every run, on several axes
//! * [`local`] — talking to the product on this machine
//! * [`lock`] — the trial lock and the host lock: who is alive
//! * [`permit`] — the handover permit, and the commit as a
//!   compare-and-swap of the selection record
//! * [`process`] — a process named by pid and creation time
//! * [`cli`] — `browser-terminal update …`: the command line asks, the host does
//! * [`handover`] — the predecessor's side: the candidate on trial, then the permit
//! * [`http`] — fetching over HTTPS with the system's own stack
//! * [`job`] — the Job a process was started in, and the Job the product owns
//! * [`resident`] — what the host's local endpoint does when asked to apply
//! * [`spawn`] — starting a successor that is neither a child nor in the
//!   predecessor's Job (WMI mediator + relay)
//! * [`trial`] — the candidate's side: on trial, then committing itself
//! * [`verdict`] — the four stages, judging and settling kept apart

pub mod build;
pub mod check;
pub mod cli;
pub mod handover;
pub mod http;
pub mod job;
pub mod journal;
pub mod local;
pub mod lock;
pub mod manifest;
pub mod permit;
pub mod process;
pub mod publish;
pub mod release;
pub mod restart;
pub mod resident;
pub mod spawn;
pub mod stage;
pub mod trial;
pub mod verdict;
pub mod version;

/// Now, in Unix milliseconds.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}
