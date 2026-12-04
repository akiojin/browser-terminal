# S5 results — ConPTY byte streams: portable-pty vs direct ConPTY vs node-pty

Machine CCS-WIN-125, Windows 11 Pro 10.0.26300, inbox `conhost.exe`
10.0.26100.9949, PowerShell 7.6.9 (PSReadLine 2.4.5), rustc 1.99.1,
Node v24.11.0. System code page 932. All captures taken 2026-12-04.

## Verdict

| Question | Answer |
|---|---|
| Which implementation matches node-pty most closely? | **Direct ConPTY with flags 0.** Outside the echo noise (below) it differs from node-pty in one place only: it delivers the last 19 bytes of the stream, which node-pty drops. |
| Do portable-pty's hard-coded flags cause an observable difference? | **Yes, and it is a blocker.** `PSEUDOCONSOLE_INHERIT_CURSOR` makes ConPTY send `ESC[6n` first and wait. Until the host answers, the shell produces no output at all: the whole 14.5 s session yielded 4 bytes. When answered, the start of the stream still differs (no initial clear/home). |
| Japanese output | Identical in all three. Text written with the Unicode console API is correct in both code pages. UTF-8 bytes written with the byte API are mis-decoded whenever the console **output** code page is 932 — and `chcp 65001` typed at a prompt does not leave it at 65001 for the next command. |
| Recommendation | Use **direct ConPTY, flags 0**. Do not use portable-pty 0.9.0 as it is. The product must add: `ClosePseudoConsole` after the shell exits and a drain to EOF; and, for Issue #73, an output-code-page setting made inside the shell session. |

No stream was byte-identical to another as a whole, not even the same
harness run twice. The cause is the echo of typed input; it is separated
from the implementation differences in the next section.

## What was built

