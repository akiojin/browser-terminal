# S0: launch-record component (Phase 0.5 spike)

Throwaway spike for the bt Rust rewrite (DESIGN.md §10.1, S0). It proves the
piece every later spike depends on: **a process launch leaves a record from
both sides** (§4.2 rule B), so a launch that disappears is never silent again
(the #68 / #49 failure mode).

- The spawner writes an *intent* line before spawning (execution id, target)
  and a *result* line after (child PID + process start time, or the OS error).
- The spawned process writes a *self* line as its first action (own PID,
  parent PID, its own start time, exe path).
- Process identity is PID + start time (Linux: `/proc/<pid>/stat` field 22),
  never PID alone.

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

## Still to prove on the real machines

- Windows: process creation time via `GetProcessTimes`, Job membership and
  its limit flags, console presence (feeds S1/S2).
- macOS: creation time via `proc_pidinfo` / `sysctl`, launchd context
  (feeds S2/S6).
