# browser-terminal — Rust implementation (Phase 1, slice 1)

The server core of the Rust replacement (v0.5.0): a local HTTP/WebSocket
server that runs real shells on PTYs and serves the repo's `src/ui.html`
unchanged, speaking the Node server's protocol exactly. Task brief:
`PHASE1-TASK.md`. Specs: `../specs/` (BT-003, BT-006, BT-008, BT-009).

The Node implementation under `../src` is untouched and stays the product
until the later phases land.

## Build, test, run

```
cd rust
cargo build
cargo test
cargo run -- --config <path-to-config.toml>
```

Without `--config` the server reads the same file as the Node server
(`%APPDATA%\browser-terminal\config.toml` on Windows) — and therefore wants
the same port. Do not start it next to a running Node server without a
config of its own; the conformance harness always uses a temp directory and
a free port.

## Layout

| Module | What it owns |
|---|---|
| `coordinator` | Single-owner actor. All session state lives here and changes serially; HTTP/WS handlers and PTY threads only send it commands. Decides message order: `hello` → replay as one binary message → `replay_end` (restored sessions, first attach only). A client whose backlog of live output passes 16 MiB (it stopped reading) is dropped; the others are unaffected. What it is sent on attach is exempt while it waits, whatever its size. |
| `pty` | The `Pty` / `PtyBackend` traits and `PtyWorker` (blocking PTY calls on a dedicated thread). Killing a shell bypasses the worker's queue, so a blocked write cannot delay it. `pty::conpty` is the Windows implementation: ConPTY called directly, creation flags 0, `ClosePseudoConsole` after the shell exits and a drain to EOF (spike S5). |
| `server` | axum HTTP + WS: `GET /`, `GET /sessions`, `GET /version`, `DELETE`/`PATCH /sessions/:id`, `/ws`. |
| `config` | `config.toml` (lenient reading, same directory as the Node server) and the token check. |
| `scrollback` | The replay trimming algorithm, ported from `src/scrollback.js`. |
| `restore` | `plan_restore`: the pure half of a restore (BT-003 FR-7). Execution is `Coordinator::execute_restore`. |
| `osc7` | Working-directory reports from the shell. |

Multiple sessions are supported: the coordinator keeps a keyed collection
and every command names its session.

## The UI page

- **Development** (debug build): `GET /` reads `../src/ui.html` from disk on
  every request, so an edit shows on reload. `--ui <path>` serves another file.
- **Release packaging**: a release build serves the copy compiled in with
  `include_str!("../../src/ui.html")` (BT-006 FR-10) and needs no file beside
  the executable. A unit test asserts the embedded copy equals the repo file.

## Japanese output (Issue #73)

PowerShell sessions start with
`-NoLogo -NoExit -Command [Console]::OutputEncoding=[System.Text.UTF8Encoding]::new()`,
which makes the console output code page UTF-8 for the session (spike S5:
this persists across prompts, `chcp 65001` does not). Other shells get
`-NoLogo` as with the Node server and are not covered.

## Conformance harness (runs on Windows)

```
cd rust/conformance
npm install            # ws + playwright-core (drives the installed Edge/Chrome)
(cd ../.. && npm ci)   # the Node reference server's own dependencies
(cd .. && cargo build)
node run.js            # or: --only protocol | ui | scrollback
```

`run.js` runs every check against the Node server (the reference) and the
Rust server and prints the verdicts side by side; the report is also written
to `conformance/out/report.md`. Each server gets a throwaway config directory
and a free port — the real config directory and port 17337 are never touched.

- `protocol.js` — HTTP and WebSocket: statuses, exact message texts, message
  order and boundaries (hello shape, replay = one binary message, exactly one
  `replay_end`, input → output, resize, `/version`, …).
- `ui.js` — Playwright, headless: opens the real page, creates a session,
  types, and asserts on the text the page rendered, including the exact
  Japanese string.
- `scrollback-parity.js` — the Node trim function and the Rust binary on the
  same inputs (the Node suite's cases plus seeded random streams).

A known bug of the reference shows as `FAIL (known)` for Node only when the
check itself ruled out everything else. For Issue #73: the session reported
a non-UTF-8 console output code page, `type` exited 0, the line is garbled,
and the same command in the same session prints the text once only the
console output encoding is switched to UTF-8. A timeout, a read error or any
other failure of the same check is a plain FAIL, and on a machine where the
Node session is already at code page 65001 (a PowerShell profile, a UTF-8
system) the check expects PASS from Node too.

`selftest.js` checks that judgement itself against described sessions (read
error, no output, failing control, code page 65001, …); `run.js` runs it
first and refuses to go on if it fails.

Exit codes of `run.js`: 0 all verdicts as expected, 1 an unexpected verdict,
2 the run itself broke (the partial results are still written to the report,
marked incomplete).

## Development-only flags

- `--dev-restore-from <file>` — read a store in the `sessions.json` format
  once at start and recreate its sessions. Used by the harness to check
  `hello.restored` / `replay_end` on the wire. Nothing is written back.
- `--dev-trim-scrollback <cap>` — trim stdin to stdout and exit (parity check).

## Not in this slice

Persistence and restore from `sessions.json` (a normal start reads no store
and saves nothing), the updater, the tray, the launcher/slots, the tabs UI,
the session guard, trial mode, the agent API (`/api/*` answers 404, as the
Node server does with `api_enabled = false`), the audit log, `/perf`, the
idle timeout, and the POSIX PTY (the crate builds a stub there).
