# S1 spike — Windows entry form: RESULTS

Run on 2026-12-04 (UTC timestamps below), Windows 11 Pro 10.0.26300,
rustc/cargo 1.99.1, `cargo build --release`, std only (no external crates).

## Verdicts

| # | Check | Verdict |
|---|-------|---------|
| 1 | GUI entry via Run key value: no window, immediate exit, 10-minute survival, exactly `--stub` | **PASS** |
| 2 | Console relay from cmd.exe and PowerShell (stdout/stderr, exit 42, piped stdin, redirect) | **PASS** |
| 3 | Japanese arguments survive the entry binary (UTF-16 unit-level match) | **PASS** |
| 4 | Ctrl-C: child dies from the console event, `bt-console.exe` exits promptly | **PASS** (with one harness caveat, see below) |
| 5 | Defender verdict on the unsigned exes | **Left alone** (no detections, not quarantined) |

## Layout

Full layout path (Japanese characters in the profile directory):

```
C:\Users\AkioJinsenji秦泉寺章夫\Workspace\browser-terminal\rust\spikes\s1-entry-form\layout
```

Contents: `bt-console.exe` (252,928 bytes), `bt-gui.exe` (223,232 bytes), and
`stub-target.exe`, which is a byte-identical copy of `bt-console.exe` (the
binary logs its arguments and exits when its own file name is `stub-target`;
used only for check 3). All three are unsigned (`Get-AuthenticodeSignature`:
`NotSigned`).

The exes are not committed (`.gitignore`). The repository's `*.log` ignore
rule also excludes the layout logs, so they are committed as copies:
`evidence/layout-stub-args.log.txt`, `evidence/layout-stub-heartbeat.log.txt`,
`evidence/layout-entry.log.txt`.

## Rust source size

| File | Lines |
|------|-------|
| `src/bin/bt-console.rs` | 141 |
| `src/bin/bt-gui.rs` | 35 |
| **Total** | **176** (limit: ~300) |

Additions beyond the brief, all in `bt-console.rs` and all spike-only:

- A console control handler that swallows Ctrl-C/Ctrl-Break in relay mode so
  the relay lives long enough to report the child's exit code. It can be
  switched off with `BT_SPIKE_NO_CTRL_HANDLER=1` (check 4 measured both).
- `BT_SPIKE_LOG=1` makes relay mode append the arguments it received and the
  child's exit code to `entry.log` next to the exe.
- The stub's startup line also records `GetConsoleWindow()` and its
  visibility, and every logged argument list includes the raw UTF-16 units.
- The `stub-target` file-name mode described above.

## Check 1 — GUI entry, no window, survival: PASS

Scripts: `check1-start.ps1`, `check1-finish.ps1`. Evidence:
`evidence/evidence-check1-start.txt`, `evidence/evidence-check1-finish.txt`.

A value `bt-spike-s1` was written under
`HKCU:\Software\Microsoft\Windows\CurrentVersion\Run` holding the quoted full
path of the layout's `bt-gui.exe` (99 characters, read back and compared).
The stored command was then started once with `Start-Process`.

| Point | Result | Evidence |
|-------|--------|----------|
| (a) no console window | PASS | 0 top-level windows (visible or hidden) owned by the `bt-gui` or stub pids; stub `MainWindowHandle` = 0; the stub's own log line reports `console_hwnd=0x0 console_visible=0`; its only child is a headless `conhost.exe 0x4` (pid 26084) with 0 windows |
| (b) `bt-gui.exe` exits immediately | PASS | pid 39440 exited with code 0; the wait returned after 196 ms; not running afterwards |
| (c) stub heartbeats ≥ 10 minutes | PASS | stub pid 43352 (ppid 39440, exe in the layout): 66 heartbeats, first `2026-12-04T10:13:58Z`, last `2026-12-04T10:24:48Z`, span 650 s, largest gap 10 s, still alive at the end. It kept running after its parent exited and across the unrelated checks 2–4 |
| (d) started with exactly `--stub` | PASS | `stub-args.log`: `pid=43352 mode=stub argc=1 args=["--stub"] utf16=[002D 002D 0073 0074 0075 0062]`; the OS-reported command line ends with `bt-console.exe" --stub` |

