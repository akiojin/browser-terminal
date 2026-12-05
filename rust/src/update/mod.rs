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

pub mod manifest;
pub mod release;
pub mod version;
