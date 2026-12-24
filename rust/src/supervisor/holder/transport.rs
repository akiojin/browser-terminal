//! Local peer-identified channels shared with the comparison harness.
use super::require;
use std::time::Duration;
use uuid::Uuid;

#[derive(Clone, Copy)]
pub enum Endpoint {
    Seat(Uuid),
    Output(Uuid),
    Typing(Uuid),
    #[cfg(all(feature = "supervisor-lab", debug_assertions))]
    Comparison(Uuid, usize),
}
impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Seat(id) => write!(f, "bt-seat-{id}"),
            Self::Output(id) => write!(f, "bt-output-{id}"),
            Self::Typing(id) => write!(f, "bt-typing-{id}"),
            #[cfg(all(feature = "supervisor-lab", debug_assertions))]
            Self::Comparison(run, i) => write!(f, "bt291-{run}-{i}"),
        }
    }
}
/// How long the holder waits for a peer in the middle of a message, and a
/// host for an answer (#358). Never how long it waits for the next peer.
const HOLDER_WAITS: Duration = Duration::from_secs(3);
const HOST_WAITS: Duration = Duration::from_secs(10);

impl Endpoint {
    /// The comparison has limits of its own.
    fn limited(self) -> bool {
        matches!(self, Self::Seat(_) | Self::Output(_) | Self::Typing(_))
    }
}

#[cfg(target_os = "macos")]
#[path = "mac.rs"]
mod os;
#[cfg(windows)]
#[path = "windows.rs"]
mod os;
pub use os::*;

/// After a peer that could not be taken in (no free handle, gone again).
/// It costs that peer its answer, never the holder its PTY.
const AFTER_FAILURE: Duration = Duration::from_millis(100);

/// `session` answers whether it was the last one.
pub fn serve(
    endpoint: Endpoint,
    session: impl FnMut(&mut Link, u32) -> bool,
) -> std::io::Result<()> {
    Listener::bind(endpoint)?.serve(session);
    Ok(())
}
