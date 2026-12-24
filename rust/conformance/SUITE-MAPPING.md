# Former Node suites → conformance harness: the mapping (BT-008 FR-10, FR-11)

What each assertion group of the former Node implementation's suites
verified, and where the same thing is verified against the Rust server.
The Node implementation has been removed from the repository: the harness
checks the Rust server only, and the `tests/…` files and line numbers of
the Node suites named below are those of the last revision that had them.
This file is the record that nothing those suites covered was dropped
unnoticed. (The four integration suites of the Node server — `server-api`,
`session-features`, `session-persistence`, and the server part of
`session-store` — were POSIX-only and skipped on win32; the harness runs
on Windows, Linux and macOS.)

Classes: **H** a harness check (id); **U** a Rust unit test; **NA** not about
the server core (Node-internal, page-only, or a later phase); **PART** partly
covered — what is missing is in the note.

Check ids: P/A/R `protocol.js`, X `persistence.js`, U `ui.js`, F
`features.js` (with R01–R08 of `resume.js`), W `shells.js`, H `heavy.js`,
O `posix.js`.

Removed with the Node implementation, because they ran both servers side
by side: S01 (scrollback trim parity of `src/scrollback.js` and the Rust
binary — the cut point is now pinned by the `scrollback.rs` unit tests
alone), T01/T02 (the store handed back and forth between the two servers)
and T03 (a store with past sessions read by the Node server). What they
showed of the Rust server alone is still checked: a store in the Node
server's format is restored (the fixture of R01–R05 and X08), a store
without `past_sessions` that holds an exited tab is restored (X03), and
what a restored server saved is restored again (X07).

## Gaps found by the mapping, and what filled them

| # | Gap (before this work) | Now |
|---|---|---|
| 1 | `POST /perf`: not in Rust, no check | ported; F03, F04, F05 + unit tests |
| 2 | AT-PTY-2 (repaint / marker and a later clear) on real ConPTY against Rust | H07, H08 — through the real page, not a simulated repaint |
| 3 | Idle timeout: not in Rust, no check | NOT ported, by the owner's decision of 2026-12-05 (not in 0.5.0; BT-003 FR-34). F06 checks that the key is read past: a silent session stays, on the wire and in the page |
| 4 | Restore of a stream cut inside an OSC; newline-terminated tail, end to end | H09 |
| 5 | A shell that cannot be started | F13 |
| 6 | `scrollback_bytes` end to end (replay and transcript) | F09, H01 |
| 7 | The process itself: refused starts, graceful stop | F14, F15, F16, F17. Not run: a start with NO config (it would write the real config directory and bind 17337) |
| 8 | Config keys the harness never set (`machine_label`, `persist_sessions`, `audit_log`) | F09, F10 |
| 9 | OSC 7 → `{"type":"cwd"}` | F18 |
| 10 | `/version` equals the build's version | F11 |
| 11 | Small wire cases (wrong token on `/`, wrong methods, exec without a session, upgrade on another path, empty `session=`, name edge cases, DELETE by query token, malformed frames, abrupt disconnect, 20 KB frame, the console line) | F11, F12 |
| 12 | POSIX only: login shell reads `~/.bash_profile`; cwd read back from the OS | filled — `posix.js`, run on Linux and macOS: O01 (login + interactive shell, the profile is read), O03 (cwd read back from the OS without OSC 7: the list, the message to attached clients, hello, the store), O04 (the store is mode 0600); and O02, O05–O08 beyond the Node suites (own terminal, the shell process ends with its session, output right before an exit, `$SHELL`, a shell that cannot be started) |

Beyond the Node suites (asked for by the task, not a port): the past-session
transcript (F01, F02), the other Windows shells (W01–W08), large output, a
client that stops reading and loses nothing (H02; the backlog files, F19),
resize storms (H01–H05).

Still PART or open after this work:

- ws: input/resize/binary after shell exit leaves server responsive (433-448) — Rust closes the socket at exit, so the Node scenario cannot occur as written
- config: missing config is created; token >= 32 hex; mode 0600; token authorizes (486-497) — NOT RUN by the harness: a start with no config would create one in the real config directory and bind 17337. Mode 0600 is POSIX-only and not set by Rust
- shellArgs: login startup file is read (242-254) — Rust uses `-l -i` (pty/mod.rs:229); untested. NA on Windows

