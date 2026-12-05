//! What the fixed launcher and the product share (BT-001): where things are
//! in an install, the names the launcher uses to tell the product how it was
//! started, and the selection record.
//!
//! Std only — no dependencies, no async runtime, no network. The launcher
//! links this crate and must stay that small.

pub mod layout;
pub mod selection;
