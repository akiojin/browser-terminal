# Phase 1, UI slice — session tabs (#72) + BT-003 spec update

Branch: `feature/rust-tabs-ui` (from develop, after PR #76). Sources:
Issue #72 and its refinement comments (the browser model: open tabs are
the auto-restore set; closing a tab ends the session and moves it to
"past sessions"), `specs/BT-003-session-persistence.md`,
`specs/BT-009-rendering.md`. The owner proposed this design himself;
implement it as specified there.

## Deliverables

1. **BT-003 spec update** (in this same branch, its own commit): the
   store distinguishes the **open-tab set** from **past sessions**.
   - Open tabs = the auto-restore set. A tab whose shell exited on its
     own still restores as a tab (exited state).
   - Closing a tab ends the shell (if alive) and moves the session to
     past sessions: name, scrollback, created/last-active timestamps are
     kept; past sessions are NOT auto-restored.
   - Past sessions live behind a dedicated dialog: **reopen** (the kept
     scrollback opens as a new tab with a fresh shell) and **delete**
     (the only destructive action, only inside the dialog).
   - Retention cap for past sessions: the issue left this undecided.
     Implement it as one named constant with a concrete default and flag
     it in the PR body as an owner decision point — do not bury it.
2. **Store extension** (Rust server): persist the open-tab set and past
   sessions in the existing store, keeping the current format version
   rules (BT-006): existing fields unchanged, the extension additive,
   and a store written by this version still loads after a downgrade to
   the slice-2 build without losing the open sessions (past sessions may
   be dropped by the old reader — say so in the PR if true).
3. **ui.html — replace the session listbox with a tab bar**:
   - One tab per open session: name + live/exited state, active tab
     highlighted, a **+** button (new session), an **×** on each tab
     (close = end session, per above). The "Kill session" action is
     abolished — the × is the only end gesture.
   - The header title and the `?session=` parameter follow the active
     tab. Switching tabs switches the attached session.
   - A "past sessions" affordance opens the dialog (list with name and
     timestamps, reopen and delete per entry).
   - Keep the current visual language of ui.html (layout, colours,
     typography) — this is a surface change, not a redesign. The UI must
     keep working against the slice-2 protocol; any protocol addition
     (e.g. listing past sessions, reopen) goes through the coordinator
     like everything else.
4. **Playwright (headless) coverage** in the conformance harness: tab
   create / switch / close; close ends the shell and the session appears
   in past sessions; reopen brings the scrollback back as a new tab;
   delete removes it; after a server restart exactly the open tabs are
   restored; the title follows the active tab. All earlier harness
   checks stay green.

## Out of scope

The updater / session guard (Phase 2), tray (Phase 3), retention-cap
final value (owner decision — see 1), Node implementation changes.

## Finish

Open a PR `feature/rust-tabs-ui` → develop titled "Phase 1 UI slice:
session tabs (#72) + BT-003 past-sessions model" with the report in the
body (what works, harness verdicts, the retention-cap decision point,
known gaps). Do not merge it. Keep the branch green (`cargo build`,
`cargo test`, harness) at the head.
