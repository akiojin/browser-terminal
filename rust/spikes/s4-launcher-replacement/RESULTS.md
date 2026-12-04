# S4 spike results — launcher (entry binary) replacement

- Machine: CCS-WIN-125, Windows 11 Pro 10.0.26300, NTFS, PowerShell 7.6.9, rustc 1.99.1
- Date: 2026-12-04. Install path contains Japanese characters.
- Binaries: `bt.exe`, `btw.exe` (one source, `src/entry.rs`, version compiled
  in), `product-stub.exe`. Script: `replace-entry.ps1`. Harness:
  `run-checks.ps1`, helpers `lib.ps1`, build `build.ps1`.
- Evidence: `evidence/check1.json` … `check4.json` (full entry/product/replace
  log lines and file states per cell).

## Verdicts

| check | verdict | result |
|---|---|---|
| 1 Rename while running | PASS | running `bt.exe` (L1) finished untouched, exit code 7 relayed; fresh launch reports L2 |
| 2 Kill at every stage | PASS | 10/10 kills (5 stages x 2 entries): the sibling entry always launched the product; every state explainable |
| 3 Sibling recovery | PASS | truncated entry fails with OS error 193 before anything starts; sibling launches the product (both roles) |
| 4 Coherence after interruption | PASS | re-running converges to L2/L2 with no `.old` left — from the specified kill point and from all 9 others |

Each check ran once. Two findings change the procedure as written in the
brief; see "The procedure the evidence supports".

## Check 1 — rename while running: PASS

`bt.exe` (L1) was started with `--sleep 10 --exit 7`; while it waited on the
product stub, `replace-entry.ps1 -Entry bt` ran to its end.

| observation | value |
|---|---|
| rename of the running `bt.exe` to `bt.exe.old` | succeeded |
| copy of the L2 build into `bt.exe` | succeeded (238,080 bytes) |
| verify launch of the new `bt.exe` (while the old one still ran) | ok, `launcher_version=L2` |
| **removal of `bt.exe.old` while the old entry still ran** | **refused: access denied (0x80070005); script exit 3** |
| files at that moment | `bt.exe=L2  bt.exe.old=L1  btw.exe=L1` |
| the running old entry | still running; later exited with code 7, stdout `product ok` |
| its product line | `launcher_version=L1 args=--tag c1-running --sleep 10 --exit 7` |
| second run of the script after the old entry exited | exit 0, "new build is in place and launches; rolling forward", `.old` removed |
| fresh launch afterwards | ok, `launcher_version=L2` |
| files at the end | `bt.exe=L2  btw.exe=L1` |

Entry log, in order (timestamps removed):

```
entry=bt.exe version=L1 pid=33884 phase=start                    <- the long-running entry
entry=btw.exe version=L1 pid=47652 phase=start                   <- script's sibling precondition
entry=bt.exe version=L2 pid=49220 phase=start                    <- script's verify, new file, old still running
entry=bt.exe version=L2 pid=49220 phase=product-exited code=0
entry=bt.exe version=L1 pid=33884 phase=product-exited code=7    <- old entry relays 7, unaffected
```

So a running entry can be renamed and replaced underneath itself, but its
old file cannot be deleted until it exits.

## Check 2 — kill at every replacement stage: PASS (10/10)

The script was paused by `REPLACE_PAUSE_AT=<stage>` and killed there by pid
(`Stop-Process -Force`); every kill landed on a paused, live script. Then
both entries were launched.

| replacing | killed at | files afterwards | `bt.exe` launch | `btw.exe` launch |
|---|---|---|---|---|
| bt | before-rename | `bt=L1 btw=L1` | ok, L1 | ok, L1 |
| bt | after-rename | `bt.old=L1 btw=L1` (no `bt.exe`) | not started, OS error 2 | ok, L1 |
| bt | mid-copy | `bt=partial L2 (119,040/238,080 B) bt.old=L1 btw=L1` | not started, OS error 193 | ok, L1 |
| bt | after-copy (before verify) | `bt=L2 bt.old=L1 btw=L1` | ok, L2 | ok, L1 |
| bt | after-verify (before remove) | `bt=L2 bt.old=L1 btw=L1` | ok, L2 | ok, L1 |
| btw | before-rename | `bt=L1 btw=L1` | ok, L1 | ok, L1 |
| btw | after-rename | `bt=L1 btw.old=L1` (no `btw.exe`) | ok, L1 | not started, OS error 2 |
| btw | mid-copy | `bt=L1 btw=partial L2 btw.old=L1` | ok, L1 | not started, OS error 193 |
| btw | after-copy | `bt=L1 btw=L2 btw.old=L1` | ok, L1 | ok, L2 |
| btw | after-verify | `bt=L1 btw=L2 btw.old=L1` | ok, L1 | ok, L2 |

- At least one entry launched the product in every cell; the untouched
  sibling worked in all ten.
- Reading the state from the files: `<name>.exe.old` present = a replacement
  of that entry was interrupted, and `.old` is always the complete previous
  build. The file in place is then missing, partial, or the complete new
  build. No other files appear (the copy goes straight to the final name).
- In four cells the entry being replaced does not launch at all (missing or
  partial). That is by design of "one entry at a time", but see finding 2.

## Check 3 — sibling recovery: PASS

The entry's path holds a truncated copy of its L2 build.

