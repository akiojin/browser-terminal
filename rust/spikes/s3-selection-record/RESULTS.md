# S3 spike results — selection record: atomic replacement and interruption

- Machine: CCS-WIN-125, Windows 11 Pro 10.0.26300, NTFS, PowerShell 7.6.9, rustc 1.99.1
- Date: 2026-12-04
- Binary: `selrec.exe` (`src/main.rs`), harness `run-checks.ps1`, helper `hold.ps1`
- Evidence: `evidence/*.json`, `evidence/check1b-selrec-error.log`

> **Read addendum 3 first if you only read one part.** It identifies the
> mechanism behind the "file not found" window and corrects two statements
> made earlier in this file: the window is **not** specific to the POSIX
> rename (MoveFileEx has it too), and "MoveFileEx never shows a reader a
> missing record" was an artefact of having sampled only ~5,200 renames.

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

---

# Addendum — POSIX-semantics rename, checks 1, 1b and 4 rerun

- Date: 2026-12-04, same machine. Evidence: `evidence/*-posix.json`,
  `evidence/check1b-posix-readloop-anomalies.log`,
  `evidence/check4-posix-selrec-error.log`.
- Change: `selrec` gained a second rename path, selected by the environment
  variable `SELREC_RENAME=posix`. It opens the temp file with DELETE access
  and calls `SetFileInformationByHandle(FileRenameInfoEx)` with
  `FILE_RENAME_FLAG_REPLACE_IF_EXISTS | FILE_RENAME_FLAG_POSIX_SEMANTICS`.
  Everything else is unchanged: same temp file, same flush, same retry policy
  (10 retries / 1800 ms on error 5, 32, 33), same `read`. The default
  (`MoveFileEx`) path is untouched and its results above stand.
- Each rerun ran once. The harness is the same, with `-Tag posix`.

## Results side by side

Writer (commit) side:

| check | rename | writes ok | failed | retries total | worst single write | wall time |
|---|---|---|---|---|---|---|
| 1 (200 flips) | MoveFileEx | 200 / 200 | 0 | 151 | 6 retries (800 ms) | 6.9 s |
| 1 (200 flips) | **POSIX** | 200 / 200 | 0 | **0** | 0 | 0.37 s |
| 1b (5000 flips) | MoveFileEx | 4997 / 5000 | 3 | 4364 | cap reached | 252 s |
| 1b (5000 flips) | **POSIX** | 5000 / 5000 | **0** | **0** | 0 | 10.3 s |
| 1c (50,000 flips, new) | **POSIX** | 50,000 / 50,000 | 0 | 0 | 0 | 113 s |

Reader side:

| check | rename | reads | `a/b` | `c/a` | torn/malformed | **no-record** | io errors |
|---|---|---|---|---|---|---|---|
| 1 | MoveFileEx | 167,248 | 108,727 | 58,521 | 0 | 0 | 0 |
| 1 | POSIX | 21,712 | 18,677 | 3,035 | 0 | 0 | 0 |
| 1b | MoveFileEx | 5,299,152 | 2,797,077 | 2,502,075 | 0 | 0 | 0 |
| 1b | POSIX | 186,432 | 99,961 | 86,470 | 0 | **1** | 0 |
| 1c | POSIX | 1,910,368 | 961,694 | 948,674 | 0 | 0 | 0 |

(The POSIX runs have fewer reads because they finish much sooner.)

Contention with an exclusive holder (check 4):

| check | rename | what happened | retries | wall time | OS error | record afterwards |
|---|---|---|---|---|---|---|
| 4 (5 s hold) | MoveFileEx | failed after the cap, recorded | 10 / 10 | 1823 ms | 5 | `a/b`, intact |
| 4 (5 s hold) | POSIX | failed after the cap, recorded | 10 / 10 | 1823 ms | 32 | `a/b`, intact |
| 4b (1 s hold) | MoveFileEx | succeeded after release | 7 | 1072 ms | - | `c/a` |
| 4b (1 s hold) | POSIX | succeeded after release | 7 | 1070 ms | - | `c/a` |

## Verdicts for the POSIX reruns

| check | verdict | note |
|---|---|---|
| 1 | PASS | 0 writer retries; every read complete |
| 1b (supplementary) | **FAIL** | all 5000 writes ok, but **one read returned `no-record`** |
| 1c (supplementary, added) | PASS | 50,000 flips, 1.91 M reads, nothing anomalous |
| 4 | PASS | same outcome as MoveFileEx; error code 32 instead of 5 |
| 4b (supplementary) | PASS | same as MoveFileEx |

