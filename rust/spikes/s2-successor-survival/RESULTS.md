# S2 spike results — successor survival

- Machine: CCS-WIN-125, Windows 11 Pro 10.0.26300, PowerShell 7.6.9, rustc 1.99.1
- Date: 2026-12-04, run id `r2` (18 cells, 6.5 min, sequential)
- Evidence: `run/results.jsonl`, `run/harness.log`, `run/probe.log`,
  `run/pred.log`, `run/relay.log`, `run/successor-self.log`,
  `run/successor-heartbeat.log`, `run/state/`

> **Update:** the Job gap described below was closed deterministically by run
> `r3` (harness-owned Job, 0x2000). See "Run r3" at the end of this file.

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

- ~~Repeat the `injob` rows from a context that really is in the bt Job.~~
  Done as run `r3` below, with a Job the harness creates itself instead of
  chasing the session's Job (whose presence varies from run to run).
- BT-008 FR-5 also lists Run-key login, Explorer and external-terminal
  contexts; this brief covered two contexts only.
- Observation times for the 4-stage check (BT-002 FR-24): the successor
  answered from the first probe 1 s after every survivable death and the
  heartbeat never slipped past 2.0 s, so nothing here argues for long
  windows; no number was derived.

---

# Run r3 — pred inside a harness-owned KILL_ON_JOB_CLOSE Job

- Date: 2026-12-04, run id `r3` (6 cells, 2.3 min, sequential), same machine.
- Harness: `run-matrix-r3.ps1` (318 lines, ASCII, Win32 via `Add-Type`). No
  Rust change; same three binaries as r2 (255 lines).
- Why: whether a bt session sits in a Job varies between runs on this machine
  (S0: `in_job=true 0x2000`; r2: `in_job=false`). r3 removes the environment
  from the question.

## Context `ownjob`

Per cell the harness:

1. `CreateJobObject` (unnamed, handle not inheritable), then
   `SetInformationJobObject` with limit flags exactly `0x2000`
   (JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE; no BREAKAWAY_OK), read back with
   `QueryInformationJobObject`.
2. `CreateProcess(pred.exe, CREATE_SUSPENDED, bInheritHandles=FALSE)`,
   `AssignProcessToJobObject`, `IsProcessInJob(pred, job)`, `ResumeThread`.
   pred cannot spawn anything before it is in the Job.
3. **Precondition:** pred's own record in `pred.log` must read
   `in_job=true job_limit_flags=0x2000`. Otherwise the cell is recorded as
   `INVALID` and no death is applied.

Deaths (~5 s after the first heartbeat, pred in `wait` mode):

- `jobclose`: the harness calls `CloseHandle` on the only Job handle. This is
  the Issue #68 event: the Job's owner goes away.
- `treekill`: `taskkill /PID <pred> /T /F`; the Job handle stays open through
  the 15 probes.

## Precondition check

All 6 cells valid, none `INVALID`. In every cell: Job flags read back
`0x2000`, harness-side `IsProcessInJob` = true, and pred's self-record
`in_job=true job_limit_flags=0x2000`. Relay and successor recorded the same
wherever they started — the Job is inherited down the chain:

```
successor  cell=r3.ownjob-direct-jobclose  pid=25264 ppid=47696 in_job=true job_limit_flags=0x2000
successor  cell=r3.ownjob-direct-treekill  pid=11356 ppid=39816 in_job=true job_limit_flags=0x2000
relay      cell=r3.ownjob-relay-jobclose   pid=30044 ppid=23152 in_job=true job_limit_flags=0x2000 status=spawned child_pid=43712
successor  cell=r3.ownjob-relay-jobclose   pid=43712 ppid=30044 in_job=true job_limit_flags=0x2000
relay      cell=r3.ownjob-relay-treekill   pid=48332 ppid=40740 in_job=true job_limit_flags=0x2000 status=spawned child_pid=38276
successor  cell=r3.ownjob-relay-treekill   pid=38276 ppid=48332 in_job=true job_limit_flags=0x2000
```

## Verdict table (run r3)

