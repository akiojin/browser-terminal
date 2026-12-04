# S3 spike results — selection record: atomic replacement and interruption

- Machine: CCS-WIN-125, Windows 11 Pro 10.0.26300, NTFS, PowerShell 7.6.9, rustc 1.99.1
- Date: 2026-12-04
- Binary: `selrec.exe` (`src/main.rs`), harness `run-checks.ps1`, helper `hold.ps1`
- Evidence: `evidence/*.json`, `evidence/check1b-selrec-error.log`

## Verdicts

| check | verdict | one-line result |
|---|---|---|
| 1 Concurrent flip/read | PASS | 167,248 reads, 0 torn, 0 malformed, 0 errors; 200/200 writes ok |
| 2 Kill mid-replacement (as specified) | PASS, but **vacuous** | 20/20 reads complete, but 0 of 20 kills hit a live writer |
| 2b Kill at each stage (supplementary) | PASS | 8/8 kills on a live writer; always old or new |
| 3 Decision cases | PASS | 14/14 cases; `reason=confirmed-missing` in exactly one |
| 4 Rename contention (5 s hold) | PASS | write failed after the cap with a recorded error; record intact |
| 1b 5000 flips (supplementary) | **FAIL** | reads perfect, but 3 of 5000 writes failed after the cap |
| 4b 1 s hold (supplementary) | PASS | write succeeded after the release, 7 retries |

The record was never observed torn, malformed or missing in any check
(5.47 million reads in total). The failures and caveats are all on the
**writer** side; see "Design findings".

## Procedure and retry policy (as implemented, not tuned during the spike)

- `write`: full content to `selection.tmp.<pid>` in the same directory,
  `sync_all` (FlushFileBuffers), close, then one
  `MoveFileExW(tmp, selection, REPLACE_EXISTING | WRITE_THROUGH)`. The
  existing record is never opened for writing. On final failure the temp
  file is removed, one line is appended to `<dir>/selrec-error.log`, exit 1.
- Retry only on ERROR_ACCESS_DENIED (5), ERROR_SHARING_VIOLATION (32),
  ERROR_LOCK_VIOLATION (33).
- Backoff before retry n: 20, 40, 80, 160, 250, 250, 250, 250, 250, 250 ms.
  - `write` (the rename): cap **10 retries, 1800 ms** total.
  - `read` (opening the record): cap **8 retries, 1300 ms** total.
- `read` is strict: nothing trimmed except CR before LF; line 1 must be
  `a|b|c`; line 2 absent, empty or `-` = no previous; unknown slot,
  `confirmed == previous`, a third non-empty line, or non-UTF-8 = malformed;
  missing file = `no-record` (not retried).
- `decide` is a pure function of the read result and which `slots/<slot>`
  directories exist.

## Check 1 — concurrent flip/read integrity: PASS

Writer process: `selrec flip <dir> 200` (alternates `c/a` and `a/b` through
the same `write` procedure). Reader process: `selrec readloop` (the same
`read` in a tight loop for the whole run).

| | reads | `a/b` | `c/a` | other valid | torn/malformed | no-record | io errors | read retries |
|---|---|---|---|---|---|---|---|---|
| check 1 (200 flips) | 167,248 | 108,727 | 58,521 | 0 | 0 | 0 | 0 | 0 |
| check 1b (5000 flips) | 5,299,152 | 2,797,077 | 2,502,075 | 0 | 0 | 0 | 0 | 0 |

Writer side:

| | writes ok | writes failed | rename retries (total) | worst single write | wall time |
|---|---|---|---|---|---|
| check 1 | 200 / 200 | 0 | 151 | 6 retries (800 ms) | 6.9 s |
| check 1b | 4997 / 5000 | **3** | 4364 | cap reached | 252 s |

Check 1 passes as specified. Check 1b is recorded as FAIL because three
writes exhausted the cap (`rename os_error=5 retries=10 waited_ms=1816`,
`evidence/check1b-selrec-error.log`); the record stayed valid throughout and
the final state read back complete. No temp file was left in either run.

## Check 2 — kill mid-replacement: PASS as specified, but it proves little

Starting from no record; iteration n writes `a/b` (odd) or `c/a` (even);
`Stop-Process -Force` after a random 0–50 ms; then `read`.