## What this shows

1. **POSIX rename removes the reader-blocks-writer problem** (design finding
   1). With a tight-loop reader holding the file open, no commit needed a
   retry in 55,200 flips; the same load cost MoveFileEx 151 retries in 200
   flips and 3 failed commits in 5000.
2. **It does not help against an exclusive (no-share) holder.** Check 4 is
   unchanged apart from the error code (SHARING_VIOLATION 32 instead of
   ACCESS_DENIED 5). The retry cap and the "commit failed, old record
   intact" path are still needed.
3. **It is not perfectly atomic for readers: one `no-record` was observed.**
   In check 1b a single read out of 186,432 got "file not found"
   (`read=168492 no-record retries=0`) while the record existed before and
   after. Across all POSIX runs that is 1 in 2,118,512 reads / 55,200 flips;
   the 50,000-flip run added to look for it did not reproduce it. MoveFileEx
   showed none in 5.47 M reads. The mechanism was not investigated; it is
   reported as observed, once.
   - No read was ever torn or malformed in either mode.
   - Why it matters: `decide` turns `no-record` into `error no-record`, so a
     launcher that reads at that instant would refuse to start even though a
     valid record exists. `read` currently retries only errors 5/32/33 and
     treats not-found as final.
   - Option, not tested: let the launcher re-read a "not found" a few times
     over a short window before concluding there is no record (a genuinely
     missing record stays missing; BT-001 FR-6 already allows a short retry
     for transient read failures).
4. **Trade-off as measured:** MoveFileEx never shows a reader anything but a
   complete record but lets any open handle starve the commit; POSIX rename
   never starves on shared opens but showed a rare not-found window. With the
   re-read in 3, POSIX rename looks like the better fit for the commit —
   that combination is the next thing to verify, it was not run here.

Not covered: durability. `MoveFileEx` was called with WRITE_THROUGH; the
POSIX path has no equivalent flag and no directory flush was added, so
behaviour on power loss may differ and was not tested (BT-008 FR-16 item 4).
Check 2 / 2b / 3 were not rerun in POSIX mode (not requested); 2b's staged
kills exercise the code before and after the rename call, which is shared.

## Rust size (updated)

320 lines, std only (285 before this addendum). This is over the ~300-line
budget by the POSIX rename path (35 lines).

---

# Addendum 2 — POSIX rename + re-read of "file not found", checks 1, 1b, 1c rerun

- Date: 2026-12-04, same machine. Evidence: `evidence/*-posix-reread.json`,
  `evidence/check1d-posix-reread-readloop-anomalies.log`.
- Change: `read` gained an opt-in re-read, selected by `SELREC_REREAD=1`: on
  "file not found" it waits 2, 5, 10 ms (3 re-reads, 17 ms in total) and
  reads again before returning `no-record`. `readloop` now also reports
  `notfound_rereads` (re-reads performed) and `reads_recovered_by_reread`
  (reads that hit not-found and then got a record). Default behaviour is
  unchanged; the rename is `SELREC_RENAME=posix` as in the first addendum.
- Each run ran once.

## Results

| check | flips | writes ok | writer retries | reads | torn/malformed | **no-record** | re-reads performed | reads recovered |
|---|---|---|---|---|---|---|---|---|
| 1 | 200 | 200 | 0 | 21,712 | 0 | 0 | 0 | 0 |
| 1b (supplementary) | 5,000 | 5,000 | 0 | 201,056 | 0 | 0 | 0 | 0 |
| 1c (supplementary) | 50,000 | 50,000 | 0 | 1,854,848 | 0 | 0 | 0 | 0 |
| 1d (supplementary, added) | 200,000 | 200,000 | 0 | 7,283,360 | 0 | **1** | 9 | 3 |

| check | verdict | note |
|---|---|---|
| 1 | PASS | the not-found window did not occur, so the re-read never ran |
| 1b | PASS | same |
| 1c | PASS | same |
| 1d | **FAIL** | 4 not-found episodes: 3 recovered by the re-read, 1 still `no-record` after all 3 re-reads |

Checks 1, 1b and 1c pass but say nothing about the re-read: it was never
triggered. Check 1d (200,000 flips, 435 s) was added to make the window
occur. It is the only run in this addendum that exercises the change.

## What 1d shows

