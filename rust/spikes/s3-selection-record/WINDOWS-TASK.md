# S3 spike — selection record: atomic replacement and interruption

Throwaway verification spike for browser-terminal's Rust rewrite (v0.5.0).
Design sources: `specs/BT-001-launcher-and-startup.md` (the selection record:
two lines — confirmed slot / previous slot or empty; commit = one replacement
after the slot contents are persisted) and `specs/BT-008-conformance-and-verification.md`
(spike S3). Work in this directory only. Std-only Rust, ≤ ~300 lines.

## Build

One binary, `selrec.exe`, with subcommands that exercise the record exactly
as the product will:

- `write <dir> <confirmed> <previous|->`: write the record for directory
  `<dir>` by the product procedure: write the full new content to a temp
  file in the same directory, flush it, then rename it over `selection`
  (MoveFileEx REPLACE_EXISTING | WRITE_THROUGH). If the rename fails with a
  sharing/access error, retry with a bounded cap (state the cap you chose
  and the backoff), then fail with a recorded error — never truncate or
  rewrite the existing record in place.
- `read <dir>`: parse and print the decision inputs: `confirmed=<slot>`,
  `previous=<slot|none>`, or a specific error. Rules: unknown slot name,
  `confirmed == previous`, or non-UTF8 garbage = malformed error (never
  guess); a missing second line or `-` = no previous (valid); a missing
  file = a distinct "no record" error.
- `decide <dir>`: the launcher's pure decision: given the record and which
  slot directories actually exist on disk, print one of:
  `boot confirmed <slot>`, `boot previous <slot> reason=confirmed-missing`,
  or `error <reason>`. (No processes are launched in this spike; the
  decision function is the deliverable.)

Slots are the single letters `a`, `b`, `c`.

## Checks

1. **Concurrent flip/read integrity.** A writer process flips the record
   between two valid states (e.g. `a/b` and `c/a`) 200 times via `write`;
   a reader process loops on `read` for the whole run and validates every
   result. PASS = every read is one of the two complete valid states; zero
   torn, zero malformed, zero transient errors surfaced after the retry
   policy.
2. **Kill mid-replacement.** Repeat 20 times: start a `write`, kill the
   writer process (Stop-Process -Force) after a random 0–50 ms, then `read`.
   PASS = every post-kill read returns either the complete old state or
   the complete new state (or "no record" only if the kill landed before
   the very first successful write of the iteration sequence — track and
   report which), never a torn or malformed record.
3. **Decision cases.** Set up slot directories and records for: normal
   (confirmed exists), confirmed directory deleted, previous directory
   deleted (confirmed exists), both deleted, and each malformed variant
   from the `read` rules. PASS = `decide` prints the specified outcome for
   every case, with `reason=confirmed-missing` exactly in the
   confirmed-deleted case.
4. **Rename contention.** A helper process holds `selection` open with an
   exclusive (no-share) handle for ~5 s. During the hold, run `write`:
   PASS = the write either succeeds after the hold is released (within its
   retry cap) or fails with a recorded error after the cap — and in both
   cases the pre-existing record still reads back intact afterwards. Report
   which of the two happened, the cap, and the total wait.

## Rules

- This directory only; kill only pids you started, by exact pid.
- Scripts ASCII-only; paths relative or via `$env:USERPROFILE`.
- Failed checks stay failed in the report with their evidence; do not tune
  the procedure mid-spike to make a check pass (if the procedure itself is
  wrong, say so in RESULTS.md as a design finding).

## Finish

Write `RESULTS.md`: per-check verdicts with the numbers (reads total /
torn / malformed for check 1; per-iteration outcomes for check 2; the case
table for check 3; the contention outcome, cap and wait for check 4), the
retry policy you implemented (cap + backoff), and the Rust line count.
Commit (`spike(s3): selection record results`), push, and print a summary.
