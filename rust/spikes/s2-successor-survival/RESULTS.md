# S2 spike results — successor survival

- Machine: CCS-WIN-125, Windows 11 Pro 10.0.26300, PowerShell 7.6.9, rustc 1.99.1
- Date: 2026-12-04, run id `r2` (18 cells, 6.5 min, sequential)
- Evidence: `run/results.jsonl`, `run/harness.log`, `run/probe.log`,
  `run/pred.log`, `run/relay.log`, `run/successor-self.log`,
  `run/successor-heartbeat.log`, `run/state/`

## Read this first: the `injob` context was NOT inside a Job

Every process in every cell recorded `in_job=false job_limit_flags=-`,
including all `injob` cells. The harness shell is a descendant of the bt
server (ancestor chain: harness pwsh <- cmd <- claude.exe <- pwsh <-
`node.exe ... tray.js`, pid 31760, which owns port 17337), so the cells did
run inside a bt PTY session — but that session is not in a Job Object today.
Spike S0 measured `in_job=true`, flags `0x2000` in a bt session; that
condition did not reproduce in this session.

Consequences:

- The Issue #68 mechanism (JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE) was **not
  exercised** by this run. The `injob` rows below are really "inside the bt
  process tree, no Job".
- `breakaway` succeeded in all 6 cells only because there was no Job to
  break away from (the flag is ignored outside a Job). Whether it is
  permitted (or fails with ERROR_ACCESS_DENIED) inside the bt Job is still
  unknown.
- This spike does not yet prove BT-008 FR-5 / BT-002 NFR-2 for the
  Job-bearing context. What it does prove is the tree-kill behaviour below.

## Verdict table (run r2)

PASS = 15/15 probes answered by the recorded successor pid, and no heartbeat
gap over 4 s (including the tail up to the last probe).

| context | method | death | verdict | answered | heartbeat |
|---|---|---|---|---|---|
| injob | direct | exit | PASS | 15/15 | advancing, max gap 2.0 s |
| injob | direct | kill | PASS | 15/15 | advancing, max gap 2.0 s |
| injob | direct | treekill | **FAIL** | 0/15 | stopped at death (0 beats after) |
| injob | relay | exit | PASS | 15/15 | advancing, max gap 2.0 s |
| injob | relay | kill | PASS | 15/15 | advancing, max gap 2.0 s |
| injob | relay | treekill | PASS | 15/15 | advancing, max gap 2.0 s |
| injob | breakaway | exit | PASS | 15/15 | advancing, max gap 2.0 s |
| injob | breakaway | kill | PASS | 15/15 | advancing, max gap 2.0 s |
| injob | breakaway | treekill | **FAIL** | 0/15 | stopped at death (0 beats after) |
| detached | direct | exit | PASS | 15/15 | advancing, max gap 2.0 s |
| detached | direct | kill | PASS | 15/15 | advancing, max gap 2.0 s |
| detached | direct | treekill | **FAIL** | 0/15 | stopped at death (0 beats after) |
| detached | relay | exit | PASS | 15/15 | advancing, max gap 2.0 s |
| detached | relay | kill | PASS | 15/15 | advancing, max gap 2.0 s |
| detached | relay | treekill | PASS | 15/15 | advancing, max gap 2.0 s |
| detached | breakaway | exit | PASS | 15/15 | advancing, max gap 2.0 s |
| detached | breakaway | kill | PASS | 15/15 | advancing, max gap 2.0 s |
| detached | breakaway | treekill | **FAIL** | 0/15 | stopped at death (0 beats after) |

14 PASS / 4 FAIL. All 18 spawns succeeded (no OS error in any cell,
including all `breakaway` spawns).

## The failed cells and their mechanism

All four failures are `treekill` with the successor as a **direct child** of
pred (`direct` and `breakaway`). Mechanism: `taskkill /T` walks the
parent-pid tree, and the successor was in it. The taskkill output names the
successor pid as a killed child, e.g. `run/state/r2.injob-direct-treekill.taskkill.txt`:

```
SUCCESS: The process with PID 11804 (child process of PID 3744) has been terminated.
SUCCESS: The process with PID 3744 (child process of PID 5596) has been terminated.
```