- The not-found window is real and repeatable under POSIX rename: 4 episodes
  in 7.28 M reads / 200,000 flips here, plus the one in the first addendum
  (5 episodes in about 11.5 M reads / 510,400 flips across all POSIX runs).
  MoveFileEx: none in 5.47 M reads.
- **A 17 ms re-read is not enough.** 9 re-reads were performed over 4
  episodes: three reads recovered (6 re-reads between them) and one read
  stayed not-found through all three re-reads and surfaced as `no-record`
  (`read=3929697 no-record retries=0`).
- So the simple picture "an instantaneous gap inside the rename" is wrong, or
  at least incomplete. Either one gap can outlast 17 ms, or — with a writer
  renaming every ~2 ms, as here — successive re-reads can each land in a new
  gap. This run cannot tell the two apart; the mechanism is still not
  investigated.
- Never torn, never malformed, in any mode.

## Where this leaves the commit procedure

| procedure | reader sees a bad/missing record | commit starved by shared opens |
|---|---|---|
| MoveFileEx (brief) | never (5.47 M reads) — **superseded by addendum 3: only 5,197 renames were sampled; the window exists here too** | yes: 151 retries / 200 flips, 3 failed / 5000 |
| POSIX rename | `no-record`, 1 in ~2 M reads | never (510,400 flips, 0 retries) |
| POSIX rename + 17 ms re-read | still 1 `no-record` in 7.28 M reads (3 of 4 episodes recovered) | never |

No tested procedure is clean on both sides. The stress here is far beyond
production (the product commits once per update, the launcher reads once per
start, and they would have to coincide within milliseconds), but the claim
"a reader always gets the old or the new record" is **not proven for POSIX
rename**, with or without this re-read.

Options from here, none tested:

- A longer / differently shaped re-read window for not-found. The 17 ms
  figure was this spike's guess; 1d shows it is too short under continuous
  flipping, and does not show what would be enough.
- Find the mechanism first (which call returns not-found, and for how long
  after a single rename), by testing one rename against many readers instead
  of a continuous flip. That would say whether the gap is bounded.
