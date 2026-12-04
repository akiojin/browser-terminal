# S4 spike — launcher (entry binary) replacement

Throwaway verification spike for browser-terminal's Rust rewrite (v0.5.0).
Design source: `specs/BT-001-launcher-and-startup.md` — the fixed launcher is
never touched by normal self-updates; it is replaced only by an explicit
command, **one entry binary at a time**, so the other entry can always still
start the product and recover an interrupted replacement. Windows has two
entries: `bt.exe` (console) and `btw.exe` (GUI subsystem). Work in this
directory only. Std-only Rust, ≤ ~300 lines.

## Build

- Two entry stubs, `bt.exe` and `btw.exe`, built from one source with a
  compiled-in version string (start with version `L1`). An entry does only
  this: append a line to `entry.log` (own file name, own launcher version,
  pid), then start `product-stub.exe` from the sibling `slots\a\` directory,
  passing through a `BT_LAUNCHER_VERSION` environment variable with its own
  version, and (console entry) wait for it and relay its exit code.
- `product-stub.exe`: appends a line to `product.log` (pid, the
  `BT_LAUNCHER_VERSION` it received), prints `product ok`, exits 0.
- A replacement script (PowerShell, ASCII) `replace-entry.ps1` that replaces
  ONE entry with a new build (version `L2`) by the candidate procedure:
  rename the running-path file to `<name>.old`, copy the new file into
  place, verify it launches, then remove `.old`. The script must expose
  stage pauses (an environment variable like `REPLACE_PAUSE_AT=<stage>`)
  so the kill checks can stop it between stages — the same hook pattern as
  spike S3's check 2b.
- Rebuilds with version `L2` for both entries, kept in a `v2\` subfolder.

## Checks

1. **Rename while running.** Start `bt.exe` (it waits on the product stub —
   make the stub sleep ~10 s for this check via an argument). While it is
   running, rename its file and copy the `L2` build into place. PASS = the
   running entry is unaffected (its product completes, exit code relayed),
   and a fresh launch afterwards reports launcher version `L2`.
2. **Kill at every replacement stage.** For each stage boundary the script
   exposes, kill the replacement script mid-replacement (Stop-Process
   -Force on the script's pid, using the stage hooks — not random timing).
   After each kill: PASS = at least one of the two entry paths exists and
   launches the product stub successfully, and the state is explainable
   from the files present (which entry is old, which is new, any `.old` or
   partial copies named in the report).
3. **Sibling recovery.** Put `bt.exe` into a broken state (its path holds a
   truncated copy of the L2 build — half the bytes). PASS = `btw.exe` still
   launches the product stub, and the broken entry's failure mode is a
   clean OS error (record it), not a hang or a half-started product. Then
   swap roles and repeat.
4. **Coherence after interrupted replacement.** Using one kill point from
   check 2 that leaves a mixed state, run the replacement script again to
   completion. PASS = it converges: both entries end at `L2`, launches
   through both entries report `L2`, and no `.old` or temp files remain.

## Rules

- This directory only; kill only pids you started, by exact pid; never
  touch the real bt installation or its Run key value.
- Scripts ASCII-only.
- A failed check stays failed with its evidence; if the candidate procedure
  is wrong, say what procedure the evidence supports instead.

## Finish

Write `RESULTS.md`: per-check verdicts with evidence (the entry/product
log lines, the file states after each kill), the replacement procedure as
proven (or the corrected procedure the evidence supports), and the Rust
line count. Commit (`spike(s4): launcher replacement results`), push, and
print a summary.
