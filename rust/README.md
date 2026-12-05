# browser-terminal — Rust implementation (Phase 1, slices 1 and 2, UI slice)

The server core of the Rust replacement (v0.5.0): a local HTTP/WebSocket
server that runs real shells on PTYs and serves the repo's `src/ui.html`
unchanged, speaking the Node server's protocol exactly. Sessions are saved
to `sessions.json` and restored at start, the agent API and the audit log
work as the Node server's do. The page shows the sessions as tabs; a closed
tab is kept as a past session (Issue #72). Task briefs: `PHASE1-TASK.md`
(slice 1), `PHASE1-SLICE2-TASK.md` (slice 2), `PHASE1-TABS-TASK.md` (UI
slice), `PHASE1-REMAINDER-TASK.md` (the remainder: past-session transcript,
idle timeout, `/perf`, the other Windows shells, the heavy checks; the
release design is `RELEASE-DESIGN.md`). Specs: `../specs/` (BT-003, BT-006,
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
| `idle` | The idle timeout's arithmetic: the config value, when a session is idle, how often to look. |
| `perf` | `POST /perf`: the line format and the append to `perf.log`. |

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
shutdown, taken before the sessions are destroyed. A session stored as
exited (by the Node server, or by an earlier version) is restored as
exited; a killed session is not restored, and neither is a closed tab or
a session whose shell exited (they are past sessions — see below). `persist_sessions =
false` in the config turns all of it off.

## Open tabs and past sessions (BT-003 v3, Issue #72)

The store keeps two things apart:

- **Open tabs** (`sessions` in `sessions.json`) — the sessions that are
  restored at start, each with a fresh shell.
- **Past sessions** (`past_sessions`) — sessions whose tab was closed, by
  its × or because its shell exited. The name, cwd, timestamps and
  scrollback tail are kept. They are never restored on their own and get
  no shell.

**A shell that exits closes its tab** (the user's `exit`, the program
ending, a crash): the session becomes a past session, exactly as with the
×, and its history ends with the exit note. Attached pages are sent
`{"type":"closed","reason":"exit"}` (`"tab"` for the ×) before their
socket closes, and move to the neighbouring tab; with no tab left the page
shows "no session" and starts no shell on its own.

**A shell the product ends does not close its tab.** A server stop or
restart saves the open tabs first, so they all come back. For an update
handoff that ends the shells while the server keeps running (Phase 2,
Issue #81) the coordinator has `Core::quiesce`: it marks each session as
stopped by the product before killing its shell, the tab stays open, and
it is saved as a tab that gets a shell again.

An open tab without a shell still exists in three cases: a store of the
Node server (or of an earlier version) that holds an exited session, a
restore that could not start a shell, and a quiesced session until the
next start. It stays until its × closes it.

| Request | What it does |
|---|---|
| `GET /past-sessions` | `{ retention_days, sessions }`, most recently closed first, without the scrollback |
| `POST /sessions/:id/close` | close a tab: end the shell, keep the session as a past session |
| `POST /past-sessions/:id/reopen` | the kept history, a reopen marker on a line of its own, and a fresh shell, as a new tab (new id; name, cwd and creation time carry over) |
| `DELETE /past-sessions/:id` | remove a past session for good — the only request that discards kept history |

These four, and the `closed` message, are an addition to the Node server's
protocol; the routes go through the coordinator, take the token and answer
503 until the restore has been executed. `DELETE /sessions/:id` is
unchanged (the session ends and is not kept); the page does not use it
against this server. For the agent API a session whose shell exited is
gone: `/api/exec` and `/api/transcript` answer 404 (410 remains the answer
for an open tab without a shell).

A past session is kept for `PAST_RETENTION_DAYS` (`src/restore.rs`: 90
days) after it was closed — by age alone, there is no cap on their number.
Retention is evaluated whenever the store is saved and once at start; each
removal is an audit line. Close, exit, reopen and delete are saved at once.

The file stays at format version 1. `past_sessions` is left out while
empty, so a store without past sessions is byte for byte what the Node
server writes. A reader that does not know the key (the Node server, the
slice-2 build) restores every open tab and drops the past sessions at its
next save (one generation survives in `sessions.json.bak`).

In the page (`src/ui.html`, shared with the Node server): a tab per open
session, **+** for a new one, **×** to close; "Past sessions" opens the
dialog with Reopen and Delete. The tab strip works by keyboard (arrow
keys, Home / End, Enter or Space to select, Delete to close). Activating a
session arms the input guard of Issue #78: text that lands in the input
path while the switch settles is dropped, and an attach does not take the
focus away from a header control. Against a server without these routes
the page hides the dialog's button and the × falls back to
`DELETE /sessions/:id` — only once the server has said so (404); while
that is not known the page does not send a DELETE.

## Agent API and audit log (BT-006)

With `api_enabled = true`: `GET /api/sessions`, `POST /api/sessions`
(`{name?}`), `POST /api/exec` (`{session, command}` → `{ok, session, seq}`)
and `GET /api/transcript?session=<id>&since=<seq>`. The token goes in the
`Authorization` header, in the query string (GET) or as `token` in the body
(POST). Disabled, every route answers 404 (a malformed POST body: 400), as
with the Node server.

`GET /api/transcript` also answers for a past session (BT-006 FR-23, Issue
#82): `alive` is false and `text` is the kept scrollback, stripped — so an
agent that sent `exit` can still read the last output and the exit note.
The kept history is one entry: its `seq` is the session's last `seq` plus
one in the run that closed it, 1 after a restart, 0 when there is no
history. A deleted or reopened past session is 404, and `/api/exec` is 404
for a past session as before.

`audit.log` (or the config's `audit_log` path) gets one line per event,
`<local time>\tsession=<label>\tvia=<ws|api|server>\t<text>`: every input
line completed in a WebSocket text frame, every API command, the restore
outcome of each start, and a session closed by a server shutdown. These
are the events the Node server records; it writes no line for a start as
such or for a session being created or deleted, and neither does this
server.

## Idle timeout and /perf

`idle_timeout_minutes` (default 0 = off; fractions allowed; read the way the
Node server reads it) closes a session that has had neither input nor
output for that long. Input is WebSocket input and `/api/exec`; a resize,
the list and the transcript do not count. The sweep runs every half
timeout, clamped to 1–30 s. The session's history and its clients get
`[session closed: idle timeout]`, the audit log gets `session closed: idle
timeout`, and the start prints `session idle timeout: N minute(s)` — all as
the Node server does. One difference (BT-003 FR-34): the closed session is
kept as a past session (`{"type":"closed","reason":"idle"}` to its
clients); the Node server discards it.

`POST /perf` appends the posted JSON object as one line, `server_ts` first,
to `perf.log` in the CONFIG directory (BT-006 FR-15; the Node server writes
to its working directory). 401 without the token, 413 above 64 KiB
(declared or actual), 400 for anything but a JSON object (an empty body is
`{}`), 500 when the file cannot be written; it answers before the restore
has finished, as the Node server's does. The page posts only with
`?perf=1`.

## Stopping the server

Ctrl+C (and Ctrl+Break, and closing the console) saves the open tabs, tells
the clients, ends the shells and exits 0. The server clears the "ignore
Ctrl+C" attribute it may have inherited (a parent started with
`CREATE_NEW_PROCESS_GROUP`, some launchers and CI runners): without that,
Ctrl+C never reached it.

A further Ctrl+C while the server is stopping changes nothing: the stop
under way goes on to its end and the exit code stays 0. (The listeners for
it are kept until the process ends; with none left, Windows would end the
process on the spot — exit code 0xC000013A — in the middle of the final
snapshot. The harness's F16 found exactly that.)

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
this persists across prompts, `chcp 65001` does not). That covers
PowerShell 7 (`pwsh`) and Windows PowerShell 5.1 (`powershell`) alike.

cmd.exe starts with `/K "chcp 65001>nul"`: in cmd the code page set by
`chcp` does hold for the session, and `type`, `findstr` and child processes
then print UTF-8 as it is. Side effects, all accepted: cmd's start banner is
not shown, cmd's own messages are in English (code page 65001 has no
localized message table), and the screen starts a few rows down. Any other
shell gets `-NoLogo`, as with the Node server, and is not covered.

The shell's path goes onto the command line with backslashes whatever the
config says: given `C:/Windows/System32/cmd.exe`, cmd.exe would read the
`/Windows…` of its own path as switches.

## Conformance harness (runs on Windows)

```
cd rust/conformance
npm install            # ws + playwright-core (drives the installed Edge/Chrome)
(cd ../.. && npm ci)   # the Node reference server's own dependencies
(cd .. && cargo build)
node run.js            # or: --only protocol | persistence | ui | features | shells | heavy | scrollback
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
  Japanese string. U08 onwards: the session tabs and the past sessions —
  create, switch (no label or stray text reaches a terminal, #78), a shell
  that exits (its tab closes), close (the shell's process ends), reopen,
  delete, a restart (exactly the open tabs come back, each with a shell),
  closing the last tab. On the Node server the same checks assert the
  fallback (no past sessions; an exited shell's tab stays).
- `features.js` (F01–F18) — the past-session transcript; `/perf` (limits,
  an unwritable log, the page's `?perf=1`); the idle timeout (wire and page);
  config keys end to end (`machine_label`, `audit_log`, `scrollback_bytes`,
  `persist_sessions = false`); the small wire cases of the Node suites; OSC 7;
  a shell that cannot be started; and the process itself — starts that must
  be refused (invalid TOML, empty token, port taken), Ctrl+C (exit 0, final
  snapshot, no shell left, the tabs back at the next start), Ctrl+C in the
  middle of a restore (seen to arrive while sessions still answer 503), a
  burst of Ctrl+C while the server is stopping, Ctrl+C with a client that
  has stopped reading while its shell prints MiBs (seen by a second client).
  Ctrl+C is delivered for real, by `ctrl-c.ps1` (attach to the server's
  console, `GenerateConsoleCtrlEvent`); for the moments that matter the
  helper is armed ahead of time and fires within milliseconds.
- `shells.js` (W01–W08) — a server configured with Windows PowerShell 5.1
  and one with cmd.exe: Japanese from the Unicode console API, as UTF-8
  bytes from native programs (`type`, `findstr`, a child cmd), typed into
  the page; in the page; in a restored and in a reopened session.
- `heavy.js` (H01–H10) — 20 000 lines on the wire and 5 000 in the page; a
  client that stops reading while its session prints ~30 MiB; 900 resizes
  (usable and not) from two clients while the shell prints, and 40 window
  resizes in the page; and AT-PTY-2 (BT-008 FR-13): a history past the cap
  through a hard kill and a restore, and a restore marker with a screen
  clear behind it, both in the real page on the real console — plus the
  awkward history ends (cut inside a title sequence, inside a control string
  in the alternate screen, a half-typed line, a trailing line break).
- `scrollback-parity.js` — the Node trim function and the Rust binary on the
  same inputs (the Node suite's cases plus seeded random streams).

Where the Rust server differs from the Node server on purpose, the check
says so in its title and asserts each side's behaviour; the list of those
differences is BT-006 FR-24.

A known bug of the reference shows as `FAIL (known)` for Node only when the
check itself ruled out everything else. For Issue #73: the session reported
a non-UTF-8 console output code page, `type` exited 0, the line is garbled,
and the same command in the same session prints the text once only the
console output encoding is switched to UTF-8. A timeout, a read error or any
other failure of the same check is a plain FAIL, and on a machine where the
Node session is already at code page 65001 (a PowerShell profile, a UTF-8
system) the check expects PASS from Node too.

Known FAILs as of this branch (a Japanese Windows machine):

| Check | Server | What |
|---|---|---|
| P12, U04, W02–W04, W06–W08 | Node | Issue #73: UTF-8 bytes of a native program are garbled (PowerShell 7, Windows PowerShell 5.1, cmd.exe) |
| F16 | Node | Ctrl+C in the middle of a restore: the Node server does not stop (node-pty: `conpty_console_list_agent: AttachConsole failed`). No Issue yet |
| H06 | both | The page loses history rows when the window grows: the rows it pulls back from its history are overwritten by the console's repaint. The server's history is intact. No Issue yet (BT-009, open items) |
| H10 | both | The restore marker is drawn near the top of the last screen, over one history line, instead of below the last line: `ESC[r` in the marker's prefix homes the cursor. No Issue yet (BT-009, open items) |

H06 and H10 are defects of the shared page and of the marker bytes both
servers send; the checks pin their exact shape and turn into an unexpected
PASS when they are fixed.

Not run by the harness: a start with no config file at all (it would create
one in the real config directory and bind port 17337), and the POSIX-only
cases of the Node suites (file modes, `/bin/sh`) — the Rust server has no
POSIX PTY yet.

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
launcher/slots, the release pipeline (designed in `RELEASE-DESIGN.md`, not
built), and the POSIX PTY (the crate builds a stub there, so on Linux and
macOS no shell can start).

Waiting for a check on a real machine by the owner (BT-009 FR-7, AC-4): the
scroll rendering of a full-screen TUI (Codex). The procedure is
`MANUAL-CHECK-TUI.md`.