- Stay with MoveFileEx and solve starvation on the writer side instead
  (longer commit cap; keep every reader's open time minimal), accepting that
  an open handle delays a commit but never shows a reader a missing record.

## Run notes

- A first attempt at the long run used 300,000 flips; it was stopped by hand
  a few seconds in because it would have exceeded the 10-minute limit for a
  background command. It produced no evidence file and is not counted. No
  process from it was left running. The 200,000-flip run replaced it.
- Rust size is now 335 lines (std only): 285 for the brief, 35 for the POSIX
  rename, 15 for the re-read and its counters. Over the ~300-line budget.

---

# Addendum 3 — mechanism of the "file not found" window

- Date: 2026-12-04, same machine (NTFS, Defender real-time protection on).
- Tool: `gapprobe.exe` (`src/gapprobe.rs`, 232 lines, std only, separate from
  `selrec`), harness `run-gapprobe.ps1`. Evidence: `evidence/gap-*.txt`
  (writer summary, per-observer totals, every episode matched against the
  writer's rename calls, and the raw timestamps).
- Method. A writer flips `selection` continuously (same temp + flush + rename
  as `selrec`) and logs the start and end of **every rename call**. Observer
  processes look at `selection` in a tight loop, each in one of three ways,
  and log every run of consecutive failures as one episode with its OS error
  and timestamps. All timestamps are raw QueryPerformanceCounter ticks, so
  they compare across processes.
  - `open`: open + read + validate the content (what `selrec read` does)
  - `attr`: `GetFileAttributesW` (no handle kept)
  - `dir`: `FindFirstFileW` on the name — a directory lookup that never opens
    the file

## Runs

| run | rename | observers | renames (ok) | renames that showed a gap | episodes seen |
|---|---|---|---|---|---|
| A | POSIX | 8 open, 4 attr, 4 dir | 104,384 | 5 | 73 |
| B | POSIX | 4 attr, 4 dir (nobody opens the file) | 108,263 | 1 | 6 |
| C | MoveFileEx | 4 attr, 4 dir | 33,825 (of 111,402 attempts) | 1 | 6 |

480 s each, each run once. B and C ran at the same time in separate
directories on the same volume.

## Findings (measured)

1. **Every missing-name interval lies inside one rename call.** All 85
   episodes are fully contained in a single rename call of the writer. None
   began before a rename started, none outlasted its return, none spanned two
   renames, none occurred while no rename was in progress.
2. **The name itself is absent from the directory.** All three ways of
   looking fail together, with ERROR_FILE_NOT_FOUND (2), during the same
   renames — including `dir`, which never opens the file. For `open`, the
   failing stage is always the open; no read ever failed and no content was
   ever wrong. So this is not an open/handle race.
3. **It does not need anyone to have the file open.** Run B has no opener and
   still shows it.
4. **It is not specific to the POSIX rename.** Run C shows the same thing
   with `MoveFileEx(REPLACE_EXISTING | WRITE_THROUGH)`: one successful rename
   during which 6 of 8 observers saw the name missing for 6.4–7.3 ms.
5. **Shape of one gap.** The name disappears 0.7–2.3 ms after the rename call
   starts and is back 0.6–3.5 ms before the call returns. Observed gap
   lengths: 2.1–9.2 ms. The affected renames took 6.0–10.5 ms; a normal
   rename takes 2.4–2.8 ms (p50). (Addendum 2's read that stayed not-found
   through a 17 ms re-read shows the tail is longer than what these runs
   caught.)
6. **It is rare, and tied to a stall rather than to rename speed alone.**
   7 gap renames in 246,472 successful renames (about 1 in 35,000). Most slow
   renames show no gap: A had 69 renames over 5 ms and 5 gaps; its slowest
   (583 ms) had none. But at the instant of B's gap the unrelated writer of
   run C was also inside a slow rename (10.4 ms), and at C's gap run B's
   writer was too (8.4 ms): both checked cases coincide with something that
   stalls renames across the volume for several ms.
7. **A blocked lookup comes back "not found".** Each `dir` episode is a
   single call that took 3–9 ms and then returned not-found, while `attr` and
   `open` failed fast, hundreds of times, over the same interval.
8. Side result: in run C, 77,577 of 111,402 `MoveFileEx` calls failed with
   ACCESS_DENIED (5) although no observer opens the file — attribute and
   directory polling alone is enough to refuse the replace. This widens
   design finding 1: it is not only open handles that starve `MoveFileEx`.

## Mechanism

What the measurements establish: a replacing rename on NTFS is not atomic
for name lookups. Inside the rename call there is a state in which the
target name is in the directory for neither the old file nor the new one.
Normally that state is too short for a tight-loop observer to catch (no
hit in roughly 35,000 renames by up to 16 observers); when the renaming
thread is held up at that point, the state stays visible for milliseconds
to every lookup in the system.

Inference, not measured: the rename is carried out as "remove the old
entry, then insert the new entry", and the hold-up is a volume-level wait
(log or metadata flush, or a filter driver such as real-time AV). Which of
these it is cannot be seen from user mode and was not investigated; Defender
was on throughout and no run was made with it off.

## Corrections to earlier parts of this file

- Addendum 1 called the window a property of the POSIX rename. It is a
  property of replace-by-rename; `MoveFileEx` has it too (finding 4).
- "MoveFileEx: none in 5.47 M reads" was true but meaningless as evidence.
  Those reads covered only 5,197 successful renames (because the reader kept
  blocking the writer), against a rate of about 1 gap per 35,000 renames.
  The number that matters is renames, not reads.
- Check 1 as written (200 flips) cannot detect this at all, in either mode.

## Consequences for the design

1. **"A reader always gets the old or the new record" does not hold on
   NTFS for a record replaced by rename, with either API.** What holds is
   weaker: a reader gets the old record, the new record, or "not found" —
   and "not found" only while a commit is in progress. Never torn, never
   malformed (over 22 million validated reads across all runs).
2. **The launcher must not treat one "not found" as "no record".** It has to
   re-read for longer than a rename can take. The gap is bounded by the
   rename call, and the rename call is not hard-bounded (583 ms seen once,
   without a gap). The 17 ms re-read of addendum 2 was too short by
   construction. Reusing the existing read cap (8 retries, 1300 ms) for "not
   found" would cover everything observed here by two orders of magnitude; a
   genuinely missing record would then cost 1.3 s before the error, on a path
   that ends in an error anyway. Not run.
3. **Choice of rename API is now a separate question from the gap.** Both
   have the gap. POSIX rename never starved (0 retries in 650,000+ renames);
   `MoveFileEx` is refused by any concurrent open and even by attribute
   polling. On these measurements POSIX rename plus the long re-read is the
   better commit; durability of the POSIX path (no WRITE_THROUGH) is still
   untested.
4. **If "never not-found" is required**, replace-by-rename cannot deliver it;
   the record would need a scheme that never removes the name (not designed
   or tested here).
5. BT-008 FR-6 ("after a kill at any stage the reader gets the old or the
   new record") is unaffected for kills — check 2b stands. The new case is a
   *concurrent* read during a live commit, which FR-6 does not mention.

## Limits

- One machine, one volume, NTFS, Defender on. Nothing here says how other
  filesystems, other AV products or 7th behave.
- 7 gap renames in total; rates and durations are small-sample.
- B and C ran concurrently and loaded each other; that is also what made
  the cross-run coincidence in finding 6 visible. A ran alone.
- Continuous flipping only. A run with one rename at a time (paced) was not
  made: at 1 gap per ~35,000 renames it would need hours.
- The kernel-side cause is inferred, not observed.

---

# Addendum 4 — POSIX rename + 1300 ms re-read of "file not found", long load

- Date: 2026-12-04, same machine. Evidence:
  `evidence/longload-posix-reread1300-{1..4}.json`. Harness:
  `run-longload.ps1` (one writer, several `readloop` reader processes).
- Change: `SELREC_REREAD=long` makes `read` re-read a "file not found" on the
  same schedule it already uses for sharing errors: waits of 20, 40, 80, 160,
  250, 250, 250, 250 ms (8 re-reads, 1300 ms in total) before returning
  `no-record`. Rename is `SELREC_RENAME=posix`. Defaults are unchanged.
  `readloop` also reports the largest number of re-reads any single read
  needed.
- Load: 4 runs at the same time in separate directories on the same volume,
  each 140,000 flips against 6 tight-loop readers (28 busy processes on 32
  cores). Each run ran once; about 11 minutes each.

## Results

| run | renames ok | writer retries | reads | torn/malformed | io errors | **no-record** | reads that hit not-found | recovered | most re-reads in one read |
|---|---|---|---|---|---|---|---|---|---|
| 1 | 140,000 / 140,000 | 0 | 6,906,112 | 0 | 0 | **0** | 40 | 40 | 1 |
| 2 | 140,000 / 140,000 | 0 | 6,898,896 | 0 | 0 | **0** | 20 | 20 | 1 |
| 3 | 140,000 / 140,000 | 0 | 6,759,488 | 0 | 0 | **0** | 25 | 25 | 2 |
| 4 | 140,000 / 140,000 | 0 | 6,785,696 | 0 | 0 | **0** | 20 | 20 | 2 |
| total | 560,000 | 0 | 27,350,192 | 0 | 0 | **0** | 105 | 105 | 2 |

All four runs PASS: every read returned one of the two complete states.

- The window occurred and the re-read was exercised: 105 reads met "file not
  found" (in at least 21 separate renames, judging by the per-reader counts)
  and every one of them went on to return a complete record.
- 95 of those reads recovered on the first re-read (20 ms later), 10 on the
  second (60 ms after the first failure). None needed a third. So the 1300 ms
  budget was used to at most 60 ms; there is headroom of about 20x over the
  worst case seen here.
- The ten reads that needed 60 ms mean the name was still missing 20 ms after
  the first failure — a longer gap than anything in addendum 3 (max 9.2 ms),
  and consistent with the 17 ms re-read of addendum 2 having failed once.
- No commit was delayed: 0 rename retries in 560,000 renames. No temp file
  left behind.

## Cost when the record really is missing

Measured with this mode on an empty directory: `read` returns
`error no-record` after 1359 ms, `decide` after 1317 ms. That is the price of
the re-read: a launch with no record at all is reported about 1.3 s later
than before. It is still an error, and still never a guess.

## Where the commit procedure stands

| procedure | reader gets a missing record | commit starved | evidence |
|---|---|---|---|
| MoveFileEx, no re-read (the brief) | yes, rarely (addendum 3, run C) | yes | 5,197 + 33,825 renames |
| POSIX rename, no re-read | yes, rarely | no | 55,200 + 212,647 renames |
| POSIX rename + 17 ms re-read | yes, once | no | 255,200 renames |
| **POSIX rename + 1300 ms re-read** | **no (0 in 27.35 M reads)** | **no (0 retries)** | **560,000 renames** |

This is the first procedure in this spike that is clean on both sides under
load. It is the one to carry into the design, with these limits:

- It is evidence, not proof: the gap has no hard upper bound (it lasts as
  long as the renaming thread is held up), the longest seen needed 60 ms, and
  the budget is 1300 ms. A stall longer than that would still surface as
  `no-record`.
- "Old or new, never anything else" now holds only for a reader that
  re-reads. Any other reader of `selection` (a `status` command, a test, a
  script) needs the same rule, or must accept a transient "not found".
- Not rerun in this mode: the exclusive-holder contention (check 4), the
  staged kills (2b) and the decision cases (3). The re-read only changes the
  not-found path, so those results should carry over, but that is argued,
  not measured. One visible change: every `no-record` outcome in check 3 /
  check 2b would now take about 1.3 s.
- Durability of the POSIX rename (no WRITE_THROUGH equivalent, no directory
  flush) is still untested.
- One machine, NTFS, Defender on; four runs loading each other.

## Rust size (updated)

`selrec`: 342 lines (285 for the brief; the rest is the POSIX rename path and
the two re-read modes with their counters). `gapprobe`: 232 lines. Both std
only.

---

# Addendum 5 — checks 2b, 3 and 4 rerun with POSIX rename + 1300 ms re-read

- Date: 2026-12-04, same machine. Mode: `SELREC_RENAME=posix`,
  `SELREC_REREAD=long` (the procedure of addendum 4). Harness:
  `run-checks.ps1 -Checks 2b,3,4 -Tag posix-reread1300`. Each check ran once.
  Evidence: `evidence/*-posix-reread1300.json` (earlier evidence files were
  not overwritten).

| check | verdict | result |
|---|---|---|
| 2b Kill at each stage | PASS | 8/8 kills on a paused, live writer; outcomes identical to the MoveFileEx run |
| 3 Decision cases | PASS | 14/14, same outputs; `reason=confirmed-missing` in exactly one case |
| 4 Contention, 5 s exclusive hold | PASS | write failed after the cap with a recorded error; record intact |
| 4b Contention, 1 s hold (supplementary) | PASS | write succeeded after the release, 7 retries |

## Check 2b

| record before | killed at stage | read after | outcome |
|---|---|---|---|
| none | temp created, empty | no-record | no record (nothing written yet) |
| none | content written, not flushed | no-record | no record |
| none | flushed and closed, before rename | no-record | no record |
| none | after rename | `c/a` | new |
| `a/b` | temp created, empty | `a/b` | old |
| `a/b` | content written, not flushed | `a/b` | old |
| `a/b` | flushed and closed, before rename | `a/b` | old |
| `a/b` | after rename | `c/a` | new |

The switch still happens at the rename and nowhere else. As before, a writer
killed before the rename leaves its `selection.tmp.<pid>` behind (6 of 8
cells); `read` and `decide` ignore it.

## Check 3

All 14 cases give the same `read` and `decide` output as in the original
run (table in "Check 3" above). The re-read changes no decision; it only
makes the `missing-file` case (and the three no-record cells of 2b) take
about 1.3 s to report.

## Check 4

| | hold | what happened | retries / cap | write wall time | OS error | record afterwards |
|---|---|---|---|---|---|---|
| check 4 | 5 s | failed after the cap, error recorded | 10 / 10 | 1827 ms (1808 ms waiting) | 32 | `a/b`, intact |
| check 4b | 1 s | succeeded after the release | 7 / 10 | 1079 ms | - | `c/a`, complete |

- Recorded error: `op=write want=c/a rename os_error=32 retries=10 waited_ms=1808`.
- A `read` during the exclusive hold returned `error io:os_error=32` after
  1313 ms — the sharing-violation path, which the not-found re-read does not
  touch.
- No temp file left in either run.

## Status of the chosen procedure

With this addendum every check of the brief has been run on the procedure
"POSIX rename + 1300 ms re-read of not-found":

| check | on this procedure | where |
|---|---|---|
| 1 concurrent flip/read | PASS, 560,000 renames / 27.35 M reads, 0 bad | addendum 4 |
| 2 kill mid-replacement (random delay) | not rerun; vacuous as written | - |
| 2b kill at each stage | PASS 8/8 | this addendum |
| 3 decision cases | PASS 14/14 | this addendum |
| 4 rename contention | PASS (fails cleanly after 1.8 s, record intact) | this addendum |

Still open, unchanged by this rerun: durability of the POSIX rename under
power loss; the cleanup of leftover temp files; the same re-read rule for
any other reader of `selection`; and that all of this is one machine, NTFS,
Defender on.