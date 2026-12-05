# browser-terminal — Rust implementation (Phase 1; Phase 2: launcher and selection record)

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
cargo run -- --config <path-to-config.toml>      # the product (`default-run`)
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
| `pty` | The `Pty` / `PtyBackend` traits and `PtyWorker` (blocking PTY calls on a dedicated thread). Killing a shell bypasses the worker's queue, so a blocked write cannot delay it. `pty::conpty` is the Windows implementation: ConPTY called directly, creation flags 0, `ClosePseudoConsole` after the shell exits and a drain to EOF (spike S5). `pty::unix` is the Linux / macOS implementation (see "POSIX" below). |
| `server` | axum HTTP + WS: `GET /`, `GET /sessions`, `GET /version`, `DELETE`/`PATCH /sessions/:id`, `/ws`, and the agent API (`/api/sessions`, `/api/exec`, `/api/transcript`) when `api_enabled = true`. |
| `config` | `config.toml` (lenient reading, same directory as the Node server) and the token check. |
| `scrollback` | The replay trimming algorithm, ported from `src/scrollback.js`. |
| `restore` | `plan_restore`: the pure half of a restore (BT-003 FR-7). |
| `store` | `sessions.json` in the Node server's format. `read_store` only reads (it is the plan, including "this file would have to be moved aside"); `save_store` (tmp + rename, previous generation to `.bak`) and `quarantine_store` (`.corrupt-<time>`) write. |
| `audit` | `audit.log`, in the Node server's line format. |
| `transcript` | The plain-text transcript the agent API reads (`stripAnsi`, `seq`). |
| `disk` | The one thread that writes to the config directory. The coordinator takes the snapshot; the write happens there, in order. |
| `osc7` | Working-directory reports from the shell. |
| `install` | The product's side of the install: how it was launched (the launcher's environment variables), the launch probe, the housekeeping at start. |
| `launcher_swap` | Replacing the launcher's entry binaries, one at a time, and recovering from an interrupted replacement. |

Two more crates in the same workspace (`cargo build` / `cargo test` cover
all three):

| Crate | What it is |
|---|---|
| `launcher` (`bt-launcher`) | The fixed launcher: `bt` and `btw.exe`. Std only. |
| `install` (`bt-install`) | What the launcher and the product share: the install layout, the launcher-to-product contract, the selection record. Std only, no dependencies. |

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

## POSIX (Linux, macOS)

`pty::unix` opens the terminal with `openpty` (node-pty's terminal settings,
`IUTF8` included) and starts the shell as the leader of a session of its own
with that terminal as its controlling terminal.

- **Shell**: the config's `shell`, else `$SHELL`, else `/bin/zsh`, else
  `/bin/bash` — started with `-l -i` (login + interactive), as the Node
  server does, so the login files (`~/.zprofile`, `~/.bash_profile`,
  `path_helper`) are read.
- **A shell that cannot be started** (not found, not executable, its
  directory gone) is an error of the start, reported to the client as
  `session_create_failed` — not a session without a shell.
- **Exit and drain**: when the shell exits, what it printed is read to the
  end before the exit is reported, so the output right before an exit is not
  lost. If a program the shell left behind still holds the terminal, the
  read stops 200 ms after the shell's exit instead of waiting for it.
- **Ending a session**: `SIGHUP` to the shell, `SIGKILL` two
  seconds later if it is still there. A blocked write does not delay it.
- **cwd**: OSC 7 when the shell sends it. Otherwise the shell's working
  directory is read back from the OS — `/proc/<pid>/cwd` on Linux,
  `proc_pidinfo` on macOS (the Node server runs `lsof` there) — whenever
  the sessions are listed, a client attaches, or the store is saved; a
  change is sent to the attached clients as `{"type":"cwd"}`.
- **Files**: `config.toml` (when the server creates it) and `sessions.json`
  are written with mode 0600.

The platform differences live in `pty` and in the paths of `config`; the
coordinator, the store and the server are the same code on every platform.

Not covered here: macOS privacy permissions (TCC) for the shells' file
access, and anything that needs eyes on a real machine.

## Conformance harness (Windows, Linux, macOS)

```
cd rust/conformance
npm install            # ws + playwright-core (drives the installed Edge/Chrome)
(cd ../.. && npm ci)   # the Node reference server's own dependencies
(cd .. && cargo build)
node run.js            # or: --only protocol | persistence | ui | scrollback | posix
node run.js --server rust   # the Rust side only
```

