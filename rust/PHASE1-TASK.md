# Phase 1, slice 1 — Rust server skeleton the current UI can drive

Branch: `feature/rust-phase1` (from develop). Design sources: `specs/`
(BT-001…BT-009), `~/workspace` design record summaries in the spike RESULTS
files under `rust/spikes/` on `feature/rust-phase05-spikes`, and the spike
verdicts listed below. This slice is the first product code of the Rust
replacement (v0.5.0) — not a spike. Follow the repo's test discipline:
tests first or alongside, and the conformance harness is part of the
deliverable, not an afterthought.

## Spike verdicts this slice must build on

- **PTY (S5)**: call ConPTY directly with creation flags **0** (matches
  node-pty). Do NOT use portable-pty (its hard-coded INHERIT_CURSOR makes
  the shell emit nothing until the client answers a cursor query). After
  the shell exits, call ClosePseudoConsole and drain to EOF — the drained
  tail (≈19 bytes) is part of the stream.
- **Japanese output (S5 / Issue #73)**: the garbling is the console output
  code page, not the PTY. At session start, ensure the session's output
  encoding is UTF-8 (for pwsh, `[Console]::OutputEncoding` set to UTF-8
  persists across prompts). Conformance must compare the actual rendered
  string — garbled output is still valid UTF-8.
- **Spawn (S2)**: not exercised in this slice (no updater yet), but do not
  structure process spawning in a way that contradicts it.

## Deliverables

1. **Crate skeleton** under `rust/` (single crate, modules):
   - `coordinator`: a single-owner actor that owns all session state
     serially; HTTP/WS handlers send it commands and never mutate state
     directly.
   - `pty`: the `Pty` trait + the Windows ConPTY implementation (direct
     API, flags 0). Blocking PTY I/O stays off the async runtime.
   - `server`: axum HTTP+WS — `GET /` serves the repo's current `ui.html`
     **unchanged** (read the file from the repo at runtime in dev, and say
     how release packaging will embed it), `GET /version`, and the WS
     endpoint speaking the **current protocol exactly**: hello /
     `hello.restored`, replay delivered as **one binary WS message**,
     exactly one `replay_end`, input, resize — message order and
     boundaries identical to the Node server (specs BT-003/BT-006).
   - `config`: read the existing `config.toml` (token, port) from the
     existing config directory; the token check behaves like the Node
     server's.
   - `scrollback`: the current trimming algorithm (port the semantics of
     `src/scrollback.js`: UTF-8 boundaries, VT parser state, alt-screen
     entry retention) — not a naive byte cap.
2. **One working session end to end**: create a session (pwsh), attach
   from the real ui.html, type commands, see output, resize — on Windows.
   Multiple sessions are not required in this slice if the coordinator's
   shape already supports them; state which.
3. **Conformance harness, runnable on Windows** (the current Node suites
   skip win32 — this harness must not):
   - Protocol checks (script or test binary): connect over WS and assert
     the hello shape, replay = one binary message, exactly one
     `replay_end`, input→output round-trip, resize effect, `/version`
     shape. Run it against BOTH the Node server (reference) and the Rust
     server; report the verdicts side by side.
   - Playwright (headless): open the Rust server's page, create a session,
     run `echo hello` and assert the text renders; run a command printing
     `日本語 テスト` and assert the rendered string matches exactly.
4. **Unit tests**: cargo tests for scrollback trimming, porting the cases
   from the Node scrollback tests; coordinator command handling tests as
   feasible.

## Out of scope for this slice

Persistence/restore (sessions.json), the updater, the tray, the
launcher/slots, the tabs UI (#72), the session guard. Do not delete or
modify the Node implementation.

## Finish

Open a PR `feature/rust-phase1` → develop titled "Phase 1 slice 1: Rust
server skeleton + Windows conformance harness" with a report in the body:
what works, the harness verdicts (Node vs Rust), the known gaps. Do not
merge it. Commit and push as you go; keep the branch green
(`cargo build`, `cargo test`) at the head.