All 20 iterations: writer had **already exited with code 0** before the kill,
`read` returned the complete new state, outcome `new`. No `old`, no
`no-record`, no torn/malformed. No temp file left.

| n | delay / actual kill time (ms) | | n | delay / actual (ms) |
|---|---|---|---|---|
| 1 | 46 / 69 | | 11 | 47 / 64 |
| 2 | 43 / 62 | | 12 | 46 / 63 |
| 3 | 36 / 54 | | 13 | 35 / 40 |
| 4 | 40 / 53 | | 14 | 39 / 51 |
| 5 | 21 / 36 | | 15 | 13 / 29 |
| 6 | 30 / 37 | | 16 | 13 / 19 |
| 7 | 14 / 20 | | 17 | 44 / 65 |
| 8 | 45 / 56 | | 18 | 43 / 55 |
| 9 | 34 / 53 | | 19 | 15 / 32 |
| 10 | 14 / 21 | | 20 | 29 / 49 |

The random draw never went below 13 ms and the whole `write` (process start
included) finishes in under ~19 ms, so no kill landed inside the procedure.
The check meets its PASS wording but is not evidence for "kill at each stage"
(BT-008 FR-6). Check 2b was added for that. The 20 iterations were not rerun.

## Check 2b (supplementary) — kill at each named stage: PASS

A test-only hook (`SELREC_PAUSE_AT=<stage>`, unset everywhere else) makes the
writer stop at one stage and wait; the harness kills it there by pid. Target
state `c/a`. Every kill landed on a paused, live writer.

| record before | killed at stage | temp file at kill | read after | outcome |
|---|---|---|---|---|
| none | temp created, empty | 0 B | no-record | no record (nothing written yet) |
| none | content written, not flushed | 0 B listed (4 B after kill) | no-record | no record |
| none | flushed and closed, before rename | 4 B | no-record | no record |
| none | after rename | (gone) | `c/a` | new |
| `a/b` | temp created, empty | 0 B | `a/b` | old |
| `a/b` | content written, not flushed | 0 B listed (4 B after kill) | `a/b` | old |
| `a/b` | flushed and closed, before rename | 4 B | `a/b` | old |
| `a/b` | after rename | (gone) | `c/a` | new |

The switch from old to new happens at the rename and nowhere else. In the six
pre-rename cells the killed writer's `selection.tmp.<pid>` stayed behind (0 B
or 4 B); `read` and `decide` ignore it.

Not covered: a kill *inside* the `MoveFileEx` call (not reachable from user
mode on demand) and power loss (BT-008 FR-16 item 4, Phase 2).

## Check 3 — decision cases: PASS (14/14)

| case | record bytes | slot dirs | `read` | `decide` |
|---|---|---|---|---|
| normal | `a\nb\n` | a b c | a / b | `boot confirmed a` |
| confirmed directory deleted | `a\nb\n` | b c | a / b | `boot previous b reason=confirmed-missing` |
| previous directory deleted | `a\nb\n` | a c | a / b | `boot confirmed a` |
| both deleted | `a\nb\n` | c | a / b | `error confirmed-and-previous-missing` |
| no second line | `a\n` | a b c | a / none | `boot confirmed a` |
| previous is `-` | `a\n-\n` | a b c | a / none | `boot confirmed a` |
| no previous, confirmed deleted | `a\n-\n` | b c | a / none | `error confirmed-missing-no-previous` |
| unknown confirmed slot | `x\nb\n` | a b c | malformed:unknown-slot | `error malformed:unknown-slot` |
| unknown previous slot | `a\nz\n` | a b c | malformed:unknown-slot | `error malformed:unknown-slot` |
| confirmed == previous | `a\na\n` | a b c | malformed:confirmed-equals-previous | `error malformed:confirmed-equals-previous` |
| non-UTF-8 garbage | `ff fe 80 0a` | a b c | malformed:non-utf8 | `error malformed:non-utf8` |
| empty file | (0 bytes) | a b c | malformed:unknown-slot | `error malformed:unknown-slot` |
| third line present | `a\nb\na\n` | a b c | malformed:extra-lines | `error malformed:extra-lines` |
| missing file | (no file) | a b c | no-record | `error no-record` |

