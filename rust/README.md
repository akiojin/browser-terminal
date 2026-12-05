# browser-terminal — Rust implementation (Phase 1, slices 1 and 2, UI slice)

The server core of the Rust replacement (v0.5.0): a local HTTP/WebSocket
server that runs real shells on PTYs and serves the repo's `src/ui.html`
unchanged, speaking the Node server's protocol exactly. Sessions are saved
to `sessions.json` and restored at start, the agent API and the audit log
work as the Node server's do. The page shows the sessions as tabs; a closed
tab is kept as a past session (Issue #72). Task briefs: `PHASE1-TASK.md`
(slice 1), `PHASE1-SLICE2-TASK.md` (slice 2), `PHASE1-TABS-TASK.md` (UI
slice). Specs: `../specs/` (BT-003, BT-006,
BT-008, BT-009).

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
the same port, and reads and WRITES the same `sessions.json` and
`audit.log` beside it. Do not start it next to a running Node server
without a config of its own; the conformance harness always uses a temp
directory and a free port.

## Layout

| Module | What it owns |
|---|---|
| `coordinator` | Single-owner actor. All session state lives here and changes serially; HTTP/WS handlers and PTY threads only send it commands. Decides message order: `hello` → replay as one binary message → `replay_end` (restored sessions, first attach only). A client whose backlog of live output passes 16 MiB (it stopped reading) is dropped; the others are unaffected. What it is sent on attach is exempt while it waits, whatever its size. |
| `pty` | The `Pty` / `PtyBackend` traits and `PtyWorker` (blocking PTY calls on a dedicated thread). Killing a shell bypasses the worker's queue, so a blocked write cannot delay it. `pty::conpty` is the Windows implementation: ConPTY called directly, creation flags 0, `ClosePseudoConsole` after the shell exits and a drain to EOF (spike S5). |
| `server` | axum HTTP + WS: `GET /`, `GET /sessions`, `GET /version`, `DELETE`/`PATCH /sessions/:id`, `/ws`, and the agent API (`/api/sessions`, `/api/exec`, `/api/transcript`) when `api_enabled = true`. |
| `config` | `config.toml` (lenient reading, same directory as the Node server) and the token check. |
| `scrollback` | The replay trimming algorithm, ported from `src/scrollback.js`. |
| `restore` | `plan_restore`: the pure half of a restore (BT-003 FR-7). |
| `store` | `sessions.json` in the Node server's format. `read_store` only reads (it is the plan, including "this file would have to be moved aside"); `save_store` (tmp + rename, previous generation to `.bak`) and `quarantine_store` (`.corrupt-<time>`) write. |
| `audit` | `audit.log`, in the Node server's line format. |
| `transcript` | The plain-text transcript the agent API reads (`stripAnsi`, `seq`). |
| `disk` | The one thread that writes to the config directory. The coordinator takes the snapshot; the write happens there, in order. |
| `osc7` | Working-directory reports from the shell. |

Multiple sessions are supported: the coordinator keeps a keyed collection
and every command names its session.

## Start, persistence and restore (BT-003)

A start goes in this order:

1. read the config and the store — reading only: nothing is started,
   moved or written yet;
2. bind the listener (a start that cannot bind has changed nothing);
3. serve: `/` and `/version` answer; `/sessions`, `/sessions/:id`, `/ws`
   and the agent API answer **503** (after the token check);
4. execute the restore, once: an unusable `sessions.json` is moved to
   `sessions.json.corrupt-<time>` and the previous generation
   (`sessions.json.bak`) is used instead; shells are started; each restored
   history gets the restore marker on a line of its own; the outcome goes
   to the console and the audit log;
5. sessions are served, and saves are allowed.

A 200 with a still-empty list would make an open tab drop the sessions it
holds and create fresh shells — hence the 503 (the tab waits and retries).

Saves follow the Node server: at once on create, rename, exit and kill;
within one second of output or a cwd change; and a final snapshot on
shutdown, taken before the sessions are destroyed. A session restored as
exited stays exited; a killed session is not restored, and neither is a
closed tab (it is a past session — see below). `persist_sessions =
false` in the config turns all of it off.

## Open tabs and past sessions (BT-003 v2, Issue #72)

The store keeps two things apart:

- **Open tabs** (`sessions` in `sessions.json`) — the sessions that are
  restored at start. A tab whose shell exited on its own is still an open
  tab and comes back as one, exited.
- **Past sessions** (`past_sessions`) — sessions whose tab was closed. The
  shell was ended; the name, cwd, timestamps and scrollback tail are kept.
  They are never restored on their own and get no shell.

| Request | What it does |
|---|---|
| `GET /past-sessions` | `{ limit, sessions }`, most recently closed first, without the scrollback |
| `POST /sessions/:id/close` | close a tab: end the shell, keep the session as a past session |
| `POST /past-sessions/:id/reopen` | the kept history, a reopen marker on a line of its own, and a fresh shell, as a new tab (new id; name, cwd and creation time carry over) |
| `DELETE /past-sessions/:id` | remove a past session for good — the only request that discards kept history |

These four are an addition to the Node server's protocol; all go through
the coordinator, take the token and answer 503 until the restore has been
executed. `DELETE /sessions/:id` is unchanged (the session ends and is not
kept); the page does not use it against this server.

At most `MAX_PAST_SESSIONS` (`src/restore.rs`, currently 20 — an open owner
decision) are kept; closing one more drops the one closed longest ago, with
an audit line. Close, reopen and delete are saved at once.

The file stays at format version 1. `past_sessions` is left out while
empty, so a store without past sessions is byte for byte what the Node
server writes. A reader that does not know the key (the Node server, the
slice-2 build) restores every open tab and drops the past sessions at its
next save (one generation survives in `sessions.json.bak`).

In the page (`src/ui.html`, shared with the Node server): a tab per open
session, **+** for a new one, **×** to close; "Past sessions" opens the
dialog with Reopen and Delete. Against a server without these routes the
page hides the dialog's button and the × falls back to
`DELETE /sessions/:id`.

## Agent API and audit log (BT-006)

With `api_enabled = true`: `GET /api/sessions`, `POST /api/sessions`
(`{name?}`), `POST /api/exec` (`{session, command}` → `{ok, session, seq}`)
and `GET /api/transcript?session=<id>&since=<seq>`. The token goes in the
`Authorization` header, in the query string (GET) or as `token` in the body
(POST). Disabled, every route answers 404 (a malformed POST body: 400), as
with the Node server.

`audit.log` (or the config's `audit_log` path) gets one line per event,
`<local time>\tsession=<label>\tvia=<ws|api|server>\t<text>`: every input
line completed in a WebSocket text frame, every API command, the restore
outcome of each start, and a session closed by a server shutdown. These
are the events the Node server records; it writes no line for a start as
such or for a session being created or deleted, and neither does this
server.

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
node run.js            # or: --only protocol | persistence | ui | scrollback
node run.js --server rust   # the Rust side only (what CI runs)
```

`run.js` runs every check against the Node server (the reference) and the
Rust server and prints the verdicts side by side; the report is also written
to `conformance/out/report.md`. Each server gets a throwaway config directory
and a free port — the real config directory and port 17337 are never touched.

- `protocol.js` — HTTP and WebSocket: statuses, exact message texts, message
  order and boundaries (hello shape, replay = one binary message, exactly one
  `replay_end`, input → output, resize, `/version`, …); the agent API
  (including AT-PTY-1: a command runs with no WebSocket ever attached and
  its output shows in the transcript); the audit log's lines.
- `persistence.js` — the real store path across real restarts (a kill and a
  new process on the same temp config directory): what is saved and when,
  the file format, `.bak`, restore with the marker, exited stays exited,
  a corrupt store quarantined (with and without a backup), the audit lines.
  With both servers: the store round trips Node → Rust → Node and
  Rust → Node → Rust, and a Rust store with a past session is started by
  the Node server (a reader that does not know `past_sessions`).
- `ui.js` — Playwright, headless: opens the real page, creates a session,
  types, and asserts on the text the page rendered, including the exact
  Japanese string. U09 onwards: the session tabs and the past sessions —
  create, switch, close (the shell's process ends), reopen, delete, a
  restart (exactly the open tabs come back), closing the last tab. On the
  Node server the same checks assert the fallback (no past sessions).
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

- `--dev-trim-scrollback <cap>` — trim stdin to stdout and exit (parity check).

(`--dev-restore-from` of slice 1 is gone: restoring is what a normal start
does, from the store in the config directory.)

## CI

The `rust` job of `.github/workflows/ci.yml` runs `cargo build` and
`cargo test` on windows-latest and ubuntu-latest, and on Windows the
conformance harness's Rust side (`node run.js --server rust`). The Node
reference runs of the harness stay local: they need the Node server's
native dependencies and the comparison only means something on a machine
where both were run.

## Not in this slice

The updater and trial mode, the session guard, the tray and autostart, the
launcher/slots, the tabs UI, `/perf`, the idle timeout
(`idle_timeout_minutes` is read by the Node server only), and the POSIX PTY
(the crate builds a stub there, so on Linux and macOS no shell can start).
