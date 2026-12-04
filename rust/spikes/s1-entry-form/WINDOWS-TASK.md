# S1 spike — Windows entry form (task for the on-machine Claude Code)

You are working on CCS-WIN-125 (Windows) in this repository checkout, in the
directory `rust/spikes/s1-entry-form/`. This is a throwaway verification spike
for browser-terminal's Rust rewrite (v0.5.0). Read this whole file before
starting; carry it out exactly, then commit and push.

## Background (one paragraph)

The Rust product ships with two fixed Windows entry binaries: `bt.exe`
(console subsystem — waits, relays stdio and the exit code) and `btw.exe`
(GUI subsystem — spawns the product and exits immediately, no console
window). The Run key autostart points at `btw.exe`. S1 proves this entry
form works on this machine, under a Japanese-character install path, before
it is baked into the product. The design source is `specs/BT-001-launcher-and-startup.md`
and spike S1 in `specs/BT-008-conformance-and-verification.md` (repo root).

## Build (std-only Rust, no external crates)

One crate in this directory with two binaries:

- `bt-console.exe` (console subsystem): relays its stdio to a child process
  and exits with the child's exit code. The child command is everything
  after a `--` separator in its own arguments. With the argument `--stub`
  instead, it acts as the stub product: it appends a heartbeat line
  (timestamp + pid) to `stub-heartbeat.log` next to its own exe every 10
  seconds, and on startup appends one line with its full argument list to
  `stub-args.log`.
- `bt-gui.exe` (GUI subsystem, `#![windows_subsystem = "windows"]`): spawns
  `bt-console.exe --stub` from its own directory with the CREATE_NO_WINDOW
  creation flag (use `std::os::windows::process::CommandExt::creation_flags`),
  then exits immediately.

Keep the total Rust source ≤ ~300 lines. Build with `cargo build --release`.

## Layout

Copy both exes into `layout/` under this spike directory. This machine's
profile path already contains Japanese characters
(`C:\Users\AkioJinsenji秦泉寺章夫\...`), which satisfies the
Japanese-install-path condition — state the full layout path in RESULTS.md.

## Checks (record every result in RESULTS.md with the evidence)

1. **GUI entry, no window, survival**: register a temporary Run key value
   named `bt-spike-s1` under `HKCU:\Software\Microsoft\Windows\CurrentVersion\Run`
   pointing at the layout's `bt-gui.exe`. Invoke the registered command once
   (this stands in for a logon launch). Verify: (a) no console window is
   visible for either exe, (b) `bt-gui.exe` exits immediately, (c) the stub
   keeps heartbeating for at least 10 minutes, (d) `stub-args.log` shows the
   stub was started with exactly `--stub`. Afterwards delete the temporary
   Run key value and stop the stub.
2. **Console relay from cmd.exe and from PowerShell** (run both): use
   `bt-console.exe` to run a child that (a) writes to stdout and stderr —
   both must appear at the caller; (b) exits with code 42 — the caller must
   see 42 (`%ERRORLEVEL%` / `$LASTEXITCODE`); (c) receives piped stdin —
   pipe text in and have the child echo it back; (d) has its stdout
   redirected to a file by the caller — the file must contain the output.
   A tiny batch/PowerShell child is fine; record the exact commands.
3. **Japanese arguments**: run `bt-console.exe -- stub-target "日本語 テスト"`
   in a mode where the stub appends its arguments to `stub-args.log` (the
   `--stub` startup line is enough if you pass the extra args through), and
   verify the recorded arguments match the sent string exactly.
   If the relay design makes this awkward, have `bt-console.exe` itself log
   the arguments it received before spawning; the point is byte-level proof
   that Japanese args survive the entry binary.
4. **Ctrl-C**: start a long-running child through `bt-console.exe` in a
   console, send Ctrl-C, and record what happens to both processes (the
   expected result: the child dies from the same console event and
   `bt-console.exe` exits promptly; note the exit code).
5. **Defender verdict**: after all runs, check
   `Get-MpThreatDetection` and report whether the unsigned spike exes were
   flagged, quarantined, or left alone.

## Rules

- Work only inside this spike directory (plus the temporary Run key value,
  which you must remove, and the stub processes, which you must stop).
- Do NOT touch the real install (`~/tools/browser-terminal`), the real bt
  Run key value, or any other session's processes.
- Scripts you write must be ASCII-only (Japanese paths via `$env:USERPROFILE`
  or relative paths, never literal Japanese in a .ps1 file).
- If a check fails, record the failure and the evidence in RESULTS.md
  instead of working around it silently — a failed check is a valid spike
  result.

## Finish

Write `RESULTS.md` in this directory (layout path, per-check verdicts with
evidence, Defender result, total line count of the Rust sources), then
`git add` this spike directory, commit with a message like
`spike(s1): Windows entry form results`, and `git push`. Print a short
summary of the verdicts at the end.
