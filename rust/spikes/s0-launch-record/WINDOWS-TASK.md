# Task for Claude Code (Windows): extend the S0 spike with the Windows fields

You are working in the browser-terminal repository, in
`rust/spikes/s0-launch-record/` on branch `feature/rust-phase05-spikes`.
Read `README.md` and `src/main.rs` first, and the design summary in
`specs/BT-001-launcher-and-startup.md` (FR-12) and
`specs/BT-008-conformance-and-verification.md` (FR-3) if present.

## Background

S0 proves rule B: a process launch leaves a record from BOTH sides (spawner
intent + result, spawned self-record), with process identity = PID + process
creation time. On Linux this is proven. The Windows run (2026-12-04) showed
the gap: `starttime=?` on both sides and `ppid=0` in the child record,
because `start_time()` reads `/proc` and the parent PID is not collected on
Windows.

## What to implement (Windows only, `#[cfg(windows)]`-gated)

Extend the records so that on Windows they carry the same identity quality
as on Linux:

1. **Process creation time** for an arbitrary PID (spawner side) and for the
   current process (child side): `OpenProcess` + `GetProcessTimes`
   (creation FILETIME as a u64). The spawner's result line and the child's
   self line must report the SAME value for the child process.
2. **Real parent PID** in the child's self-record (e.g. Toolhelp32 snapshot:
   `CreateToolhelp32Snapshot` / `Process32FirstW` / `Process32NextW`).
   It must equal the spawner's own PID.
3. **Job membership**: `IsProcessInJob` for the current process; record
   `in_job=true/false`. If you can also read the Job's limit flags cheaply,
   record them; if not, leave a note in the README (do not fake values).
4. **Console presence**: record whether the process has a console
   (e.g. `GetConsoleWindow` non-null), as `console=true/false`.

## Constraints

- **No external crates.** The frozen launcher lives under a std-only
  constraint; direct `extern "system"` FFI declarations to kernel32 are
  allowed and expected. Do not add dependencies to `Cargo.toml`.
- Do not break the Linux build or behavior: gate everything by cfg, and keep
  the record format (`key=value`, same keys) unchanged. On Windows the keys
  `starttime` and `ppid` simply gain real values; the new keys (`in_job`,
  `console`) may appear on Windows records.
- Keep the spike small and readable (the spike budget is ~300 lines total;
  a modest excess for the FFI declarations is acceptable if the README
  notes it).
- If a Win32 call cannot be made to work, record what failed and why in the
  README's Windows section instead of emitting placeholder values.

## Verification (do all of it, on this machine)

1. `cargo build --release` succeeds.
2. Run both cases into a fresh dir `run-win2`:
   `cargo run --release -- spawn .\run-win2` and
   `cargo run --release -- spawn-missing .\run-win2`, then show
   `run-win2\launch-record.log`.
3. Check from the log: spawner result PID == child self PID; spawner result
   starttime == child self starttime (a real number, not `?`); child ppid ==
   the spawner's PID; the failure case still records intent + result(error)
   with no child line.
4. Update the README: move the Windows items from "Still to prove" to a
   dated Windows result note, including the values the run actually showed.

## Finish

Commit on `feature/rust-phase05-spikes` with a message like
`spike(s0): Windows launch records (creation time, ppid, job, console)`
and push. Report: what you implemented, the verification log contents, the
commit hash, and anything that did not work.
