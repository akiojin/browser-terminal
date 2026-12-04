//! browser-terminal, Rust implementation — Phase 1, slice 1.
//!
//! A local HTTP/WebSocket server that runs real shells on PTYs and serves
//! the repo's `src/ui.html` unchanged. This slice is the server core the
//! current UI can drive, speaking the Node server's protocol exactly.
//!
//! Modules:
//! * [`coordinator`] — the single-owner actor holding all session state
//! * [`pty`] — the `Pty` trait and the Windows ConPTY implementation
//! * [`server`] — axum HTTP + WebSocket
//! * [`config`] — `config.toml` and the token check
//! * [`scrollback`] — the replay trimming algorithm
//! * [`restore`] — the pure planning half of a restore
//! * [`osc7`] — working-directory reports from the shell

pub mod config;
pub mod coordinator;
pub mod osc7;
pub mod pty;
pub mod restore;
pub mod scrollback;
pub mod server;

/// The version `/version` reports.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
