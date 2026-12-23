//! Local peer-identified channels shared with the comparison harness.
use super::require;
use uuid::Uuid;

#[derive(Clone, Copy)]
pub enum Endpoint {
    Seat(Uuid),
    #[cfg(all(feature = "supervisor-lab", debug_assertions))]
    Comparison(Uuid, usize),
}
impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Seat(id) => write!(f, "bt-seat-{id}"),
            #[cfg(all(feature = "supervisor-lab", debug_assertions))]
            Self::Comparison(run, i) => write!(f, "bt291-{run}-{i}"),
        }
    }
}
#[cfg(target_os = "macos")]
#[path = "mac.rs"]
mod os;
#[cfg(windows)]
#[path = "windows.rs"]
mod os;
pub use os::*;
