# S0: launch-record component (Phase 0.5 spike)

Throwaway spike for the bt Rust rewrite (DESIGN.md §10.1, S0). It proves the
piece every later spike depends on: **a process launch leaves a record from
both sides** (§4.2 rule B), so a launch that disappears is never silent again
(the #68 / #49 failure mode).

- The spawner writes an *intent* line before spawning (execution id, target)
  and a *result* line after (child PID + process start time, or the OS error).
- The spawned process writes a *self* line as its first action (own PID,
  parent PID, its own start time, exe path).
- Process identity is PID + start time (Linux: `/proc/<pid>/stat` field 22;
  Windows: creation FILETIME from `GetProcessTimes`), never PID alone.

Std-only, single file, no external crates — the same constraint the frozen
launcher will live under.

## Run

```
cargo run -- spawn <logdir>          # success case
cargo run -- spawn-missing <logdir>  # failure case: target does not exist
cat <logdir>/launch-record.log
```

## Pass criteria (Linux, verified 2026-12-04 on this VM)

Success case: three lines share one execution id; the child's self-reported
PID and start time equal the spawner's result line.

Failure case: the spawner still writes intent + result (with the OS error);
no child line exists. The record alone shows where the launch died.

## Windows (verified 2026-12-04, Windows 11 Pro 10.0.26300, `run-win2`)

All Windows code is `#[cfg(windows)]`-gated direct kernel32 FFI in the `win`
module of `src/main.rs`; no crates. The record keys are unchanged; the child's
self line gains `in_job`, `job_limit_flags` (only when in a Job) and `console`.

| Field | Source |
| --- | --- |
| `starttime` | `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` + `GetProcessTimes`; raw creation FILETIME as u64 (100 ns ticks since 1601) |
| `ppid` | `CreateToolhelp32Snapshot` / `Process32FirstW` / `Process32NextW` |
| `in_job` | `IsProcessInJob(current, NULL)` |
| `job_limit_flags` | `QueryInformationJobObject(NULL, JobObjectExtendedLimitInformation)`, `LimitFlags` in hex |
| `console` | `GetConsoleWindow()` non-null |

Observed (`run-win2/launch-record.log`, success case then failure case):

```
side=spawner phase=intent exec=1188-1796373300062 ... target=...\s0-launch-record.exe
side=spawner phase=result exec=1188-1796373300062 ... pid=17612 starttime=134408469000640401 status=spawned
side=child phase=self exec=1188-1796373300062 ... pid=17612 ppid=1188 starttime=134408469000640401 in_job=true job_limit_flags=0x2000 console=false exe=...\s0-launch-record.exe
side=spawner phase=intent exec=40036-1796373300201 ... target=/nonexistent/bt-spike-target
side=spawner phase=result exec=40036-1796373300201 ... status=error error=3
```

- Spawner result PID == child self PID (17612); both sides report the same
  creation time (134408469000640401).
- Child `ppid` (1188) == the spawner's PID (the exec id prefix).
- Failure case: intent + result (`error=3`, ERROR_PATH_NOT_FOUND), no child line.

Notes and limits:

- This run was launched from an agent harness, not an interactive terminal:
  `in_job=true` with `0x2000` (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) and
  `console=false` describe that environment. A run from a plain terminal is
  expected to differ; it has not been recorded here.
- `job_limit_flags` is for the process's immediate Job only. With nested Jobs
  the outer Jobs' flags are not visible through this call.
- `console` is "has a console window handle". Under ConPTY the handle is a
  pseudo-window, so this does not distinguish a visible console from a hidden
  one.
- A failed Win32 call yields `starttime=?` / `ppid=0` or omits `in_job` /
  `job_limit_flags`; nothing is faked. No call failed in this run.
- The spawner opens the child by PID while still holding the `Child` handle,
  so the PID cannot be reused before the creation time is read.
- `src/main.rs` is 288 lines (was 138); the growth is the FFI declarations
  and structs, within the ~300-line spike budget.
- The non-Windows path was only type-checked from this machine
  (`cargo check --target aarch64-apple-darwin`); the Linux run was not
  repeated after this change.

## Still to prove on the real machines

- Windows: the same record from an interactive terminal and under the real
  launcher's Job (feeds S1/S2).
- macOS: creation time via `proc_pidinfo` / `sysctl`, launchd context
  (feeds S2/S6).