| Harness | Implementation | Creation flags (from its source) |
|---|---|---|
| `pty-direct` (`src/bin/pty_direct.rs`) | kernel32 `CreatePseudoConsole`, two anonymous pipes, `--flags N` to isolate flags | 0 |
| `pty-portable` (`src/bin/pty_portable.rs`) | `portable-pty` 0.9.0, `native_pty_system()` | `INHERIT_CURSOR \| RESIZE_QUIRK \| WIN32_INPUT_MODE` = 7 (`src/win/psuedocon.rs` lines 86–89, not configurable) |
| `pty-node` (`pty-node.js`) | `node-pty` 1.1.0 (the version in the product's lockfile), spawned with the product's options | `inheritCursor ? 1 : 0`, default false → 0 (`src/win/conpty.cc` line 292) |

All three used the inbox console host: there is no `conpty.dll` beside the
Rust executables (portable-pty would prefer one), and node-pty's
`useConptyDll` defaults to false.

The two Rust harnesses share `src/lib.rs` (session runner); `pty-node.js`
mirrors it. Sessions are data files (`session-main.txt`, `session-jp.txt`,
`session-jp2.txt`): one line per step with the delay after it, so the
delays are identical by construction. `run-one.ps1` runs one capture with
`TERM=xterm-256color` and a fresh empty `APPDATA` (PSReadLine history stays
in this directory and starts empty). `compare.js` produces the evidence
files. Rust: 475 lines (crates `portable-pty`, `sha2`); Node: 103 lines.

Two commands precede step 1 in every session: prediction off and a fixed
prompt `PS> `. Without them the prompt would carry the working directory
into every step.

Evidence, all under `evidence/`: per capture `<name>.bin` (raw bytes),
`.json` (summary: byte count, SHA-256, step offsets, exit facts),
`.chunks.txt` (every read: time, offset, length), `.escaped.txt` (readable
dump split by step). Comparisons: `diff-main.txt` (pairwise, per step, with
offsets and hex), `parts-main.txt`, `parts-jp.txt`, `jp-lines.txt`,
`jp2-lines.txt`.

## Captures

| Capture | Run 1 bytes / SHA-256 | Run 2 bytes / SHA-256 | Exit code |
|---|---|---|---|
| `direct-main` | 2221 / `ebba68ae88c6` | 2274 / `2e57c721ac68` | 0 |
| `node-main` | 2204 / `989ea42671da` | 2095 / `273b683dfa08` | 0 |
| `portable-main` (as the crate offers it) | 162 / `32f73fc58798` | 162 / `32f73fc58798` | none — shell never ran the session, killed by the harness |
| `portable-dsr-main` (harness answers `ESC[6n`) | 2212 / `aea27795179b` | 2197 / `af11eda89b3a` | 0 |
| `direct-f1-main` (flags 1, not answered) | 162 / `32f73fc58798` | — | none, killed |
| `direct-f1-dsr-main` (flags 1, answered) | 2068 / `11149daf2708` | 1923 / `dafa84b428bf` | 0 |
| `direct-f6-main` (flags 2\|4) | 2212 / `862482070a6e` | 2313 / `f5c42665577e` | 0 |
| `direct-f7-dsr-main` (flags 7, answered) | 1931 / `55532033d04a` | 2207 / `3716a5f755dd` | 0 |

The last four rows are not in the brief; they isolate which flag causes
what.

## Run-to-run noise vs implementation differences

`parts-main.txt` splits every step at its first CR LF — the Enter that ends
the echoed command — and groups the 12 complete captures by the exact bytes
of each half.

**Noise: the echo half.** PSReadLine redraws the typed line with syntax
colouring, in a varying number of frames depending on how the input bytes
arrive. Example, step 4 width, same harness twice (`diff-main.txt`, first
pair): `direct-main-run1` @1860 has 319 bytes where `direct-main-run2`
@2060 has 172 — run 1 drew the line up to `…WindowSize.He`, then drew it
again complete. Variants per step: setup 6, step 2 8, step 3 4, step 4
width 6. The same variant appears under different implementations (e.g.
setup variant `a8462c4efa1f` in direct, portable and flags-7 captures) and
the same implementation shows different ones in its two runs, so this is
noise.

**Noise: where `ESC[?25h ESC[m` lands.** After a command with no or short
output, the cursor-show and attribute-reset arrive either before the output
or after the prompt (`\e[?25h\e[mPS> ` vs `PS> \e[?25h`). Two steps show it
(setup, step 4 width); both variants occur in direct, node and portable
captures.

**Identical in all 12 captures** (output half, one variant each):

| Step | Bytes | Content |
|---|---|---|
| 1 ASCII | 73 | three lines and the prompt |
| 2 Japanese | 34 | `e6 97 a5 e6 9c ac e8 aa 9e 20 e3 83 86 e3 82 b9 e3 83 88`, CR LF, prompt |
| 3 escapes | 334 | `ESC[2J`, the box, `ESC[K` on each of 24 rows |
| 4 resize | 361 (whole step) | `ESC[?25l ESC[8;30;120t ESC[H`, a repaint of 30 rows, `ESC[6;5H ESC[?25h` |

In step 3 the script wrote the box and then overwrote two parts of it.
ConPTY does not pass those writes through: the stream carries each row once
with its final content (`│ESC[7m inverse ESC[27m         │`,
`│  REPAINTEDnt      │`). The same holds for all three implementations.

**Implementation differences** — two regions, both consistent across runs:

### 1. Start of stream: INHERIT_CURSOR

Flags 0 (direct, node, and flags 6), step `start`, 202 bytes:

```
\e[?9001h\e[?1004h\e[?25l\e[2J\e[m\e[HPowerShell 7.6.9\r\n
\e]0;C:\Program Files\PowerShell\7\pwsh.exe\x07\e[?25hPS C:\…>
```

portable-pty as offered (`portable-main-run1`, identical in run 2 and
byte-identical to direct with flags 1, SHA-256 `32f73fc58798…`):

- offset 0, t = 48 ms: `1b 5b 36 6e` (`ESC[6n`, a cursor-position request).
- Nothing else for the whole session. All seven inputs were written without
  error; the shell process existed but nothing reached the stream, and it
  had not exited 10 s after `exit` was typed. The harness killed it.
- After the kill and `ClosePseudoConsole`, 158 bytes arrived:
  `\e[?9001h\e[?1004h\e[?25l\e[?9001l\e[?1004l\e[2J\e[m\e[H`, 29 × CR LF,
  `\e[H\e]0;…pwsh.exe\x07\e[?25h`.

portable-pty with the harness answering `ESC[1;1R` (`portable-dsr-main`),
step `start`, 193 bytes (`diff-main.txt`, pair `portable-dsr-main-run1` vs
`node-main-run1`: common prefix 2, common suffix 103):

```
\e[6n\e[?9001h\e[?1004h\e[m\e]0;C:\Program Files\PowerShell\7\pwsh.exe\x07\e[?25hPowerShell 7.6.9\r\n
PS C:\…>
```

Against flags 0: `ESC[6n` added at offset 0; `ESC[?25l ESC[2J` and `ESC[H`
absent (no initial clear and home); the title sequence comes before the
banner instead of after it. After this step, every output half is the same
as with flags 0.

Attribution: direct with flags 1 reproduces both behaviours exactly
(unanswered: same 162 bytes; answered: same 193-byte start as portable).
Direct with flags 6 (`RESIZE_QUIRK | WIN32_INPUT_MODE`, no INHERIT_CURSOR)
has the flags-0 start and the same resize step. So in this session
INHERIT_CURSOR accounts for all of the portable-pty difference, and the
other two flags show nothing. Limit: the session sends plain text only, so
it would not show a change in how key input is encoded.

### 2. End of stream

| | direct / portable (answered) | node-pty |
|---|---|---|
| Last step, output half | `\e[?25h\e[?9001l\e[?1004l\e[m` (25 bytes) | `\e[?25h` (6 bytes) |
| Shell exit seen | 31–53 ms after `exit` was typed (process handle polled every 10 ms) | exit event 1034–1036 ms after `exit` was typed |
| Stream after the shell exits | no EOF by itself in 3 s; the pipe stays open | no further data in 3 s |
| After `ClosePseudoConsole` | the last 19 bytes `1b 5b 3f 39 30 30 31 6c 1b 5b 3f 31 30 30 34 6c 1b 5b 6d` arrive, EOF 4–5 ms after the call | not applicable — node-pty closes it internally and the 19 bytes are never delivered |
| Exit code | 0 | 0 |

Offsets: `direct-main-run1` @2202 length 19; `node-main-run1` ends at 2204
(`diff-main.txt`, step `step5-exit`, common prefix 23). The 19 bytes turn
off win32-input mode and focus reporting and reset attributes.

## Native-exe Japanese case (Issue #73)

`jp-print.exe <std|raw> <id>` prints `[[JP<id>:日本語 テスト]] ocp=<N> icp=<N>`
(the console output and input code pages it sees). `std` is Rust
`print!`, which uses the Unicode console API (`WriteConsoleW`); `raw` writes
the same UTF-8 bytes with `WriteFile`, as a program using the byte API does.
Expected bytes: `e6 97 a5 e6 9c ac e8 aa 9e 20 e3 83 86 e3 82 b9 e3 83 88`.

Results were the same in all six captures (direct, node, portable-answered;
two runs each) — `jp-lines.txt`:

| Case | Code pages seen by the exe | Bytes delivered for the string | Valid UTF-8 | Is the printed string |
|---|---|---|---|---|
| after `chcp 932`, `std` | out 932, in 932 | `e6 97 a5 e6 9c ac e8 aa 9e 20 e3 83 86 e3 82 b9 e3 83 88` | yes | yes |
| after `chcp 932`, `raw` | out 932, in 932 | `e8 ad 8c ef bd a5 e8 ad 9b ef bd ac e9 9a b1 e3 83 bb e7 b9 9d e3 83 bb e3 81 9b e7 b9 9d e3 83 bb` (33 bytes) | yes | **no** — `譌･譛ｬ隱・繝・せ繝・`, and one of the two closing brackets is consumed |
| after `chcp 65001` at the previous prompt, `std` | **out 932**, in 65001 | expected bytes | yes | yes |
| after `chcp 65001` at the previous prompt, `raw` | **out 932**, in 65001 | the same 33 wrong bytes | yes | **no** |
| `chcp 65001 > $null; jp-print raw` on one line | out 65001, in 65001 | expected bytes | yes | yes |
| `chcp 932 > $null; jp-print raw` on one line | out 932, in 932 | the 33 wrong bytes | yes | no |
| after `[Console]::OutputEncoding = UTF8`, `raw` / `std` / `raw`, three prompts later (`jp2-lines.txt`, one run each) | out 65001, in 932 | expected bytes, all three | yes | yes |

Reading:

- The stream is always valid UTF-8: ConPTY converts to UTF-8 on the way out.
  The damage happens earlier, when the console decodes the program's bytes
  with the output code page. "Decodes as valid UTF-8" therefore does not
  detect this fault; the string has to be compared.
- The session starts at 932 (the first `chcp` reports 932).
- `chcp 65001` reports `Active code page: 65001`, but by the time the next
  command runs the output code page is 932 again; only the input code page
  stayed changed. Which component restores it was not established.
- Setting `[Console]::OutputEncoding` inside pwsh did persist across
  prompts.
- The PTY implementation plays no part: three implementations, same bytes.

## Recommendation for the product (BT-009 / Phase 1)

1. **Call ConPTY directly with creation flags 0.** It is the configuration
   node-pty uses, and it reproduced node-pty's stream in every region that
   is not echo noise, apart from the 19 trailing bytes.
2. **Do not adopt portable-pty 0.9.0 as it is.** Its INHERIT_CURSOR flag
   cannot be turned off, and with it the server would have to parse the
   output for `ESC[6n` and inject a reply before the shell shows anything.
   A server that only relays bytes to a browser would start with a dead
   terminal until a client attaches and its terminal emulator answers. The
   direct call is one 178-line file in this spike (`pty_direct.rs`, FFI
   declarations and harness glue included).
3. **End of stream is the product's job.** With direct ConPTY the output
   pipe does not reach EOF when the shell exits. The server must watch the
   process handle, then call `ClosePseudoConsole`, then read to EOF; the
   last 19 bytes arrive only then. These bytes are new relative to the Node
   product, so replay and the suites that compare against it will see them.
4. **Exit is reported about one second sooner** than node-pty reports it
   (≈ 40 ms vs ≈ 1035 ms). Anything timed around session end should expect
   that.
5. **Issue #73 is not fixed by the choice of PTY.** If the product wants
   native programs that write UTF-8 bytes to display correctly, it has to
   set the output code page inside the session. Here `chcp 65001` at the
   prompt did not hold and `[Console]::OutputEncoding` did. This was
   observed for pwsh only.
6. **ConPTY re-renders.** Overwrites inside one application write are
   collapsed to final row content, and a resize emits a full repaint
   (`ESC[8;30;120t` plus all rows). This is the same under node-pty, so the
   repaint / markerClear suites (AT-PTY-2) face the same stream shape as
   today.

## Limits

- One machine, one console host build, one shell (pwsh 7.6.9); two runs per
  harness. Windows PowerShell 5.1 and cmd were not run.
- node-pty returns strings; its bytes here are those strings re-encoded as
  UTF-8. A chunk boundary inside a multi-byte character could not be
  observed on that side.
- The answer to `ESC[6n` was a fixed `ESC[1;1R`; other positions were not
  tried.
- `RESIZE_QUIRK` and `WIN32_INPUT_MODE` showed no effect, on a session with
  one resize and plain-text input. That is not evidence that they never
  matter.
- No large output, no resize bursts, no full-screen TUI (BT-009 FR-2, FR-7
  are not covered here).
- `portable-jp-run1/2` (unanswered, 101 bytes each) were taken before the
  code-page report and the two same-line steps were added to
  `session-jp.txt`; they hung at `ESC[6n` either way. The other jp captures
  were retaken after that change and replace the earlier ones.
- The jp output halves show small variants between captures
  (`parts-jp.txt`); with two runs each they could not be separated from the
  `ESC[?25h ESC[m` noise above. The extracted string bytes do not vary.
