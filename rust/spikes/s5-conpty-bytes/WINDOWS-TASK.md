# S5 spike — ConPTY byte streams: portable-pty vs direct ConPTY vs node-pty

Throwaway verification spike for browser-terminal's Rust rewrite (v0.5.0).
Design sources: `specs/BT-008-conformance-and-verification.md` (spike S5) and
`specs/BT-009-rendering.md`. The Rust server must spawn shells on Windows
ConPTY. Two candidate implementations exist — the `portable-pty` crate
(which hard-codes ConPTY creation flags, including INHERIT_CURSOR) and
direct ConPTY API calls with flags 0 — and the incumbent Node product uses
node-pty. This spike compares the **raw byte streams** the three deliver
for the same scripted session and decides the implementation. Work in this
directory only.

## Build three harnesses

Each harness spawns the same shell session under a PTY, drives the fixed
script below, and writes the raw output bytes to a file (plus a small JSON
summary: byte count, SHA-256 of the stream, spawn/exit facts).

- `pty-portable`: Rust with the `portable-pty` crate (this spike may use
  crates — it exists to measure one).
- `pty-direct`: Rust calling ConPTY directly (CreatePseudoConsole with
  input/output pipes and creation flags 0) via FFI.
- `pty-node`: a small Node script using `node-pty` (the current product's
  dependency; install it locally in this directory if needed).

## The fixed session (identical for all three)

Shell: `pwsh -NoProfile` (PowerShell 7). Initial size 80×24. Steps:

1. At the prompt, run a command that prints plain ASCII lines.
2. Run a command that prints `日本語 テスト` (Japanese output through the
   PTY — see also the native-exe case below).
3. Run a small script that writes escape sequences directly: clear screen,
   home, draw a box with line-drawing characters, position the cursor and
   overwrite part of the box (a repaint), then move on.
4. Resize the PTY to 120×30, then run a command that prints the new width
   (so the stream shows how the resize was handled).
5. Exit the shell; record how the stream ends and the exit code.

Drive the steps by writing to the PTY input with fixed delays; keep the
delays identical across harnesses. Prompts and echo are part of the stream —
that is fine, they are part of what is being compared.

## The native-exe Japanese case (Issue #73)

A tiny Rust exe `jp-print.exe` that prints `日本語 テスト` and exits. Run it
under each harness twice: console code page 932 and code page 65001
(`chcp` before running it). Record the exact bytes the harness delivers
for that line in each case, and whether they decode as valid UTF-8 for the
printed string.

## Comparison and verdict

- Compare the three streams step by step: byte-identical, or characterize
  every differing region (which step, what bytes, which implementation
  added/dropped/changed what — especially anything attributable to
  INHERIT_CURSOR or other creation flags, and the end-of-stream behaviour).
- RESULTS.md states: which implementation matches the node-pty reference
  most closely; whether portable-pty's hard-coded flags cause an
  observable difference; the Japanese-output result per implementation and
  code page; and a recommendation for the product (BT-009 / Phase 1),
  including any flag or handling the product must add itself.
- Timing/dynamic bytes (timestamps do not appear in a PTY stream, but
  prompt rendering may vary run to run): run each harness twice and note
  which differences are run-to-run noise vs implementation differences.

## Rules

- This directory only; kill only pids you started, by exact pid.
- Scripts ASCII-only (build the Japanese strings from code points in
  scripts; the Rust/Node sources may carry them as UTF-8 literals).
- Report differing bytes as evidence (offsets + hex excerpts in RESULTS.md
  or evidence files); "identical/different" without the regions is not a
  result.

## Finish

Write `RESULTS.md` with the comparison table, the differing regions, the
Japanese-case table, and the recommendation. Commit
(`spike(s5): ConPTY byte-stream results`), push, and print a summary.