| context | method | death | valid | verdict | answered | heartbeat | evidence |
|---|---|---|---|---|---|---|---|
| ownjob | direct | jobclose | yes | **FAIL** | 0/15 | stopped at death (0 beats after) | successor in Job, killed with it |
| ownjob | direct | treekill | yes | **FAIL** | 0/15 | stopped at death (0 beats after) | taskkill lists successor 11356 as child |
| ownjob | relay | jobclose | yes | **FAIL** | 0/15 | stopped at death (0 beats after) | relay and successor both `in_job=true` |
| ownjob | relay | treekill | yes | PASS | 15/15 | advancing, max gap 2.0 s | taskkill lists only pred 40740 |
| ownjob | breakaway | jobclose | yes | **FAIL** | 0/15 | no successor ever started | spawn `os_error=5 PermissionDenied` |
| ownjob | breakaway | treekill | yes | **FAIL** | 0/15 | no successor ever started | spawn `os_error=5 PermissionDenied` |

1 PASS / 5 FAIL. No cell was rerun.

## What r3 establishes

- **Job close kills everything, whatever the spawn recipe.** No method
  survives `jobclose`. In all three `jobclose` cells pred was alive before
  the close and gone after it, with no kill sent to it.
- **The relay hop does not leave a Job.** Relay and successor both inherit
  membership. The relay's value is limited to what r2 already showed: it cuts
  the parent-pid link, so it survives a tree kill (and only that).
- **CREATE_BREAKAWAY_FROM_JOB is refused** (ERROR_ACCESS_DENIED, 5) in a Job
  whose flags are `0x2000`, i.e. without JOB_OBJECT_LIMIT_BREAKAWAY_OK
  (0x800). The spawn fails outright, so in this context `breakaway` is worse
  than `direct`: there is no successor at all. r2's six `breakaway` passes
  were an artefact of having no Job.
- Combined with r2:

  | surrounding context | direct | relay | breakaway |
  |---|---|---|---|
  | no Job (r2, both contexts) | dies on treekill | survives all | dies on treekill |
  | Job `0x2000` (r3) | dies on jobclose and treekill | dies on jobclose | cannot spawn |

  No single recipe survives every death in every context. The same binary
  and the same spawn call give opposite outcomes depending on a Job the
  product neither created nor can see without asking.

## Design consequence

**The product must not rely on whether a surrounding Job exists. It has to
create and own its Job itself.**

- The ambient state is not a constant: on this one machine a bt session was
  in a `0x2000` Job in S0 and in no Job in r2. A design that works "because
  we are (or are not) in a Job" is correct only by accident.
- Process lifetime therefore has to hang off a Job handle the product holds
  on purpose: created by the host, with flags it chose, assigned explicitly
  (rule A: one place for flags, handle inheritance, Job membership and the
  record). What must die with the host goes in that Job; the successor's
  membership is a decision the predecessor makes, not something inherited by
  default. If breakaway is part of the handover recipe, it only works from a
  Job that the product itself created with BREAKAWAY_OK — r3 shows it is
  refused from a Job that lacks it.
- Rule C (relay) stays, but its claim narrows: it defends against tree kill,
  not against Job close. It cannot be the #68 fix on its own.
- Rule B's record (`in_job`, `job_limit_flags`) is what made r2's false
  comfort visible; Ready must report it for the candidate, and a candidate
  that finds itself in a Job it does not own, with KILL_ON_JOB_CLOSE and no
  breakaway, should not be confirmed as a successor.

Limit of this conclusion, not tested here: owning a Job does not by itself
get a process out of an **outer** Job that forbids breakaway — r3 shows none
of the three recipes can do that from inside. If the host can be started
inside such a Job (as S0 observed for a bt session), the start path needs a
launch that does not descend from the Job at all. r2's `detached` context
(WMI `Win32_Process Create`, parent = WMI provider host, `in_job=false`) is
one such path, but it was only run from a no-Job session; "WMI launch from
inside a `0x2000` Job" is the natural next cell.

## r3 run notes

- No leftover processes or listeners after the run. Cleanup was by recorded
  pid, plus the Job handle each cell created itself.
- Only port 17937 was used; the bt server (17337) was not touched.
- Evidence: the `r3.*` lines in `run/results.jsonl` (including
  `job_limit_flags_set`, `harness_isprocessinjob`, `pred_self_job`,
  `relay_self_job`, `successor_self_job`), `run/pred.log`, `run/relay.log`,
  `run/successor-self.log`, `run/probe.log`, `run/harness.log`,
  `run/state/r3.*`.

