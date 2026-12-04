# Phase 1, slice 2 — persistence & restore, agent API, audit log, Rust CI

Branch: `feature/rust-persistence` (from develop, after PR #75). Design
sources: `specs/BT-003-session-persistence.md`, `specs/BT-006-config-and-
compatibility.md`, `specs/BT-008-conformance-and-verification.md`, and the
slice-1 code in `rust/` (the coordinator already contains the restore
plan/execute split and a dev-only restore flag — this slice makes restore
a normal-startup behaviour and removes the dev flag's special status).

## Deliverables

1. **Persistence in normal startup** (BT-003):
   - The server loads `sessions.json` from the real config directory on
     startup, using the slice-1 restore plan (pure: no spawns, no writes)
     and executes the restore exactly once, after the listener is bound.
   - `/sessions` answers 503 until restore has been executed, then 200
     (the host rule from the design record).
   - Store writes follow the existing format and the Node behaviour:
     atomic tmp+rename save, previous generation rotated to `.bak`,
     corrupt store quarantined to `sessions.json.corrupt-<timestamp>` and
     logged, restore marker line appended to restored scrollback exactly
     as the Node server does, exited sessions restored as exited, killed
     sessions not restored. Scrollback trimming stays the slice-1 port.
   - The periodic save and the shutdown save behave like the Node
     server's (same triggers: create/destroy/rename/exit + timer).
2. **Agent API** (BT-006): `/api/sessions`, `/api/exec`,
   `/api/transcript` with the current semantics, gated by `api_enabled`
   in config and the existing token; when disabled, the endpoints answer
   as the Node server does.
3. **Audit log**: appends in the current format to the config-dir
   `audit.log` for the events the Node server records (startup, restore
   outcomes, session create/destroy, update-related lines are out of
   scope until Phase 2).
4. **Rust CI job**: a CI workflow job that runs `cargo build`,
   `cargo test`, and the conformance harness's Rust-side checks on
   windows-latest (and ubuntu-latest where the code builds), so the Rust
   results stop being local-only. The harness's Node-side reference runs
   may stay local if CI time becomes a problem — say which in the PR.
5. **Conformance**: extend the harness with restore cases against the
   real store path (temp config dir): server restart → sessions restored
   with marker, exited stays exited, corrupt store quarantined and the
   server starts empty. All slice-1 checks must stay green.

## Out of scope

Trial mode and the update flow (Phase 2), the session guard (Phase 2),
tray/autostart (Phase 3), the tabs UI (#72, its own slice), POSIX PTY
(stub stays). Do not modify the Node implementation.

## Finish

Open a PR `feature/rust-persistence` → develop titled "Phase 1 slice 2:
persistence & restore, agent API, audit log, Rust CI" with the report in
the body (what works, harness verdicts Node vs Rust, known gaps). Do not
merge it. Keep the branch green (`cargo build`, `cargo test`, harness) at
the head.
