# browser-terminal — Rust implementation (Phase 1; Phase 2: launcher and selection record)

The server core of the Rust replacement (v0.5.0): a local HTTP/WebSocket
server that runs real shells on PTYs and serves the repo's `src/ui.html`
unchanged, speaking the Node server's protocol exactly. Sessions are saved
to `sessions.json` and restored at start, the agent API and the audit log
work as the Node server's do. The page shows the sessions as tabs; a closed
tab is kept as a past session (Issue #72). Task briefs: `PHASE1-TASK.md`
(slice 1), `PHASE1-SLICE2-TASK.md` (slice 2), `PHASE1-TABS-TASK.md` (UI
slice), `PHASE1-REMAINDER-TASK.md` (the remainder: past-session transcript,
`/perf`, the other Windows shells, the heavy checks; the
release design is `RELEASE-DESIGN.md`). Specs: `../specs/` (BT-003, BT-006,
BT-008, BT-009).

"The Node server" below is the former implementation (v0.4 and earlier).
It was removed from this tree — the last commit that has it is tagged
`node-final`, and the `src/*.js` files named in this document and in the
sources' comments are to be read there — and it is named where its file
formats, wire protocol and behaviour are what this implementation keeps
to: an install that ran it has its config, `sessions.json` and
`audit.log`, and they are read as they are. Of `../src` only the page,
`ui.html`, is left; this server serves it.

## Build, test, run

```
cd rust
cargo build
cargo test
cargo run -- --config <path-to-config.toml>      # the product (`default-run`)
```

Without `--config` the server reads the file the Node server read
(`%APPDATA%\browser-terminal\config.toml` on Windows) — and therefore wants
the same port, reads the same `sessions.json` (once: see "The store"
below), and WRITES its store and `audit.log` beside it. Do not start a development build next to a running
product without a config of its own; the conformance harness always uses a
temp directory and a free port.

## Layout

| Module | What it owns |
|---|---|
| `coordinator` | Single-owner actor. All session state lives here and changes serially; HTTP/WS handlers and PTY threads only send it commands. Decides message order: `hello` → replay as one binary message → `replay_end` (restored sessions, first attach only). |
| `outbox` | One client's outgoing queue. A client that stops reading is neither dropped nor does it lose anything: up to 16 MiB of live output wait in memory, the rest in a file of its own under `backlog/` in the config directory, and all of it is delivered in order once it reads again (BT-006 FR-25). What it is sent on attach waits in memory, whatever its size. |
| `pty` | The `Pty` / `PtyBackend` traits and `PtyWorker` (blocking PTY calls on a dedicated thread). Killing a shell bypasses the worker's queue, so a blocked write cannot delay it. `pty::conpty` is the Windows implementation: ConPTY called directly, creation flags 0, `ClosePseudoConsole` after the shell exits and a drain to EOF (spike S5). `pty::unix` is the Linux / macOS implementation (see "POSIX" below). |
| `server` | axum HTTP and WebSocket handlers for the page and the [agent API](#agent-api-and-audit-log-bt-006) when `api_enabled = true`. |
| `config` | `config.toml` (lenient reading, same directory as the Node server) and the token check. |
| `scrollback` | The replay trimming algorithm, ported from `src/scrollback.js`, and the cut of what is KEPT (the store, the history): the same, except that an alt-screen span under the target is kept from its entry (BT-003 FR-37; reading a store never cuts). `History` is a session's history as its output arrives: the parser's state at its end is carried along, so the cut is found from the new bytes and the history is not read again (BT-003 NFR-4). Its `replay` is what a page is sent: the replay cut, and the screen a marker kept (`KEEP_SCREEN`, `kept_screen`; BT-003 FR-42) as its entry and its tail. |
| `restore` | `plan_restore`: the pure half of a restore (BT-003 FR-7). |
| `store` | Reading the store, without changing anything: `read_store` is the plan of a restore, from the split layout or from `sessions.json` (format 1, the Node server's), including "this file would have to be moved aside". `quarantine_store` (`.corrupt-<time>`) writes; `save_store` writes format 1 and is what tests and fixtures use — the product no longer does. |
| `split` | The store the product writes (BT-003 FR-43..FR-48): `sessions.index.json` and one history file per session under `history/`. A save appends what a session put out since the save before and replaces the index; an open tab's file holds all the session ever put out (format 3, Issue #140: nothing is taken off its front, and a start reads only the end that memory keeps); format 1 is read once and left as it is. |
| `audit` | `audit.log`, in the Node server's line format. |
| `applog` | `logs/bt.log`: what the product says about itself, and more of it in Developer mode (Issue #222). |
| `transcript` | The plain-text transcript the agent API reads (`stripAnsi`, `seq`). |
| `disk` | The one thread that writes to the config directory. The coordinator takes the snapshot; the write happens there, in order. |
| `osc7` | Working-directory reports from the shell. |
| `perf` | `POST /perf`: the line format and the append to `perf.log`. |
| `stages` | How long the stages of the first read take (the store at startup, a save, a replay), written to `perf.log` when the server is started with `BT_PERF_STAGES=1` (Issue #124). |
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
4. execute the restore, once: an unusable index (or `sessions.json`,
   where that is what is read) is moved to `<name>.corrupt-<time>` and the
   previous generation (`<name>.bak`) is used instead; a `sessions.json`
   that was read is written out in the split layout; shells are started;
   each restored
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
  restored at start, each with its program where that was kept (see
  "Kept terminals" below), and with a fresh shell otherwise.
- **Past sessions** (`past_sessions`) — sessions whose tab was closed, by
  its × or because its shell exited. The name, cwd, timestamps and
  scrollback tail are kept. They are never restored on their own and get
  no shell. Closing a fresh, unlocked tab with no input and at most 16 KiB
  of startup output normally discards it. A lock, a running child process,
  a shell that exited on its own or a reopened history keeps the record
  (BT-003 FR-82, BT-010 FR-9).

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
| `GET /past-sessions/:id/preview` | `{ lines }`: the last lines of the session as text (at most six, not blank), made from the end of its history without opening it (BT-003 FR-58, Issue #161) |

These five, and the `closed` message, are an addition to the Node server's
protocol; the routes go through the coordinator, take the token and answer
503 until the restore has been executed. `DELETE /sessions/:id` is
unchanged (the session ends and is not kept); the page does not use it
against this server. After the shell exits, `/api/exec` returns 404 and
`/api/transcript` still serves the retained record. An open tab without
a shell returns 410 for input.

An unlocked past session is kept for `PAST_RETENTION_DAYS` (`src/restore.rs`, 90
days) after it was closed. Locked records are exempt while the lock holds.
There is no cap on their number.
Retention is evaluated whenever the store is saved and once at start; each
removal is an audit line. Close, exit, reopen and delete are saved at once.

The file stays at format version 1. `past_sessions` is left out while
empty, so a store without past sessions is byte for byte what the Node
server writes. A reader that does not know the key (the Node server, the
slice-2 build) restores every open tab and drops the past sessions at its
next save (one generation survives in `sessions.json.bak`).

### The store

```text
<config>/sessions.json          format 1 — read once, never written again
<config>/sessions.index.json    the open tabs and the past sessions (+ .bak)
<config>/history/open-<id>.log  an open tab's history, as bytes: all of it
<config>/history/past-<id>.log  a past session's history
```

Before this layout the store was `sessions.json` alone, with every history in it
as base64: each save wrote all of it, and a start decoded all of it before
it could list the tabs (Issue #124). Now a save appends to the history
files what the sessions put out since the save before, and replaces the
index, which is small. The history of a past session is not read at a
start: it is read when the session is reopened or its transcript is asked
for.

`sessions.json` is read when there is no index — the first start of a
version that knows the split layout — and stays as it is from then on. A
version that only knows format 1 (and the Node server) starts from it, with
the tabs and histories of that moment. If such a version runs and saves,
the next start of this one sees that `sessions.json` changed, takes it for
the newer store, and moves the index and `history/` it had to
`*.stale-<time>` (they are not deleted; nothing removes them later either).

In the page (`src/ui.html`): a tab per open
session, **+** for a new one, **×** to close; "Past sessions" opens the
dialog with Reopen and Delete, and under each entry the last lines of
the session (its preview). The tab strip works by keyboard (arrow
keys, Home / End, Enter or Space to select, Delete to close). Activating a
session arms the input guard of Issue #78: text that lands in the input
path while the switch settles is dropped, and an attach does not take the
focus away from a header control. Against a server without these routes
the page hides the dialog's button and the × falls back to
`DELETE /sessions/:id` — only once the server has said so (404); while
that is not known the page does not send a DELETE.

The × never ends in silence (Issue #120). The tab says at once that it is
being closed; the answer is waited for 10 s; the page's connection to the
session stays up meanwhile, so what is typed still arrives (the server
says `closed` on it and ends it). A close that got no answer, was refused
or could not be sent is said in the error bar, with the reason and that
the session is still open, and the tab is as it was. Before, the page let
its connection go first and waited without end: a request that never came
back left a session that nothing reached any more — nothing typed, no
second × — and nothing on the page said so. The page's other requests
(the lists, rename, reopen, delete) are given up after 8 s as well, so
that unanswered ones do not pile up. Tests: `tests/e2e/close.spec.js`.

## Agent API and audit log (BT-006)

Set `api_enabled = true` and send `Authorization: Bearer <token>` on every
request. A bare token in the header also works. Page cookies never grant
API access. The normal checks run in order — disabled (404), missing or
invalid token (401), then startup restore pending (503). The update trial
gate runs first and refuses all agent operations.

All routes accept `?token=` except `POST /api/sessions` and `POST /api/exec`.
Only those two accept a body `token`. For Node compatibility they parse the
body before the normal checks, so malformed JSON returns 400 and JSON
`null` returns 500 even with the API disabled.

| Method and path | Request and result |
|---|---|
| `GET /api/sessions` | Open tabs in order. Each has a string `group` ID, initially `"default"` unless specified. |
| `POST /api/sessions` | Create a tab. Optional `name`, `subtitle`, `profile` or `profile_id`, `profile_source`, `cwd_of` and `group`. Returns the new session. |
| `POST /api/exec` | Send a command using the target checks below. Returns `{ok, session, seq}`. |
| `GET /api/commands` | `?session=<id>[&since=<n>]` returns the open tab's shell integration records. |
| `GET /api/transcript` | `?session=<id>[&since=<seq>]` returns plain output for open and past sessions. |
| `POST /api/sessions/:id/lock` | Supply `{"owner":"line A"}` for an unlocked open tab. Save the returned `key` and `revision`. |
| `DELETE /api/sessions/:id/lock` | Release the lock on an open or past session with its operation key. |
| `GET /api/groups` | Ordered groups including empty groups, their member IDs and `last_active`. |
| `POST /api/groups` | Create a group with optional `name`, `color` and `sessions` (tab IDs). |
| `PATCH /api/groups/:id` | Set `name`, `color` or `collapsed`. Returns the updated group. |
| `DELETE /api/groups/:id` | Delete an empty group. A nonempty group returns 409 with `code: confirmation_required` and `count`. |
| `POST /api/groups/:id/move` | Move before `before_group` (group ID) or `before` (tab ID), or to the end with `null`. Returns the session list. |
| `POST /api/groups/:id/ungroup` | Move members to the default group in order and dissolve the group. No tab closes. |
| `PATCH /api/sessions/:id` | Edit `name`, `subtitle`, `pinned` or `color`. A field left out stays as it is, and `null` clears `name`, `subtitle` or `color`. A body with none of the four is refused with 400. Returns the updated session. |
| `POST /api/sessions/:id/move` | Move before tab `before` or to the end. Set `group` to an ID or `null` for default. Omit it to follow the placement. |
| `POST /api/sessions/:id/close` | Close a single tab under the conditions below. |
| `GET /api/past-sessions` | Retention period and records, newest closed first. |
| `GET /api/past-sessions/:id/preview` | Up to six nonblank lines without starting a shell. |
| `POST /api/past-sessions/:id/reopen` | Open in the default group with a new ID and assignment 0. A failed launch leaves the record intact. |
| `GET /api/profiles` | Config names only, in config order, as `[{"name":"…"}]`. |
| `GET /api/sessions/:id/history.txt` | Stream an open tab's plain history or request just the end with `?tail=<bytes>` (up to 4 MiB). |

The default group rejects deletion and dissolution with 409 `default_group`.
Only the page records a human's active tab. Group deletion previews and
bulk close, killing a session, deleting past records, taking over a lock,
managing profiles and loading raw history for rendering remain UI-only.

**Selecting a profile.** Creation can also select a managed definition
by unique name or by `profile_id`, even though the list omits managed
definitions. An ambiguous name returns 400. To select the config entry
in that case, send `{"profile":"build","profile_source":"config"}`.

**Target and ownership.** For `POST /api/exec`, send `session` and
`expected_session` with the same ID, `expected_name` with the current
`user_name` (falling back to `name`), `command` and `expected_assignment`
with the exact `assignment` from the list. Only assignment 0 permits
omission. If the target changes, inspect the tab before sending more input.

On a locked session send `X-BT-Operation-Key: <key>` for input, edits to
the name or subtitle, close, reopen and lock release. A missing or stale
key returns 409 `locked`. Sending an old key after release also fails.
Reading, moving tabs and changing just the pin or color require no key.
The lock stays with the past record and follows it on reopen.

**Closing a tab.** First end your program normally and check for the shell
prompt. An empty body, `{}` or `{"close_running":false}` returns 409
`{"running":true}` if the shell has a child process. A program started
directly by a profile or replacing its shell with `exec` can run without
children and escape detection. Do not automatically retry with an override.

Only a deliberate `{"close_running":true}` with the current lock's key
allows closing a detected running program. This option requires an active
lock even on an idle tab. Never lock another line's tab to close it.
`?unless=running` explicitly requests the default check. Combining it with
the override, repeating it, giving it another value or sending an invalid
body returns 400. A successful close returns `{"ok":true}`. A discarded
unused tab has no record to reopen.

`GET /api/transcript` also answers for a past session (BT-006 FR-23, Issue
#82): `alive` is false and `text` is the kept scrollback, stripped — so an
agent that sent `exit` can still read the last output and the exit note.
The kept history is one entry: its `seq` is the session's last `seq` plus
one in the run that closed it, 1 after a restart, 0 when there is no
history. A deleted or reopened past session is 404, and `/api/exec` is 404
for a past session as before.

`audit.log` (or the configured `audit_log` path) records completed WebSocket
text input lines, API commands, restore and shutdown events, and lock
operations. Name and subtitle edits, close and reopen log lock refusals
as `via=api` for agents and `via=http` for the page. Successful agent
operations in this set each log one `via=api` line with the target ID,
the action and, where applicable, the close override flag or the new ID.
These records omit keys, tokens, the request body and the edited text.

## No idle timeout; a client that stops reading; /perf

There is no idle timeout (owner's decision of 2026-12-05, BT-003 FR-34: it
is not something a terminal does, and it was off by default and unused). A
session ends when its tab is closed, its shell exits or it is deleted —
never for being quiet. `idle_timeout_minutes` may be in a config file the
Node server wrote: it is read past, whatever its value. A new config file
still gets the line `idle_timeout_minutes = 0`, as the Node server writes
it. The Node server closes and discards an idle session when the key is
positive; that difference is intended (BT-006 FR-24).

A client that stops reading is kept, and loses nothing (owner's decision of
2026-12-05, BT-006 FR-25). Up to 16 MiB of live output wait for it in
memory; what comes after that is appended to files of its own,
`backlog/<pid>-<random>/<client>-<piece>.backlog` in the config directory
(pieces of about 8 MiB; one that has been read is deleted, so a client that
reads but stays behind does not make the disk grow). When the client reads
again it gets everything — memory first, then the file — in the order it
was sent, binary and control messages alike, and is an ordinary client
again once it has caught up (the file is then empty). The other clients,
the other sessions and the HTTP routes never wait for it, and the server's
memory grows by the limit at most. The files go when the connection ends
and when the server stops. Each server keeps `owner.lock` in its own
directory under `backlog/` locked while it lives: at a start, after the
bind, the directories whose lock nobody holds (a killed server's) are
removed, and nothing else — not a running server's (another config file in
the same directory), not a file that merely ends in `.backlog`. There is no
limit on how much may wait on disk.

**A connection that breaks** (BT-006 FR-26, Issue #91): the page gives
itself an id (`/ws?...&client=<id>`); the server then numbers the frames it
sends (`{"type":"stream","from":0}` first, the hello is frame 1), the page
says how far it got (`{"type":"ack","seq":N}`), and the server keeps what
it sent until it is acknowledged. When the connection breaks without a
goodbye, the client stays attached: what it is owed goes on waiting as
above. The page's next connection (`&since=<its count>`) is sent
`{"type":"stream","from":<count>}` and then what follows — no hello, no
replay, the screen stays. A client is kept like that for as long as its
session lives: there is no time limit and no size limit (the owner's
decision of 2026-12-06). It is let go of only when its session closes, when
the server stops, and when what waits for it cannot be kept on disk. After
that, after a page reload and after a server restart (both outside what
0.5.0 covers) a connection is a new attach with the replay of the
scrollback, as before. The Node server ignores all of it and the page
behaves towards it as it always did.

One case still ends such a connection: the file cannot be written or read
back (a full disk, a directory that cannot be made, a damaged file). The
console then gets `a client's waiting output could not be kept on disk …`
and that client is closed; holding everything in memory instead would put
every session at risk. And when its session is closed or deleted, or the
server stops, the client gets the notice behind what it has not read, with
five seconds to take it; a stopping server waits for its connections to be
done with that (a client that reads is done at once) before it exits.

What this does NOT do: carry a broken connection's unsent output over to a
new connection. A client that connects again gets the replay (the
scrollback, capped at `scrollback_bytes`), as before. Continuing exactly
where a broken connection left off needs the client to tell the server how
far it got, which the protocol has no message for (BT-006, open items).

`POST /perf` appends the posted JSON object as one line, `server_ts` first,
to `perf.log` in the CONFIG directory (BT-006 FR-15; the Node server writes
to its working directory). 401 without the token, 413 above 64 KiB
(declared or actual), 400 for anything but a JSON object (an empty body is
`{}`), 500 when the file cannot be written; it answers before the restore
has finished, as the Node server's does. The page posts only with
`?perf=1`.

### The stages of the first read (Issue #124)

Started with `BT_PERF_STAGES=1` in its environment, the server writes how
long the stages of the first read took to the same `perf.log`, one JSON
line each (durations in milliseconds; `at_*` since the start of `main`).
Without the variable nothing is measured and nothing is written.

| `kind` | When | What it holds |
|---|---|---|
| `bt-startup` | once, when the restore has been executed | `store_bytes`; `store_read_ms` (the file), `store_utf8_ms`, `store_json_ms` (the parse into a JSON tree), `store_plan_ms` (base64 and the records), `plan_sessions`, `plan_past_sessions`, `plan_bytes`; `store_stamp_ms` (the SHA-256 of a `sessions.json` that was read), `store_split_read_ms` (the index and the history files), `restore_ms` and, inside it and summed over the sessions, `restore_shells_ms`, `restore_cut_ms`, `restore_cut_read` (how many histories had to be read for their cut), `restore_transcript_ms`; `at_config_loaded_ms`, `at_store_planned_ms`, `at_bound_ms`, `at_restored_ms` |
| `bt-snapshot` | each save, in the coordinator's thread | `brought_bytes`, `copy_ms`: copying what each session put out since the save before |
| `bt-save` | each save, in the disk thread | `brought_bytes`; `appended` / `appended_bytes` (history files added to), `rewritten` / `rewritten_bytes` (history files written whole), `index_bytes`, `write_ms` (all of it, with the flushes to disk) |
| `bt-replay` | each attach | `kept_bytes`, `replay_bytes`, `cut_ms` (cutting the replay out of what is kept, and copying it) |

`node tests/bench/first-read.js` (from the repository's root, after
`cargo build --release` here and `npm ci` there) measures a server it
starts for the purpose — a config directory of its own under the system's
temporary directory, a free port — on made-up data: the startup on stores
of several sizes and shapes, and, with the Chrome on the machine, a page
attaching to a session that holds a long history (the socket, the replay
received, read into the screen, painted). `--sizes 1,10,100` are megabytes
of history (`--plain-sizes` and `--alt-sizes` for the two kinds of history
a page attaches to), `--runs 3` the repetitions, `--out <file>` keeps every
number as JSON, written after each scenario. A history is printed by a
program in a session; one that is not printed within `--print-minutes`
(20) is given up on and recorded as such. It is not part of CI: the large
sizes take minutes and gigabytes. The numbers that were taken are in
`tests/bench/results/`; its generators of made-up histories (`plainText`,
`altFrames`, `writeStore`) can be `require`d by other tests.

`node tests/bench/rounds.js` measures what the server costs while it runs:
processor and memory with a session that is quiet, one with a tool at work
and one that draws the whole screen 30 times a second, 30 seconds each
(Issue #214). `--server <binary>` starts a server for the purpose, as above;
`--live` measures the installed one as it runs: it opens a session of its
own and closes only that one. It needs no packages. The limits, for the
machine they were set on: 1 % of the processors over a condition, 5 % in its
worst 10 seconds, a working set of 300 MiB. The workflow *Performance round*
(started by hand) sets this beside the last formal release on one runner.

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

### A long history (BT-009 FR-8)

The page keeps the history as data — up to 50,000 lines, the oldest going
first — and makes page elements only for the rows in view: `#term` holds
exactly as many row elements as the screen has rows, whatever the history's
length, and the view moves through the history a line at a time (the wheel,
Shift+PageUp / PageDown, the scrollbar: its thumb can be dragged, and a press
on the track above or below it moves one screen). The first and the last
line of the history are both reachable.

- **What it costs**: a row of the history holds its text, not the screen's
  width, and equal cells are one object — 50,000 lines of 120 columns took
  354 MB the way rows were kept before and take 34 MB now (measured with the
  page's emulator under Node). A line of output and a resize cost the same
  with 50,000 lines of history as with none.
- **What reads the data**: Copy screen, the screen image and the kept views
  of the tabs read the history's data, never the document.
- **The price**: the browser's own find-in-page (Ctrl+F) and Select All
  (Ctrl+A) work on the document, so they see the rows in view and nothing
  else. The search over the whole history is the product's own (below).
- **The search** (BT-009 FR-12): Ctrl+Shift+F, or the Find button, opens a
  field over the terminal's top right corner. It searches the history and
  the screen for plain text (a wrapped line is one line), counts and marks
  the matches, and moves the view to one: Enter for the match before
  (older), Shift+Enter for the one after, Esc to close. While the field has
  the focus the keys are the field's; with the focus on the terminal every
  key goes to the program — except Ctrl+Shift+F, which the program no
  longer gets. Ctrl+F goes to the program as before.
- **Copy history** (BT-009 FR-13): the button copies everything the page
  holds of the tab — the history and the screen — as text, a wrapped line
  as one line. What is not in the copy (lines that went at the page's
  limit, history the server has and the page has not loaded) is said in a
  note that stays. Copy screen, a drag selection and Select All are as
  they were.
- **Show older history** (BT-009 FR-14): an attach loads the newest part
  of a session's history. With the view at the first line the page holds,
  and older history on the server, a band over the terminal's first row
  offers it; pressed (or Shift+PageUp there), up to 1 MiB of older output
  is read and its lines are put in front. The lines on show do not move.
  While history is on show the page keeps up to 200,000 lines; back at
  the newest lines it keeps 50,000, and what went can be loaded again.
  (The server's side — `GET /sessions/<id>/history` and the hello's
  `replay_from` and `history_from` — is Issue #140's A4.)
- **Search older** (BT-009 FR-15): in the search field, when there is
  older history on the server. It loads that history piece by piece until
  the text is found in a piece, the first output is reached, the page
  holds 200,000 lines, or it is stopped (the button, or Esc).
- **Download history** (BT-009 FR-16): the whole history of the tab — also
  what the page has not loaded — as a text file, as the server keeps it
  (`GET /sessions/<id>/history.txt`). The browser downloads it itself; the
  page only asks first whether the server can give it, and says so when it
  cannot. No button with a server that does not say where its history
  begins.
- **History that is not saved** (BT-009 FR-17): when the server stops
  keeping history (its disk is nearly full) a bar under the header says
  so and stays until it resumes; output of a tab that could not be saved
  is said there too. Where "Show older history" comes to a stretch the
  store does not hold, a line in the history says how much was not saved.

Tests: `tests/term-core.test.js` (the history's data) and
`tests/e2e/scrollback.spec.js` (the document's size, both ends reached).

## The loading display (Issue #119, BT-009 FR-11)

From the moment a session is asked for — the page opening, a tab chosen, a
reconnect — until its screen is on show, the page says in the terminal area
what it is doing, so that a wait is never a blank:

- **Three steps**, listed with the one in hand marked: connecting (up to the
  hello), receiving the history (hello to replay), drawing the screen (the
  replay being read).
- **How far it is**: the seconds it has taken; the size of the history on its
  way (the hello says it: `replay_bytes`, 0 when no replay follows — the
  replay is one message, so there is no share to show while it is received);
  the share drawn, in percent. A long replay is read over several frames
  (12 ms at a time) into a screen off the page and still takes the place of
  the one on show in a single paint.
- **Stuck or not**: after 8 s without any progress the display changes
  (amber, "No progress for N s"). A failure — the connection lost, the server
  not answering or answering with an error — changes it at once (red, the
  step that failed, what happens next, a *Try again* button).
- **No flicker**: a load that ends within 200 ms is not announced; a display
  that is up stays 300 ms.
- **Over a screen that is there** (kept from the last time its tab was shown,
  or up when the connection went) the display is a small note in the top
  right corner, and the screen stays readable. Only an empty screen is
  covered. The header's dot goes on saying the state of the connection.

Tests: `tests/term-core.test.js` (what the display says for each state) and
`tests/e2e/loading.spec.js` (the server's frames held back on their way to
the page: the order of the steps, the stall, the failure, no display when
it is quick, a tab not loaded yet against a kept one).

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
- **Files**: `config.toml` (when the server creates it), the store's index
  and the history files are written with mode 0600; `history/` is 0700.

The platform differences live in `pty` and in the paths of `config`; the
coordinator, the store and the server are the same code on every platform.

Not covered here: macOS privacy permissions (TCC) for the shells' file
access, and anything that needs eyes on a real machine.

## Conformance harness (Windows, Linux, macOS)

```
cd rust/conformance
npm install            # ws + playwright-core (drives the installed Edge/Chrome)
(cd .. && cargo build)
node run.js            # or: --only protocol | persistence | ui | features | shells | heavy | posix
```

On Windows the sessions are PowerShell; on Linux and macOS they are bash
(`shell = "/bin/bash"` in the run's config, with a home directory of the
run's own, so no profile of the user is read). The checks are written once:
`sh()` in `lib.js` gives each command in the dialect of the run's shell and
refuses a command it does not know. `BT_CONF_BROWSER` names a Chromium-family
executable for the UI checks where neither Edge nor Chrome is installed.

`run.js` runs every check against the built server and prints the
verdicts; the report is also written to `conformance/out/report.md`. Every
server it starts gets a throwaway config directory and a free port — the
real config directory and port 17337 are never touched. (Until the Node
server was removed the harness ran each check against both, side by side;
`conformance/SUITE-MAPPING.md` keeps the mapping from the Node suites.)

- `protocol.js` — HTTP and WebSocket: statuses, exact message texts, message
  order and boundaries (hello shape, replay = one binary message, exactly one
  `replay_end`, input → output, resize, `/version`, …); the agent API
  (including AT-PTY-1: a command runs with no WebSocket ever attached and
  its output shows in the transcript); the audit log's lines.
- `persistence.js` — the real store path across real restarts (a kill and a
  new process on the same temp config directory): what is saved and when,
  the file format, `.bak`, restore with the marker, exited stays exited,
  a corrupt store quarantined (with and without a backup), the audit lines;
  a store in the Node server's format (a fixture) is restored.
- `ui.js` — Playwright, headless: opens the real page, creates a session,
  types, and asserts on the text the page rendered, including the exact
  Japanese string. U08 onwards: the session tabs and the past sessions —
  create, switch (no label or stray text reaches a terminal, #78), a shell
  that exits (its tab closes), close (the shell's process ends), reopen,
  delete, a restart (exactly the open tabs come back, each with a shell),
  closing the last tab.
- `features.js` (F01–F19; F07 and F08 are gone with the idle timeout) — the
  past-session transcript; `/perf` (limits, an unwritable log, the page's
  `?perf=1`); no idle timeout (a silent session stays, on the wire and in the
  page, with `idle_timeout_minutes` set);
  config keys end to end (`machine_label`, `audit_log`, `scrollback_bytes`,
  `persist_sessions = false`); the small wire cases of the Node suites; OSC 7;
  a shell that cannot be started; and the process itself — starts that must
  be refused (invalid TOML, empty token, port taken), Ctrl+C (exit 0, final
  snapshot, no shell left, the tabs back at the next start), Ctrl+C in the
  middle of a restore (seen to arrive while sessions still answer 503), a
  burst of Ctrl+C while the server is stopping, Ctrl+C with a client that
  has stopped reading while its shell prints MiBs (seen by a second client);
  backlog files left by a killed server (removed after the bind, never by a
  refused start).
  Ctrl+C is delivered for real, by `ctrl-c.ps1` (attach to the server's
  console, `GenerateConsoleCtrlEvent`); for the moments that matter the
  helper is armed ahead of time and fires within milliseconds.
- `shells.js` (W01–W08) — a server configured with Windows PowerShell 5.1
  and one with cmd.exe: Japanese from the Unicode console API, as UTF-8
  bytes from native programs (`type`, `findstr`, a child cmd), typed into
  the page; in the page; in a restored and in a reopened session.
- `heavy.js` (H01–H10) — 20 000 lines on the wire and 5 000 in the page; a
  client that stops reading while its session prints ~30 MiB (it stays
  connected, the rest waits on disk, and once it reads again it has the same
  bytes as the client that read, by hash); 900 resizes
  (usable and not) from two clients while the shell prints, and 40 window
  resizes in the page; and AT-PTY-2 (BT-008 FR-13): a history past the cap
  through a hard kill and a restore, and a restore marker with a screen
  clear behind it, both in the real page on the real console — plus the
  awkward history ends (cut inside a title sequence, inside a control string
  in the alternate screen, a half-typed line, a trailing line break).
- `posix.js` — Linux and macOS only: the shell is a login + interactive shell
  on a terminal of its own, in the home directory; `$SHELL` is used when the
  config names no shell; the cwd is read back from the OS without OSC 7 (the
  list, the message to attached clients, hello, the store); the store is
  mode 0600; ending a session ends the shell process; the output right
  before an exit is not lost; a shell that cannot be started leaves no live
  session and the server keeps serving.

Where the server differs on purpose from what the Node server did, the
check says so in its title; the list of those differences is BT-006 FR-24.

There is no known FAIL at present. (A check can pin the exact shape of an
open defect as a known FAIL; it turns into an unexpected PASS when the
defect is fixed. H06 — the page losing history rows when the window grew,
Issue #84 — and H10 — the restore marker drawn over a history line, Issue
#80 — were such checks: both defects are fixed, both are plain checks now.)

Not run by the harness: a start with no config file at all (it would create
one in the real config directory and bind port 17337). On Linux and macOS
`features.js`, `shells.js` and `heavy.js` are skipped (the report names
them): the last two are about Windows shells and the Windows console;
`features.js` types PowerShell and has no bash form yet.

`selftest.js` checks that judgement itself against described sessions (read
error, no output, failing control, code page 65001, …) and the translator on
examples: one command of each kind `sh()` knows, in its bash form, and
commands it must refuse — both platforms' rules, on every platform. It does
not go through every command the suites type (a command `sh()` does not know
stops the check that types it), nor what `posix.js` types as bash directly;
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

## Self-update (BT-002, BT-004; Phase 2)

An installed copy (`<install>/slots/<a|b|c>/browser-terminal`, started
through `bt` / `btw`) updates itself. The running product is the only one
that does it; the command line and the page ask it over the local,
token-protected endpoints.

```
browser-terminal update status [--config <path>]
browser-terminal update check
browser-terminal update apply                          # stage and apply; open tabs come back as open tabs
browser-terminal update apply --now                    # the same, at once: no notice
browser-terminal update cancel                         # take back an update that is announced
browser-terminal update apply --confirm                # stage; list the sessions and a ticket (exit code 3)
browser-terminal update apply --end-sessions <ticket>  # go on if the sessions are still those
                              [--accept-store-format]  # where the way back to the old version ends
```

`update` has to be the first argument. Open tabs are no reason not to
apply (BT-004 version 2, Issue #129): the sessions are saved, and the new
version brings every tab back as an open tab — the same id and name, the
history from the store. Where the terminals are kept (below) their programs
go on; otherwise their shells end, and each tab gets a fresh one.

* **The ordinary way** (`update apply`, the tray's update item). If
  nothing runs in any session it is applied at once. If something does —
  a session's shell has a child process — the update is *announced*: every
  open page shows it with the seconds left, the command line lists the
  sessions concerned, and for 30 seconds it can be stopped (`update
  cancel`, the same tray item, the button on the page). Then it is
  applied. Nothing is refused and nothing waits for the sessions to end.
  Asked from inside a session, that session does not count.
* **At once** (`update apply --now`, the tray's "Update now, without
  notice"). No notice. There is no `--force`: nothing is forced past the
  verification of the release or the final save — `--now` skips the
  notice and nothing else.
* **Confirming first**, for whoever wants to: `--confirm` lists the
  sessions with a ticket, and `--end-sessions <ticket>` goes on only while
  the set of sessions is the one the ticket was given for.

An update after which the previous version cannot read the sessions any
more (the store's format goes up) needs `--accept-store-format` on the
normal ways — `apply`, with a notice or without, and `--confirm` /
`--end-sessions`; the tray's update item does not apply it and says which
command does. `--now` (and the tray's `Update now, without notice`) is the
forced way: asking for it is that consent. The update is applied, and the
command and the product's log say that there is no way back with the
sessions intact and that this was not asked. With no product running, `apply` stages the new version
into a free slot and stops — nothing is started, nothing is selected.
Exit codes: 0 done, announced or nothing to do, 1 not applied, 2 usage,
3 a confirmation or a consent is needed.

| Endpoint | |
|---|---|
| `GET /update/status` | this version, and how the last update went (the record's headline) |
| `POST /update/check` | what the channel offers; changes nothing |
| `POST /update/apply` `{mode: "apply", own_session?, accept_store_format?}` | check, verify, stage, apply: 202 `handing_over` — or `announced` (`seconds`, `busy`: the sessions in which something runs) — or `needs_consent`; `up_to_date`, `refused`, `failed`, `busy`, `error` otherwise |
| `POST /update/apply` `{mode: "now"}` | the same, without the notice — and without the consent: where the store's format goes up the answer holds `fallback_stops: true` and `store_format_consent: "implied"` |
| `POST /update/cancel` | `cancelled` (with the version) or `nothing_announced`; 409 `busy` once the update is being applied |
| `POST /update/apply` `{}` | check, verify, stage; answers `confirm` with the ticket — the confirmation, for whoever asks for one |
| `POST /update/apply` `{version, ticket, accept_store_format?}` | 202 `handing_over` — or `confirm` again with `changed: true` when the ticket is old |

While an update is announced the pages get
`{"type":"update-notice","version":…,"seconds":…}` every few seconds, and
`{"type":"update-cancelled"}` when it is taken back.

What happens on `apply`, in order:

1. **Check and stage.** The channel's release (`update_channel` in the
   config: `stable`, the default, or `rc`) is read, its manifest is
   verified against the keys built into this binary (fail closed: no key,
   no update), the binary for this target is downloaded into a free slot
   and verified by size and SHA-256. Nothing else has changed so far.
2. **The sessions.** (After the notice, if there was one.) The pages are told
   `{"type":"updating"}`, the final save is taken, and only when it is on
   disk are the shells ended, or let go where they are kept (below). The
   tabs stay open tabs (Issue #81). From
   the final save on this process saves nothing more, and what a console
   still writes while it is torn down is not history. A final save that
   fails ends nothing: `failed: final save`, service as before.
3. **The handover.** The old version closes the pages' connections, gives
   up the port, writes the order (`<install>/update/trial.json`) and
   starts the new version from its slot with `--trial <order>` through
   the mediator (`update::spawn`), so that it does not die with the old
   one: on Windows the mediator is started over WMI, outside the old
   one's job; on macOS it is started as the leader of a new session,
   outside the old one's process group — which is what launchd ends
   when the process it started is gone.
4. **The trial.** The candidate takes the trial lock, reads the config
   (never creates one) and the store without changing either, binds the
   port, checks that a console can be started, and answers only
   `GET /version` and `GET /trial` (its ready report); everything else is
   `503 {"updating":true}`, and a page asking for its session is put off,
   never told `no_such_session`. No shell is started; no file of the
   config directory is touched.
5. **The verdict.** The old version reads the ready report (Ready),
   watches it stay that way (Stable), records the permit in the update
   record and issues it — single use, with an expiry — and leaves with
   exit code 0. The candidate takes the permit, waits until the old
   process is gone (Confirmed), and commits: the selection record is
   swapped by compare-and-set and read back (Commit).
The product puts itself into a Job of its own at start (kill on close):
its shells end with it however it ends. The candidate is started outside
of that Job — through the mediator — and reports the Job it finds itself
in; one held in somebody else's kill-on-close Job without breakaway is
not confirmed.

6. **After the commit**, in this order: the host lock, the restore —
   exactly once, a fresh shell per tab under its id, with the restore
   marker — and only then service opens and saves are allowed. The trial
   lock is given up; the next update can begin.

If it does not come to the permit — the candidate does not start, dies,
or is not ready in time — the old version ends it, withdraws the order,
takes the port again and gives every tab a fresh shell, or the program
that was kept for it, again
(`{"type":"resumed"}` to pages still attached); the record says the update
failed and the old version is back. If the old version dies before the
permit, the candidate does not confirm itself: it gives back the lock and
the port, starts the confirmed version through the fixed entry, waits for
its answer, and leaves (the orphan rule). The selection record changes in
exactly one place, the commit; a kill anywhere before it leaves the old
version selected, a kill anywhere after it leaves the new one selected,
and the next ordinary start closes the run in the record
(`update: 0.5.0 -> 0.5.1: …` on its console) — "updated" only when the new
version actually served.

**Kept terminals** (Windows and macOS; BT-001 FR-15 and FR-16, BT-003 FR-86).
Each new tab's program runs under a holder: a copy of the product under
`<install>/holders/`, outside the slots, one process per tab. On an update,
a restart or the loss of the server nothing of it ends. The old version
saves and lets go; the new one takes each terminal up where the save ends,
and nobody starts a second shell for it. New ones are kept only where the
version before this one, which a rollback would bring back, looks for kept
terminals too (it is asked with `--launch-probe`), and where bt was started
by its own entry, and once a switch from the Node version is through (until
then the installer can go back); the log says why not. Then, or where a holder cannot be
started, the shell runs in the server as before, and steps 2 and 6 end it
and start a fresh one. Quit ends them all (BT-005 FR-21), and so does the
end of the login (FR-22).

Files under `<install>/update/`: `journal.json` (the record of the runs),
`trial.json` (the order of the handover under way), `permit.json`,
`trial.lock` / `host.lock`, `trial.log` (the candidate's own lines — it
has no console).

The page (`src/ui.html`): on `{"type":"updating"}` — or a `503 {"updating":true}` from
`/sessions` — the status reads "updating", the page keeps its session id
and keeps asking for it about once a second, and the failed attempts do
not count towards giving up or towards picking another session. That
lasts at most three minutes; after that the ordinary recovery applies.

### Tests

- Unit tests next to each module of `src/update/` and the guard tests in
  `src/coordinator.rs`.
- `tests/successor_unix_e2e.rs` (Linux, macOS): the successor is
  nobody's child, in a session of its own without a terminal, with the
  spec's environment only; a kill of the predecessor's process group
  and the predecessor's end both spare it.
- `tests/update_e2e.rs` (Windows, macOS): a real install — the launcher
  entries, the product binary as old and as new version, the real
  successor start, real terminals — against a
  release service on the same machine and a shell stub that counts its
  starts. Two updates in a row with tabs open; the trial (no shell, the
  config directory byte for byte, 503 instead of `no_such_session`, a
  damaged store reported and left alone, no config — no trial); releases
  that do not verify (unknown key, manifest changed after signing,
  download cut short); the ticket over the endpoint and the command line;
  staging with no product running; a final save that fails; a candidate
  that never answers; and a kill of either side at each boundary of the
  handover.
- The same file, `--ignored`: the real page in a real browser across an
  update and across a failed one (`conformance/update-ui.js`; needs
  `npm ci` in `conformance/`). A release candidate's checks run them on
  Windows after the conformance harness.

### Debug builds only

A debug build takes its version from a trailer appended to the binary
(`\nBT-DEBUG-VERSION:<v>\n`), extra trusted keys from
`BT_DEBUG_UPDATE_KEYS`, the release service's address from
`BT_DEBUG_UPDATE_API` (plain HTTP to loopback is allowed then), and ends
itself at a named point with `BT_DEBUG_UPDATE_DIE_AT` (hangs there with
`BT_DEBUG_UPDATE_HANG_AT`). None of it exists in a release build.

### Open points (for the owner)

- The two release keys are built in (`update::build::EMBEDDED_KEYS`; see
  Releases below). Where the spare key's private half is kept is the
  owner's.
- The observation times of the verdict (`update::verdict::TIMING`) and
  the permit's lifetime are provisional.
- Fetching is implemented for Windows (WinHTTP) and macOS (Foundation's
  URL loading, in a session that keeps nothing); on Linux the updater
  builds and refuses.
- An ordinary start of the product outside the launcher is not refused
  (BT-002 FR-13).
- "First launcher x new product" is checked with the launcher built from
  this tree at compatibility level 1 starting the newly committed version;
  the binary of the first *released* launcher can only be frozen into the
  test once it exists.
- Power loss. The selection record is written to a temporary file,
  flushed, and renamed over the old one; a writer cut off at any point
  leaves the old record or the new one, never a torn one
  (`install/src/selection.rs`, tested at each point). On NTFS the rename
  itself cannot be written through, so after the commit the candidate
  flushes the record file once more and reads it back before it restores
  or saves anything. If a power loss still loses the rename, the old
  record names the old version: the next start is the old version, it
  restores from the store, and the run is closed as failed. None of this
  was tested by actually cutting power.

## Tray and start at login (BT-005; Phase 3, Windows and macOS)

The product puts up its own tray icon, from its own process: no helper
process, no script, no script host (`tray-icon` + `muda`; FR-1, FR-2,
NFR-1). `tray_enabled = false` in the config, or `BT_NO_TRAY` in the
environment (anything but empty or `0`), starts none. A tray that cannot
be shown is said on the console and is no reason not to serve.

Windows and macOS share the menu's model, the service and the native
menu's code. They differ in where the icon lives:

- **Windows**: on a thread of its own, with its own message loop
  (`src/tray/icon.rs`).
- **macOS** (FR-13, FR-14): the system's user interface answers on the
  process's first thread and nowhere else. So `main` gives the resident
  product — the runtime, the server, everything — a second thread
  (`tray::with_main_thread`, `src/tray/macos.rs`), and the first one
  waits for the icon. While no icon is wanted (a candidate on trial,
  `BT_NO_TRAY`, `tray_enabled = false`) it only waits, and the process
  never becomes an application of the desktop. With the icon it becomes
  an accessory — no Dock icon, no window, never in front — and runs the
  event loop there; a state reaches the menu within 200 ms, or when an
  open menu closes. The process ends when the product's thread ends it
  (Quit, Ctrl+C, SIGTERM — the same shutdown as everywhere), and also
  when that thread fails: no process is left with only its icon. The
  icons are template images (`assets/tray-icon-macos*.png`, black and
  transparency, 18 points at two pixels a point), which the system draws
  in the menu bar's colour. "Open in browser" and "Copy token" ask the
  workspace and the pasteboard directly; no `open`, no `pbcopy`.
- **Linux**: no icon; the product serves without one.

- **The menu** (`src/tray/model.rs`) is five groups of fixed items, as
  the Node version has them since Issue #34: *update* / *Open in browser*,
  *Copy token* / *Start server*, *Stop server* / *Start at login*,
  *Developer mode* / *Quit*. The native menu is built once
  (`src/tray/icon.rs`); a state change reaches it as changes to the items
  that are there — a title, whether it can be picked, a check mark —
  never as an item added, removed or rebuilt (FR-6, Issue #50). The update
  item is therefore always there, first, and always says the version that
  runs, in brackets (FR-16, Issue #125; there is no item for the version
  alone):
  - `Check for updates (v0.5.1)` — as a rule; a pick asks the channel;
  - `Checking for updates… (v0.5.1)` — cannot be picked;
  - `Update available: v0.5.2 (v0.5.1 → v0.5.2)` — a pick goes on to the
    update;
  - `Up to date (v0.5.1)` — the user asked and there is nothing newer.
    It is said until the menu has been opened: the menu opened after the
    check shows it, the one after that says "Check for updates" again.
    (The icon reports the click its menu opens with — the button going
    up on Windows, down on macOS — and takes a new state only when the
    menu has closed.) A check the product makes by itself does not
    announce "Up to date"; a check that came to nothing (the channel not
    reached, a release that does not verify) leaves the plain item.
  - `Updating… (v0.5.1 → v0.5.2)` while it is applied.

  The version is the one the product calls itself: a release candidate
  shows its channel (`v0.5.1-rc.1`). What the item says is decided by
  pure functions (`model::items`, `model::after_check`,
  `model::menu_opened`).
- **The badge** (FR-7): the icon is `assets/tray-icon-update.png` while an
  update is offered, `assets/tray-icon.png` otherwise (macOS:
  `tray-icon-macos-update.png`, `tray-icon-macos.png`).
- **The icon decides nothing** (FR-4). It reports the picked item; what
  that leads to is in `src/tray/service.rs`, as a request to whoever owns
  the thing — the coordinator and the update host (the very calls the
  local endpoint makes), the config file, the registration for start at
  login — and what the menu shows afterwards is read back from there.
  A click flips a check mark by itself; it is put back to what is the case.
- **An update picked in the menu is applied with the tabs open** (BT-004
  version 2, BT-005 FR-17; Issue #129). The update item is the ordinary
  way: applied at once if nothing runs in any session; otherwise announced
  — the item then says "Updating in 30 s — pick to cancel (v… → v…)", and
  picking it takes the update back. Right under it, always there, is
  "Update now, without notice": it can be picked while an update is
  offered or announced, and applies it at once. Where the way back to the
  previous version would end, the item points to the command line.
  With the icon up, the channel is asked 30 seconds after the server
  serves and every ten minutes after that (Issue #238; fixed, no
  setting) — only then, and never by a candidate on trial. A look is one
  request for the list of releases; nothing is downloaded until an update
  is applied. A look that gets no answer leaves the item as it was, and
  none is made while an update is announced or applied.
- **Stop server / Start server.** Stop ends the serving exactly as Ctrl+C
  does — the tabs are saved, the clients told, the shells ended (not
  those of an installed copy on Windows and macOS, see below), the port given back — and keeps the process, its place as the install's host,
  and the icon. Start is a fresh start from the same process: the tabs
  are restored. A start that cannot begin (the port is taken, the config
  does not read) says so and leaves the process stopped. Quit is Ctrl+C.
  Where holders keep the terminals, Stop ends only the serving: the
  coordinator stays, takes the output and saves it, and Start gives it the
  config as it is then. Start and Quit say how many terminals go on, or end.
- **Developer mode** is `update_channel = "rc"` in the config file: that
  one line comes or goes, the rest of the file stays byte for byte
  (`config::set_update_channel`), and the running update host asks the
  new channel from then on. While it is on, the submenu *Developer* is in
  the menu; its first five items say what the product measures about
  itself (`src/diagnostics.rs`; FR-25, Issue #223): uptime, sessions, the
  size of the store, memory, connected clients — again every five
  seconds, and not at all while it is off.
- **A candidate on trial has no tray** and looks for no update (FR-11;
  BT-002 FR-18): its icon comes up when it is committed and serves — the
  predecessor's goes when that process ends, a moment before or after.

Start at login (`src/autostart.rs`) registers the install's fixed entry
and nothing else, under the name the Node version used — so there is one
registration, never two:

- **Windows** (FR-9): the user's `Run` key
  (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, value
  `browser-terminal`) holds the quoted path of the install's `btw.exe`.
- **macOS** (FR-12): a LaunchAgent of the user,
  `~/Library/LaunchAgents/com.browser-terminal.plist`, with three keys:
  the label, `ProgramArguments` — `<install>/bt`, that one element —,
  and `RunAtLoad`. No `KeepAlive`: a server that was stopped or quit
  stays so. It is a file and nothing more — `launchctl` is not called —
  so `on` starts nothing now and `off` ends nothing that runs; like the
  `Run` key, it is about the next login. The file is written whole
  (under another name, then renamed), mode 0644. An agent of the same
  label that starts something else — the Node version's, another
  install's, one that is not run at load, one in the binary form — is
  "another program's" (FR-15); the entry is this install's when it is
  that file, however the path to it is spelled (the launcher resolves
  links on the way to itself).

The entry never moves and starts whatever version is selected, so an
update has no reason to touch the registration and does not (FR-8,
AC-4). It is changed by two things only: "Start at login" in the menu,
and

```
browser-terminal autostart            # autostart: on | off
browser-terminal autostart on | off
```

(FR-10; from an installed copy — elsewhere there is no entry to register).
`off` removes this install's registration and leaves another program's
under the same name alone, saying so; `on` takes the name over.

### Tests

Unit tests: the menu model (every state: the same items in the same
order), the native menu itself (built for real, taken through a round of
every toggle and an update, and read back from the system after each
step — on macOS that is `tests/tray_native.rs`, a test with a `main` of
its own, because the icon needs the first thread; it also checks how the
process ends when the product's thread returns, exits or panics), the
icons, the registration (under a registry key, or in a LaunchAgents
directory, of the test's own, with an install path that holds a space
and Japanese; on macOS the agent is also read with the system's
`plutil`), the LaunchAgent's text on every system, the channel line, and
what each pick leads to. Real binaries, Windows (`tests/update_e2e.rs`):

| Check | Requirement |
|---|---|
| `autostart on` registers `"<install>\btw.exe"`; an update — candidate and all — leaves the value byte for byte; the new version reads it as its own and removes it | FR-8 – FR-11, AC-4 |
| Stop: nobody answers, the process stays; the settings change meanwhile; Start: the same process serves the same tabs, each with the program that it had; it is still the host; Quit ends it, also while stopped | FR-1, FR-3, FR-4 |
| An update picked with tabs open stages and ends nothing, however often it is picked; without tabs it is applied | FR-4, BT-004 |

Real binaries, macOS (`tests/macos_e2e.rs`; the icon really appears in
the menu bar of whoever runs them):

| Check | Requirement |
|---|---|
| `bt autostart on` writes the agent; `plutil` reads one program argument, `<install>/bt`; started as a login starts it — that program, no arguments, a login's environment — the product serves; the menu's switch writes and removes the same file, byte for byte; `off` ends nothing that runs | FR-8, FR-10, FR-12, FR-15, NFR-1, AC-8 |
| With the icon up: Stop — nobody answers, the process stays; Start — it serves again; Quit while stopped — exit code 0; nothing is said about a tray that could not be shown | FR-1 – FR-4, FR-13, AC-9 |
| SIGTERM while the first thread runs the icon's loop: the ordinary shutdown, exit code 0 | FR-13, AC-9 |

Debug builds only: `BT_DEBUG_TRAY_PICKS=<file>` — every line appended to
the file is an item's name, picked as if in the menu (a menu cannot be
clicked from a test); `BT_DEBUG_TRAY_DEVELOPER=<file>` — the titles in
the submenu for developers, one a line, empty while it is not in the
menu; `BT_DEBUG_AUTOSTART_KEY=<key under HKCU>` (macOS:
`<a directory>`) — where the registration goes instead of the `Run` key
(the user's LaunchAgents). `.cargo/config.toml` sets
`BT_NO_TRAY` for `cargo test` and `cargo run`; to see the tray, start the
built binary itself.

### Open points (for the owner)

- **Not checked on a real desktop by a person** — these are the phase's
  exit: a round of the toggles with the eye on the menu (AC-1), the start
  after a new login (AC-2, AC-6: Run key → `btw.exe` → the product with
  no window, alive ten minutes after `btw.exe` ended), the badge as drawn
  (AC-3), and an update with the icon up, including the moment one icon
  goes and the other comes (AC-5). What was checked by machine is above.
- The registration is written at install (FR-8) by `browser-terminal
  install` (below), unless it is told `--no-autostart`.
- The update item is always shown (it checks when nothing is offered).
  The Node version showed it only while an update was offered — by
  hiding an item, which the fixed item set of FR-6 rules out here.
- Linux: no icon and no start at login; the product serves without them
  and says so when asked. The PATH entry (FR-8) is the installer's, on
  every system.
- macOS: updates are applied (BT-002 version 2). launchd, when the
  process it started hands over and ends, leaves the successor alone —
  it leads a session of its own — so the agent needs no
  `AbandonProcessGroup`. The icons changing places during an update
  (AC-5) and the start after a new login (AC-2) are a person's checks.
- `browser-terminal copy-token [--config <file>]` puts the config's
  token on the clipboard and says nothing else (Issue #241; Windows and
  macOS, where the tray's "Copy token" writes the clipboard). The other
  verbs of the Node tray's command line (`status`, `open`, `start`,
  `stop`; BT-006 FR-8) are not there yet.
- While stopped by the menu, the process answers no request: `update
  status` from a command line finds nobody.
- The first check's delay and the interval are provisional.

## Installing, and the switch from the Node version (BT-007 v9)

The installer is the product itself (`src/installer/`). The binary of a
release carries the launcher's entries (`build.rs` builds `bt` / `btw` from
this tree for the same target and embeds them), so the one file that was
fetched and checked holds a whole install; a release has no further asset.

```
browser-terminal install [--dir <install>] [--no-autostart] [--no-start] [--yes]
browser-terminal install [--dir <install>] --from-node <tree> [--node <node>] [--yes]
```

`install` has to be the first argument. `<install>` is
`%LOCALAPPDATA%\browser-terminal` unless named. The config is always the
default one (`%APPDATA%\browser-terminal\config.toml`): the fixed entry
takes no arguments, so what it starts reads the default config. Exit codes:
0 done, 1 not done, 2 usage.

**A first install** places the entries, this binary as the product in slot
`a`, and the selection record — the record last, so a placement that was
cut off is simply done again; an install that is there is never written
over — starts the product through each entry in probe mode, registers
`<install>\btw.exe` for the login, and starts it. It refuses, before
anything is changed, where the Node version is registered for the login or
something that is not this install's product answers on the configured
port.

**An install of another version** of the Rust product is brought up to the
installer's version (FR-19 – FR-26, Issue #127; `src/installer/upgrade.rs`,
`run::bring_up`). This is the way up from a version that cannot update
itself; the regular way is still `update apply`.

1. The versions: up only. A newer version installed, the same version in
   another file, an update on trial — refused, nothing changed.
2. This binary goes into a free slot (never into a slot the selection
   record names), is compared with what it was copied from, and is started
   for a look at the store, as in step 3 of the switch.
3. If a version of this install serves: its sessions are shown and the
   consent asked (`--yes`, or `yes` typed). Without it nothing is stopped.
4. The store is copied to `<install>/backups/before-upgrade-…` once it has
   stopped changing: every file of it — `sessions.json` and its `.bak`,
   `sessions.index.json` and its `.bak`, and the files of `history/`. Put
   back where they were in the config directory (with the product stopped,
   and the store that is there moved away first), they are the sessions and
   histories of that moment. A copy is never written over: each run of the
   installer keeps one more, as large as the store.
5. The selection record is replaced as an update's commit replaces it:
   confirmed = the new slot, previous = the version before.
6. The version that serves is stopped: told to end (it saves once more) on
   Unix, ended outright on Windows.
7. This version is started through the fixed entry and seen Ready and
   Stable. The sessions come back from the store under their ids.

A failure after 5 puts the record back to what it was and starts the
version before again, if it was serving. Nothing records how far a run got:
the record and who serves say it, so a run that was cut off is run again.
`--no-start` does 1, 2, 4 and 5 and leaves what runs alone. The
registration for the login and the entries are not touched.

Who may be stopped: only the product of this install. What answers on the
port is that if it answers `/version` to the config's token with a version
and a pid, AND the system says that this pid runs from
`<install>/slots/<slot>/browser-terminal`. Anything else — the Node
version, another install's product, a copy run by hand — is never ended,
and what the installer says names what it found: only where nothing says
"Rust version" is `--from-node` mentioned. A registration for the login
that starts another install's entry is called that, not "the Node version".

**Run the switch from a terminal outside bt**, such as Terminal.app on
macOS, PowerShell on Windows, or a separate SSH connection. Stopping Node
disconnects its terminals and can end the installer before Rust starts.
If this happens, open a terminal outside bt and **run the same command
again** with the same install directory and Node tree. Use absolute paths
if you change directories. The installer resumes from `switch.json`.

The switch (`--from-node <the Node version's git clone>`) uses the existing
config directory and `sessions.json` and follows the seven steps of
BT-007 FR-9. Before placing files, on resuming, and before
asking for consent in step 4, the installer checks whether the Node server
is an ancestor of the installer. It uses the pid from `/version` or, for
older versions, the processes listening on the configured port. A match
stops the installer with exit code 1, even with `--yes`. Node keeps running
and any existing progress is preserved. The check can miss a session if
the process chain has been broken or cannot be read, so the consent
message always explains how to resume.

1. **Check** — the tree has `src/tray.js`, its `status` is understood and
   names this config and port, who answers on the port, what is registered
   for the login. Anything amiss: nothing was changed, nothing was started
   or stopped. How things are is recorded in `<install>\switch.json`.
2. **Place** — as a first install does.
3. **Look** — the placed product is started with `--switch-probe <file>`:
   it reads the config (never creates one) and the store the Node version
   wrote, says what a start would restore, starts a console, binds a port
   the system picks on the loopback, and ends. Nothing in the config
   directory changes; the Node version goes on serving.
4. **Stop the Node version** — the sessions are listed and what can be lost
   is said; `yes` has to be typed (or `--yes` given). The installer waits
   until `sessions.json` has not been written for 5 s, copies it and its
   `.bak` to `<install>\backups\before-switch-…`, checks that it was not
   written meanwhile, runs the Node version's `stop`, and waits until the
   port can be bound. A Node version that was not running is not started
   and not stopped; the store is copied all the same, since the Rust
   version writes it once it serves. macOS: the Node version's `stop` can miss its own
   server (with the older agent's file present it only asks launchd to
   end that agent). If the port is still held 10 s after `stop`, the
   installer sends SIGTERM — on which the Node version saves and ends —
   to the process that holds the port, and only if its command line
   runs this tree's `src/tray.js` or `src/server.js`; anything else on
   the port is left alone and the switch fails there.
5. **Start the Rust version** through `btw.exe` — on Windows the way the
   updater starts a successor (WMI starts this binary as a mediator, which
   starts the entry and leaves), so the product is neither a child of the
   installer nor in a Job the installer is held in: the installer can be
   run from a terminal of the product, and what it starts does not end
   with that terminal's product. It runs in the caller's session, on its
   desktop. The product has to answer on the
   configured port as this version (Ready) and still do so two seconds
   later, as the same process (Stable). It restores from the store itself.
6. **The login** — the Node version's `autostart off`; then the installer
   LOOKS whether a registration of the Node version is left (the task
   `browser-terminal`, the `Run` value by what it holds); only when none
   is, the fixed entry is registered. Both are never registered.
   macOS: the registrations are the user's LaunchAgents
   `com.browser-terminal` (the Node version's or the entry's, by what it
   starts) and the older `com.akiojin.browser-terminal`, which the Node
   version's `autostart off` does not know: the installer moves that
   file to `<install>/backups/login-registrations/`. launchd is asked
   nothing; a copy somebody renamed (`….plist.disabled`) is no agent.
7. **Confirm** — the Rust version still answers; the record says `done`.

A failure in steps 2 to 5 puts things back: a Rust version that was started
is ended, and a Node version that ran at the beginning is started again
with its own `start` and has to answer (one that did not run is not
started). The placed files stay. From step 6 on nothing is undone: the
installer stops with the record as it is. **Running the installer again
goes on from wherever it stopped** — also after it was killed, and after
the machine went down between the two halves of step 6 (then neither
version runs and nothing is registered: the installer starts the Rust
version, sees it serve, and registers the entry).

The installer never changes a file of the Node version's tree and writes
nothing into the config directory itself (the Node version's own commands
remove its wrapper script there; the Rust version, once it serves, writes
what it always writes).

### After the switch

- **Do not use the Node version's command line any more.** On Windows its
  `stop` ends whatever holds the port — the Rust version — and its
  `autostart off` removes the value `browser-terminal` under the `Run` key,
  which is now the Rust entry's registration. Its `status` reports the Rust
  version as "running" and as its own autostart: it looks at the port and
  at the value's name only.
- The Node version's tree stays where it is until the Rust version has
  updated itself once and that has been checked (BT-007 FR-16).

### Going back to the Node version (FR-18)

1. `"<install>\slots\<slot>\browser-terminal" autostart off` — first, or
   both would be registered once the Node version registers itself.
2. Quit the Rust version (the tray's Quit, or Ctrl+C in its console).
3. Copy the store out of the config directory: `sessions.json`,
   `sessions.json.bak`, `sessions.index.json`, `sessions.index.json.bak` and
   the directory `history/`. (The Node version reads `sessions.json`, which
   the Rust version has not written since it first started here: the Node
   version starts from the sessions of that moment.)
   **The Node version does not read past sessions and drops them at its
   first save** — from the store, and with the next save from `.bak`. This
   copy is the only way to get them back, and merging it with what happened
   under the Node version is manual work.
4. `node src/tray.js autostart on`, then `node src/tray.js start`, in the
   Node version's tree.

To come back to the Rust version, run the switch again (`install
--from-node <tree>`, FR-34): the record of the first switch does not stand in
the way, an older version in the install is brought up on the way, and the
Rust version restores the sessions the Node version saved last. (Step 1 above
has to be done: with the entry still registered the installer says so and
changes nothing.) What holds the port is stopped only where the system says
that it is a `node` program — on Windows, all that listens on that port
number, since the Node version's `stop` ends all of it.

### By hand

Use a terminal outside bt for these steps too.

The same steps in the same order, should the installer not be usable: check
`node src/tray.js status`; create `<install>\slots\a\`, put the product
there as `browser-terminal.exe`, put `bt.exe` and `btw.exe` (built from
`launcher/`) into `<install>`, and write the two lines `a` and an empty line
(LF endings) to `<install>\selection`; run `…\slots\a\browser-terminal.exe
--switch-probe <a file outside the config directory>` and read the file;
wait until `sessions.json` has rested for 5 s, copy it and `.bak` away,
`node src/tray.js stop`, and see that nothing answers on the port; start
`<install>\btw.exe` and open the page; `node src/tray.js autostart off`,
check that neither the task `browser-terminal` nor the `Run` value is left,
then `…\slots\a\browser-terminal.exe autostart on`.

### Tests

- Unit tests next to each module of `src/installer/`: the placement, the
  record and what follows from it (every state: the next step, never both
  registrations, a run from any point ends in the same state), the Node
  version's `status`, the rest of the store, the copy, the registrations
  (a registry key of the test's own), the look.
- `tests/installer_e2e.rs`: the placement with the real launcher and the
  real probe.
- `tests/switch_e2e.rs` (Windows, macOS; needs `node` on the PATH): the installer
  as a process, against a stand-in for the Node version
  (`tests/node-stub`: the same commands and lines, a server holding the
  port, the `Run`-value registration; run by the real `node`). Each test
  has its own config directory (`APPDATA`; macOS: `HOME`), install
  directory, registry key (macOS: directory of agents) and task name. At
  its end a test ends every process that runs from its own directory and
  fails if one is left; what a run that was cut off left behind is ended
  at the start of the next one (Issue #244).
  macOS adds: a server the Node version's `stop` misses is ended and the
  older agent set aside; something else on the port is never ended.

| Check | |
|---|---|
| A first install places, registers and serves; again: nothing changes. Refused where the Node version is registered or serving | BT-001, BT-005 FR-8 |
| The switch: the Rust version serves the Node version's sessions under their ids, the registration is the entry's alone, the Node tree is byte for byte, the store's copy is outside the config directory | FR-9, AC-7, AC-11, AC-14 |
| The serving Node process launches the installer, with and without a pid in its response. The installer refuses, even with `--yes`. Running outside the session shows the disconnection and recovery notice and completes the switch. | AC-21, AC-22 |
| The look changes nothing in the config directory while the Node version serves; a store that cannot be read stops the switch untouched | AC-4 |
| A failure at each of steps 2 – 5 (six points): the Node version answers again, registered as it was; stopped at the beginning: not started; step 1: nothing changed | FR-11, AC-5 |
| The installer killed after each step (nine points) and run again completes; between the halves of step 6 nothing is registered; machine down there: Rust is started, then registered | FR-12, AC-6, AC-13 |
| Without consent the Node version is not stopped; one that does not give up the port, and an `autostart off` that leaves a registration, are found by looking | FR-10, FR-9 step 6 |

### Debug builds only

`BT_DEBUG_SWITCH_FAIL_AT=<point>`, `BT_DEBUG_SWITCH_DIE_AT=<point>` (fail or
end the installer there), `BT_DEBUG_SWITCH_QUIET_MS` (the rest the store
needs), `BT_DEBUG_NODE_TASK` (the task name looked for). The build takes
`BT_LAUNCHERS_DIR` (entries built elsewhere; skips building them).

### Open points (for the owner)

- **Not checked against the real Node version** (the tag `node-final`), and
  not on a real machine: the stand-in follows its source. In particular the
  scheduled-task form of its registration is only looked for, never
  created by a test.
- **The first trust** (RELEASE-DESIGN §6.3.1): the script that checks a
  download against keys from another channel does not exist yet. Until it
  does, the binary is checked by hand against `SHA256SUMS`.
- On Windows the Node version is stopped without a final save; what
  changes between its last save and the stop is lost (FR-10, NFR-2).
- Between the two halves of step 6 nothing is registered (FR-12).
- The embedded entries are not covered by the release workflow's check of
  imported DLLs (the product is).
- Linux: `install` places an install there too; start at login and the
  switch are for Windows and macOS only so far.

## Development-only flags

- `--dev-trim-scrollback <cap>` — trim stdin to stdout and exit.
- `BT_DEBUG_SWAP_DIE_AT=<entry>:<stage>` (debug builds only) — end
  `--replace-launcher` at that stage (tests).

(`--dev-restore-from` of slice 1 is gone: restoring is what a normal start
does, from the store in the config directory.)

## CI

`.github/workflows/ci.yml` holds every check. `release.yml` calls it once
for each release candidate, which is published only when all of it passed.
A pull request runs the part that is needed to judge it:

| | pull request | release candidate |
|---|---|---|
| unit tests of the page's terminal emulator (`node tests/term-core.test.js`) | yes | yes |
| Linux: `cargo build`, `cargo test`, the conformance harness (`node run.js`, with the `posix` suite) | yes | yes |
| Linux: a type check of the Windows and macOS code, tests included | yes | yes |
| Windows and macOS: the tests of the holder (`--features supervisor-lab`) | where the change can affect them | yes |
| Windows: the build that those tests made imports what Windows provides, and nothing else beside the C runtime (`.github/windows-imports.ps1`; the release asks the same of the product) | where the change can affect them | yes |
| Windows and macOS: `cargo build`, `cargo test`, the conformance harness; on Windows the self-update checks that drive a browser (`cargo test --test update_e2e -- --ignored`) | with the label `all-systems` | yes |

- `.github/ci-scope.sh` decides from the names of the changed files what a
  change can affect. A change of documents only (`docs/`, `specs/`, `*.md`)
  runs none of these, and makes no release candidate.
- A pull request whose base is not `develop` leaves nothing out: its checks
  stay when the base becomes `develop`.
- The label `all-systems` is for a change whose behaviour on Windows or macOS
  has to be seen before the merge (the tray, the installer, the POSIX PTY on
  macOS). It counts from the next push.
- A merge that breaks something on Windows or macOS only shows in the
  Release run of `develop`: no release candidate comes out until it is
  mended, so that goes first. Whoever merges looks at that run.
- The required checks of `develop` are `page (terminal emulator unit tests)`
  and `rust (ubuntu-latest | windows-latest | macos-latest)`. One that is not
  needed is reported as skipped, which counts as passed.
- Only a run for `develop` writes the build cache; pull requests read it.
- The experiments of `spikes/291` (all of `comparison::` but
  `product_holder_`, and `supervisor::spool`) are not part of CI: what they
  compared is decided. They still have to compile. Run them by hand as
  `spikes/291/README.md` says.

The compiler is the one `rust-toolchain.toml` names.

## Releases (RELEASE-DESIGN §2 – §5)

`.github/workflows/release.yml` publishes:

- on every push to `develop`, a release candidate `vX.Y.Z-rc.N` (a
  prerelease). `X.Y.Z` is `Cargo.toml`'s version, N one more than the
  highest RC tag of that version. Once `vX.Y.Z` is tagged, `develop` makes
  no more RCs of that version, and none where only documents changed since
  the last one;
- on a pushed tag `vX.Y.Z` (it must be `Cargo.toml`'s version), the release
  itself, marked latest.

The manual **Version Release** workflow bumps the current version on
`develop` as selected, waits for its RC, then tags that commit. After the
stable release is public it pushes one more commit to `develop`, increasing
the patch component in both Cargo files to start the next RC cycle.
For example, releasing 0.6.0 starts RCs for 0.6.1.
Nothing is merged into `develop` until it is through: a merge would replace
a waiting run of its RC.

A release holds the product for each target as a bare binary
(`browser-terminal-<version>-<target>[.exe]`; Windows x86_64, macOS arm64
and x86_64, Linux x86_64 gnu), one manifest listing them all
(`browser-terminal-<version>.manifest.json`), its detached signature
(`.sig`), `SHA256SUMS` (the products and the manifest, in the form
`sha256sum -c` reads) and `SHA256SUMS.sig`.

The version is given to the build, not written into `Cargo.toml`:
`BT_RELEASE_VERSION=0.5.0-rc.3` (it must be `Cargo.toml`'s version or an RC
of it — `build.rs` stops otherwise) and `BT_BUILD_COMMIT`. The product says
both: `browser-terminal --version` prints
`browser-terminal <version> (<commit>, <target>)` and starts nothing.

The jobs:

1. **plan** — the version of the run.
2. **verify** — every check of `ci.yml` on Windows, Linux and macOS. Nothing
   is signed or published unless it passed. A tag on the commit of a
   published RC is not checked again: that commit has passed.
   **build**, beside it, per target, without any secret — the release
   build (Windows: C runtime linked in, and the imports checked against
   `.github/windows-system-dlls.txt`), and `--version` compared with the
   run's version and commit. In a pull request that changes the pipeline the
   Linux row also rehearses manifest, signature and check with a key made
   on the spot and thrown away.
3. **sign**, in the `release` environment — compares the products with the
   SHA-256 that each build job gave, writes the manifest, signs it
   and `SHA256SUMS` with the secret `BT_RELEASE_SIGNING_KEY`, and checks
   the result with the keys built into the product (`EMBEDDED_KEYS` in
   `src/update/build.rs`): what passes is what an installed product
   accepts. Without the secret an RC run ends here with a warning and
   publishes nothing; a tag run fails.
4. **publish** — a draft release with exactly those files, fetched back and
   checked again, then made public.

`bt-release` (`src/bin/bt-release.rs`, over `src/update/publish.rs`) is the
tool of steps 2 – 4; it is not shipped. Its checks are the updater's own
(`manifest::verify_signature`, `manifest::parse`).

```
bt-release keygen <private-key-file>      a new key; prints the public key
bt-release public-key                     of the key in BT_RELEASE_SIGNING_KEY
bt-release embedded-keys                  the keys this build trusts
bt-release manifest <dir> <version> <commit>
bt-release sign <dir> <version>           key in BT_RELEASE_SIGNING_KEY
bt-release verify <dir> <version> [--commit <c>] [--key <hex>]...
```

**The keys** (two: BT-002 FR-9). The private key is 32 random bytes in
base64; it is never an argument and never printed. Both public keys are in
`EMBEDDED_KEYS`:

| | key id | private half |
|---|---|---|
| release key | `bdbc6b17610c1919` | the secret `BT_RELEASE_SIGNING_KEY` of the `release` environment; the workflow signs with it |
| spare key | `e7c5caf8469fba03` | kept offline by the owner; signs only when the release key is lost or leaked |

To replace a key: `cargo run --bin bt-release -- keygen <file outside the
repository>`, put the file's one line into the secret (release key) or
keep it offline (spare), and put the printed public key into
`EMBEDDED_KEYS`. Installed products trust the keys they were built with,
so a change of keys goes out in a release signed by a key they already
trust (RELEASE-DESIGN §5.4). `bt-release public-key` (with the private key
in `BT_RELEASE_SIGNING_KEY`) and `bt-release embedded-keys` print the keys
to compare.

## Not in this slice

The two-sided launch record (BT-001
rules A–C) and the relay, trimming `launcher.log`, installing and the switch
from the Node version on macOS and Linux (Windows: see "Installing"), and the
script that checks a download before its first run (RELEASE-DESIGN §6.3.1).

Not in 0.5.0 by decision: the idle timeout (see above).

Waiting for a check on a real machine by the owner (BT-009 FR-7, AC-4): the
scroll rendering of a full-screen TUI (Codex). The procedure is
`MANUAL-CHECK-TUI.md`.