---

# Run r4 — WMI launch from inside the 0x2000 Job

- Date: 2026-12-04, run id `r4` (2 cells, 45 s), same machine. Harness:
  `run-matrix-r3.ps1 -RunId r4 -Methods wmi` (unchanged; same `ownjob`
  context, same precondition, same two deaths as r3).
- Rust change: `pred` gained a fourth method, `wmi`. pred starts a
  short-lived `powershell.exe` helper (a normal child, so inside the Job),
  which calls `Invoke-CimMethod Win32_Process Create` for `successor.exe`
  and prints the WMI return value and pid; pred logs that and keeps waiting.
  `pred.exe` was rebuilt for this; `successor.exe` / `relay.exe` are the
  r2/r3 binaries. Rust total is now 287 lines (lib 167, pred 78, successor 30,
  relay 12).

## Verdict table (run r4)

| context | method | death | valid | verdict | answered | heartbeat |
|---|---|---|---|---|---|---|
| ownjob | wmi | jobclose | yes | PASS | 15/15 | advancing, max gap 2.0 s |
| ownjob | wmi | treekill | yes | PASS | 15/15 | advancing, max gap 2.0 s |

2 PASS / 0 FAIL. Neither cell was rerun.

## Evidence

Precondition held in both cells (Job flags read back `0x2000`, harness
`IsProcessInJob` = true, pred self-record `in_job=true
job_limit_flags=0x2000`). The successor is outside the Job and outside
pred's tree; its parent is pid 36620 = `WmiPrvSE.exe`:

```
pred       cell=r4.ownjob-wmi-jobclose pid=49852 ppid=27608 in_job=true job_limit_flags=0x2000
pred       cell=r4.ownjob-wmi-jobclose phase=result status=wmi helper_exit=0 wmi_return=0 child_pid=27272
successor  cell=r4.ownjob-wmi-jobclose pid=27272 ppid=36620 in_job=false job_limit_flags=-
pred       cell=r4.ownjob-wmi-treekill pid=34720 ppid=27608 in_job=true job_limit_flags=0x2000
pred       cell=r4.ownjob-wmi-treekill phase=result status=wmi helper_exit=0 wmi_return=0 child_pid=50584
successor  cell=r4.ownjob-wmi-treekill pid=50584 ppid=36620 in_job=false job_limit_flags=-
```

- `jobclose`: pred was alive before `CloseHandle(job)` and gone after it;
  the successor answered all 15 probes and logged 8 heartbeats after the close.
- `treekill`: taskkill lists only pred 34720
  (`run/state/r4.ownjob-wmi-treekill.taskkill.txt`); pred had no children
  left at death time.

## What r4 establishes

A process inside a KILL_ON_JOB_CLOSE Job that forbids breakaway **can** get a
successor out, by not creating it itself: WMI creates it from the provider
host, so it inherits neither the Job nor the parent link. This is the only
recipe measured in this spike that survives both Job close and tree kill.

| surrounding context | direct | relay | breakaway | wmi |
|---|---|---|---|---|
| no Job (r2) | dies on treekill | survives all | dies on treekill | not run as a method (r2 `detached` used WMI to start pred) |
| Job `0x2000` (r3, r4) | dies on both | dies on jobclose | cannot spawn | **survives both** |

For the design consequence above: this closes the stated limit. The host can
be launched clear of an outer Job it does not own, and from there create and
own its own Job as required.

Not covered by r4, so not claimed:

- WMI start cost was about 1 s here (first heartbeat 0.8–2.0 s after pred
  start, including Windows PowerShell startup). A product would call WMI/COM
  directly; that path was not built.
- The WMI-created successor gets its own console (conhost), is started by a
  service host with that host's environment rather than the caller's, and
  needs the WMI service to be running and permitted. None of these were
  examined (window visibility, environment, AV reaction, hardened machines).
- `wmi` with pred exiting normally or killed by `Stop-Process` was not run
  (only the two r3 deaths were requested); with the successor outside both
  the Job and the tree there is no known mechanism left, but it is unmeasured.
- The Job here is the harness's own with flags exactly `0x2000`. Other Job
  restrictions (e.g. UI limits, silo/container Jobs) were not tested.