`reason=confirmed-missing` appears in the confirmed-deleted case only. The
three cases beyond the brief (no previous + confirmed deleted, empty file,
third line) are this spike's own reading of "never guess"; their outcomes are
proposals, not spec.

## Check 4 — rename contention: PASS

Helper holds `selection` open with `FileShare.None`; `write c a` starts
~0.7 s into the hold.

| | hold | what happened | retries / cap | write wall time | record afterwards |
|---|---|---|---|---|---|
| check 4 | 5 s | **failed after the cap**, error recorded | 10 / 10 | 1823 ms (1808 ms waiting) | `a/b`, intact |
| check 4b | 1 s | **succeeded** after the release | 7 / 10 | 1072 ms | `c/a`, complete |

- Recorded error (check 4): `op=write want=c/a rename os_error=5 retries=10 waited_ms=1808`.
  The rename is refused with ACCESS_DENIED (5), not SHARING_VIOLATION (32).
- No temp file left in either run.
- Extra observation: a `read` *during* the exclusive hold returned
  `error io:os_error=32` after its own cap (1313 ms). So an exclusive holder
  blocks the launcher's read too, and the launcher ends with an error rather
  than a guess. (In 4b the helper had already released the handle when the
  read ran, so it read `c/a`.)

## Design findings

1. **Readers block the replacement on Windows.** `MoveFileEx(REPLACE_EXISTING)`
   fails with ACCESS_DENIED while any handle is open on `selection` — including
   an ordinary reader that opened it with full sharing (Rust `fs::read` shares
   read/write/delete). Against one tight-loop reader, 151 of 200 commits needed
   a retry, one waited 800 ms, and at 5000 flips 3 commits failed outright
   after 1.8 s. Readers never saw a bad record; the cost lands entirely on the
   commit. A real launcher reads once per start, so this is far harsher than
   production — but anything that opens the file (AV scan, indexer, backup, a
   `status` call) has the same effect, and a commit that hits the cap is a
   failed update. The procedure in the brief is safe but not starvation-free.
   Options to weigh, none tested here: a POSIX-semantics rename
   (`SetFileInformationByHandle` + `FileRenameInfoEx` with
   `FILE_RENAME_FLAG_POSIX_SEMANTICS`), which replaces a file that is open; a
   larger cap for the commit; keeping readers' open time minimal.
2. **The commit must treat "rename failed after the cap" as a normal
   outcome**, not an exception: the old record is intact and the update is
   simply not committed (fits BT-002 FR-28/FR-30). The 1800 ms cap is this
   spike's choice; the 4-stage timing in BT-002 FR-24 has to budget for it.
3. **Interrupted writers leave `selection.tmp.<pid>` behind.** Harmless to
   `read`/`decide`, but nothing removes them. The launcher must not (BT-001
   FR-4: it writes only `launcher.log`), so the product needs a startup sweep
   — and must never treat a temp file as a record.
4. **`read` under an exclusive holder is an error after 1.3 s**, not a
   fallback. That matches BT-001 FR-6 (short retry, then error with a trace),
   but it means a third party holding the file can stop a launch; the launcher
   should log the OS error code so this is diagnosable.
5. **Check 2 as written cannot reach the procedure**: a full `write` takes
   under ~19 ms including process start. A conformance test for this needs
   stage hooks (as in 2b) or fault injection, not a random delay.

## Run notes

- Checks 1, 1b, 2, 3, 4, 4b ran once, on the 272-line build. Check 2b needed
  the pause hook, so it ran on the final 285-line build; the hook is inert
  unless `SELREC_PAUSE_AT` is set. Nothing was rerun, and the retry policy was
  not changed after the first run.
- The reader/writer loops for check 1 are subcommands of `selrec` (`flip`,
  `readloop`) calling the same `write`/`read` code, so the reader is tight
  enough to collide with the rename; a PowerShell loop spawning `selrec read`
  per iteration would have been far gentler.
- Work stayed in this directory (`work/`, git-ignored). Only processes
  started by the harness were stopped, by pid. Nothing was left running.

## Rust size

285 lines, std only, one binary (`src/main.rs`).