Cleanup: the `bt-spike-s1` value was removed and confirmed absent; the stub
was stopped by pid (43352) and confirmed gone; 0 spike processes from the
layout remained.

Limit of this check: the launch was a manual start of the stored command
from a logged-on session, as the brief specifies. An actual logon-time start
by Explorer was not exercised.

## Check 2 — Console relay from cmd.exe and PowerShell: PASS

Child: `child.cmd` (prints `child-stdout-line` to stdout and
`child-stderr-line` to stderr, echoes one stdin line when called with
`stdin`, then `exit /b 42`). `bt-console.exe` started the `.cmd` file directly
from its Japanese-character path.

Exact commands (from `check2.cmd`; `%BT%` = `%~dp0layout\bt-console.exe`,
`%CH%` = `%~dp0child.cmd`, `%EV%` = `%~dp0evidence`):

```bat
"%BT%" -- "%CH%" plain
"%BT%" -- "%CH%" plain 1>"%EV%\c2-cmd-stdout.txt" 2>"%EV%\c2-cmd-stderr.txt"
echo piped-text-from-cmd| "%BT%" -- "%CH%" stdin
"%BT%" -- "%CH%" plain > "%EV%\c2-cmd-redirect.txt"
```

Exact commands (from `check2.ps1`; `$bt`, `$ch`, `$ev` are the same paths):

```powershell
& $bt -- $ch plain
& $bt -- $ch plain 1> "$ev\c2-$Tag-stdout.txt" 2> "$ev\c2-$Tag-stderr.txt"
"piped-text-from-$Tag" | & $bt -- $ch stdin
& $bt -- $ch plain > "$ev\c2-$Tag-redirect.txt"
```

Each script's own stdout and stderr were captured separately
(`evidence/c2-<caller>-run.stdout.txt` / `.stderr.txt`).

| Point | cmd.exe | PowerShell 7.6.9 | Windows PowerShell 5.1 |
|-------|---------|------------------|------------------------|
| (a) stdout and stderr both reach the caller, on their own streams | PASS | PASS | PASS |
| (b) exit code 42 | `ERRORLEVEL=42` (all 4 runs) | `LASTEXITCODE=42` (all 4 runs) | `LASTEXITCODE=42` (all 4 runs) |
| (c) piped stdin echoed back | `child-stdin-echo:piped-text-from-cmd` | `child-stdin-echo:piped-text-from-ps7` | `child-stdin-echo:piped-text-from-ps5` |
| (d) caller redirect to file | `c2-cmd-redirect.txt` = `child-stdout-line` | `c2-ps7-redirect.txt` = `child-stdout-line` | `c2-ps5-redirect.txt` = `child-stdout-line` |

Notes:

- Windows PowerShell 5.1 writes its redirect files as UTF-16 and wraps
  redirected native stderr in a `NativeCommandError` record
  (`c2-ps5-stderr.txt`). That is 5.1's behaviour for any native command; the
  line itself is present.
- My first cmd.exe attempt failed before reaching the spike: I launched the
  script as `cmd /c check2.cmd` and cmd did not find it by bare name. Re-run
  as `cmd /c .\check2.cmd`; the results above are from that run.

## Check 3 — Japanese arguments: PASS

Script: `check3.ps1` (ASCII-only; the string is built from code points).
Evidence: `evidence/c3-pwsh.txt`, `evidence/c3-powershell.txt`,
`evidence/layout-stub-args.log.txt`, `evidence/layout-entry.log.txt`.

Command, run from PowerShell 7.6.9 and from Windows PowerShell 5.1:

```powershell
& $bt -- stub-target $jp     # $jp = "日本語 テスト"
```

Sent UTF-16 units: `65E5 672C 8A9E 0020 30C6 30B9 30C8`.