On Windows the sessions are PowerShell; on Linux and macOS they are bash
(`shell = "/bin/bash"` in the run's config, with a home directory of the
run's own, so no profile of the user is read). The checks are written once:
`sh()` in `lib.js` gives each command in the dialect of the run's shell and
refuses a command it does not know. `BT_CONF_BROWSER` names a Chromium-family
executable for the UI checks where neither Edge nor Chrome is installed.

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
- `scrollback-parity.js` — the Node trim function and the Rust binary on the
  same inputs (the Node suite's cases plus seeded random streams).
- `posix.js` — Linux and macOS only: the shell is a login + interactive shell
  on a terminal of its own, in the home directory; `$SHELL` is used when the
  config names no shell; the cwd is read back from the OS without OSC 7 (the
  list, the message to attached clients, hello, the store); the store is
  mode 0600; ending a session ends the shell process; the output right
  before an exit is not lost; a shell that cannot be started leaves no live
  session and the server keeps serving.

A known bug of the reference shows as `FAIL (known)` for Node only when the
check itself ruled out everything else. For Issue #73: the session reported
a non-UTF-8 console output code page, `type` exited 0, the line is garbled,
and the same command in the same session prints the text once only the
console output encoding is switched to UTF-8. A timeout, a read error or any
other failure of the same check is a plain FAIL, and on a machine where the
Node session is already at code page 65001 (a PowerShell profile, a UTF-8
system) the check expects PASS from Node too. POSIX has no console code
page: there the same check is `cat jp.txt`, and it expects PASS from both.

`selftest.js` checks that judgement itself against described sessions (read
error, no output, failing control, code page 65001, …) and the POSIX form of
every command the checks type — both platforms' rules, on every platform;
`run.js` runs it first and refuses to go on if it fails.

Exit codes of `run.js`: 0 all verdicts as expected, 1 an unexpected verdict,
2 the run itself broke (the partial results are still written to the report,
marked incomplete).

## Launcher, slots and the selection record (BT-001; Phase 2, first part)

Task brief: `PHASE2-LAUNCHER-TASK.md`. Spikes: S1, S3, S4 on
`feature/rust-phase05-spikes`.

```
<install>/bt(.exe)                         console launcher
<install>/btw.exe                          Windows only: GUI-subsystem launcher
<install>/slots/{a,b,c}/browser-terminal(.exe)
<install>/selection                        the selection record
<install>/launcher.log                     launch traces, append-only
<install>/launcher-swap.lock               empty; held during a launcher replacement
```

### The selection record (`install/src/selection.rs`)

Two lines, each ended by a line feed: the confirmed slot, then the previous
slot (empty when there is none) — `a\nb\n`, `a\n\n`. Anything else is
malformed and an error: nothing is trimmed (no CR, no spaces, no `-`), and
a record without its final line feed is a record cut short.

- **Writing** (`selection::write`): the whole content into
  `selection.tmp.<pid>` in the same directory, flushed, then renamed over
  `selection` — on Windows with POSIX semantics
  (`FileRenameInfoEx`, `REPLACE_IF_EXISTS | POSIX_SEMANTICS`), so an open
  reader does not block it; on a file system without that, the classic
  replacing rename. The rename is retried 10 times / 1800 ms, on errors 5,
  32 and 33 only. Still refused then: `Err`, the record is what it was.
- **Reading** (`selection::read`): on Windows the name can be absent for a
  few milliseconds inside a rename, so "not found" is read again, on the
  schedule used for sharing violations: 8 times / 1300 ms (20, 40, 80, 160,
  250, … ms). A record that is really missing costs that long. Elsewhere a
  rename is atomic for lookups and nothing is retried. Every reader has to
  use `read`; `read_once` is one bare observation.
- **The slot rules** as functions: `free_slots` (where a candidate may be
  written), `committed(candidate)`, `rolled_back()`.
- **Leftovers**: a writer killed before its rename leaves its temporary
  file. The launcher never removes anything; the product does at its start
  (`sweep_temp_files`, files older than a minute).

### The launcher (`launcher/`)

283 lines, std only, no network, no async runtime. It reads the record,
starts the confirmed version, starts the previous one **only if the system
refuses to create the confirmed process**, and passes arguments and the exit
code through. It interprets no argument and never starts a second version
after one has started — a crash or a non-zero exit is the product's result.

| | Unix `bt` | Windows `bt.exe` | Windows `btw.exe` |
|---|---|---|---|
| how it gets out of the way | becomes the product (`execv`) | waits, relays stdio and the exit code | starts the product (no window, no stdio) and exits 0 |
| Ctrl+C | inherited "ignore" is reset before the exec | inherited "ignore" is cleared; `bt.exe` itself survives Ctrl+C / Ctrl+Break to pass on the product's exit code | inherited "ignore" is cleared |

What the product is told (environment): `BT_LAUNCHER_VERSION`,
`BT_LAUNCHER_ENTRY` (`bt` / `btw`), `BT_LAUNCH_ID`, `BT_LAUNCH_SLOT`,
`BT_LAUNCH_REASON` (`confirmed`, or
`previous:confirmed-refused:os_error=<n>`).

The launcher's own exit codes — everything else is the product's:

| code | meaning |
|---|---|
| 125 | the selection record is missing, unreadable or malformed; nothing was started |
| 126 | the system refused to create every version the record allows; nothing was started |

`launcher.log` (next to the launcher, append-only, never read to decide
anything) gets one line before each attempt, one for a refusal, and on
Windows one for the start and one for the exit:

```
2026-12-05T13:12:06.080Z launcher=0.5.0 entry=bt pid=55908 id=1a2465550bf-da64 phase=before slot=a reason=confirmed
```

Never the arguments. Nobody trims this file yet.

### The launch probe

`browser-terminal --launch-probe <file>` (first argument, exactly one
value) writes what the launcher told it to `<file>` and exits 0 — no
config, no bind, no shell. Since the launcher interprets nothing,
`bt --launch-probe <file>` is how an entry binary is checked without
starting the product for real (`install::probe_entry`).

### Replacing the launcher (`--replace-launcher`)

```
bt --replace-launcher <dir with the new bt / btw.exe> [--expect-launcher-version <v>]
```

One entry at a time (`btw.exe` first), the procedure spike S4 proved with
its three rules — see the head of `src/launcher_swap.rs`. In short: refuse
while the other entry does not start the product or has a pending `.old`;
rename the entry to `.old`, copy the new build, start the product through
it (probe), remove `.old`. A new build that does not start the product is
taken out again. `.old` that cannot be removed because the old entry is
still running (always the case for `bt.exe` when the command runs through
it) is a completed replacement; a later start removes the file.

**When no entry works.** Windows has two entries and the procedure keeps
one of them working at every moment. Unix has only `bt`: a replacement
killed between the rename and the end of the copy leaves `bt` missing or
incomplete (with `bt.old` beside it). The product does not need an entry
to run — start it from its slot (the slot named on the first line of
`<install>/selection`):

```
<install>/slots/<slot>/browser-terminal --replace-launcher <dir>
```

That run puts `bt.old` back first and then replaces `bt` as usual; it
needs nothing but the new build in `<dir>`, and it says per entry what it
did.

Starting the product from the slot without arguments (the server) also
looks after `bt.old` — in the background, once the server is listening,
and it can fail (another replacement running, a file that cannot be
moved). It prints what it did; go on with `bt --replace-launcher <dir>`
only after this line:

```
install: bt: an interrupted replacement was undone (…); the earlier launcher is back — run the replacement again
```

`… could not be undone: …` or `install: launcher replacement not checked:
…` mean that `bt` is not back; use the command above instead. The same
two ways work on Windows.

A new build that was refused while somebody was running it cannot be
removed on Windows; it is renamed to `<entry>.rejected` (`.rejected.1`, …
if that one is still running too) so that it is never the entry, and
removed at a later start or replacement. For the moment in between, a
note `<entry>.refused` marks the build in place as refused: nothing keeps
such a build.

At its start (after the bind, off the serving path) the product finishes
what a killed replacement left: an entry with `.old` that starts the
product is kept and `.old` removed; one that does not is removed and `.old`
put back. Both the command and this recovery hold `launcher-swap.lock`.

### Tests

- `install`: the format (every malformed shape), the slot rules, cut-off
  writes at each stage, the write limit under an exclusive holder (Windows),
  one writer against six readers, the sweep.
- `launcher/tests/e2e.rs`: the real `bt` / `btw.exe` starting a stand-in
  product (`launcher/tests/stub/`, a real program that reports what it was
  given and can exit with a code, crash or wait) — arguments, exit codes,
  stdio, every kind of refusal, no second start, record errors, launches
  during commits, a real Ctrl+C in a real console (Windows).
- `tests/launcher_e2e.rs`: nothing stood in for — the real launcher, the
  real product in a slot. Two launcher builds with different versions are
  built by the test itself (`cargo build -p bt-launcher` with
  `BT_LAUNCHER_BUILD_VERSION`, into `target/launcher-test-builds/`).
  Replacement complete, through the entry being replaced, while the old
  entry runs a product, killed at each of the five stages for each entry
  (debug builds: `BT_DEBUG_SWAP_DIE_AT=<entry>:<stage>` ends the command
  there), and the recovery at the product's start.

## Development-only flags

- `--dev-trim-scrollback <cap>` — trim stdin to stdout and exit (parity check).
- `BT_DEBUG_SWAP_DIE_AT=<entry>:<stage>` (debug builds only) — end
  `--replace-launcher` at that stage (tests).

(`--dev-restore-from` of slice 1 is gone: restoring is what a normal start
does, from the store in the config directory.)

## CI

The `rust` job of `.github/workflows/ci.yml` runs `cargo build` and
`cargo test` on windows-latest, ubuntu-latest and macos-latest, then the
conformance harness: on Windows its Rust side (`node run.js --server rust`;
the Node reference runs stay local there), on Linux and macOS both servers
side by side (`node run.js`), the `posix` suite included.

## Not in this slice


The updater and trial mode (check, stage, trial start, the four-step
verdict — nothing writes the selection record yet except tests), the
session guard, the tray and autostart, the two-sided launch record (BT-001
rules A–C) and the relay, installing (nothing creates the layout above
outside the tests), trimming `launcher.log`, `/perf`, the idle timeout
(`idle_timeout_minutes` is read by the Node server only).
