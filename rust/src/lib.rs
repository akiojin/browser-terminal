//! browser-terminal, Rust implementation — Phase 1 (slices 1 and 2).
//!
//! A local HTTP/WebSocket server that runs real shells on PTYs and serves
//! the repo's `src/ui.html` unchanged, speaking the Node server's protocol
//! exactly. Sessions are saved to `sessions.json` and restored at start;
//! the agent API and the audit log work as the Node server's do.
//!
//! Modules:
//! * [`coordinator`] — the single-owner actor holding all session state
//! * [`pty`] — the `Pty` trait, with the Windows (ConPTY) and the POSIX
//!   (openpty) implementations
//! * [`server`] — axum HTTP + WebSocket, the agent API
//! * [`config`] — `config.toml` and the token check
//! * [`scrollback`] — the replay trimming algorithm
//! * [`restore`] — the pure planning half of a restore
//! * [`store`] — `sessions.json`: reading (pure), saving, quarantine
//! * [`audit`] — the audit log
//! * [`applog`] — `logs/bt.log`, what the product says about itself
//! * [`bundle`] — the diagnostics file a developer writes from the tray
//! * [`diagnostics`] — what the product measures about itself, for the tray
//! * [`experiments`] — the features that are on in Developer mode only
//! * [`transcript`] — the plain-text transcript the agent API reads
//! * [`disk`] — the one thread that writes to the config directory
//! * [`perf`] — `perf.log`, the page's performance snapshots
//! * [`preview`] — the last lines of a past session, for the list of them
//! * [`stages`] — how long the stages of the first read take (opt-in)
//! * [`outbox`] — one client's outgoing queue: memory first, then a file
//! * [`readers`] — what is read out of a session's output as it goes by:
//!   the bell, the title, the working directory, the shell's commands
//! * [`osc7`] — what a working-directory report says
//! * [`install`] — how this process was launched, the launch probe, and
//!   the housekeeping the fixed launcher leaves to the product
//! * [`launcher_swap`] — replacing the launcher's entry binaries
//! * [`installer`] — installing, and the switch from the Node version
//! * [`stop_reason`] — who sent the signal that stops the server (Unix)
//! * [`tray`] — the tray icon and its menu, in the product's own process
//! * [`autostart`] — start at login: the registration of the fixed entry
//!
//! The fixed launcher itself is the crate `launcher`; what it shares with
//! the product (the install layout, the selection record) is `install`.

pub mod applog;
pub mod audit;
pub mod autostart;
pub mod bundle;
pub mod commands;
pub mod config;
pub mod coordinator;
pub mod diagnostics;
pub mod disk;
pub mod experiments;
pub mod gate;
pub mod guard;
pub mod image;
pub mod install;
pub mod installer;
pub mod launcher_swap;
pub mod osc7;
pub mod outbox;
pub mod resume;
pub mod perf;
pub mod plain;
pub mod preview;
pub mod profiles;
pub mod pty;
pub mod readers;
pub mod restore;
pub mod scrollback;
pub mod split;
pub mod server;
pub mod session_lock;
pub mod stages;
#[cfg(unix)]
pub mod stop_reason;
pub mod store;
pub mod supervisor;
pub mod tabs;
pub mod transcript;
pub mod title;
pub mod tray;
pub mod update;
pub mod upload;
pub mod width_table;

/// The version `/version` reports: `Cargo.toml`'s, or the release
/// candidate's whole version when the build was given one (`build.rs`).
pub const VERSION: &str = env!("BT_VERSION");
/// The commit this was built from (`unknown` outside the release build).
pub const BUILD_COMMIT: &str = env!("BT_BUILD_COMMIT");