No check pins a known FAIL at present (see `../README.md`): H06 (the
page, Issue #84) and H10 (the marker bytes, Issue #80) did, and are plain
checks since the fixes.

## 1. tests/server-api.test.js

| Node test (line) | aspect | class | harness check / unit test | note |
|---|---|---|---|---|
| main: server listening (136) | start line | H | lib.startServer waits for `listening` | |
| main: pty self-check passed (137) | `pty spawn self-check: ok` in log | NA | — | node-pty spawn-helper (Node-internal) |
| main: api enabled announced (138) | stdout `agent API: enabled` | H | F11 |  |
| http: / without token 401 + gate text, no perf field (141-145) | token gate | H | P03 | |
| http: /?perf=1 -> 401, hidden field (146-149) | gate carries what was asked for (`next`: perf=1, the session), by POST to `/auth` — an intended difference (BT-006 FR-24 item 12, Issue #240) | H | P03; U `server.rs the_gate_form_carries_what_was_asked_for_and_no_token` | |
| http: / wrong token 401 (150) | wrong Bearer on `/` | H | F11; P01, P03 |  |
| http: / Bearer 200, html contains "browser-terminal" (152-154) | UI served | H | P04 (byte-identical, query token) | |
| http: raw Authorization / query token on `/` (155-158) | 3 token forms | H | P02 (on /version), P04 (query on /); U `config.rs token_check_matches_the_node_server` | |
| http: /sessions 401 / 200 `[]` (161-165) | list | H | P13 (401), P06 (empty list) | |
| http: /version 401/200, version == package.json, pid (166-175) | version | H | P01, P02; F11 (the value equals the build's version) |  |
| http: unknown path 404 (178) | 404 | H | P05 | |
| http: POST /sessions 404 (180), PUT / 404 (182) | wrong methods | H | P05; F11 |  |
| kill: no token 401, unknown id 404 (186-189) | DELETE irregulars | H | P19 (401; second delete 404) | |
| perf: 4 irregular + success + log line (192-202) | POST /perf | H | F03 (wire), F04 (unwritable log), F05 (the page, `?perf=1`); U `perf.rs *`, `server.rs perf_*` | intended difference: the file is in the config directory (BT-006 FR-15) |
| api: list without token 401 (205) | | H | A01 | |
| api: create invalid JSON 400 before auth (207) | | H | A05, P21; U `server.rs the_agent_api_is_404_while_disabled` | |
| api: create wrong body token 401 (209) | | PART | A01 (wrong body token on /api/exec; no token on /api/sessions) | a wrong token in the BODY of `POST /api/sessions` itself is not sent by the harness: the two routes share the token check (`server.rs`), but that route is not checked on its own |
| api: create 200, name, alive (211-215) | | H | A02 | |
| api: create without name -> shell-N (218-221) | | H | A02 | |
| api: list contains created (223-227) | | H | A02 | |
| api: exec unknown session 404 (229) | | H | A05 | |
| api: exec without `session` field 404 (231) |  | H | F11 |  |
| api: exec invalid JSON 400 (233) | | H | A05 | |
| api: exec 200 `ok:true` (235-237) | | H | A03 | |
| api: transcript 200, eventually has output (243-250) | | H | A03 | |
| api: transcript since=999999 -> "" (251) | | H | A04 (since = newest seq -> "") | |
| api: transcript unknown 404 / no session 404 / no token 401 (253-258) | | H | A04, A01 | |
| api: transcript strips ANSI (261-267) | | H | A03 (`no ESC`) | |
| api: strips OSC-ST, charset, ESC-char -> "XYZW" (271-277) | stripAnsi families | U | `transcript.rs strips_what_the_node_server_strips` | |
| sessions: cwd follows `cd /tmp` via OS readback (281-289) | /proc (Linux) / lsof (macOS) | NA/GAP | — | Rust has no OS readback (only OSC 7). Node has none on win32 either. Whether dropped on purpose for Linux/macOS: not determined |
| sessions: OSC 7 pushes `{"type":"cwd","cwd":"/usr"}` to attached clients (295-298) | cwd message | H | F18 (wire, list, later hello, Tabs panel and page title; unusable reports ignored); U `coordinator.rs an_osc7_report_updates_the_cwd_and_notifies_once`, `osc7.rs *` |  |
| sessions: exited shell alive=false (302-311) | exit | H | P18 (the tab is closed; a past session) | differs from the Node suite on purpose: BT-003 FR-32 |
| api: exec on exited -> 410 (313) | | H | A05 (404: the exit closed the tab) | U `coordinator.rs exec_refuses_a_missing_or_exited_session` (410 path = shell ended by the product) |
| kill: exited session destroyed 200, second 404 (314-317) | | H | P19 | |
| ws: upgrade to `/nope?token=` never opens (322-329) | upgrade on unknown path | H | F11 |  |
| ws: upgrade without token 401 (333-340) | | H | P06 | |
| ws: new session announced, shell-N (343-345) | hello | H | P07 | |
| ws: JSON input / plain text / binary (348-353) | input forms | H | P08, P09 | |
| ws: connection survives malformed frames (357-363) | `{not json at all`, `{"nope":true}`, `{"type":"input","data":42}`, `{"type":"input"}`, `{"type":"mystery","data":"x"}` then a command still works | H | F12; P10; U `server.rs unusable_control_frames_are_swallowed…` |  |
| ws: valid resize applies; irregular ignored (366-376) | resize | H | P10 (rows 0, rows "x"); U adds -1, missing, 1e9 | |
| ws: line for audit produced output (380-381) | | H | P22 | |
| ws: backspace-edited line `echo abc\x7f\x7fZ` -> `aZ` (387-388) | DEL passes to shell | U | `audit.rs typed_input_becomes_lines` (audit buffer) | shell-side editing is the shell's own |
| ws: server unaffected by `ws.terminate()` (392-396) | abrupt client | H | F12; H02 (a client that stops reading: kept, and served everything once it reads again — BT-006 FR-25) |  |
| ws: second client same id, replay, fan-out (400-404) | reattach | H | P14, P15 | |
| ws: unknown session -> no_such_session + close (407-410) | | H | P16 | |
| ws: `name=` honoured (413-414) | | H | P20 | |
| ws: `session=` (empty) creates new (415-416) |  | H | F11 |  |
| ws: 20 KB input frame processed, server responsive (420-423) | large input | H | F12 |  |
| kill: live session destroyed, socket closed (426-428) | | H | P19 | |
| ws: input/resize/binary after shell exit leaves server responsive (433-448) | post-exit input | PART | X05 (typing into restored-exited produces nothing); U `coordinator.rs input_for_an_unknown_session_is_dropped` | Rust closes the socket at exit, so the Node scenario cannot occur as written |
| audit: api and ws lines in audit.log (452-458) | | H | P22, A06 | |
| api disabled: list/create/exec 404; /sessions 200 (469-476) | | H | P21, P05 | |
| config: missing config is created; token >= 32 hex; mode 0600; token authorizes (486-497) | first start | PART | U `config.rs creates_a_missing_config_that_reads_back` (64-char token, reads back) | NOT RUN by the harness: a start with no config would create one in the real config directory and bind 17337. Mode 0600 is POSIX-only and not set by Rust |
| config: invalid TOML exits 1, log has `failed to load config` (504-507) |  | H | F14; U `config.rs invalid_toml_is_an_error` |  |
| config: empty token exits 1, log has `empty token` (512-515) |  | H | F14; U `config.rs empty_or_missing_token_is_an_error` |  |
| bind: second server on same port exits 1, `failed to bind` (520-526) |  | H | F14 | intended difference: Rust binds before it restores, so a refused start starts no shell (BT-006 FR-24) |
| signal: SIGINT exits 0 (533-536) |  | H | F15 (Ctrl+C on the console), F16 (during a restore), F17 (with a stalled client under load); U `coordinator.rs shutdown_*` | Windows: Ctrl+C is delivered by `ctrl-c.ps1` |
| audit: custom relative `audit_log` honoured (541-551) |  | H | F09; U `audit.rs the_log_path_follows_the_config` |  |
| scrollback: replay trimmed to cap; live saw more (640-655) | `scrollback_bytes = 300` | H | F09; U `coordinator.rs the_replay_is_trimmed_at_a_parser_ground_point…` |  |
| badshell: server starts; create 200; session alive=false; exec 410 (573-588) | `shell = "/nonexistent/bt-shell"` | H | F13 (wire and the page); U `coordinator.rs a_failed_spawn_*`, `conpty.rs a_missing_program_is_an_error_not_a_session` | differs from the Node suite on purpose: the session is refused (500 / `session_create_failed`), not created without a shell |
| perf500: perf.log is a directory -> 500 (609-611) |  | H | F04 |  |
| transcript: old entries trimmed past 4x cap (618-633) | `scrollback_bytes = 200` | H | F09; H01; U `transcript.rs the_oldest_entries_go_once_the_limit_is_passed` |  |

## 2. tests/server-hardening.test.js

Despite the name, this file tests only `src/spawn-helper.js` (node-pty `spawn-helper` exec-bit repair and the boot PTY probe). It makes no HTTP request.

| Node test (line) | aspect | class | harness / unit | note |
|---|---|---|---|---|
| find: * (41-48) | findSpawnHelpers | NA | — | Node-internal (node-pty prebuilds) |
| repair: * (57-70, 75-83) | chmod repair, logging, failed chmod | NA | — | Node-internal |
| probe: * (88-111) | probePtySpawn with injected spawn | NA | — | Node-internal |
| real: * (117-124) | real node-pty resolves, /bin/true spawns | NA | — | nearest Rust equivalent: `conpty.rs output_arrives_without_a_client…`, A03 |
| irregular: * (131-173) | vanished helper, throwing drain, /usr/bin/true | NA | — | Node-internal |

## 3. tests/session-features.test.js

| Node test (line) | aspect | class | harness / unit | note |
|---|---|---|---|---|
| osc7: * / osc7 tracker: * (31-43) | OSC 7 parsing, split sequences | U | `osc7.rs payload_parsing`, `readers.rs osc_7_says_where_the_shell_is_ended_by_bel_or_st` (every split), `a_directory_that_was_cut_is_not_used` | |
| proc: / lsof: (48-55) | OS cwd readers | NA | — | not in Rust (see §1 cwd row) |
| idle: * / sweep: * (60-71) | `idleTimeoutMs`, `isIdle`, `sweepIntervalMs` | NA (not in 0.5.0) | — | the idle timeout is not part of the Rust server (BT-003 FR-34, owner's decision of 2026-12-05) |
| plist: / unit: / plan: (76-104) | service helper | NA | — | autostart/service helper: BT-005 (Phase 3) |
| ui: cwd label / title: / machine label: / basename: / option: / ui: element present (109-179) | ui.html helpers | NA | — | page-only (no server) |
| config: machine_label parsed / absent (191-194) | config parse | U | `config.rs machine_label_overrides_the_hostname`, `missing_keys_take_the_defaults` | |
| machine: * (196-204) | label resolution: trim, blank -> hostname | U | `config.rs machine_label_overrides_the_hostname` | non-string label (42): Rust reads a TOML integer as its text ("42"); Node `resolveMachineLabel` falls back to hostname only for a non-string *object field* — at config level Node also does `String(raw)`; same result |
| shellArgs: * (210-215) | spawn args | U+H | `pty/mod.rs powershell_gets_the_utf8_output_setting`, `cmd_gets_the_utf8_code_page`, `a_forward_slash_path_goes_onto_the_command_line_with_backslashes`; W01–W08 (Windows PowerShell 5.1, cmd.exe) | intended difference (#73, BT-006 FR-24) |
| winShell: * (219-237), shell: bare name (361-367) | Windows shell resolution | U | `pty/mod.rs config_shell_wins_as_is`, `pwsh_is_preferred_then_powershell`, `falls_back_to_the_stock_location_then_the_bare_name` | |
| shellArgs: login startup file is read (242-254) | bash `-l -i` reads ~/.bash_profile | GAP (POSIX only) | — | Rust uses `-l -i` (pty/mod.rs:229); untested. NA on Windows |
| trim: * (259-290) | scrollback cut point | U | `scrollback.rs` (one test per case) | |
| trim: replayed alt state / frame matches live (292-308) | trimmed bytes through TermCore | U | `scrollback.rs` (the cut point); the TermCore half is page-only | |
| trim: irregular scanner paths (315-356) | DCS/SOS/PM/APC, charset, ESC #, doubled ESC, RIS, fallbacks, null/empty | U | `scrollback.rs string_sequences_are_consumed_like_osc` … `empty_buffer_is_tolerated` | `null` buffer: JS-only |
| integration: server started; idle timeout announced (406-408) | `idle_timeout_minutes = 0.05`; log `session idle timeout` | H (intended difference) | F06 | Rust announces nothing: it has no idle timeout (BT-006 FR-24 item 4) |
| integration: /perf 401 / 200 / one line / server_ts / body kept / bad JSON 400 / nothing appended (412-435) | POST /perf | H | F03 |  |
| integration: gate /?perf=1, /, /?perf=0, authorized /?perf=1 200 (441-454) | gate | H | P03; F05 (the page opened with `?perf=1` and the token) |  |
| integration: session created, cwd == homedir (456-461) | | H | A02, P07 | |
| integration: bogus id -> no_such_session, closed (465-478) | | H | P16 | |
| integration: destroying a session closes its socket (482-499) | DELETE with `?token=` query | H | P19; F11 (`?token=`) |  |
| integration: cwd follows `cd /` in the list (501-513) | OS readback | NA/GAP | — | as §1 |
| integration: idle session closed; `closing idle session` logged (516-523) | idle sweep | H (intended difference) | F06 | Node closes the silent session; Rust keeps it open, on the wire and in the page, with no note, no `closed` message, no audit line (BT-003 FR-34, AC-21) |

## 4. tests/session-persistence.test.js

| Node test (line) | aspect | class | harness / unit | note |
|---|---|---|---|---|
| rename: hello unnamed, shell-1 (147-148) | | H | P07 | |
| rename: PATCH 200, trimmed, label unchanged (150-154) | | H | P17 | label-unchanged not asserted literally (P17 checks keys + user_name) |
| rename: list shows user name (156-157) | | H | X03 | |
| rename: reattach hello carries the name (160-161) | | H | X04, R02 | only after a restart; same-run reattach: U `coordinator.rs` hello text |
| rename: capped at 64 chars (165-167) |  | H | F11; U `restore.rs user_names_are_sanitized` |  |
| rename: `""` clears to null (168-170) |  | H | F11; P17 |  |
| rename: null accepted (171-172) | | H | P17 | |
| rename: unknown 404 / no token 401 / non-string 400 / bad JSON 400 / array 400 (175-184) | | H | P17 | |
| machine: hello carries configured `machine_label = "test-box"` (782-791) |  | H | F09 |  |
| machine: hello defaults to hostname (795-803) | | H | P07 | |
| persist: output in transcript; rename ok (202-210) | | H | X01 | |
| persist: sessions.json written **on shutdown (SIGTERM)**, 1 record, id, user_name (212-217) | graceful-stop snapshot | H | F15 (the final snapshot after Ctrl+C); X01 |  |
| persist: `restored 1 session(s)` on stdout (222) | | H | X06 (audit log line; Rust also prints it) | stdout itself not asserted |
| persist: restored list: same id, user name, alive (223-227) | | H | X03 | |
| persist: hello carries restored name; scrollback replayed; marker replayed (229-233) | | H | X04 | |
| persist: restored shell executes commands (236-242) | | H | X04, R04 | |
| persist: kill ok; killed session not resurrected (245-254) | | H | X01 (killed one not in store), X03 (restored list is exactly the two) | |
| exited: exit recorded; restores as exited, no shell; scrollback replayed (274-290) | | H | X03, X05 | Rust: store planted (exit closes the tab there); U `a_tab_stored_as_exited_is_still_an_open_tab`, `a_session_restored_as_exited_starts_no_shell…` |
| dangling: persisted stream ends inside an unterminated OSC; no marker before restart (430-448) | fixture | H | H09 (store fixture ending inside an OSC, a DCS in the alternate screen, a half-typed line) |  |
| dangling: replayed; marker in raw replay; marker **renders** in TermCore(80,24) (451-462) | #53 | H | H09 (rendered by the real page); R02 | the marker's POSITION is H10 (Issue #80, fixed) |
| repaint: * (485-591) | #53 recurrence | H | H07 (cap-scale history, hard kill, the real page on real ConPTY, a further resize); X04, R02, R05 | AT-PTY-2 (BT-008 FR-13) |
| clear: * (609-776) | #53 third round | H | H08 (two eras, a screen clear behind the first marker, the real page); X07 | AT-PTY-2 (BT-008 FR-13) |
| ownline A: tail not newline-terminated; `partial + "\r\n\x07\x1b\\"`; marker renders alone on its line (853-889) | #59 | H | H09 (`half`: rendered alone on its row); R02, R03, X04 |  |
| ownline B: newline-terminated tail gets no extra CRLF (894-918) | #59 | H | H09 (`nl`: the bytes before the boundary); U `restore.rs the_marker_starts_on_its_own_line` |  |
| toggle: `persist_sessions = false` -> no sessions.json (300-308) |  | H | F10 |  |
| corrupt: server starts, list empty (312-320) | | H | X09 | |
| preserve 1: corrupt main no backup: quarantined bytes intact, fresh save, audit names `corrupt-` (333-366) | #61 | H | X09 | |
| preserve 2: generation left a `.bak`; junk main -> backup restored, id kept, quarantine holds junk, audit mentions `sessions.json.bak` (371-406) | #61 | H | X02 (.bak = previous generation), X08 | |

## 5. tests/session-store.test.js (unit tests of `src/session-store.js`)

| Node test (line) | aspect | class | Rust unit test | note |
|---|---|---|---|---|
| name: * (34-42) | sanitizeUserName | U | `restore.rs user_names_are_sanitized`; P17 (`"  build\u0007 box "`) | |
| cap: * (47-52) | capPersistScrollback 256 KiB | U | `restore.rs oversized_scrollback_is_cut_at_a_parser_ground_point`, `store.rs the_saved_scrollback_is_cut_by_the_scrollback_algorithm` | |
| serialize / round-trip: * (57-82) | format | U+H | `store.rs the_file_is_written_as_the_node_server_writes_it`, `what_is_saved_reads_back`; X01 (keys, layout) | |
| parse: corrupt / hostile (87-105) | drops bad records, re-sanitizes | U | `restore.rs an_unusable_store_gives_no_plan`, `malformed_records_are_dropped_not_fatal`, `base64_is_read_as_leniently_as_node_reads_it` | `""` and `{"sessions":"nope"}` not literal cases in Rust (`{"sessions":{}}` is) |
| parse: sparse record defaults (107-113) | cwd null, alive true | U | `restore.rs plans_the_sessions_of_a_node_store`, `malformed_records_are_dropped_not_fatal` | missing-`alive` default seen only via `"alive":"no"` -> true |
| save/load: * (118-142) | atomic save, no tmp, empty set, corrupt -> null | U+H | `store.rs a_save_keeps_the_previous_generation_and_leaves_no_tmp`, `a_missing_store_is_not_a_problem`, `reading_a_corrupt_store_changes_nothing_on_disk`; X02 | |
| marker: * (147-161) | marker text + boundary reset | U+H | `restore.rs the_marker_starts_on_its_own_line`; R02 (exact bytes) | |
| suffix: * (175-185) | CRLF before boundary only for a mid-line tail | U | same; `coordinator.rs the_restore_marker_is_on_its_own_line_after_a_half_typed_tail` | bare-LF tail has no literal Rust case (rule is "last byte != \n") |
| detailed: * (205-218) | failure kinds missing/parse/read | U | `store.rs a_missing_store_is_not_a_problem`, `reading_a_corrupt_store…`, `a_store_that_cannot_be_read_is_a_read_failure` | |
| backup: * (221-228) | .bak = previous generation | U+H | `store.rs a_save_keeps_the_previous_generation…`; X02 | |
| recovered: * (231-280) | healthy / corrupt+bak / read error / no bak / missing main + bak | U+H | `store.rs a_missing_main_file_falls_back_to_the_backup`, `quarantine_moves_the_file_aside_with_the_node_stamp`, `the_outcome_lines_are_the_node_servers`; `coordinator.rs a_corrupt_store_is_moved_aside_and_the_server_starts_empty`, `a_corrupt_store_restores_from_the_previous_generation`, `a_store_that_cannot_be_preserved_is_never_saved_over`; X08, X09 | |
| quarantine: * (283-287) | timestamped name; missing source -> null | U+H | `store.rs quarantine_moves_the_file_aside_with_the_node_stamp`; X08 (name regex) | |

## 6. tests/term-core.test.js

The whole file runs in-process: it cuts `TERM-CORE` / `UI-HELPERS` out of `src/ui.html` with `new Function` (no `vm`, no server, no socket). It is independent of which server serves the page; the Rust binary serves the same bytes (P04; U `server.rs the_embedded_page_is_the_repo_page`). Only §37-39 import a server module (`RESTORE_MARKER` from `src/session-store.js`).

| Node test (line) | aspect | class | concerns server behaviour? |
|---|---|---|---|
| §1-19, 23 visibleText (20-248) | emulator: CR, EL, SGR, scrollback, wrap, alt screen, mouse modes, ICH/DCH, ED/EL, scroll region, DSR, wide chars, tabs, chunked feed, OSC, prefixed CSI, DA | NA (page-only) | no |
| §20-22 real-stream fixtures (250-325) | recorded less / Claude Code streams from `tests/fixtures` | NA (page-only) | no |
| §23 paste payload (327-343) | bracketed paste | NA (page-only) | no |
| §24 click/screenshot/share helpers (345-369) | | NA (page-only) | no |
| §25 error bar (371-411) | formats the server's `{"type":"error","message":…}` | NA (page-only) | consumes server strings `spawn shell failed: …`, `no such session`; the wire text is P16 / U `a_failed_spawn_reports_session_create_failed` |
| §26 wide-char erase (413-464) | | NA (page-only) | no |
| reopen marker placement (466-489) | literal reopen boundary `\x07\x1b\\\x1b[?2026l\x1b[?1049l\x1b7\x1b[r\x1b8` + reopen marker | NA (page-only) | uses the **Rust** server's reopen bytes as a literal; the server side is U `restore.rs the_reopen_marker_starts_on_its_own_line_too`, U15 |
| §27 recovery / tabAfterClose / past labels / backoff (491-542) | pure helpers | NA (page-only) | comment mentions "idle destroy"; no server call |
| §28-34 ?2026, paint decisions, wheel plan, row versions, terminal queries, SyncScan/planOutFeed (544-882) | | NA (page-only) | no |
| §35 PerfAgg / perfFrameBucket / utf8ByteLength (884-966) | shape of the snapshot POSTed to /perf | NA (page-only) | defines the /perf body (detail §A) |
| §36 perfOnFor (968-988) | `?perf=1` + `sessionStorage.bt_perf` latch | NA (page-only) | pairs with the gate's hidden field (P03) |
| §37 marker after dangling tails (990-1032) | RESTORE_MARKER after unterminated OSC / OSC 7 / DCS / open ?2026 / scroll region / alt screen | NA (page-only) | uses Node's marker constant; Rust's is byte-identical per R02 |
| §38 seal vs repaint (1034-1086) | `sealScrollback` before a synthetic ConPTY repaint | NA (page-only) | synthetic repaint; the server half is `replay_end` (R02, X04) |
| §39 replay guard (1088-1251) | `replayGuard` + queue order, synthetic two-era stream | NA (page-only) | synthetic stream; the real-bytes version is session-persistence markerClear |

## 7. Other suites (one line each)

- `tests/tray-cli.test.js` — not a harness check: the Rust product has `autostart [on|off]` (Rust tests: `autostart::tests`, `update_e2e` "start at login…"); the other verbs (BT-006 FR-8) are not there yet.
- `tests/tray-core.test.js` — not a harness check: the menu's items and order are `tray::model::tests`; start at login is `autostart::tests`. The Node state machine around a separate server process has no counterpart (one process).
- `tests/tray-gui-startup.test.js` — nothing maps: there is no helper to start (BT-005 FR-2); the icon coming up is `tray::icon::tests`.
- `tests/tray-icons.test.js` — the same pictures (`assets/tray-icon*.png`), decoded in `tray::icon::tests`.
- `tests/tray-integration.test.js` — not a harness check: tray + server in one process is `update_e2e` "the tray's stop and start…" and "an update picked in the tray…".
- `tests/tray-protocol.test.js` — nothing maps: there is no helper protocol (BT-005 FR-2). Its group order (Issue #34) is `tray::model::tests`.
- `tests/tray-update-inplace.test.js` — out of scope: in-place update via the tray; BT-002 (Phase 2).
- `tests/update-core.test.js` — out of scope: updater; BT-002 (Phase 2).

## 8. Self-update (no Node counterpart)

The Node server's updater (`tests/update-core.test.js`,
`tests/tray-update-inplace.test.js`) replaced files in place and was a
different design; nothing of it maps. The Rust updater's checks are Rust
tests, not harness checks, because they need an install directory, two
versions of the product and a release service:

- `rust/tests/update_e2e.rs` — BT-002 AC-1 (two updates in a row), AC-2
  (releases that do not verify), AC-5/AC-8 and BT-008's fault injection (a
  kill of either side at each boundary), FR-12 (staging only), FR-16 – FR-21
  and BT-008 AT-TRIAL (the trial changes nothing, starts no shell), FR-31
  (the orphan rule); BT-004 AC-2, AC-3, AC-7, AC-9, AC-10 (the ticket, over
  the endpoint and the command line).
- `rust/conformance/update-ui.js`, started by the two `--ignored` tests of
  the same file — Issue #81 and BT-002 FR-32/FR-33 with the real page: the
  "updating" status, the tabs kept under their ids, the page back by
  itself on the tab it was on, history and a working shell; once for an
  update and once for one that fails on trial. The restore line's
  rendering is reported, not asserted, as in U17.

---

## Duplicates

Across harness files / against Rust unit tests:
- Agent API disabled -> 404: P05 (`GET /api/sessions`) and P21.
- Bad JSON on `/api/sessions` and `/api/exec` -> 400: P21 (API off) and A05 (API on).
- Token accepted three ways: P02 (/version) and A01 (/api/sessions).
- Session object shape (`SESSION_KEYS`): P13, P17, A02.
- hello(restored) -> one binary replay -> `replay_end` text: R02, X04; exactly-once: R05, X07.
- Marker once / on its own line: R03, X04 (count), X07 (two after two restarts).
- Fresh shell works after restore: R04, X04.
- Restored list keeps id/name/user_name/created_at: R01, X03, X08.
- Exit -> exit note + past session: P18, X01, A05, U12.
- DELETE forgets a session: P19, X01.
- Rename: P17, X01/X02 (status only).
- Moving a tab (Issue #168; no Node counterpart): P23 (wire) vs `coordinator.rs moving_a_tab_*`, `server.rs a_tab_is_moved_with_post_sessions_id_move`; the index's `tab_order`: X01.
- Groups of tabs (Issue #169; no Node counterpart): P24 (wire) vs `tabs.rs` (the rules of the row), `coordinator.rs tabs_are_grouped_*`, `the_groups_are_saved_*`, `server.rs tabs_are_grouped_over_http`.
- Audit line format (`AUDIT_LINE`): P22, A06, X06 (and X08/X09 exact lines); the same lines in `store.rs the_outcome_lines_are_the_node_servers`.
- Resize reaches the shell: P10, U06. Japanese output: P11/P12 vs U03/U04 (wire vs rendered).
- Reattach replay: P14 (wire) vs U07 (rendered).
- Corrupt store: X08/X09 vs `coordinator.rs a_corrupt_store_*` vs `store.rs` tests.