| broken entry | truncation | broken entry launch | product started by it | sibling launch |
|---|---|---|---|---|
| bt | half (119,040 B) — as specified | not started, OS error 193 | no | btw ok, L1 |
| btw | half — as specified | not started, OS error 193 | no | bt ok, L1 |
| bt / btw | 0 bytes (supplementary) | not started, OS error 193 | no | ok |
| bt / btw | first 1,024 bytes (supplementary) | not started, OS error 193 | no | ok |
| bt / btw | all but the last 4,096 bytes (supplementary) | not started, OS error 193 | no | ok |

The failure mode is clean in all eight cases: `CreateProcess` returns
ERROR_BAD_EXE_FORMAT (193), no process is created, no hang, no dialog, no
entry-log line and no product line from the broken entry. The entry log of
such a case contains only the sibling's lines.

## Check 4 — coherence after an interrupted replacement: PASS

Specified case: `bt` killed at `mid-copy`.

| step | result |
|---|---|
| files after the kill | `bt=partial L2 (119,040/238,080 B)  bt.old=L1  btw=L1` |
| trying the *other* entry first (`-Entry btw`) | refused, exit 1: `bt.exe.old exists; finish replacing bt first`; files unchanged |
| re-run `-Entry bt` | exit 0: `restoring .old` -> `renamed to .old` -> `copied 238080 bytes` -> verify L2 -> `done` |
| then `-Entry btw` | exit 0 |
| files at the end | `bt.exe=L2  btw.exe=L2`, nothing else |
| launches | bt ok L2, btw ok L2 |

Supplementary: the same sequence from all other kill points (5 stages x 2
entries, 10 cells including the specified one) converged every time to
`bt.exe=L2 btw.exe=L2` with both launches reporting L2 and no `.old`.
(From `before-rename` there is no `.old`, so the sibling-first attempt is not
refused and simply replaces the sibling; the end state is the same.)

## The procedure the evidence supports

The candidate in the brief — rename to `.old`, copy into place, verify,
remove `.old` — works, but only with three additions. Without them it either
cannot be re-run or reports a failure in its most common use.

1. **Removing `.old` must be allowed to fail, and a leftover `.old` must be a
   normal state.** While the old entry process is alive its file can be
   renamed but not deleted (check 1). The explicit replace command will
   normally be reached *through* `bt.exe`, which is then waiting on the
   product — so for `bt` the final step fails on every in-place run. The
   replacement has succeeded at that point; cleanup has to happen on a later
   run (the product's startup, or the next replace). `btw.exe` spawns and
   leaves, so it is not affected in the same way.
2. **A recovery rule at the start, keyed on `<name>.exe.old`.** If it exists:
   when the file in place is byte-identical to the new build and launches,
   roll forward (delete `.old`); otherwise delete whatever is in place,
   rename `.old` back, and start over. This is what makes every kill point
   of check 2 converge in check 4. The candidate as written would stop at
   its first step (renaming onto an existing `.old`).
3. **A precondition on the sibling.** Refuse to touch an entry while the
   sibling has an `.old` pending or does not launch. This is the rule that
   keeps "at least one working entry" true across interruptions; check 4
   shows it refusing the wrong order.

Proven procedure for one entry `X` with sibling `Y`:

```
0. refuse if Y.exe.old exists or Y does not launch the product
1. if X.exe.old exists:
     X.exe == new build and launches  -> delete X.exe.old, done
     else                             -> delete X.exe (if any), rename X.exe.old -> X.exe
2. rename X.exe -> X.exe.old
3. copy the new build to X.exe, flushed
4. launch X.exe; if it does not start the product with the expected launcher
   version: delete X.exe, rename X.exe.old -> X.exe, fail
5. delete X.exe.old; if that is refused, report "replaced, cleanup pending"
```

## Findings beyond the checks

1. **There is a window in which the entry being replaced cannot start**
   (steps 2–3: path missing, then partial). A launch through it then fails
   with OS error 2 or 193 and nothing falls back to the sibling
   automatically — e.g. a login through the Run key (`btw.exe`) in that
   window starts nothing. The window is short and the state is recoverable,
   but it exists. Not tested here: staging the new build under a temporary
   name first and then doing two renames (old -> `.old`, staged -> in place)
   would remove the partial-file state and shrink the window to the gap
   between two renames.
2. **Verification needs a harmless launch.** Step 4 here starts the product
   stub. The real launcher interprets no arguments (BT-001 FR-3), so
   verifying a real entry means actually starting the product; the product
   needs a no-op mode reachable through the entry for this.
3. **A truncated entry is safe to leave behind**: it cannot half-start
   anything (check 3), so the partial state of check 2 is inert.
4. `BT_LAUNCHER_VERSION` arrived in the product for every launch, through
   both entries, and is what the verify step and all checks used to tell L1
   from L2.

## Limits

- Kills are at the five stage boundaries, between operations. A kill *inside*
  the rename or copy system call, and power loss, were not tested (the copy's
  half-written state is covered by `mid-copy`).
- The script is PowerShell, as the brief asks; the product will do this in
  Rust. The file-system behaviour is the same, the code is not.
- Replacement was only run against an entry that was idle or waiting on its
  child. Other holders of the file (AV scan, a second running copy) were not
  exercised; spike S3 showed such holders can refuse a rename.
- No Run key, no real bt installation and no real product were involved.
- One machine, NTFS, Defender on.

## Rust size

87 lines, std only: `src/entry.rs` 55, `src/bin/product_stub.rs` 25,
`src/bin/bt.rs` 3, `src/bin/btw.rs` 4.
