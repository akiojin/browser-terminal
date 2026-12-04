# S2 spike — successor survival (task for the on-machine Claude Code)

You are working on CCS-WIN-125 (Windows) in this repository checkout, in the
directory `rust/spikes/s2-successor-survival/`. This is a throwaway
verification spike for browser-terminal's Rust rewrite (v0.5.0). Read this
whole file before starting; carry it out exactly, then commit and push.

## Background

When bt updates itself, a worker starts the new server (the "successor") and
then dies. On this machine the old Node worker's successor kept dying with
it (Issue #68; root mechanism: the successor lands in a Windows Job Object
with JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE — spike S0 measured `in_job=true`,
flags `0x2000` inside a bt session). The Rust design (specs BT-001/BT-002)
therefore says: successors are never direct children — a short-lived relay
hop spawns the real host — but the exact spawn recipe per launch context is
what this spike must prove. Design sources: `specs/BT-008-conformance-and-verification.md`
(spike S2) and `specs/BT-002-self-update.md` in the repo root.

## Build (std-only Rust, no external crates; total ≤ ~300 lines)

One crate, three tiny binaries:

- `successor.exe`: binds TCP 127.0.0.1:17937, answers any connection with
  one line `ok pid=<pid>` and closes. Every 2 s it appends a heartbeat line
  to `successor-heartbeat.log` next to its exe. At startup it appends a
  self-record to `successor-self.log`: pid, parent pid, creation FILETIME,
  `in_job` and `job_limit_flags` (Win32 FFI like spike S0:
  GetProcessTimes / IsProcessInJob / QueryInformationJobObject).
- `relay.exe`: spawns `successor.exe` from its own directory, appends what
  it did (child pid or OS error) to `relay.log`, and exits immediately.
- `pred.exe` (the predecessor): takes a method argument and spawns the
  successor chain, appends its plan and the spawn result to `pred.log`,
  then waits until killed (or until it is told to exit — see the matrix):
  - `direct`: spawn `successor.exe` directly.
  - `relay`: spawn `relay.exe` (which spawns the successor and exits).
  - `breakaway`: spawn `successor.exe` with the CREATE_BREAKAWAY_FROM_JOB
    creation flag (0x01000000, via CommandExt::creation_flags); record
    whether the spawn succeeded or failed and the OS error if it failed.

## The matrix (run every cell; record every result)

Contexts (who starts `pred.exe`):

- `injob`: started from the harness PowerShell session (this bt session is
  itself inside the bt server's job tree — that is the point).
- `detached`: started via WMI `Win32_Process Create` (a small helper .ps1
  that starts pred, records its pid in a state file, and exits), which
  lands outside the bt server's process tree.

Methods: `direct`, `relay`, `breakaway` (as above).

Predecessor death (applied ~5 s after the successor's first heartbeat):

- `exit`: pred is told to exit normally (have pred exit on its own after a
  fixed 5 s in this mode — simplest: an `exit` argument variant).
- `kill`: `Stop-Process -Id <pred pid> -Force`.
- `treekill`: `taskkill /PID <pred pid> /T /F`.

That is 2 × 3 × 3 = 18 cells. For each cell, after the death event, probe
the successor's port once per second for 15 s (a small PowerShell or Rust
probe; a TCP connect + read of the `ok` line) and record: answered count /
15, and whether the successor's heartbeat kept advancing. Clean up each
cell's successor by exact pid before the next cell.

**PASS for a cell** = the successor answers all 15 probes and its heartbeat
never gaps by more than 4 s. Anything else is a FAIL with the evidence
kept — failed cells are the valuable output of this spike; do not retry a
failed cell into passing, and do not change the design mid-spike.

## Rules

- Work only inside this spike directory. Kill processes ONLY by the exact
  pids your state files recorded (the one exception is the `treekill`
  cell's `taskkill /T`, which is scoped to the pred pid you started).
- Never touch the real bt server (port 17337), its sessions, or any pid you
  did not start. The spike uses port 17937 only.
- Scripts must be ASCII-only (paths via `$env:USERPROFILE` or relative).
- Run cells sequentially; keep the whole run under ~30 minutes by using the
  timings above (shorten the post-death probe to 15 s as specified).

## Finish

Write `RESULTS.md`: the 18-cell table (context × method × death → verdict,
answered count, heartbeat note), the successor self-record excerpts for at
least the `injob` cells (in_job / flags), which spawn recipe(s) survived
every death in each context, and the total Rust line count. Then
`git add` this spike directory, commit (`spike(s2): successor survival results`),
`git push`, and print the verdict table.