| Stage | Recorded | Match |
|-------|----------|-------|
| `bt-console.exe` received (`entry.log`) | `argc=3`, third argument `65E5 672C 8A9E 0020 30C6 30B9 30C8` | exact, one argument (the space did not split it) |
| child `stub-target.exe` received (`stub-args.log`) | `argc=1 utf16=[65E5 672C 8A9E 0020 30C6 30B9 30C8]` | exact |
| `stub-args.log` on disk | contains UTF-8 bytes `E6 97 A5 E6 9C AC E8 AA 9E 20 E3 83 86 E3 82 B9 E3 83 88` | exact |

Both PowerShell editions gave the same result; `bt-console.exe` exited 0.

Notes:

- The Japanese text looks garbled inside `evidence/c3-*.txt`. That is the
  console code page applied when the script's output was captured; the hex
  units in the same lines and the UTF-8 log copies are the proof.
- Not run from cmd.exe: a `.cmd` script cannot carry the literal Japanese
  string under the ASCII-only rule.

## Check 4 — Ctrl-C: PASS (with a harness caveat)

Script: `check4.ps1`. It starts
`bt-console.exe -- powershell.exe -NoProfile -Command "Start-Sleep -Seconds 300"`
in its own new console, attaches to that console, and raises `CTRL_C_EVENT`
with `GenerateConsoleCtrlEvent`. This is a synthetic Ctrl-C delivered to the
whole console, not a physical key press.

| Run | `bt-console.exe` | Child `powershell.exe` | Evidence |
|-----|------------------|------------------------|----------|
| Relay with its Ctrl-C handler (default) | exited 57 ms after the event, exit code **1** (relayed from the child; `entry.log` has `child-exit code=1`) | exited, code 1 | `evidence/c4-handler-reset.txt` |
| Relay without the handler (`BT_SPIKE_NO_CTRL_HANDLER=1`) | exited 4 ms after the event, exit code **0xC000013A** (-1073741510, `STATUS_CONTROL_C_EXIT`); no `child-exit` line, it died before the child | exited, code 1 | `evidence/c4-nohandler-reset.txt` |

Both forms meet the expected result. They differ in the exit code the caller
sees: the child's own code with the handler, `0xC000013A` without it.

**Caveat — first attempt did nothing.** The first two runs
(`evidence/c4-handler.txt`, `evidence/c4-nohandler.txt`) sent the event
successfully but neither process exited within 10 s, with or without the
handler; the script then force-stopped both. The cause was the test harness:
the session this ran in starts its processes with Ctrl-C ignored, and that
state is inherited by child processes. After the launcher cleared it with
`SetConsoleCtrlHandler(NULL, FALSE)` before starting `bt-console.exe`
(`-ResetIgnore`), both runs behaved as in the table. This matters for the
product: **an entry binary started by a parent that ignores Ctrl-C inherits
that state, and then neither it nor its child reacts to Ctrl-C.**

## Check 5 — Defender verdict: left alone

Evidence: `evidence/c5-defender.txt`, taken after all runs.

- Defender active: `AMServiceEnabled=True`, `RealTimeProtectionEnabled=True`,
  `AntivirusEnabled=True`, signature version 1.463.595.0.
- `Get-MpThreatDetection`: 0 entries in total, so none for the spike exes or
  this directory.
- All three exes are still present in `layout\` at their original sizes; none
  was quarantined or blocked during any run.
- `Get-MpPreference` showed one exclusion-path entry that does not cover this
  directory. The query ran without elevation, so that entry may be a
  placeholder rather than a real path; I did not confirm the exclusion list
  from an elevated session.

## Files

- `Cargo.toml`, `Cargo.lock`, `src/bin/bt-console.rs`, `src/bin/bt-gui.rs` — the crate
- `check1-start.ps1`, `check1-finish.ps1`, `check2.cmd`, `check2.ps1`,
  `check3.ps1`, `check4.ps1`, `child.cmd` — check scripts (ASCII-only)
- `check1-state.json` — pids saved between the two halves of check 1
- `evidence/` — captured output of every run plus copies of the layout logs