(11804 = successor, 3744 = pred.) In the `relay` treekill cells the relay had
already exited, so the successor's parent pid pointed at a dead process and
the tree walk never reached it:
`run/state/r2.injob-relay-treekill.taskkill.txt` lists only the pred pid.
`pred_children_before_death` in `results.jsonl` shows the same thing: the
successor is listed as pred's child for `direct`/`breakaway` and is absent
for `relay`.

CREATE_BREAKAWAY_FROM_JOB does nothing against a tree kill: it leaves the
parent pid link intact.

## Which recipe survived every death

| context | direct | relay | breakaway |
|---|---|---|---|
| injob (bt tree, no Job) | fails treekill | **survives all 3** | fails treekill |
| detached (WMI) | fails treekill | **survives all 3** | fails treekill |

Only the one-hop relay survived every death in both contexts. This supports
adopting rule C (BT-001 FR-13) on the tree-kill ground alone. It is not yet
evidence that the relay escapes a KILL_ON_JOB_CLOSE Job: a relay's child
inherits the Job unless it breaks away, and that case was not present.

## Successor self-records (`run/successor-self.log`)

`injob` cells:

```
cell=r2.injob-direct-exit pid=20640 ppid=12788 creation=134408557260015030 in_job=false job_limit_flags=-
cell=r2.injob-direct-kill pid=16904 ppid=4664 creation=134408557468631307 in_job=false job_limit_flags=-
cell=r2.injob-direct-treekill pid=11804 ppid=3744 creation=134408557676745962 in_job=false job_limit_flags=-
cell=r2.injob-relay-exit pid=3156 ppid=32748 creation=134408557896269469 in_job=false job_limit_flags=-
cell=r2.injob-relay-kill pid=18372 ppid=5288 creation=134408558104051953 in_job=false job_limit_flags=-
cell=r2.injob-relay-treekill pid=42312 ppid=48384 creation=134408558312382067 in_job=false job_limit_flags=-
cell=r2.injob-breakaway-exit pid=32484 ppid=48256 creation=134408558523579177 in_job=false job_limit_flags=-
cell=r2.injob-breakaway-kill pid=34212 ppid=42224 creation=134408558732248760 in_job=false job_limit_flags=-
cell=r2.injob-breakaway-treekill pid=28128 ppid=25996 creation=134408558940430741 in_job=false job_limit_flags=-
```

The `detached` cells read the same (`in_job=false job_limit_flags=-`); pred's
parent there is pid 35764 (the WMI provider host) instead of the harness.
pred and relay recorded the same identity fields in `pred.log` / `relay.log`,
all `in_job=false`.

## Run notes

- **Run `r1` is invalid and was not counted.** It stopped after its first
  cell (`r1.injob-direct-exit`, logged FAIL 0/15) because of a harness bug:
  with exactly one heartbeat line, PowerShell unrolled the array to a string,
  the harness read successor pid `0`, so no probe reply could match and the
  successor was not cleaned up. The successor itself was alive and answering
  (`ok pid=14240`; 8 heartbeats after pred's exit). Fix: one `@(...)` in
  `run-matrix.ps1`. The leftover successor 14240 was stopped by its recorded
  pid after checking its exe path, and the full matrix was rerun as `r2`.
  The `r1` lines are left in the logs. No cell of `r2` was rerun.
- The Rust sources and both scripts were left by an earlier one-shot run that
  stopped before building; this run took them over unchanged apart from the
  fix above. No leftover processes or listeners were found at takeover, and
  none remain now.
- Only port 17937 was used; the bt server (17337) and its sessions were not
  touched. Kills were by recorded pid only, plus the scoped `taskkill /T`.
- `detached` pred gets its own conhost (WMI gives it a console); `injob`
  pred shares the harness console.

## Rust size

255 lines total, std only, no external crates: `src/lib.rs` 167,
`src/bin/pred.rs` 46, `src/bin/successor.rs` 30, `src/bin/relay.rs` 12.

## Open after this spike

- Repeat the `injob` rows from a context that really is in the bt Job
  (`in_job=true`, flags `0x2000` as in S0), or find out why this session is
  not in one. Until then the Job half of rule C and the Ready-time Job check
  (BT-008 open items) stay undecided.
- BT-008 FR-5 also lists Run-key login, Explorer and external-terminal
  contexts; this brief covered two contexts only.
- Observation times for the 4-stage check (BT-002 FR-24): the successor
  answered from the first probe 1 s after every survivable death and the
  heartbeat never slipped past 2.0 s, so nothing here argues for long
  windows; no number was derived.
