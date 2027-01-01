// Unit tests for the TermCore emulator embedded in src/ui.html.
// Extracts the code between the TERM-CORE markers and exercises it.
const fs = require("fs");
const path = require("path");

const html = fs.readFileSync(path.join(__dirname, "..", "src", "ui.html"), "utf8");
// The bytes the server appends to a restored session's history
// (`RESTORE_BOUNDARY` + `RESTORE_MARKER_TEXT` in rust/src/restore.rs).
const RESTORE_MARKER = "\x07\x1b\\\x1b[?2026l\x1b[?1049l\x1b[r" +
  "\r\n\x1b[33m--- session restored after restart; the previous shell and its programs ended ---\x1b[0m\r\n";
const begin = html.indexOf("/* === TERM-CORE-BEGIN === */");
const end = html.indexOf("/* === TERM-CORE-END === */");
if (begin < 0 || end < 0) { console.error("FAIL: TERM-CORE markers not found"); process.exit(1); }
const src = html.slice(begin, end);
const { TermCore, TermFind, tcKeySeq, tcFindUrls, tcKeypadSeq } = new Function(src + "\nreturn { tcKeypadSeq: typeof tcKeypadSeq === \"undefined\" ? null : tcKeypadSeq, TermCore, TermFind: typeof TermFind === \"undefined\" ? null : TermFind, tcKeySeq: typeof tcKeySeq === \"undefined\" ? null : tcKeySeq, tcFindUrls: typeof tcFindUrls === \"undefined\" ? null : tcFindUrls };")();

let failures = 0;
function eq(actual, expected, name) {
  if (actual === expected) console.log("PASS: " + name);
  else { failures++; console.log("FAIL: " + name + "\n  expected: " + JSON.stringify(expected) + "\n  actual:   " + JSON.stringify(actual)); }
}
function ok(cond, name) { eq(!!cond, true, name); }

// 1. CR overwrite: "hello\rH" -> "Hello"
{
  const t = new TermCore(80, 24);
  t.feed("hello\rH");
  eq(t.lineText(0), "Hello", "CR overwrite hello\\rH -> Hello");
}

// 2. \\r progress overwrite: printf 'a\\rb\\n'
{
  const t = new TermCore(80, 24);
  t.feed("a\rb\n");
  eq(t.lineText(0), "b", "progress overwrite a\\rb -> b");
}

// 3. Line-editing redraw: full-line redraw with EL (bash/zsh style)
{
  const t = new TermCore(80, 24);
  t.feed("echo abc\r\x1b[Kecho abd");
  eq(t.lineText(0), "echo abd", "redraw with CR + CSI K");
}
// 3b. Cursor-forward + EL
{
  const t = new TermCore(80, 24);
  t.feed("abcdef\r\x1b[3C\x1b[K");
  eq(t.lineText(0), "abc", "cursor forward + EL to end");
}
// 3c. Backspace moves cursor back; next char overwrites
{
  const t = new TermCore(80, 24);
  t.feed("abc\x08\x08X");
  eq(t.lineText(0), "aXc", "backspace overwrite");
}

// 3d. What the holder writes after a loss (`CLOSED` in
// rust/src/supervisor/output.rs) closes whatever was cut off, and shows nothing.
for (const [name, cut] of [["nothing", ""], ["a CSI", "\x1b[38;5;1"], ["ESC (", "\x1b("],
  ["ESC )", "\x1b)"], ["ESC #", "\x1b#"], ["an ESC", "\x1b"], ["an OSC", "\x1b]0;ti"], ["a DCS", "\x1bPq"]]) {
  const t = new TermCore(80, 24);
  t.feed("text" + cut);
  t.feed("\x1b\x1b\x1b\\ABC");
  eq(t.lineText(0), "textABC", "a loss after " + name + " swallows nothing and shows nothing");
}

// 4. SGR colors land on cells
{
  const t = new TermCore(80, 24);
  t.feed("\x1b[31mR\x1b[0mN");
  eq(t.cell(0, 0).s.fg, 1, "SGR 31 -> fg palette 1");
  eq(t.cell(1, 0).s.fg, null, "SGR 0 resets fg");
  const t2 = new TermCore(80, 24);
  t2.feed("\x1b[1;38;5;196mX\x1b[48;2;10;20;30mY");
  eq(t2.cell(0, 0).s.fg, 196, "SGR 38;5;196 -> fg 196");
  eq(t2.cell(0, 0).s.bold, true, "SGR 1 -> bold");
  eq(t2.cell(1, 0).s.bg, "rgb(10,20,30)", "SGR 48;2 -> truecolor bg");
}

// 5. Scrollback: lines flow out of a 3-row screen
{
  const t = new TermCore(10, 3);
  t.feed("l1\r\nl2\r\nl3\r\nl4\r\nl5");
  eq(t.scrollback.map(r => t.rowText(r)).join(","), "l1,l2", "scrollback holds l1,l2");
  eq(t.screenText(), "l3\nl4\nl5", "screen shows l3..l5");
}

// 6. DECAWM wrap
{
  const t = new TermCore(5, 4);
  t.feed("abcdefgh");
  eq(t.lineText(0), "abcde", "wrap: line0 full");
  eq(t.lineText(1), "fgh", "wrap: line1 continues");
}
// 6b. Wrap off (?7l): last column is overwritten
{
  const t = new TermCore(5, 4);
  t.feed("\x1b[?7labcdefg");
  eq(t.lineText(0), "abcdg", "DECAWM off: last col overwritten");
}

// 7. Alternate screen: enter, draw, leave -> main screen restored
{
  const t = new TermCore(20, 4);
  t.feed("main");
  t.feed("\x1b[?1049hALT");
  eq(t.lineText(0), "ALT", "alt screen shows ALT");
  t.feed("\x1b[?1049l");
  eq(t.lineText(0), "main", "leaving alt screen restores main");
}

// 7b. Mouse modes: tracking + SGR flags follow DECSET/DECRST
{
  const t = new TermCore(20, 4);
  eq(t.mouseModes.size, 0, "mouse modes start empty");
  t.feed("\x1b[?1002h\x1b[?1006h");
  eq(t.mouseModes.has(1002) && t.mouseModes.has(1006), true, "mouse modes tracked on DECSET");
  t.feed("\x1b[?1006l");
  eq(t.mouseModes.has(1006), false, "SGR flag clears on DECRST");
  eq(t.mouseModes.has(1002), true, "tracking mode survives SGR clear");
  t.feed("\x1b[?1002l");
  eq(t.mouseModes.size, 0, "all mouse modes clear");
}

// 8. Insert / delete chars, insert lines
{
  const t = new TermCore(20, 4);
  t.feed("abcd\r\x1b[2@");  // insert 2 blanks at start
  eq(t.lineText(0), "  abcd", "ICH inserts blanks");
  t.feed("\x1b[2P");        // delete 2 chars at cursor (cursor at col 2)
  eq(t.lineText(0), "abcd", "DCH deletes chars");
}
{
  const t = new TermCore(20, 4);
  t.feed("one\r\ntwo\r\nthree\x1b[2;1H\x1b[L");
  eq(t.screenText(), "one\n\ntwo\nthree", "IL inserts a blank line");
}

// 9. ED / EL modes
{
  const t = new TermCore(10, 3);
  t.feed("aaa\r\nbbb\r\nccc\x1b[2J");
  eq(t.screenText(), "\n\n", "ED 2 clears screen");
  const t2 = new TermCore(10, 3);
  t2.feed("hello\r\x1b[2K");
  eq(t2.lineText(0), "", "EL 2 clears line");
}

// 10. Scroll region: lines scroll only inside the region
{
  const t = new TermCore(10, 4);
  t.feed("r0\r\nr1\r\nr2\r\nr3");
  t.feed("\x1b[2;3r");      // region rows 2..3 (1-based)
  t.feed("\x1b[3;1H");      // cursor to region bottom
  t.feed("\r\nNEW");
  eq(t.lineText(0), "r0", "scroll region: row above untouched");
  eq(t.lineText(3), "r3", "scroll region: row below untouched");
  eq(t.lineText(2), "NEW", "scroll region: new line at region bottom");
}

// 11. DSR: cursor position report goes through onResponse
{
  const t = new TermCore(80, 24);
  let resp = null;
  t.onResponse = (s) => { resp = s; };
  t.feed("ab\x1b[6n");
  eq(resp, "\x1b[1;3R", "DSR 6n reports cursor position");
}

// 12. Wide (CJK) characters occupy 2 cells
{
  const t = new TermCore(10, 2);
  t.feed("あい");
  eq(t.cell(0, 0).w, 2, "wide char width flag");
  eq(t.cell(1, 0).w, 0, "wide char continuation cell");
  eq(t.cx, 4, "cursor advanced by 4 for two wide chars");
  eq(t.lineText(0), "あい", "wide char line text");
}

// 13. Tab stops every 8
{
  const t = new TermCore(40, 2);
  t.feed("a\tb");
  eq(t.lineText(0), "a       b", "tab moves to next multiple of 8");
}

// 14. Chunked feed: escape sequence split across feeds
{
  const t = new TermCore(80, 24);
  t.feed("\x1b[3");
  t.feed("1mR");
  eq(t.cell(0, 0).s.fg, 1, "CSI split across chunks still parses");
}

// 15. OSC is consumed (window title does not leak onto the screen)
{
  const t = new TermCore(80, 24);
  t.feed("\x1b]0;my title\x07ok");
  eq(t.lineText(0), "ok", "OSC sequence consumed");
}

// 16. Scroll region with DECSTBM + reverse index at top
{
  const t = new TermCore(10, 3);
  t.feed("a\r\nb\r\nc");
  t.feed("\x1b[1;1H\x1bM"); // RI at top of full-screen region scrolls down
  eq(t.lineText(0), "", "RI inserts blank at top");
  eq(t.lineText(1), "a", "RI shifts content down");
}

// 17. Prefixed CSI is NOT the plain sequence: CSI > 4 ; 2 m is XTMODKEYS
// (modifyOtherKeys), not SGR -- it must not switch on underline/dim.
{
  const t = new TermCore(80, 24);
  t.feed("\x1b[>4;2mX");
  eq(t.cell(0, 0).s.underline, false, "CSI >4;2m does not set underline (XTMODKEYS)");
  eq(t.cell(0, 0).s.dim, false, "CSI >4;2m does not set dim (XTMODKEYS)");
  const t2 = new TermCore(80, 24);
  t2.feed("\x1b[4mX");
  eq(t2.cell(0, 0).s.underline, true, "plain CSI 4m still sets underline");
}

// 18. Prefixed CSI u is the Kitty keyboard protocol, not SCOR cursor restore.
{
  const t = new TermCore(80, 24);
  t.feed("ab\x1b[s");            // save cursor at (2,0)
  t.feed("\r\n\r\nXYZ");         // move away, cursor ends at (3,2)
  const before = [t.cx, t.cy];
  t.feed("\x1b[>5u");            // kitty: push keyboard flags
  eq([t.cx, t.cy].join(","), before.join(","), "CSI >5u does not restore cursor (kitty push)");
  t.feed("\x1b[<u");             // kitty: pop keyboard flags
  eq([t.cx, t.cy].join(","), before.join(","), "CSI <u does not restore cursor (kitty pop)");
  t.feed("\x1b[?u");             // kitty: query keyboard flags
  eq([t.cx, t.cy].join(","), before.join(","), "CSI ?u does not restore cursor (kitty query)");
  t.feed("\x1b[u");              // plain SCOR: restores the saved position
  eq([t.cx, t.cy].join(","), "2,0", "plain CSI u still restores cursor");
}

// 19. DA response only for the unprefixed primary query.
{
  const t = new TermCore(80, 24);
  let resp = null;
  t.onResponse = (s) => { resp = s; };
  t.feed("\x1b[>0c");
  eq(resp, null, "CSI >0c (secondary DA) gets no primary DA response");
  t.feed("\x1b[c");
  ok(resp !== null && resp.indexOf("\x1b[?") === 0, "plain CSI c still answers primary DA");
}

// 23. visibleText: the window the UI shows at a scroll offset (Copy screen)
{
  const t = new TermCore(10, 3);
  t.feed("l1\r\nl2\r\nl3\r\nl4\r\nl5");
  eq(t.visibleText(0), "l3\nl4\nl5", "visibleText(0) is the live screen");
  eq(t.visibleText(0), t.screenText(), "visibleText(0) matches screenText");
  eq(t.visibleText(1), "l2\nl3\nl4", "visibleText(1) scrolls one line back");
  eq(t.visibleText(2), "l1\nl2\nl3", "visibleText(2) reaches the scrollback top");
  eq(t.visibleText(99), "l1\nl2\nl3", "visibleText clamps past the scrollback top");
  const t2 = new TermCore(10, 3);
  t2.feed("only");
  eq(t2.visibleText(0), "only\n\n", "visibleText keeps blank rows on a short screen");
}

// --- Real-stream fixtures (recorded with script(1) / tmux pipe-pane) --------
// lessHosts:   GNU less 590 painting /etc/hosts (16 lines) at 177x40,
//              TERM=xterm-256color, full session including quit.
// lessRepaint: GNU less 590 on a 3-line file at 60x12, with a Ctrl-L repaint
//              (the repaint emits the "~" past-EOF filler lines).
// claudeBoot:  Claude Code 2.1.323 first-run screen inside tmux at 177x40.
const FIXTURES = {
  lessHosts: "G1s/MTA0OWgbWzIyOzA7MHQbWz8xaBs9DSMgTWFuYWdlZCBieSBzcGF3bmQuIFN0YXRpYyBydW50aW1lLWNlbGwgL2V0Yy9ob3N0cywgcmVuZGVyZWQgZnJvbSBpbnN0YWxsLXRpbWUNCiMgY29uc3RhbnRzIGFuZCBiaW5kLW1vdW50ZWQgcmVhZC1vbmx5IGludG8gdGhlIGNlbGwgKGFuZCBwcml2c2VwIHdvcmtlcnMpLg0KIyBUaGlzIGZpbGUgaXMgYXV0aG9yaXRhdGl2ZSBhbmQgY29tcGxldGU6IGl0IGlzIE5PVCBtZXJnZWQgd2l0aCBhbnkgaW5oZXJpdGVkDQojIHJvb3RmcyBlbnRyeS4gQWxsIHZhbHVlcyBhcmUgc3RhdGljIHJlbmRlciBjb25zdGFudHMsIHNvIHRoZSBjb250ZW50IGlzIHN0YWJsZQ0KIyBhY3Jvc3MgYm9vdHMgYW5kIGlkZW50aWNhbCBvbiBldmVyeSBWTSBvZiBhIGdpdmVuIGltYWdlLg0KMTI3LjAuMC4xIGxvY2FsaG9zdA0KOjoxIGxvY2FsaG9zdCBpcDYtbG9jYWxob3N0IGlwNi1sb29wYmFjaw0KIyBNYXAgdGhlIGNlbGwncyBvd24gaG9zdG5hbWUgdG8gbG9vcGJhY2sgaW4gYm90aCBmYW1pbGllcyBzbyBzdWRvL3N5c3RlbWN0bA0KIyBob3N0bmFtZSBjYW5vbmljYWxpemF0aW9uIHJlc29sdmVzIHZpYSBOU1MgZmlsZXMgaW5zdGVhZCBvZiBzdGFsbGluZyB+MzBzIG9uIGENCiMgRE5TIHF1ZXJ5IHRvIHRoZSBlZ3Jlc3MgZ2F0ZXdheSwgd2hpY2ggY2Fubm90IHJlc29sdmUgdGhlIGludGVybmFsIG1hY2hpbmUgbmFtZS4NCjEyNy4wLjEuMSBodGNoLXJ1bnRpbWUNCjo6MSBodGNoLXJ1bnRpbWUNCiMgRWdyZXNzIHByb3h5IGFsaWFzZXMuIFRoZSBjZWxsIChhbmQgR1dTIHByaXZzZXAgd29ya2VycyB0aGF0IGluaGVyaXQgdGhlIGNlbGwNCiMgcHJveHkgZW52KSByZXNvbHZlIGhhdGNoLWVncmVzcy1wcm94eSB0byB0aGUgdmV0aCBnYXRld2F5IGFkZHJlc3MuDQoxOTguMTkuMC4xIGhhdGNoLWVncmVzcy1wcm94eQ0KZmQ4Yjo0Zjg0OjdkMzI6OTk6OjEgaGF0Y2gtZWdyZXNzLXByb3h5DQobWzdtL2V0Yy9ob3N0cyAoRU5EKRtbMjdtG1tLDRtbSxtbPzFsGz4bWz8xMDQ5bBtbMjM7MDswdAo=",
  lessRepaint: "G1s/MTA0OWgbWzIyOzA7MHQbWz8xaBs9DWFscGhhDQpiZXRhDQpnYW1tYQ0KG1s3bXRpbnkudHh0IChFTkQpG1syN20bW0sNG1tLLi4uc2tpcHBpbmcuLi4NCmFscGhhDQpiZXRhDQpnYW1tYQ0KG1sxbX4bWzBtDQobWzFtfhtbMG0NChtbMW1+G1swbQ0KG1sxbX4bWzBtDQobWzFtfhtbMG0NChtbMW1+G1swbQ0KG1sxbX4bWzBtDQobWzFtfhtbMG0NChtbN20oRU5EKRtbMjdtG1tLDRtbSxtbPzFsGz4bWz8xMDQ5bBtbMjM7MDswdAo=",
  claudeBoot: "L2hvbWUvaGF0Y2gvd29ya3NwYWNlL3RtcC1idC9jbGF1ZGUtY2xpL25vZGVfbW9kdWxlcy8uYmluL2NsYXVkZQ0KG1s/MjAwNGwNGzcbW3IbOBtbPzI1aBtbPzI1bBtbPzIwMDRoG1s/MjAzMWgbWz8xMDA0aBtbPHUbWz41dRtbPjQ7Mm0bWzM4OzU7MTc0bVdlbGNvbWUbWzlHdG8bWzEyR0NsYXVkZRtbMTlHQ29kZRtbMjRHG1szODs1OzI0Nm12Mi4xLjMyMxtbMzltDQ0KLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLg0NCg0NChtbNkcqG1s0NkfilojilojilojilojilojilpPilpPilpENDQobWzM0RyobWzQ0R+KWiOKWiOKWiOKWk+KWkRtbNTRH4paR4paRDQ0KG1sxM0filpHilpHilpHilpHilpHilpEbWzQzR+KWiOKWiOKWiOKWk+KWkQ0NChtbNUfilpHilpHilpEbWzExR+KWkeKWkeKWkeKWkeKWkeKWkeKWkeKWkeKWkeKWkRtbNDNH4paI4paI4paI4paT4paRDQ0KG1s0R+KWkeKWkeKWkeKWkeKWkeKWkeKWkeKWkeKWkeKWkeKWkeKWkeKWkeKWkeKWkeKWkeKWkeKWkeKWkRtbMjdHG1sxbSobWzQ0RxtbMjJt4paI4paI4paT4paR4paRG1s1NUfilpMNDQobWzQ2R+KWkeKWk+KWk+KWiOKWiOKWiOKWk+KWk+KWkQ0NChtbMzg7NTsyNDZtICobWzM2R+KWkeKWkeKWkeKWkRtbMzltDQ0KG1szODs1OzI0Nm0gG1szNEfilpHilpHilpHilpHilpHilpHilpHilpEbWzM5bQ0NChtbMzg7NTsyNDZtIBtbMzJH4paR4paR4paR4paR4paR4paR4paR4paR4paR4paR4paR4paR4paR4paR4paR4paRG1szOW0NDQobWzdHG1szODs1OzE3NG0g4paI4paI4paI4paI4paI4paI4paI4paI4paIG1s1N0cbWzM4OzU7MjQ2bSobWzM5bQ0NChtbN0cbWzM4OzU7MTc0beKWiOKWiOKWhOKWiOKWiOKWiOKWiOKWiOKWhOKWiOKWiBtbNDJHG1szOW0bWzFtKhtbMjJtDQ0KG1s3RxtbMzg7NTsxNzRtIOKWiOKWiOKWiOKWiOKWiOKWiOKWiOKWiOKWiBtbMjNHG1szOW0qDQ0KLi4uLi4uLhtbMzg7NTsxNzRt4paIG1sxMEfilogbWzE0R+KWiBtbMTZH4paIG1szOW0uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4uLi4NDQoNDQobWz4wcRtbP3UbXTc1MDE7PwcbW2MbWz8yMDI2JHAbW2MbWzJHTGV0J3MbWzhHZ2V0G1sxMkdzdGFydGVkLg0NCg0NChtbMkcbWzFtQ2hvb3NlG1s5R3RoZRtbMTNHdGV4dBtbMThHc3R5bGUbWzI0R3RoYXQbWzI5R2xvb2tzG1szNUdiZXN0G1s0MEd3aXRoG1s0NUd5b3VyG1s1MEd0ZXJtaW5hbBtbMjJtDQ0KG1syRxtbMzg7NTsyNDZtVG8bWzVHY2hhbmdlG1sxMkd0aGlzG1sxN0dsYXRlciwbWzI0R3J1bhtbMjhHL3RoZW1lG1szOW0NDQoNDQobWzZHQXV0bxtbMTFHKG1hdGNoG1sxOEd0ZXJtaW5hbCkNDQobWzJHG1szODs1OzE1M23ina8bWzRHG1szODs1OzExNG3inJQbWzZHG1szODs1OzE1M21EYXJrG1sxMUdtb2RlG1szOW0NDQobWzZHTGlnaHQbWzEyR21vZGUNDQobWzZHRGFyaxtbMTFHbW9kZRtbMTZHKGNvbG9yYmxpbmQtZnJpZW5kbHkpDQ0KG1s2R0xpZ2h0G1sxMkdtb2RlG1sxN0coY29sb3JibGluZC1mcmllbmRseSkNDQobWzZHRGFyaxtbMTFHbW9kZRtbMTZHKEFOU0kbWzIyR2NvbG9ycxtbMjlHb25seSkNDQobWzZHTGlnaHQbWzEyR21vZGUbWzE3RyhBTlNJG1syM0djb2xvcnMbWzMwR29ubHkpDQ0KDQ0KG1syRxtbMzg7NTsyMzlt4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWM4pWMG1szOW0NDQobWzJHG1szODs1OzIzMW0bWzJtIDEbWzVHG1syMm0gG1szODs1OzgxbWZ1bmN0aW9uG1szODs1OzIzMW0gG1szODs1OzE0OG1ncmVldBtbMzg7NTsyMzFtKCkbWzIzR3sbWzM5bQ0NChtbMkcbWzM4OzU7MTY3bRtbNDg7NTs1Mm0gMiAtG1szODs1OzIzMW0gIGNvbnNvbGUubG9nKCJIZWxsbywgV29ybGQhIik7ICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgIBtbMzltG1s0OW0NDQobWzJHG1szODs1Ozc3bRtbNDg7NTsyMm0gMiArG1szODs1OzIzMW0gIGNvbnNvbGUuG1szODs1OzE0OG1sb2cbWzM4OzU7MjMxbSgbWzM4OzU7MTg2bSJIZWxsbywgG1s0ODs1OzI4bUNsYXVkZRtbNDg7NTsyMm0hIhtbMzg7NTsyMzFtKTsgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAbWzM5bRtbNDltDQ0KG1syRxtbMzg7NTsyMzFtG1sybSAzG1s1RxtbMjJtIH0bWzM5bQ0NChtbMkcbWzM4OzU7MjM5beKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjOKVjBtbMzltDQ0KG1syRxtbMzg7NTsyNDZtIFN5bnRheBtbMTBHdGhlbWU6G1sxN0dNb25va2FpG1syNUdFeHRlbmRlZBtbMzRHKGN0cmwrdBtbNDJHdG8bWzQ1R2Rpc2FibGUpG1szOW0NDQobWzFDG1sxNEE=",
};
function fixture(name) { return Buffer.from(FIXTURES[name], "base64").toString("utf8"); }
function splitAfter(s, marker) { // [through marker, rest]
  const i = s.indexOf(marker);
  return i < 0 ? [s, ""] : [s.slice(0, i + marker.length), s.slice(i + marker.length)];
}

// 20. Real less stream: content is painted from row 0 in the alt screen and
// leaving less restores the main screen.
{
  const t = new TermCore(177, 40);
  t.feed("user@mac ~ % less /etc/hosts\r\n");
  const stream = fixture("lessHosts");
  const [active, quit] = splitAfter(stream, "/etc/hosts (END)\x1b[27m");
  t.feed(active);
  eq(t.altActive, true, "less: alt screen active while running");
  ok(t.lineText(0).indexOf("# Managed by spawnd") === 0, "less: content starts at row 0");
  ok(t.lineText(5).indexOf("127.0.0.1 localhost") === 0, "less: hosts entry on row 5");
  ok(t.lineText(15).indexOf("fd8b:4f84:7d32:99::1 hatch-egress-proxy") === 0, "less: last hosts line on row 15");
  ok(t.lineText(16).indexOf("/etc/hosts (END)") === 0, "less: (END) status on row 16");
  eq(t.cell(0, 16).s.reverse, true, "less: (END) status is reverse video");
  t.feed(quit);
  eq(t.altActive, false, "less: alt screen left after quit");
  ok(t.lineText(0).indexOf("user@mac ~ % less /etc/hosts") === 0, "less: main screen restored after quit");
}

// 21. Real less repaint (Ctrl-L): the repaint repaints the whole screen by
// scrolling; the final grid is content rows, bold "~" filler rows, then the
// (END) status on the last row.
{
  const t = new TermCore(60, 12);
  const stream = fixture("lessRepaint");
  // The first paint's status also contains "(END)"; cut after the LAST one,
  // which ends the Ctrl-L repaint (the quit tail that follows is not fed).
  const i = stream.lastIndexOf("(END)\x1b[27m");
  t.feed(stream.slice(0, i + "(END)\x1b[27m".length));
  eq(t.altActive, true, "less repaint: alt screen active");
  eq(t.lineText(0), "alpha", "less repaint: row 0 is first content line");
  eq(t.lineText(1), "beta", "less repaint: row 1");
  eq(t.lineText(2), "gamma", "less repaint: row 2");
  eq(t.lineText(3), "~", "less repaint: tilde filler starts at row 3");
  eq(t.lineText(10), "~", "less repaint: tilde filler reaches row 10");
  eq(t.cell(0, 3).s.bold, true, "less repaint: tildes are bold");
  eq(t.lineText(11), "(END)", "less repaint: (END) on the last row");
  eq(t.cell(0, 11).s.reverse, true, "less repaint: (END) is reverse video");
}

// 22. Real Claude Code 2.1.323 boot stream: words are placed with CHA and the
// frame must not collapse or pick up stray attributes from prefixed CSI
// (XTMODKEYS CSI >4;2m, kitty keyboard CSI >5u / <u / ?u).
{
  const t = new TermCore(177, 40);
  t.feed(fixture("claudeBoot"));
  const rows = [];
  for (let y = 0; y < 40; y++) rows.push(t.lineText(y));
  const rowOf = (text) => rows.findIndex(r => r.indexOf(text) >= 0);
  eq(rows[1], "Welcome to Claude Code v2.1.323", "claude: banner intact on row 1 (no overwrite interleave)");
  eq(t.cell(0, 1).s.underline, false, "claude: banner not underlined by XTMODKEYS mis-parse");
  eq(t.cell(0, 1).s.dim, false, "claude: banner not dimmed by XTMODKEYS mis-parse");
  ok(rowOf("Let's get started.") > 1, "claude: 'Let's get started.' on its own row below the banner");
  ok(rowOf("Choose the text style") > rowOf("Let's get started."), "claude: theme prompt below greeting");
  ok(rowOf("Dark mode") > rowOf("Choose the text style"), "claude: theme options below prompt");
  ok(rowOf("function greet()") > rowOf("Dark mode"), "claude: preview code below options");
  ok(rowOf("Syntax theme:") > rowOf("function greet()"), "claude: syntax theme line below preview");
  ok(rowOf("Syntax theme:") >= 20, "claude: frame keeps full height (no vertical collapse)");
}

// 23. Paste payload shaping: newline normalization and bracketed paste.
{
  const t = new TermCore(80, 24);
  eq(t.pastePayload("ls -la"), "ls -la", "paste: plain single line unchanged");
  eq(t.pastePayload("echo a\necho b"), "echo a\recho b", "paste: LF becomes CR without bracketed paste");
  eq(t.pastePayload("echo a\r\necho b"), "echo a\recho b", "paste: CRLF normalized to one CR");
  eq(t.pastePayload("echo a\recho b"), "echo a\recho b", "paste: lone CR treated as newline");
  eq(t.pastePayload("make test\n"), "make test\r", "paste: trailing newline kept (runs the command)");
  eq(t.pastePayload(""), "", "paste: empty text stays empty");
  t.feed("\x1b[?2004h");
  eq(t.bracketedPaste, true, "paste: DECSET 2004 tracked");
  eq(t.pastePayload("echo a\necho b"), "\x1b[200~echo a\necho b\x1b[201~", "paste: bracketed paste wraps, LF kept inside");
  eq(t.pastePayload("echo a\r\necho b"), "\x1b[200~echo a\necho b\x1b[201~", "paste: bracketed paste normalizes CRLF to LF");
  eq(t.pastePayload("a\x1b[201~b"), "\x1b[200~ab\x1b[201~", "paste: embedded end marker stripped");
  t.feed("\x1b[?2004l");
  eq(t.pastePayload("echo a\necho b"), "echo a\recho b", "paste: DECRST 2004 restores plain payload");
}

// 24. UI helpers: click-to-focus decision for drag selection.
{
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */");
  const hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  if (hBegin < 0 || hEnd < 0) { console.error("FAIL: UI-HELPERS markers not found"); process.exit(1); }
  const helpers = new Function(html.slice(hBegin, hEnd) +
    "\nreturn { clickShouldFocusIme, screenshotFileName, canCopyImage, screenshotNotCopiedNote, formatSessionError, errorBarAfterEvent };")();
  eq(helpers.clickShouldFocusIme(""), true, "ui: plain click (no selection) focuses IME");
  eq(helpers.clickShouldFocusIme("selected text"), false, "ui: click ending a drag selection keeps the selection");
  eq(helpers.screenshotFileName(new Date("2026-11-16T16:06:27.891Z")), "browser-terminal-2026-11-16T16-06-27.png",
     "ui: screenshot file name format");
  // Screenshot (BT-009 FR-18): the picture goes to the clipboard where the
  // page can write one; where it cannot, the note says it was not copied.
  const Item = function () {};
  eq(helpers.canCopyImage(null, Item), false, "ui: no navigator -> no picture on the clipboard");
  eq(helpers.canCopyImage({}, Item), false, "ui: no clipboard (plain http that is not localhost) -> no");
  eq(helpers.canCopyImage({ clipboard: { writeText() {} } }, Item), false, "ui: a clipboard for text only -> no");
  eq(helpers.canCopyImage({ clipboard: { write() {} } }, undefined), false, "ui: no ClipboardItem -> no");
  eq(helpers.canCopyImage({ clipboard: { write() {} } }, Item), true, "ui: clipboard.write and ClipboardItem -> yes");
  eq(helpers.screenshotNotCopiedNote({ secure: false, error: "", name: "a.png" }),
     "A browser lets a page write to the clipboard only on https or localhost, and this address is neither: the screenshot was not copied. It was saved as a file (a.png) instead.",
     "ui: screenshot note on an address that has no clipboard");
  eq(helpers.screenshotNotCopiedNote({ secure: true, error: "NotAllowedError", name: "a.png" }),
     "The browser did not let this page put the picture on the clipboard (NotAllowedError): the screenshot was not copied. It was saved as a file (a.png) instead.",
     "ui: screenshot note after a refusal");
  eq(helpers.screenshotNotCopiedNote({ secure: true, error: "", name: "a.png" }),
     "This browser gives a page no way to put a picture on the clipboard: the screenshot was not copied. It was saved as a file (a.png) instead.",
     "ui: screenshot note in a browser without the means");
}

// 25. UI helpers: the session error bar shows a creation failure only
// for attempts the user made, keeps it across the socket close, and
// clears it on the next success. Automatic attempts (page-load restore,
// backoff reconnects) never raise it.
{
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */");
  const hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  const helpers = new Function(html.slice(hBegin, hEnd) +
    "\nreturn { formatSessionError, errorBarAfterEvent };")();
  eq(helpers.formatSessionError("spawn shell failed: posix_spawnp failed."),
     "Failed to start session: spawn shell failed: posix_spawnp failed.",
     "errbar: server message is prefixed for display");
  eq(helpers.formatSessionError(""), "Failed to start session", "errbar: empty message still names the failure");
  eq(helpers.formatSessionError(undefined), "Failed to start session", "errbar: missing message still names the failure");
  eq(helpers.formatSessionError("  no such session  "), "Failed to start session: no such session",
     "errbar: message is trimmed");

  let text = "";
  text = helpers.errorBarAfterEvent(text, { type: "error", message: "spawn shell failed: posix_spawnp failed." });
  eq(text, "Failed to start session: spawn shell failed: posix_spawnp failed.", "errbar: error event sets the text");
  text = helpers.errorBarAfterEvent(text, { type: "close" });
  ok(text.length > 0, "errbar: socket close does NOT clear the error");
  text = helpers.errorBarAfterEvent(text, { type: "open" });
  ok(text.length > 0, "errbar: socket open does NOT clear the error");
  text = helpers.errorBarAfterEvent(text, { type: "error", message: "no such session" });
  eq(text, "Failed to start session: no such session", "errbar: a newer error replaces the older one");
  text = helpers.errorBarAfterEvent(text, { type: "session", id: "abcd1234", name: "shell-1", alive: true });
  eq(text, "", "errbar: a successful session clears the error");
  eq(helpers.errorBarAfterEvent("", null), "", "errbar: null event keeps empty state");
  eq(helpers.errorBarAfterEvent("x", {}), "x", "errbar: typeless event keeps current text");

  // Automatic attempts: an error must not raise the bar at all.
  eq(helpers.errorBarAfterEvent("", { type: "error", message: "spawn shell failed: posix_spawnp failed." }, { alert: false }),
     "", "errbar: automatic attempt error does not raise the bar");
  eq(helpers.errorBarAfterEvent("x", { type: "error", message: "no such session" }, { alert: false }),
     "x", "errbar: automatic attempt error leaves an existing bar untouched");
  eq(helpers.errorBarAfterEvent("", { type: "error", message: "no such session" }, { alert: true }),
     "Failed to start session: no such session", "errbar: user attempt error raises the bar");
  eq(helpers.errorBarAfterEvent("x", { type: "session", id: "abcd1234", name: "shell-1", alive: true }, { alert: false }),
     "", "errbar: a successful session clears the error even for automatic attempts");
}

// 26. Wide chars: overwriting or erasing either half erases the whole
// char (regression tests from bt-freeze-repro/repro-b-widechar.js — a
// leftover half used to render as a stale glyph over TUI input lines).
{
  const t = new TermCore(20, 3);
  t.feed("あいうえお");
  t.feed("\x1b[1;2H"); // cx = 1: continuation cell of あ
  t.feed("X");
  eq(t.lineText(0), " Xいうえお", "wide: overwrite continuation cell erases the lead too");

  const t2 = new TermCore(20, 3);
  t2.feed("あいう");
  t2.feed("\x1b[1;4H"); // cx = 3: continuation cell of い
  t2.feed("\x1b[K");
  eq(t2.lineText(0), "あ", "wide: EL from a continuation cell erases the whole char");

  const t3 = new TermCore(20, 3);
  t3.feed("あいう");
  t3.feed("\x1b[1;2H"); // cx = 1: continuation cell of あ
  t3.feed("\x1b[1P");
  eq(t3.lineText(0), "あう", "wide: DCH at a continuation cell does not split the char");

  const t4 = new TermCore(20, 3);
  t4.feed("abcde");
  t4.feed("\x1b[1;2H");
  t4.feed("X");
  eq(t4.lineText(0), "aXcde", "wide: narrow overwrite unchanged (control)");

  const t5 = new TermCore(20, 3);
  t5.feed("あい");
  t5.feed("\x1b[1;1H"); // cx = 0: lead cell of あ
  t5.feed("X");
  eq(t5.lineText(0), "X い", "wide: overwrite lead cell erases the continuation too");

  const t6 = new TermCore(20, 3);
  t6.feed("ab");
  t6.feed("\x1b[1;1H");
  t6.feed("あ");
  eq(t6.lineText(0), "あ", "wide: wide char overwrites two narrow cells cleanly");

  const t7 = new TermCore(20, 3);
  t7.feed("あいう");
  t7.feed("\x1b[1;4H"); // cx = 3: continuation cell of い
  t7.feed("\x1b[1X");   // ECH 1 (erase in place, no shift)
  eq(t7.lineText(0), "あ  う", "wide: ECH on a continuation cell erases the whole char");

  const t8 = new TermCore(20, 3);
  t8.feed("あいう");
  t8.feed("\x1b[1;2H"); // cx = 1: continuation cell of あ
  t8.feed("\x1b[1@");   // ICH 1
  eq(t8.lineText(0), "あ いう", "wide: ICH at a continuation cell does not split the char");
}

// A screen the restore marker keeps (Issue #124, BT-003 FR-42): a
// full-screen program was running when the shell ended. The marker says
// "keep the screen" before it leaves the alt screen, and the program's
// last screen is in the history — after what the main screen held, before
// the marker's line.
{
  const KEEP = "\x1b]7373;bt;keep-screen\x07";
  const boundary = (keep) => "\x07\x1b\\\x1b[?2026l" + (keep ? KEEP : "") + "\x1b[?1049l\x1b7\x1b[r\x1b8";
  const marker = "\r\n\x1b[33m--- session restored after restart; the previous shell and its programs ended ---\x1b[0m\r\n";
  const markerLine = "--- session restored after restart; the previous shell and its programs ended ---";
  const program = "\x1b[?1049h\x1b[H\x1b[2J" + "\x1b[1;1Htitle of the program" + "\x1b[3;5H\x1b[32mthird row, indented\x1b[0m" + "\x1b[6;1Hstatus: working";
  const lines = (t) => (t.scrollbackText() + "\n" + t.screenText()).split("\n").map((l) => l.replace(/\s+$/, ""));
  const shown = (t) => { const all = lines(t); while (all.length && all[all.length - 1] === "") all.pop(); while (all.length && all[0] === "") all.shift(); return all; };

  const t = new TermCore(100, 24);
  t.feed("PS> app\r\n" + program + "\r\n" + boundary(true) + marker + "PS> fresh");
  eq(t.altActive, false, "kept screen: the alt screen was left");
  eq(JSON.stringify(shown(t)), JSON.stringify(["PS> app", "title of the program", "", "    third row, indented", "", "", "status: working", "", markerLine, "PS> fresh"]),
    "kept screen: what the main screen held, the program's last screen, the marker, the new prompt");
  // The rows keep their styles.
  const row = t.scrollback.find((r) => t.rowText(r).includes("third row"));
  ok(row && row[4].s !== row[0].s, "kept screen: a kept row has the colours it was drawn with");

  // Without the request (a marker written by an older version) nothing
  // of the program is left, as before.
  const old = new TermCore(100, 24);
  old.feed("PS> app\r\n" + program + "\r\n" + boundary(false) + marker + "PS> fresh");
  eq(JSON.stringify(shown(old)), JSON.stringify(["PS> app", "", markerLine, "PS> fresh"]), "kept screen: a marker that does not ask keeps nothing");

  // On the main screen the request does nothing.
  const plain = new TermCore(80, 24);
  plain.feed("PS> echo one\r\none\r\nPS> " + "\r\n" + boundary(true) + marker + "PS> fresh");
  const same = new TermCore(80, 24);
  same.feed("PS> echo one\r\none\r\nPS> " + "\r\n" + boundary(false) + marker + "PS> fresh");
  eq(JSON.stringify(lines(plain)), JSON.stringify(lines(same)), "kept screen: asked for on the main screen, nothing changes");
  eq(plain.cy + "," + plain.cx, same.cy + "," + same.cx, "kept screen: …nor where the cursor is");

  // A program that leaves the alt screen itself takes its screen along,
  // also after a request that was made earlier on the main screen.
  const quit = new TermCore(80, 24);
  quit.feed("PS> app\r\n" + KEEP + program + "\x1b[?1049l" + "PS> ");
  eq(JSON.stringify(shown(quit)), JSON.stringify(["PS> app", "PS>"]), "kept screen: a program that quits leaves nothing");

  // A screen taller than what the history's cut sent: only the rows that
  // were drawn are kept, without the blank ones below them; a blank
  // screen keeps nothing.
  const blank = new TermCore(100, 24);
  blank.feed("PS> app\r\n\x1b[?1049h\x1b[H\x1b[2J" + boundary(true) + marker + "PS> fresh");
  eq(JSON.stringify(shown(blank)), JSON.stringify(["PS> app", "", markerLine, "PS> fresh"]), "kept screen: a blank screen adds no rows");

  // More rows than the screen: the main screen's lines and the kept
  // screen are all in the history, in order.
  const tall = new TermCore(40, 6);
  let main = "";
  for (let i = 1; i <= 9; i++) main += "main-" + i + "\r\n";
  let frame = "\x1b[?1049h\x1b[H\x1b[2J";
  for (let y = 1; y <= 6; y++) frame += "\x1b[" + y + ";1Hframe-row-" + y;
  tall.feed(main + frame + boundary(true) + marker + "PS> fresh");
  const got = shown(tall).filter((l) => l !== "");
  const want = [];
  for (let i = 1; i <= 9; i++) want.push("main-" + i);
  for (let y = 1; y <= 6; y++) want.push("frame-row-" + y);
  want.push("--- session restored after restart; the", "previous shell and its programs ended --", "-", "PS> fresh");
  eq(JSON.stringify(got), JSON.stringify(want), "kept screen: nothing is lost on a small screen");
}

// What a dead program asked the terminal to send is off after the marker
// (Issue #247): a past session whose program had asked for mouse reports
// was reopened, and every move of the pointer was typed into the new
// shell. The boundary is the server's (RESTORE_BOUNDARY in
// rust/src/restore.rs).
{
  const boundary = "\x07\x1b\\\x1b[?2026l\x1b]7373;bt;keep-screen\x07\x1b[?1049l\x1b[?1;66;1000;1002;1003;1004;1005;1006;1015;2004l\x1b[?25h\x1b7\x1b[r\x1b8";
  const marker = "\r\n\x1b[33m--- session reopened; the previous shell and its programs ended ---\x1b[0m\r\n";
  const asked = "\x1b[?1049h\x1b[?1003h\x1b[?1006h\x1b[?1004h\x1b[?2004h\x1b[?1h\x1b[?66h\x1b[?25lTUI";
  const t = new TermCore(80, 24);
  t.feed("PS> app\r\n" + asked);
  eq([...t.mouseModes].sort().join(" "), "1003 1006", "leftover modes: the program asked for mouse reports");
  ok(t.focusReport && t.bracketedPaste && t.appCursor && t.appKeypad && !t.cursorVisible, "leftover modes: …and for the rest");
  t.feed(boundary + marker + "PS> ");
  eq(t.mouseModes.size, 0, "leftover modes: no mouse reports after the marker");
  ok(!t.focusReport && !t.bracketedPaste && !t.appCursor && !t.appKeypad, "leftover modes: no focus reports, bracketed paste, application keys");
  ok(t.cursorVisible, "leftover modes: the cursor is shown again");
  ok(!t.altActive, "leftover modes: the alt screen is left, as before");
  const lines = (t.scrollbackText() + "\n" + t.screenText()).split("\n").map((l) => l.trimEnd()).filter(Boolean);
  eq(lines.slice(-3).join("|"), "TUI|--- session reopened; the previous shell and its programs ended ---|PS>", "leftover modes: the kept screen, the marker and the prompt are where they were");
  // A program started afterwards is heard as before.
  t.feed("\x1b[?1000h\x1b[?1006h");
  eq([...t.mouseModes].sort().join(" "), "1000 1006", "leftover modes: a program that asks afterwards gets its reports");
  // With the boundary it had, the modes stayed on.
  const old = new TermCore(80, 24);
  old.feed("PS> app\r\n" + asked + "\x07\x1b\\\x1b[?2026l\x1b]7373;bt;keep-screen\x07\x1b[?1049l\x1b7\x1b[r\x1b8" + marker + "PS> ");
  eq([...old.mouseModes].sort().join(" "), "1003 1006", "leftover modes: the boundary it had left them on");
}

// Reopened past session (Issue #72): the marker must land AFTER the
// history's last line. The boundary resets the scroll region with
// DECSTBM, which also homes the cursor; the reopen boundary wraps it in
// DECSC / DECRC so the marker does not overwrite the screen's second row.
{
  const history = "PS> echo one\r\none\r\nPS> echo two\r\ntwo\r\nPS> ";
  const reopenBoundary = "\x07\x1b\\\x1b[?2026l\x1b[?1049l\x1b7\x1b[r\x1b8";
  const marker = "\r\n\x1b[33m--- session reopened; the previous shell and its programs ended ---\x1b[0m\r\n";
  const screen = (t) => {
    const out = [];
    for (let y = 0; y < t.rows; y++) { const l = t.lineText(y).replace(/\s+$/, ""); if (l) out.push(l); }
    return out;
  };
  const want = ["PS> echo one", "one", "PS> echo two", "two", "PS>",
    "--- session reopened; the previous shell and its programs ended ---", "PS> fresh"];
  const t = new TermCore(80, 24);
  t.feed(history + "\r\n" + reopenBoundary + marker + "PS> fresh");
  eq(JSON.stringify(screen(t)), JSON.stringify(want), "reopen: the marker follows the history, nothing is overwritten");
  // The same with a scroll region a dead program left behind.
  const r = new TermCore(80, 24);
  r.feed(history + "\x1b[2;4r\x1b[5;6H" + "\r\n" + reopenBoundary + marker + "PS> fresh");
  eq(JSON.stringify(screen(r)), JSON.stringify(want), "reopen: a leftover scroll region is reset, the cursor stays");
  eq(r.scrollTop + "," + r.scrollBottom, "0,23", "reopen: the scroll region is the whole screen again");

  // The restore marker (Issue #80) has the same prefix now: it is drawn
  // below the last line of the history and over none of it. With the
  // prefix it had — DECSTBM alone — it landed on the screen's second row.
  const restoreMarker = "\r\n\x1b[33m--- session restored after restart; the previous shell and its programs ended ---\x1b[0m\r\n";
  const restoreLine = "--- session restored after restart; the previous shell and its programs ended ---";
  const wantRestored = ["PS> echo one", "one", "PS> echo two", "two", "PS>", restoreLine, "PS> fresh"];
  const rs = new TermCore(100, 24);
  rs.feed(history + "\r\n" + reopenBoundary + restoreMarker + "PS> fresh");
  eq(JSON.stringify(screen(rs)), JSON.stringify(wantRestored), "restore: the marker follows the history, nothing is overwritten");
  const old = new TermCore(100, 24);
  old.feed(history + "\r\n" + "\x07\x1b\\\x1b[?2026l\x1b[?1049l\x1b[r" + restoreMarker + "PS> fresh");
  eq(screen(old)[1], restoreLine, "restore: the prefix it had put the marker on the second row, over the history");
  ok(!screen(old).includes("one"), "restore: …and that history line was gone");
  // A long history: the marker is the row right below its last line.
  const long = new TermCore(100, 24);
  let many = "";
  for (let i = 0; i < 80; i++) many += "pos-" + i + " x\r\n";
  long.feed(many + reopenBoundary + restoreMarker + "PS> fresh");
  const rows = (long.scrollbackText() + "\n" + long.screenText()).split("\n").map((l) => l.replace(/\s+$/, "")).filter(Boolean);
  eq(rows.filter((l) => l.startsWith("pos-")).length, 80, "restore: every line of a long history is there");
  eq(rows[rows.indexOf("pos-79 x") + 1], restoreLine, "restore: the marker is the row below the last line");
}

// 27. UI helpers: session recovery after the attached session is gone
// (server restart / idle destroy). The fallback picks a live session
// other than the dead one, or null -> create a fresh session.
{
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */");
  const hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  const helpers = new Function(html.slice(hBegin, hEnd) +
    "\nreturn { pickRecoverySession, reconnectDelayMs, tabAfterClose, pastSessionLabel, pastSessionMeta, formatSessionTime, pastPreviewLines, nextPastPreview };")();
  const list = [
    { id: "dead1", alive: true },
    { id: "live1", alive: true },
    { id: "gone1", alive: false },
    { id: "live2", alive: true },
  ];
  eq(helpers.pickRecoverySession(list, "dead1"), "live1", "recovery: first live session other than the dead one");
  eq(helpers.pickRecoverySession(list, "nosuch"), "dead1", "recovery: unknown exclude id -> first live session");
  eq(helpers.pickRecoverySession([{ id: "a", alive: false }], "x"), null, "recovery: no live session -> null (create fresh)");
  eq(helpers.pickRecoverySession([], "x"), null, "recovery: empty list -> null");
  eq(helpers.pickRecoverySession(null, "x"), null, "recovery: non-array list -> null");
  eq(helpers.pickRecoverySession(undefined, "x"), null, "recovery: missing list -> null");

  // Session tabs (Issue #72): closing the active tab activates the tab
  // to its right, else the one to its left; the last tab leaves none.
  eq(helpers.tabAfterClose(list, "live1"), "gone1", "tabs: closing a middle tab -> the next one to the right");
  eq(helpers.tabAfterClose(list, "dead1"), "live1", "tabs: closing the first tab -> the next one");
  eq(helpers.tabAfterClose(list, "live2"), "gone1", "tabs: closing the last tab -> the one to its left");
  eq(helpers.tabAfterClose([{ id: "only" }], "only"), null, "tabs: closing the only tab -> none (no session)");
  eq(helpers.tabAfterClose(list, "nosuch"), "dead1", "tabs: closed id not listed -> the first tab");
  eq(helpers.tabAfterClose([], "x"), null, "tabs: empty list -> null");
  eq(helpers.tabAfterClose(null, "x"), null, "tabs: non-array -> null");

  // Past sessions: entry label and the line under it.
  eq(helpers.pastSessionLabel({ name: "shell-3", user_name: "build" }), "build (shell-3)", "past: user name leads");
  eq(helpers.pastSessionLabel({ name: "shell-3", user_name: null }), "shell-3", "past: label alone");
  eq(helpers.formatSessionTime(""), "", "past: no time -> blank");
  eq(helpers.formatSessionTime(null), "", "past: null time -> blank");
  eq(helpers.formatSessionTime("not a time"), "", "past: unparsable time -> blank");
  const when = new Date(2026, 11, 5, 9, 7, 30);
  eq(helpers.formatSessionTime(when.toISOString()), "2026-12-05 09:07", "past: local time to the minute");
  eq(helpers.pastSessionMeta({ closed_at: when.toISOString(), created_at: null, last_active_at: null, cwd: "C:\\work" }),
     "closed 2026-12-05 09:07 · C:\\work", "past: unknown times are left out");
  eq(helpers.pastSessionMeta({ closed_at: when.toISOString(), created_at: when.toISOString(), last_active_at: when.toISOString(), cwd: "" }),
     "closed 2026-12-05 09:07 · created 2026-12-05 09:07 · last active 2026-12-05 09:07", "past: closed, created, last active");

  // Past sessions: the preview (Issue #161, BT-003 FR-58). What the
  // server answered, as the lines to show.
  const same = (actual, expected, name) => eq(JSON.stringify(actual), JSON.stringify(expected), name);
  same(helpers.pastPreviewLines({ lines: ["PS> echo hi", "hi", "PS>"] }), ["PS> echo hi", "hi", "PS>"], "preview: the lines as they are");
  same(helpers.pastPreviewLines({ lines: [] }), [], "preview: no lines is an answer (nothing to preview)");
  same(helpers.pastPreviewLines({ lines: ["<img src=x onerror=alert(1)>", "<b>&amp;</b>"] }), ["<img src=x onerror=alert(1)>", "<b>&amp;</b>"],
    "preview: markup is text, and stays as it was written");
  same(helpers.pastPreviewLines({ lines: ["    indented", "tail   "] }), ["    indented", "tail"], "preview: the indentation stays, blanks at the end go");
  same(helpers.pastPreviewLines({ lines: ["1", "2", "3", "4", "5", "6", "7", "8"] }), ["3", "4", "5", "6", "7", "8"], "preview: no more than six lines, the last ones");
  same(helpers.pastPreviewLines({ lines: ["a", 7, null, { x: 1 }, ["b"], "", "   ", "c"] }), ["a", "c"], "preview: only strings that hold something");
  same(helpers.pastPreviewLines({ lines: ["one\r\ntwo\x1b[31mred\x07\u0085"] }), ["one  two [31mred"], "preview: a line holds no line end and no control character");
  eq(Array.from(helpers.pastPreviewLines({ lines: ["あ".repeat(500)] })[0]).length, 200, "preview: a line has at most 200 characters");
  eq(helpers.pastPreviewLines({ lines: ["😀".repeat(300)] })[0], "😀".repeat(200), "preview: cut between characters, not inside one");
  for (const [answer, what] of [[null, "null"], [undefined, "nothing"], ["text", "a string"], [{}, "no lines"], [{ lines: "PS>" }, "lines that are no list"], [{ lines: null }, "null lines"]]) {
    eq(helpers.pastPreviewLines(answer), null, "preview: " + what + " is not an answer");
  }
  // Which preview is asked for next: in the order shown, each once.
  {
    const past = [{ id: "p1" }, { id: "p2" }, null, { name: "no id" }, { id: "p3" }];
    const known = new Map(), failed = new Set();
    eq(helpers.nextPastPreview(past, known, failed), "p1", "preview: the first entry first");
    known.set("p1", ["PS>"]);
    eq(helpers.nextPastPreview(past, known, failed), "p2", "preview: then the next without one");
    failed.add("p2");
    eq(helpers.nextPastPreview(past, known, failed), "p3", "preview: one that was asked in vain is not asked again");
    known.set("p3", []);
    eq(helpers.nextPastPreview(past, known, failed), null, "preview: an empty preview is a preview; none is left");
    failed.clear();
    eq(helpers.nextPastPreview(past, known, failed), "p2", "preview: asked again once the failures are forgotten (the dialog was opened again)");
    eq(helpers.nextPastPreview([], known, failed), null, "preview: no past sessions, nothing to ask");
    eq(helpers.nextPastPreview(null, known, failed), null, "preview: no list, nothing to ask");
  }

  eq(helpers.reconnectDelayMs(0), 500, "recovery: backoff starts at 500ms");
  eq(helpers.reconnectDelayMs(1), 1000, "recovery: backoff doubles");
  eq(helpers.reconnectDelayMs(2), 2000, "recovery: backoff doubles again");
  eq(helpers.reconnectDelayMs(3), 4000, "recovery: backoff keeps doubling");
  eq(helpers.reconnectDelayMs(4), 8000, "recovery: backoff caps at 8s");
  eq(helpers.reconnectDelayMs(10), 8000, "recovery: backoff stays capped");
  eq(helpers.reconnectDelayMs(-1), 500, "recovery: negative attempt clamps to the start");
}

// 28. Synchronized update (?2026): TermCore tracks the open/close state so
// the UI can hold painting until the frame is final.
{
  const t = new TermCore(80, 24);
  eq(t.syncUpdate, false, "?2026: initially off");
  t.feed("\x1b[?2026h");
  eq(t.syncUpdate, true, "?2026: h opens a synchronized update");
  t.feed("abc");
  eq(t.syncUpdate, true, "?2026: still open while content lands");
  eq(t.lineText(0), "abc", "?2026: content is applied to the grid while open");
  t.feed("\x1b[?2026l");
  eq(t.syncUpdate, false, "?2026: l closes the update");
  // Split across feeds: the CSI itself may straddle a chunk boundary.
  const t2 = new TermCore(80, 24);
  t2.feed("\x1b[?202");
  eq(t2.syncUpdate, false, "?2026: partial CSI does not open early");
  t2.feed("6h");
  eq(t2.syncUpdate, true, "?2026: split CSI still opens");
  // Combined with other private modes in one sequence.
  const t3 = new TermCore(80, 24);
  t3.feed("\x1b[?2026;1006h");
  eq(t3.syncUpdate, true, "?2026: combined params open the update");
  ok(t3.mouseModes.has(1006), "?2026: combined params keep other modes");
  t3.feed("\x1b[?2026l");
  eq(t3.syncUpdate, false, "?2026: close after combined open");
  // Reset (session re-attach) must not leave a stale open state behind.
  t3.feed("\x1b[?2026h");
  t3.resetAll();
  eq(t3.syncUpdate, false, "?2026: resetAll clears the open state");
}

// 29. UI helpers: the ?2026 paint decision — hold while a block is open,
// arm the fallback timer only once, render as soon as no block is open.
{
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */");
  const hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  const helpers = new Function(html.slice(hBegin, hEnd) +
    "\nreturn { syncHoldAction };")();
  eq(helpers.syncHoldAction(false, false), "render", "syncHold: no block -> render");
  eq(helpers.syncHoldAction(false, true), "render", "syncHold: block closed with timer pending -> render");
  eq(helpers.syncHoldAction(true, false), "hold", "syncHold: block open, no timer -> hold (arm fallback)");
  eq(helpers.syncHoldAction(true, true), "wait", "syncHold: block open, timer armed -> wait");
}

// 30. TermCore counts ?2026 block closes (syncClosed): the paint path
// uses the counter to notice that a frame became final inside a feed.
{
  const t = new TermCore(80, 24);
  eq(t.syncClosed, 0, "?2026 count: starts at 0");
  t.feed("\x1b[?2026h");
  eq(t.syncClosed, 0, "?2026 count: open does not count");
  t.feed("\x1b[?2026l");
  eq(t.syncClosed, 1, "?2026 count: close counts once");
  t.feed("\x1b[?2026l");
  eq(t.syncClosed, 1, "?2026 count: redundant close does not count");
  t.feed("\x1b[?2026h\x1b[?2026l");
  eq(t.syncClosed, 2, "?2026 count: open+close inside one feed counts");
  t.feed("\x1b[?1006;2026h");
  t.feed("\x1b[?1006;2026l");
  eq(t.syncClosed, 3, "?2026 count: combined params count");
  t.resetAll();
  eq(t.syncClosed, 0, "?2026 count: resetAll clears the counter");
}

// 31. UI helpers: the sync-close paint decision and the wheel send plan.
{
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */");
  const hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  const helpers = new Function(html.slice(hBegin, hEnd) +
    "\nreturn { syncClosePaint, planWheelSend };")();
  const scp = helpers.syncClosePaint;
  eq(scp(-Infinity, 0, 8), true, "syncClosePaint: never painted -> paint now");
  eq(scp(100, 105, 8), false, "syncClosePaint: 5ms after last paint -> coalesce");
  eq(scp(100, 108, 8), true, "syncClosePaint: 8ms after last paint -> paint now");
  const plan = helpers.planWheelSend;
  const check = (acc, gestureStart, cap, steps, rest, name) => {
    const p = plan(acc, 20, cap, gestureStart);
    eq(p.steps, steps, name + " (steps)");
    eq(p.restPx, rest, name + " (rest)");
  };
  check(0, false, 3, 0, 0, "wheelPlan: no delta");
  check(19, false, 3, 0, 19, "wheelPlan: sub-line mid-gesture waits");
  check(19, true, 3, 1, -1, "wheelPlan: gesture start borrows the first line");
  check(3, true, 3, 1, -17, "wheelPlan: small first delta still starts");
  check(1, true, 3, 0, 1, "wheelPlan: 1px jitter does not start");
  check(-3, true, 3, -1, 17, "wheelPlan: upward gesture start borrows");
  check(20, false, 3, 1, 0, "wheelPlan: exactly one line");
  check(75, false, 3, 3, 15, "wheelPlan: event cap leaves a drainable backlog");
  check(-75, false, 3, -3, -15, "wheelPlan: upward event cap");
  check(45, false, 2, 2, 5, "wheelPlan: drain cap");
  // Distance preservation over a gesture: borrowed line is repaid by the
  // accumulator, so the total steps match the pixel distance.
  let acc = 0, total = 0;
  for (const d of [3, 5, 8, 12, 17, 23, 30]) {
    acc += d;
    const p = plan(acc, 20, 3, total === 0);
    total += p.steps; acc = p.restPx;
  }
  eq(total, Math.floor(98 / 20), "wheelPlan: gesture total matches distance");
}

// Mouse reports (Issue #112): what is sent for a press, a release and a
// move, by the tracking mode the app asked for and by the encoding.
{
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */");
  const hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  const { mouseTracking, mouseReport } = new Function(html.slice(hBegin, hEnd) +
    "\nreturn { mouseTracking, mouseReport };")();
  const modes = (...n) => new Set(n);
  const ev = (kind, button, col, row, mods = {}) => ({ kind, button, col, row, ...mods });
  const hex = (str) => [...str].map((c) => c.charCodeAt(0).toString(16).padStart(2, "0")).join(" ");

  eq(mouseTracking(modes()), null, "mouse: no mode, no tracking");
  eq(mouseTracking(modes(1006)), null, "mouse: ?1006 alone is an encoding, not a request");
  eq(mouseTracking(modes(1000)), "button", "mouse: ?1000");
  eq(mouseTracking(modes(1000, 1002)), "drag", "mouse: ?1002 over ?1000");
  eq(mouseTracking(modes(1000, 1002, 1003, 1006)), "any", "mouse: ?1003 over the others");

  // No tracking mode: nothing, whatever the event.
  for (const m of [modes(), modes(1006)]) {
    eq(mouseReport(m, ev("down", 0, 1, 1)), "", "mouse: no tracking, press");
    eq(mouseReport(m, ev("up", 0, 1, 1)), "", "mouse: no tracking, release");
    eq(mouseReport(m, ev("move", 0, 1, 1)), "", "mouse: no tracking, drag");
    eq(mouseReport(m, ev("move", null, 1, 1)), "", "mouse: no tracking, move");
  }

  // ?1006: the button stays in the release, which ends in "m".
  for (const track of [1000, 1002, 1003]) {
    const m = modes(track, 1006);
    eq(mouseReport(m, ev("down", 0, 12, 5)), "\x1b[<0;12;5M", `mouse: ?${track} SGR left press`);
    eq(mouseReport(m, ev("up", 0, 12, 5)), "\x1b[<0;12;5m", `mouse: ?${track} SGR left release`);
    eq(mouseReport(m, ev("down", 1, 1, 1)), "\x1b[<1;1;1M", `mouse: ?${track} SGR middle press`);
    eq(mouseReport(m, ev("up", 1, 1, 1)), "\x1b[<1;1;1m", `mouse: ?${track} SGR middle release`);
    eq(mouseReport(m, ev("down", 2, 300, 80)), "\x1b[<2;300;80M", `mouse: ?${track} SGR right press, far cell`);
    eq(mouseReport(m, ev("up", 2, 300, 80)), "\x1b[<2;300;80m", `mouse: ?${track} SGR right release`);
  }
  // The old encoding: three bytes, each +32; a release names no button (3).
  for (const track of [1000, 1002, 1003]) {
    const m = modes(track);
    eq(hex(mouseReport(m, ev("down", 0, 12, 5))), "1b 5b 4d 20 2c 25", `mouse: ?${track} old left press`);
    eq(hex(mouseReport(m, ev("up", 0, 12, 5))), "1b 5b 4d 23 2c 25", `mouse: ?${track} old release`);
    eq(hex(mouseReport(m, ev("down", 1, 1, 1))), "1b 5b 4d 21 21 21", `mouse: ?${track} old middle press`);
    eq(hex(mouseReport(m, ev("down", 2, 1, 1))), "1b 5b 4d 22 21 21", `mouse: ?${track} old right press`);
    eq(hex(mouseReport(m, ev("up", 2, 1, 1))), "1b 5b 4d 23 21 21", `mouse: ?${track} old right release`);
  }
  // Moves: none under ?1000; with a button under ?1002; all under ?1003.
  eq(mouseReport(modes(1000, 1006), ev("move", 0, 3, 3)), "", "mouse: ?1000 says nothing of a drag");
  eq(mouseReport(modes(1000, 1006), ev("move", null, 3, 3)), "", "mouse: ?1000 says nothing of a move");
  eq(mouseReport(modes(1002, 1006), ev("move", 0, 3, 4)), "\x1b[<32;3;4M", "mouse: ?1002 left drag");
  eq(mouseReport(modes(1002, 1006), ev("move", 2, 3, 4)), "\x1b[<34;3;4M", "mouse: ?1002 right drag");
  eq(mouseReport(modes(1002, 1006), ev("move", null, 3, 4)), "", "mouse: ?1002 says nothing of a move with no button");
  eq(mouseReport(modes(1003, 1006), ev("move", 1, 3, 4)), "\x1b[<33;3;4M", "mouse: ?1003 middle drag");
  eq(mouseReport(modes(1003, 1006), ev("move", null, 3, 4)), "\x1b[<35;3;4M", "mouse: ?1003 move with no button");
  eq(hex(mouseReport(modes(1002), ev("move", 0, 3, 4))), "1b 5b 4d 40 23 24", "mouse: ?1002 old drag");
  eq(hex(mouseReport(modes(1003), ev("move", null, 3, 4))), "1b 5b 4d 43 23 24", "mouse: ?1003 old move with no button");
  // Modifiers: shift 4, alt 8, ctrl 16.
  eq(mouseReport(modes(1000, 1006), ev("down", 0, 1, 1, { alt: true })), "\x1b[<8;1;1M", "mouse: alt");
  eq(mouseReport(modes(1000, 1006), ev("down", 0, 1, 1, { ctrl: true })), "\x1b[<16;1;1M", "mouse: ctrl");
  eq(mouseReport(modes(1000, 1006), ev("down", 2, 1, 1, { shift: true, alt: true, ctrl: true })), "\x1b[<30;1;1M", "mouse: all modifiers");
  eq(mouseReport(modes(1002, 1006), ev("move", 0, 1, 1, { ctrl: true })), "\x1b[<48;1;1M", "mouse: ctrl drag");
  eq(hex(mouseReport(modes(1000), ev("up", 0, 1, 1, { ctrl: true }))), "1b 5b 4d 33 21 21", "mouse: old release with ctrl");
  // The old encoding has one byte per coordinate, and the input is sent
  // as text: up to cell 95 (byte 127), nothing beyond.
  eq(hex(mouseReport(modes(1000), ev("down", 0, 95, 95))), "1b 5b 4d 20 7f 7f", "mouse: old encoding, the last cell it can name");
  eq(mouseReport(modes(1000), ev("down", 0, 96, 1)), "", "mouse: old encoding, a column it cannot name");
  eq(mouseReport(modes(1000), ev("down", 0, 1, 96)), "", "mouse: old encoding, a row it cannot name");
  eq(mouseReport(modes(1000, 1006), ev("down", 0, 96, 96)), "\x1b[<0;96;96M", "mouse: ?1006 names the same cell");
  // Not a button the protocol names.
  eq(mouseReport(modes(1003, 1006), ev("down", 3, 1, 1)), "", "mouse: a fourth button is not reported");
  eq(mouseReport(modes(1003, 1006), ev("down", null, 1, 1)), "", "mouse: a press needs a button");
}

// --- 32. Row mutation versions (render() element-reuse key) -----------------
// render() reuses a row's DOM element iff the row array is identical and
// its version is unchanged, so every cell-level mutation path must bump
// the version of the row array it writes — and pure cursor/scroll
// movement must not.
{
  const t = new TermCore(10, 3);
  const row0 = t.grid[0];
  eq(t.rowVersion(row0), 0, "rowVer: fresh row starts at 0");
  t.feed("ab");
  eq(t.rowVersion(row0), 2, "rowVer: printChar bumps per char");
  const v = t.rowVersion(row0);
  t.feed("\x1b[3;1H"); // cursor move only
  eq(t.rowVersion(row0), v, "rowVer: cursor move does not bump");
  t.feed("\x1b[K");
  ok(t.rowVersion(t.grid[2]) > 0, "rowVer: erase-in-line bumps its row");
  eq(t.rowVersion(row0), v, "rowVer: erase on another row leaves this one");
  t.feed("\x1b[1;1H\x1b[2P"); // DCH on row 0
  ok(t.rowVersion(row0) > v, "rowVer: DCH bumps its row");
  const v2 = t.rowVersion(row0);
  t.feed("\x1b[2@"); // ICH on row 0
  ok(t.rowVersion(row0) > v2, "rowVer: ICH bumps its row");
  const v3 = t.rowVersion(row0);
  t.feed("́"); // combining char attaches to lastCell
  ok(t.rowVersion(row0) > v3, "rowVer: combining char bumps the cell's row");
  const t2 = new TermCore(4, 2);
  t2.feed("xy\x1b[2J");
  ok(t2.rowVersion(t2.grid[0]) > 0 && t2.rowVersion(t2.grid[1]) > 0,
     "rowVer: erase-in-display bumps all rows");
  const t3 = new TermCore(4, 2);
  t3.feed("\x1b#8");
  ok(t3.rowVersion(t3.grid[0]) > 0 && t3.rowVersion(t3.grid[1]) > 0,
     "rowVer: DECALN bumps all rows");
  // A row scrolled into scrollback keeps identity + version (no bump):
  // the local-scroll fast path repositions its element without repaint.
  const t4 = new TermCore(4, 2);
  t4.feed("one\r\ntwo\r\nthree\r\n");
  const sbRow = t4.scrollback[t4.scrollback.length - 1];
  const sbVer = t4.rowVersion(sbRow);
  t4.feed("four\r\n");
  eq(t4.rowVersion(sbRow), sbVer, "rowVer: scrollback row is not mutated by later output");
}

// 33. Terminal queries: OSC 10/11 color reports, primary DA, kitty flags
// query. Apps (Codex measured) probe these at startup to pick a theme;
// the replies must go through onResponse and never reach the screen.
{
  const t = new TermCore(80, 24);
  const resps = [];
  t.onResponse = (s) => { resps.push(s); };
  t.feed("\x1b]11;?\x1b\\");
  eq(resps.join(""), "\x1b]11;rgb:0c0c/0f0f/1414\x1b\\", "OSC 11;? reports the theme background (ST)");
  resps.length = 0;
  t.feed("\x1b]10;?\x07");
  eq(resps.join(""), "\x1b]10;rgb:d8d8/dede/e9e9\x1b\\", "OSC 10;? reports the theme foreground (BEL)");
  resps.length = 0;
  t.feed("\x1b]10;rgb:0000/0000/0000\x07"); // setting form: not a query
  eq(resps.length, 0, "OSC 10 set form gets no reply");
  t.feed("\x1b]0;window title\x07");
  eq(resps.length, 0, "OSC 0 (title) gets no reply");
  eq(t.screenText().trim(), "", "OSC content is never drawn");
  t.feed("\x1b[c");
  eq(resps.join(""), "\x1b[?1;2c", "primary DA answers VT220-style");
  resps.length = 0;
  t.feed("\x1b[?u");
  eq(resps.join(""), "\x1b[?0u", "kitty flags query answers 0 (unsupported)");
  resps.length = 0;
  t.feed("\x1b[>7u"); // kitty push: not a query
  eq(resps.length, 0, "kitty push gets no reply");
  // A query split across feeds still answers once, at the terminator.
  t.feed("\x1b]11");
  eq(resps.length, 0, "no reply before the OSC terminator");
  t.feed(";?\x1b\\");
  eq(resps.join(""), "\x1b]11;rgb:0c0c/0f0f/1414\x1b\\", "split OSC 11;? answers at ST");
}
{
  // Caller-supplied theme colors (the UI layer passes the CSS variables).
  const t = new TermCore(80, 24, { fg: "#112233", bg: "#AABBCC" });
  const resps = [];
  t.onResponse = (s) => { resps.push(s); };
  t.feed("\x1b]10;?\x1b\\\x1b]11;?\x1b\\");
  eq(resps.join(""), "\x1b]10;rgb:1111/2222/3333\x1b\\\x1b]11;rgb:aaaa/bbbb/cccc\x1b\\",
     "OSC replies use the configured colors, channels scaled to 16 bit");
  const t2 = new TermCore(80, 24, { fg: "red", bg: "#12345" }); // invalid: defaults
  const resps2 = [];
  t2.onResponse = (s) => { resps2.push(s); };
  t2.feed("\x1b]11;?\x07");
  eq(resps2.join(""), "\x1b]11;rgb:0c0c/0f0f/1414\x1b\\", "invalid color opts fall back to the theme defaults");
}
{
  // Real stream: Codex 0.164.0-alpha.9 (VM) startup, the first 55 bytes of
  // a pty recording (the same probe column bt-scroll-perf/cap_vm.py
  // answers). The probes arrive in this order: DSR 6n, OSC 10;?, OSC 11;?,
  // kitty query, primary DA — and the replies must come back in order.
  const raw = Buffer.from("G1s/MjAwNGgbWz40OzBtG1s+N3UbWz8xMDA0aBtbNm4bXTEwOz8bXBtdMTE7PxtcG1s/dRtbYw==", "base64").toString("utf8");
  const t = new TermCore(120, 30);
  const resps = [];
  t.onResponse = (s) => { resps.push(s); };
  t.feed(raw);
  eq(resps.join(""),
     "\x1b[1;1R" +
     "\x1b]10;rgb:d8d8/dede/e9e9\x1b\\" +
     "\x1b]11;rgb:0c0c/0f0f/1414\x1b\\" +
     "\x1b[?0u" +
     "\x1b[?1;2c",
     "Codex startup probes get the full reply column in order");
  eq(t.screenText().trim(), "", "Codex probe bytes draw nothing");
}

// 34. UI helpers: SyncScan + planOutFeed — the receive-path batching
// must know where ?2026 blocks begin and end in output TermCore has
// not parsed yet, so a flush can feed whole frames and hold a frame
// whose close has not arrived. The scanner mirrors TermCore's own
// sequence handling (BT-009 FR-54).
{
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */");
  const hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  const helpers = new Function(html.slice(hBegin, hEnd) +
    "\nreturn { SyncScan, planOutFeed };")();
  const { SyncScan, planOutFeed } = helpers;
  const CAP = 64 * 1024, EXT = 64 * 1024;

  // Plain text: no blocks, the cap is the only limit.
  {
    const s = new SyncScan();
    s.scan("hello world");
    eq(s.blocks.length, 0, "scan: plain text has no blocks");
    eq(s.syncOpen, false, "scan: plain text leaves sync closed");
    eq(planOutFeed(11, s.blocks, CAP, EXT), 11, "plan: short plain text feeds whole");
    eq(planOutFeed(100000, s.blocks, CAP, EXT), CAP, "plan: plain text slices at the cap");
    eq(planOutFeed(0, s.blocks, CAP, EXT), 0, "plan: empty queue feeds nothing");
  }
  // One complete block.
  {
    const s = new SyncScan();
    const stream = "\x1b[?2026h" + "abc" + "\x1b[?2026l";
    s.scan(stream);
    eq(s.blocks.length, 1, "scan: one block recorded");
    eq(s.blocks[0][0], 0, "scan: block starts at the open ESC");
    eq(s.blocks[0][1], stream.length, "scan: block ends past the close final");
    eq(s.syncOpen, false, "scan: closed block leaves sync closed");
    eq(planOutFeed(stream.length, s.blocks, CAP, EXT), stream.length, "plan: a whole frame feeds whole");
    s.consume(stream.length);
    eq(s.blocks.length, 0, "scan: consume drops a fully fed block");
  }
  // Open block at the tail: feed only what precedes it.
  {
    const s = new SyncScan();
    s.scan("ab\x1b[?2026hcd");
    eq(s.syncOpen, true, "scan: unclosed block is open");
    eq(s.blocks[0][0], 2, "scan: open block starts after the prefix");
    eq(s.blocks[0][1], Infinity, "scan: open block has no end yet");
    eq(planOutFeed(9, s.blocks, CAP, EXT), 2, "plan: an open tail block feeds only its prefix");
    eq(planOutFeed(5000, [[0, Infinity]], CAP, EXT), 0, "plan: an open head block holds everything");
  }
  // Sequences split across chunks are still recognized.
  {
    const s = new SyncScan();
    s.scan("\x1b[?202");
    eq(s.blocks.length, 0, "scan: a split open is not yet a block");
    s.scan("6h");
    eq(s.blocks.length, 1, "scan: a split open completes across chunks");
    s.scan("xx\x1b[?202");
    s.scan("6l");
    eq(s.blocks[0][1], 18, "scan: a split close completes across chunks");
    eq(s.syncOpen, false, "scan: split close closes the block");
  }
  // ?2026 without its ESC inside a string is content; an ESC ends the
  // string, and the block that it begins is one (as TermCore reads it).
  {
    const s = new SyncScan();
    s.scan("\x1b]0;title[?2026h\x07" + "\x1bPz[?2026h\x07[?2026h\x1b\\");
    eq(s.blocks.length, 0, "scan: the letters of ?2026 inside a string are not a block");
    for (const cut of ["\x1b]0;title", "\x1bPz\x07", "\x1b_z", "\x1b[3", "\x1b("]) {
      const text = cut + "\x1b[?2026h";
      for (let at = 0; at <= text.length; at++) {
        const s2 = new SyncScan();
        s2.scan(text.slice(0, at)); s2.scan(text.slice(at));
        eq(JSON.stringify(s2.blocks.map((b) => b[0])), JSON.stringify([cut.length]), "scan: a block behind " + JSON.stringify(cut) + ", cut off by its ESC, in two pieces at " + at);
      }
    }
    // CAN and SUB cancel: what follows is text.
    const s4 = new SyncScan();
    s4.scan("\x1b[?\x182026h" + "\x1b\x1a[?2026h" + "\x1b]0;\x18[?2026h" + "\x1bP\x1a[?2026h");
    eq(s4.blocks.length, 0, "scan: a cancelled sequence opens no block");
    s4.scan("\x1b]0;t\x18\x1b[?2026h");
    eq(s4.blocks.length, 1, "scan: ... and one behind a cancelled string is seen");
    // A control character behind the ESC does not end the sequence.
    const s6 = new SyncScan();
    s6.scan("\x1b\x07[?2026h");
    eq(s6.syncOpen, true, "scan: a BEL between the ESC and its [");
    // "ESC ( 0" is over at its 0: a letter behind it is text.
    const s5 = new SyncScan();
    s5.scan("\x1b(0\x1b[?2026h");
    eq(s5.blocks[0][0], 3, "scan: a block right behind a charset");
    const s3 = new SyncScan();
    s3.scan("\x1b]0;t\x1b\\" + "\x1b[?2026h");
    eq(s3.blocks.length, 1, "scan: a block after an ST-terminated string is seen");
    eq(s3.blocks[0][0], 7, "scan: block offset counts the string bytes");
  }
  // Multi-parameter mode sequences: only a list containing 2026 counts.
  {
    const s = new SyncScan();
    s.scan("\x1b[?2026;1006h");
    eq(s.syncOpen, true, "scan: ?2026;1006h opens");
    s.scan("\x1b[?1006l");
    eq(s.syncOpen, true, "scan: ?1006l alone does not close");
    s.scan("\x1b[?2026l");
    eq(s.syncOpen, false, "scan: ?2026l closes");
    const s2 = new SyncScan();
    s2.scan("\x1b[?2026h\x1b[?2026h\x1b[?2026l");
    eq(s2.blocks.length, 1, "scan: a repeated open is one block (transitions only)");
  }
  // planOutFeed at the cap boundary.
  {
    eq(planOutFeed(70000, [[0, 70000]], CAP, EXT), 70000,
       "plan: a frame ending within extend past the cap feeds whole");
    eq(planOutFeed(200000, [[0, 200000]], CAP, EXT), CAP,
       "plan: a giant closed frame slices at the cap");
    eq(planOutFeed(1000, [[100, 200]], 150, EXT), 100,
       "plan: cap inside a later block feeds the prefix first");
    eq(planOutFeed(1000, [[100, 200]], CAP, EXT), 1000,
       "plan: a block ending before the cap does not limit the feed");
  }
  // consume() shifts the spans of partially fed blocks.
  {
    const s = new SyncScan();
    s.scan("0123456789\x1b[?2026hAB\x1b[?2026l");
    s.consume(10);
    eq(s.blocks[0][0], 0, "scan: consume shifts a block start to the head");
    eq(s.blocks[0][1], 18, "scan: consume shifts a block end");
  }
  // Cross-check against TermCore: chunked feeding along the scanner's
  // plan reaches the same screen as one whole feed.
  {
    const stream = "pre\x1b[?2026h\x1b[H\x1b[38;5;75mframe one\x1b[K\x1b[?2026l" +
                   "mid\x1b]0;title\x07\x1b[?2026h\x1b[Hframe two\x1b[?2026lpost";
    const whole = new TermCore(40, 5);
    whole.feed(stream);
    const s = new SyncScan();
    const chunked = new TermCore(40, 5);
    let rest = stream;
    s.scan(rest);
    let guard = 0;
    while (rest.length && guard++ < 50) {
      const n = planOutFeed(rest.length, s.blocks, 16, 16);
      if (n <= 0) break;
      chunked.feed(rest.slice(0, n));
      s.consume(n);
      rest = rest.slice(n);
    }
    eq(rest.length, 0, "scan/plan: the whole stream is feedable in slices");
    eq(chunked.screenText(), whole.screenText(), "scan/plan: sliced feeding matches whole feeding");
    eq(chunked.syncClosed, whole.syncClosed, "scan/plan: block closes are counted the same");
  }
}

// 35. UI helpers: perf instrumentation aggregation (?perf=1). The frame
// buckets, UTF-8 byte counting and the window aggregator are pure, so
// they are driven here with synthetic values; the render counters are
// the H1/H2 probes (target = rows render() had to decide on, rebuilt =
// rows paintRow() actually rebuilt, sigHit = the difference).
{
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */");
  const hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  const helpers = new Function(html.slice(hBegin, hEnd) +
    "\nreturn { perfFrameBucket, utf8ByteLength, PerfAgg };")();

  eq(helpers.perfFrameBucket(0), 0, "perf bucket: 0ms -> 0");
  eq(helpers.perfFrameBucket(16.7), 0, "perf bucket: 16.7ms -> 0 (boundary)");
  eq(helpers.perfFrameBucket(16.8), 1, "perf bucket: 16.8ms -> 1");
  eq(helpers.perfFrameBucket(33), 1, "perf bucket: 33ms -> 1 (boundary)");
  eq(helpers.perfFrameBucket(33.1), 2, "perf bucket: 33.1ms -> 2");
  eq(helpers.perfFrameBucket(50), 2, "perf bucket: 50ms -> 2 (boundary)");
  eq(helpers.perfFrameBucket(50.1), 3, "perf bucket: 50.1ms -> 3");
  eq(helpers.perfFrameBucket(100), 3, "perf bucket: 100ms -> 3 (boundary)");
  eq(helpers.perfFrameBucket(100.1), 4, "perf bucket: 100.1ms -> 4");
  eq(helpers.perfFrameBucket(5000), 4, "perf bucket: huge -> 4");

  eq(helpers.utf8ByteLength(""), 0, "utf8: empty");
  eq(helpers.utf8ByteLength("abc\x1b[0m"), 7, "utf8: ASCII + escapes count 1 each");
  eq(helpers.utf8ByteLength("é"), 2, "utf8: 2-byte char");
  eq(helpers.utf8ByteLength("あ"), 3, "utf8: 3-byte char");
  eq(helpers.utf8ByteLength("😀"), 4, "utf8: surrogate pair counts 4, not 6");
  eq(helpers.utf8ByteLength("aあb"), 5, "utf8: mixed widths");

  const agg = new helpers.PerfAgg(1000);
  agg.noteFrameInterval(16.7);
  agg.noteFrameInterval(20);
  agg.noteFrameInterval(120);
  agg.noteFrameInterval(-5); // clock noise: ignored
  agg.noteLongTask(80);
  agg.noteLongTask(55.25);
  agg.noteRender(12.34, 60, 60); // H1 shape: every target row rebuilt
  agg.noteRender(3, 10, 4);       // signature fallback rescued 6 rows
  agg.noteFeed(100, 100);
  agg.noteFeed(10, 30);
  const snap = agg.snapshot({
    cols: 235, rows: 60, dpr: 2, visibilityChanges: 1,
    longtaskSupported: true, final: false, clientTs: "2026-11-18T00:00:00.000Z",
  }, 6000);
  eq(snap.kind, "bt-perf", "perf snap: kind tag");
  eq(snap.windowMs, 5000, "perf snap: window length");
  eq(snap.cols, 235, "perf snap: cols carried from meta");
  eq(snap.rows, 60, "perf snap: rows carried from meta");
  eq(snap.dpr, 2, "perf snap: dpr carried from meta");
  eq(snap.visibilityChanges, 1, "perf snap: visibility changes carried");
  eq(snap.longtaskSupported, true, "perf snap: longtask support flag");
  eq(snap.final, false, "perf snap: final flag");
  eq(snap.frames.count, 3, "perf snap: negative interval ignored");
  eq(JSON.stringify(snap.frames.hist), JSON.stringify([1, 1, 0, 0, 1]), "perf snap: frame histogram");
  eq(snap.frames.maxMs, 120, "perf snap: frame max");
  eq(snap.longtasks.count, 2, "perf snap: longtask count");
  eq(snap.longtasks.totalMs, 135.3, "perf snap: longtask total (0.1ms rounding)");
  eq(snap.longtasks.maxMs, 80, "perf snap: longtask max");
  eq(snap.renders.count, 2, "perf snap: render count");
  eq(snap.renders.totalMs, 15.3, "perf snap: render total (0.1ms rounding)");
  eq(snap.renders.maxMs, 12.3, "perf snap: render max");
  eq(snap.renders.targetRowsTotal, 70, "perf snap: target rows total");
  eq(snap.renders.targetRowsMax, 60, "perf snap: target rows max");
  eq(snap.renders.rebuiltRowsTotal, 64, "perf snap: rebuilt rows total");
  eq(snap.renders.rebuiltRowsMax, 60, "perf snap: rebuilt rows max");
  eq(snap.renders.sigHitRowsTotal, 6, "perf snap: sig hits = target - rebuilt");
  eq(snap.feeds.count, 2, "perf snap: feed count");
  eq(snap.feeds.chars, 110, "perf snap: feed chars");
  eq(snap.feeds.bytes, 130, "perf snap: feed bytes");

  // snapshot() resets the window: a second snapshot is all zeros and
  // its window starts where the first one ended.
  const snap2 = agg.snapshot({
    cols: 235, rows: 60, dpr: 2, visibilityChanges: 0,
    longtaskSupported: false, final: true, clientTs: "2026-11-18T00:00:05.000Z",
  }, 11000);
  eq(snap2.windowMs, 5000, "perf snap2: window restarts at previous snapshot");
  eq(snap2.frames.count, 0, "perf snap2: counters reset");
  eq(snap2.renders.count, 0, "perf snap2: renders reset");
  eq(snap2.feeds.bytes, 0, "perf snap2: feeds reset");
  eq(snap2.longtaskSupported, false, "perf snap2: unsupported longtask recorded as false");
  eq(snap2.final, true, "perf snap2: final flag set");
}

// 36. UI helpers: perf enablement (perfOnFor). ?perf=1 is the entry
// point; once seen, the main script latches it into sessionStorage
// (bt_perf) because the token gate's GET form drops the query on
// submit, and the load after the gate must still measure. The pure
// decision is: on iff the parameter is exactly "1" or the latched
// flag is exactly "1"; anything else is off.
{
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */");
  const hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  const helpers = new Function(html.slice(hBegin, hEnd) +
    "\nreturn { perfOnFor };")();

  eq(helpers.perfOnFor("1", null), true, "perf on: ?perf=1 in the URL");
  eq(helpers.perfOnFor("1", "1"), true, "perf on: param and latched flag");
  eq(helpers.perfOnFor(null, "1"), true, "perf on: latched flag survives the gate hop (param gone)");
  eq(helpers.perfOnFor(null, null), false, "perf off: no param, no flag (normal use)");
  eq(helpers.perfOnFor(null, "0"), false, "perf off: stored value other than \"1\"");
  eq(helpers.perfOnFor("0", null), false, "perf off: ?perf=0 does not enable");
  eq(helpers.perfOnFor("", null), false, "perf off: empty param does not enable");
  eq(helpers.perfOnFor("0", "1"), true, "perf on: a non-\"1\" param does not clear the latch");
}

// 37. Issue #53: the restore marker must survive a replay whose
// saved stream ends mid-sequence. A shell killed while emitting
// leaves the persisted scrollback ending inside an unterminated
// string sequence (PowerShell/PSReadLine sets an OSC title on
// every prompt render; DCS likewise), an open ?2026 frame, or the
// alt screen — and the marker bytes appended raw are parsed as
// part of that dangling construct, so the line never renders.
// RESTORE_MARKER opens with a boundary reset (BEL + ST, ?2026
// close, alt-screen exit, scroll-region reset); these feeds pin
// that the marker line is VISIBLE after each dangling state.
{
  const dangling = {
    "unterminated OSC title": "PS> echo hi\r\nhi\r\nPS> \x1b]0;title from the dead shell",
    "unterminated OSC 7": "PS> \x1b]7;file://host/Users/x",
    "unterminated DCS": "PS> \x1bPz$rgpayload",
    "open ?2026 frame": "PS> \x1b[?2026hpartial prompt paint",
    "scroll region left set": "PS> \x1b[5;20rregion content",
  };
  for (const [name, tail] of Object.entries(dangling)) {
    const t = new TermCore(80, 24);
    t.feed(tail);
    t.feed(RESTORE_MARKER);
    t.feed("fresh prompt> ");
    const all = t.scrollbackText() + "\n" + t.screenText();
    ok(all.includes("session restored after restart"), `restore marker visible after ${name} (Issue #53)`);
    ok(all.includes("fresh prompt>"), `fresh shell output visible after ${name} (Issue #53)`);
  }
  // Alt screen left active by the dead program: the marker (and
  // the fresh shell) belong on the MAIN screen — painted into the
  // alt grid they vanish the moment anything leaves the alt
  // screen, taking the whole restored boundary with them.
  {
    const t = new TermCore(80, 24);
    t.feed("main screen line\r\n\x1b[?1049halt screen content");
    t.feed(RESTORE_MARKER);
    t.feed("fresh prompt> ");
    t.feed("\x1b[?1049l"); // a later full-screen app enters and leaves alt
    const all = t.scrollbackText() + "\n" + t.screenText();
    ok(all.includes("session restored after restart"), "restore marker survives a later alt exit (Issue #53)");
    ok(all.includes("main screen line"), "restore returns to the main screen (Issue #53)");
  }
}

// 38. Issue #53 (recurrence): a restored session's replay ends with
// the history tail and the restore marker ON THE GRID. When the tab
// attaches it reports its real size, and on Windows the fresh
// shell's ConPTY answers the resize with a full-viewport repaint of
// its own screen (a prompt and blanks) — overwriting whatever the
// replay left on the grid. (The persisted bytes were complete all
// along; the loss is render-side.) The client therefore seals the
// replay into scrollback — sealScrollback, driven by the server's
// replay_end message — before any live output lands. These tests
// pin both halves: an unsealed replay really does lose its tail to
// a repaint (the bug), and a sealed replay survives it.
{
  const repaint = (rows, prompt) => {
    let s = "\x1b[?25l\x1b[H";
    for (let r = 0; r < rows; r++) {
      if (r === 0) s += prompt;
      s += "\x1b[K";
      if (r < rows - 1) s += "\r\n";
    }
    return s + "\x1b[1;1H\x1b[?25h";
  };
  const history = [];
  for (let i = 0; i < 60; i++) history.push(`history line ${i}\r\n`);
  const replay = history.join("") + "FINAL_CMD_OUTPUT\r\n" + RESTORE_MARKER + "fresh prompt> ";

  // The bug, pinned: without the seal, the repaint erases the tail.
  {
    const t = new TermCore(80, 24);
    t.feed(replay);
    t.feed(repaint(24, "fresh prompt> "));
    const all = t.scrollbackText() + "\n" + t.screenText();
    ok(!all.includes("session restored after restart"), "repaint erases the unsealed restore marker (Issue #53 bug)");
    ok(!all.includes("FINAL_CMD_OUTPUT"), "repaint erases the unsealed history tail (Issue #53 bug)");
    ok(all.includes("history line 0"), "repaint leaves already-scrolled-back history intact (Issue #53)");
  }
  // The fix: seal first; the repaint then only touches the grid.
  {
    const t = new TermCore(80, 24);
    t.feed(replay);
    eq(typeof t.sealScrollback, "function", "TermCore exposes sealScrollback (Issue #53)");
    if (typeof t.sealScrollback === "function") {
      t.sealScrollback();
      eq(t.screenText().trim(), "", "seal leaves a blank grid (Issue #53)");
      ok(t.scrollbackText().includes("session restored after restart"), "seal moves the marker into scrollback (Issue #53)");
      t.feed(repaint(24, "fresh prompt> "));
      const all = t.scrollbackText() + "\n" + t.screenText();
      ok(all.includes("session restored after restart"), "sealed marker survives the ConPTY repaint (Issue #53)");
      ok(all.includes("FINAL_CMD_OUTPUT"), "sealed history tail survives the ConPTY repaint (Issue #53)");
      ok(t.screenText().includes("fresh prompt>"), "repaint draws the live screen after the seal (Issue #53)");
    }
  }
}

// 39. Issue #53 (third round): a restore marker ALSO dies mid-feed,
// before replay_end. The real machine's saved stream — read directly
// from sessions.json (2026-12-04) — has the shape:
//   …history tail → boundary reset + marker → ESC[2J → pwsh prompt…
// The [2J is the fresh shell's startup clear, captured into the
// stream at the PREVIOUS restore. When a later client replays that
// stream, the clear is processed in the middle of the feed and
// erases the grid in place: the screenful then on the grid — the
// history tail and the previous restore's marker — vanishes without
// ever reaching scrollback. rc.15's seal cannot help: it runs at
// replay_end, after the clear already fired. The fix is a replay
// guard in TermCore: while a restored session's replay is fed
// (bracketed by in-order queue actions), a full clear first copies
// the grid's content into scrollback. These tests drive the stream
// through the real client queue path — SyncScan + planOutFeed + the
// flush loop's action/take/feed order — with the chunks interleaved
// exactly as the page enqueues them (guard on at the session hello,
// guard off right after the replay chunk, seal at replay_end).
{
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */");
  const hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  const { SyncScan, planOutFeed } = new Function(html.slice(hBegin, hEnd) +
    "\nreturn { SyncScan, planOutFeed };")();
  const FEED_CAP = 64 * 1024, FEED_EXT = 64 * 1024;

  // A synchronous mirror of flushOutput's core loop: action chunks
  // run in stream order; text is scanned, planned and fed in slices.
  function driveQueue(t, chunks) {
    const scan = new SyncScan();
    const queue = [];
    let len = 0;
    for (const c of chunks) {
      if (typeof c === "string") { queue.push(c); len += c.length; scan.scan(c); }
      else queue.push(c);
    }
    const take = (n) => {
      let s = "";
      while (n > 0 && queue.length && typeof queue[0] === "string") {
        const h = queue[0];
        if (h.length <= n) { s += h; n -= h.length; queue.shift(); }
        else { s += h.slice(0, n); queue[0] = h.slice(n); n = 0; }
      }
      len -= s.length;
      return s;
    };
    for (;;) {
      while (queue.length && typeof queue[0] !== "string") {
        const a = queue.shift();
        if (a && typeof a.action === "function") a.action();
      }
      if (!len) break;
      let n = planOutFeed(len, scan.blocks, FEED_CAP, FEED_EXT);
      if (n <= 0) n = Math.min(len, FEED_CAP); // flushOutput's hold-timeout fallback
      const s = take(n);
      scan.consume(s.length);
      t.feed(s);
      if (!len && !queue.length) break;
    }
  }

  // The real stream shape at 80x24: PS-flavored history (an OSC
  // title per prompt), era-1 final commands, the previous restore's
  // marker, the fresh shell's startup clear + prompt + new commands,
  // and the current restore's marker at the tail (the server appends
  // it to the replay).
  const era1 = [];
  for (let i = 0; i < 40; i++)
    era1.push(`\x1b]0;powershell\x07PS C:\\Users\\test> echo line-${i}\r\nline-${i} output\r\n`);
  era1.push("PS C:\\Users\\test> echo PREV_FINAL\r\nPREV_FINAL_CMD\r\nPS C:\\Users\\test> ");
  // Era 2 (the shell started by the previous restore): its startup
  // clear, then enough commands that its final ones sit at the
  // bottom of the grid — the geometry the real machine had. (The
  // tail marker's own boundary reset homes the cursor, DECSTBM
  // style, and its text lands on the grid's top rows; the two era-2
  // lines under it are not asserted on.)
  const era2 = [];
  era2.push("\x1b[2J\x1b[HPS C:\\Users\\test> echo POST\r\nPOST_RESTORE_CMD\r\n");
  for (let i = 0; i < 4; i++)
    era2.push(`PS C:\\Users\\test> echo post-${i}\r\npost-${i} output\r\n`);
  era2.push("PS C:\\Users\\test> echo POST_FINAL\r\nPOST_FINAL_CMD\r\nPS C:\\Users\\test> ");
  const stream = era1.join("") + RESTORE_MARKER + era2.join("") + RESTORE_MARKER;
  const markerCount = (s) => s.split("session restored after restart").length - 1;
  const repaint = (rows, prompt) => {
    let s = "\x1b[?25l\x1b[H";
    for (let r = 0; r < rows; r++) {
      if (r === 0) s += prompt;
      s += "\x1b[K";
      if (r < rows - 1) s += "\r\n";
    }
    return s + "\x1b[1;1H\x1b[?25h";
  };
  // Split the replay at awkward points — inside the first marker's
  // text, inside the [2J itself — the way a sliced flush could.
  const cut1 = stream.indexOf("session restored") + 3;
  const cut2 = stream.indexOf("\x1b[2J") + 2;
  const chunks = [stream.slice(0, cut1), stream.slice(cut1, cut2), stream.slice(cut2)];

  // The bug, pinned (rc.15 behavior: seal only, no guard): the
  // mid-feed clear erases the first marker and the history tail;
  // only the tail marker survives, via the seal.
  {
    const t = new TermCore(80, 24);
    driveQueue(t, [...chunks, { action: () => t.sealScrollback() }]);
    const all = t.scrollbackText() + "\n" + t.screenText();
    eq(markerCount(all), 1, "unguarded replay keeps only the tail marker (Issue #53 bug)");
    ok(!all.includes("PREV_FINAL_CMD"), "unguarded replay loses the history tail to the mid-feed clear (Issue #53 bug)");
    ok(all.includes("POST_FINAL_CMD"), "unguarded replay keeps the new shell's tail via the seal");
  }

  // The fix: guard bracketed around the replay, seal at replay_end.
  {
    const t = new TermCore(80, 24);
    driveQueue(t, [
      { action: () => { t.replayGuard = true; } },
      ...chunks,
      { action: () => { t.replayGuard = false; } },
      { action: () => t.sealScrollback() },
    ]);
    let all = t.scrollbackText() + "\n" + t.screenText();
    eq(markerCount(all), 2, "guarded replay keeps both restore markers (Issue #53)");
    ok(t.scrollbackText().includes("session restored after restart"),
       "guard moves the first marker into scrollback at the clear (Issue #53)");
    ok(all.includes("PREV_FINAL_CMD"), "guarded replay keeps the history tail (Issue #53)");
    ok(all.includes("POST_FINAL_CMD"), "guarded replay keeps the post-clear tail (Issue #53)");
    // …and the ConPTY repaint after the attach changes nothing.
    t.feed(repaint(24, "PS C:\\Users\\test> "));
    all = t.scrollbackText() + "\n" + t.screenText();
    eq(markerCount(all), 2, "guarded + sealed replay survives the repaint (Issue #53)");
    ok(all.includes("PREV_FINAL_CMD"), "history tail survives the repaint (Issue #53)");
  }

  // Guard semantics at the TermCore level.
  {
    const t = new TermCore(40, 5);
    t.feed("one\r\ntwo\r\nthree");
    t.replayGuard = true;
    t.feed("\x1b[2J\x1b[Hnew");
    ok(t.scrollbackText().includes("one") && t.scrollbackText().includes("three"),
       "guard: a full clear preserves the grid into scrollback");
    eq(t.lineText(0), "new", "guard: the clear still blanks the grid");
    t.replayGuard = false;
    t.feed("\r\nfour");
    t.feed("\x1b[2J\x1b[Hgone");
    ok(!t.scrollbackText().includes("four") && !t.screenText().includes("four"),
       "guard off: a full clear erases as before");
    // Partial clears are not guarded: ED 0 erases in place.
    const t2 = new TermCore(40, 5);
    t2.feed("alpha\r\nbeta");
    t2.replayGuard = true;
    t2.feed("\x1b[H\x1b[J");
    eq(t2.scrollbackText(), "", "guard: a partial clear (ED 0) does not preserve");
    // Alt-screen content is never preserved into scrollback.
    const t3 = new TermCore(40, 5);
    t3.feed("main line\r\n");
    t3.replayGuard = true;
    t3.feed("\x1b[?1049hALT CONTENT\x1b[2J\x1b[?1049l");
    ok(!t3.scrollbackText().includes("ALT CONTENT"), "guard: alt-screen content is not preserved");
    ok(t3.screenText().includes("main line"), "guard: leaving alt restores the main screen");
    // resetAll drops the guard (a fresh attach starts unguarded).
    t3.resetAll();
    eq(t3.replayGuard, false, "resetAll clears the replay guard");
  }
}

// --- A long history (BT-009 FR-8) ----------------------------------------
// The history is kept in full, up to tens of thousands of lines, and what
// it costs must not grow with the screen's width or be paid again on every
// line and every resize.
{
  // The default limit is tens of thousands of lines.
  const big = new TermCore(80, 24);
  ok(big.scrollbackLimit >= 50000, "history: the default limit is at least 50,000 lines");

  // Every line up to the limit is kept and read back, in order.
  const t = new TermCore(40, 5, { scrollbackLimit: 2000 });
  let out = "";
  for (let i = 1; i <= 1500; i++) out += "line-" + i + "\r\n";
  t.feed(out);
  eq(t.scrollback.length, 1500 - 4, "history: every line that left the screen is kept");
  eq(t.rowText(t.scrollback[0]), "line-1", "history: the first line reads back");
  eq(t.rowText(t.scrollback[t.scrollback.length - 1]), "line-1496", "history: the last line reads back");
  eq(t.visibleText(t.scrollback.length).split("\n")[0], "line-1", "history: the view at the top starts with the first line");

  // Past the limit the oldest lines go; never more than the limit is
  // kept, and never much less (the oldest go a batch at a time, not one
  // array shift per line).
  out = "";
  for (let i = 1501; i <= 9000; i++) out += "line-" + i + "\r\n";
  t.feed(out);
  ok(t.scrollback.length <= 2000, "history: never more than the limit (" + t.scrollback.length + ")");
  ok(t.scrollback.length >= 2000 - 256, "history: and not much less than the limit (" + t.scrollback.length + ")");
  eq(t.rowText(t.scrollback[t.scrollback.length - 1]), "line-8996", "history: the newest line is the last");
  const first = Number(t.rowText(t.scrollback[0]).slice(5));
  eq(first, 8996 - t.scrollback.length + 1, "history: the lines kept are the newest ones, without a gap");
  // A small limit is exact (the tests and a config may set one).
  const small = new TermCore(20, 2, { scrollbackLimit: 3 });
  small.feed("a\r\nb\r\nc\r\nd\r\ne\r\nf\r\ng\r\n");
  eq(small.scrollbackText(), "d\ne\nf", "history: a small limit is kept exactly");

  // A row in the history holds its text, not the width of the screen: no
  // cells for the blank rest of the line.
  const w = new TermCore(200, 3);
  w.feed("short\r\n\x1b[41mred\x1b[0m tail\r\n\r\n\r\n\r\n");
  ok(w.scrollback[0].length <= 5, "history: a row keeps no cells for the blank rest of its line (" + w.scrollback[0].length + ")");
  eq(w.rowText(w.scrollback[0]), "short", "history: the trimmed row reads the same");
  eq(w.rowText(w.scrollback[1]), "red tail", "history: a styled row reads the same");
  eq(w.scrollback[1][0].s.bg, 1, "history: and keeps its colors");
  eq(w.scrollback[2].length, 0, "history: an empty line holds no cells");
  // Blanks that show (a background color to the end of the line) stay.
  const bg = new TermCore(10, 2);
  bg.feed("\x1b[44m\x1b[Kx\x1b[0m\r\n\r\n\r\n");
  eq(bg.scrollback[0].length, 10, "history: blanks with a background color are kept");

  // Equal cells are one object in the history: 50,000 lines of text do
  // not cost 50,000 x columns objects.
  const sh = new TermCore(30, 2);
  sh.feed("aaa\r\naaa\r\n\x1b[32mgg\x1b[0m\r\n\x1b[32mgg\x1b[0m\r\nend\r\n\r\n\r\n");
  ok(sh.scrollback[0][0] === sh.scrollback[0][1] && sh.scrollback[0][0] === sh.scrollback[1][2],
     "history: equal plain cells are shared");
  ok(sh.scrollback[2][0] === sh.scrollback[3][1], "history: equal cells of equal style are shared, although each line set the style anew");
  ok(sh.scrollback[0][0] !== sh.scrollback[2][0], "history: cells of different style are not");
  // A taller window (Issue #84). The history stays where it is: no row
  // of it comes back onto the screen. The screen keeps its rows at the
  // top and gets blank rows at the bottom — which is what the console
  // (ConPTY) does with its own screen before it paints it again in full.
  // Rows pulled back from the history were painted over by that, and
  // were gone from the page.
  const grow = new TermCore(20, 4);
  let printed = "";
  for (let i = 0; i < 10; i++) printed += "gr-" + i + "\r\n";
  grow.feed(printed + "PS> ");
  eq(grow.scrollbackText().split("\n").length, 7, "grow: seven lines are in the history before");
  eq(grow.screenText(), "gr-7\ngr-8\ngr-9\nPS>", "grow: the screen before");
  const historyBefore = grow.scrollback.slice();
  grow.resize(20, 7);
  ok(grow.scrollback.length === 7 && historyBefore.every((r, i) => grow.scrollback[i] === r),
     "grow: a taller window takes no row out of the history");
  eq(grow.screenText(), "gr-7\ngr-8\ngr-9\nPS>\n\n\n", "grow: the screen keeps its rows at the top, blank rows are added below");
  eq(grow.cx + "," + grow.cy, "4,3", "grow: the cursor stays on its row");
  // The console's repaint of its whole screen, as ConPTY sends it after
  // the resize: its rows from the top, the rest erased.
  grow.feed("\x1b[H" + "gr-7\x1b[K\r\ngr-8\x1b[K\r\ngr-9\x1b[K\r\nPS> \x1b[K\x1b[J");
  const all = (grow.scrollbackText() + "\n" + grow.screenText()).split("\n").filter((l) => l.startsWith("gr-"));
  eq(all.join(" "), [0, 1, 2, 3, 4, 5, 6, 7, 8, 9].map((i) => "gr-" + i).join(" "), "grow: after the console's repaint every line is there, once");
  // Smaller, then taller (the order the window is dragged in): still all.
  grow.resize(20, 3);
  grow.feed("\x1b[H" + "gr-8\x1b[K\r\ngr-9\x1b[K\r\nPS> \x1b[K\x1b[J");
  grow.resize(20, 9);
  grow.feed("\x1b[H" + "gr-8\x1b[K\r\ngr-9\x1b[K\r\nPS> \x1b[K\x1b[J");
  const again = (grow.scrollbackText() + "\n" + grow.screenText()).split("\n").filter((l) => l.startsWith("gr-"));
  eq(again.join(" "), [0, 1, 2, 3, 4, 5, 6, 7, 8, 9].map((i) => "gr-" + i).join(" "), "grow: smaller and taller again, every line is there, once");
  // Shorter, with the screen not full: the blank rows below the cursor
  // go, nothing moves into the history (the console keeps its rows at
  // the top, and its repaint would show them a second time).
  const part = new TermCore(20, 8);
  part.feed("one\r\ntwo\r\nPS> ");
  part.resize(20, 5);
  eq(part.scrollback.length, 0, "shrink: a screen that still fits gives nothing to the history");
  eq(part.screenText(), "one\ntwo\nPS>\n\n", "shrink: its rows stay at the top");
  eq(part.cx + "," + part.cy, "4,2", "shrink: the cursor stays on its row");
  // Shorter than what is on it: the rows above the cursor's new place go
  // into the history, in order.
  part.resize(20, 2);
  eq(part.scrollbackText(), "one", "shrink: the row that no longer fits goes into the history");
  eq(part.screenText(), "two\nPS>", "shrink: the cursor's row is the last");
  eq(part.cx + "," + part.cy, "4,1", "shrink: the cursor follows its row");
  // The alternate screen grows the same way, and the main screen under it.
  const alt = new TermCore(10, 2);
  alt.feed("a\r\nb\r\nc\x1b[?1049hALT");
  alt.resize(10, 4);
  eq(alt.scrollbackText(), "a", "grow: the history is untouched under the alternate screen");
  alt.feed("\x1b[?1049l");
  eq(alt.screenText(), "b\nc\n\n", "grow: the main screen under it grew at the bottom too");
  // …and shrinks with it: its rows above the saved cursor go into the history.
  const alt2 = new TermCore(10, 4);
  alt2.feed("a\r\nb\r\nc\r\nd\x1b[?1049hALT");
  alt2.resize(10, 2);
  eq(alt2.screenText(), "ALT\n", "shrink: the alternate screen gives nothing to the history");
  alt2.feed("\x1b[?1049l");
  eq(alt2.scrollbackText(), "a\nb", "shrink: the main screen under the alternate one gave its top rows to the history");
  eq(alt2.screenText(), "c\nd", "shrink: and is as high as the window");
  eq(alt2.cx + "," + alt2.cy, "1,1", "shrink: its cursor is where it was, on the last row");

  // Issue #324: no repaint from the shell is needed to recover the suffix.
  const narrow = new TermCore(16, 5);
  narrow.feed("abcd\x1b[31m界\x1b[0mefg");
  narrow.resize(5, 5);
  eq(narrow.screenText(), "abcd\n界efg\n\n\n", "resize: a wide character moves intact");
  eq(narrow.cell(1, 1).w, 0, "resize: the continuation follows the wide cell");
  ok(narrow.cell(0, 1).s.fg !== null, "resize: the style follows the text");
  narrow.feed("!");
  narrow.resize(16, 5);
  eq(narrow.lineText(0), "abcd界efg!", "resize: pending wrap and wide padding survive a round trip");
  eq(narrow.cx + "," + narrow.cy, "10,0", "resize: insertion point follows the text");

  const full = new TermCore(12, 2);
  full.feed("before\r\nabcdefghijkl");
  full.resize(4, 2);
  eq(full.historyText(), "before\nabcdefghijkl", "resize: overflow reaches history in order");
  full.feed("!");
  eq(full.historyText(), "before\nabcdefghijkl!", "resize: output continues at the right margin");

  const hidden = new TermCore(12, 4);
  hidden.feed("abcdefghij\x1b[?1049hALT");
  hidden.resize(5, 4);
  hidden.feed("\x1b[?1049l!");
  eq(hidden.screenText(), "abcde\nfghij\n!\n", "resize: the saved main screen and cursor reflow together");

  const nowrap = new TermCore(4, 2);
  nowrap.feed("abcd\x1b[?1049h\x1b[?7l\x1b[?1049l!");
  eq(nowrap.screenText(), "abc!\n", "resize: disabling wrap in the alternate screen cancels pending wrap");

  for (const alt of [false, true]) {
    const t = new TermCore(60, 5);
    const text = "ABCDEF".split("").map(c => c.repeat(20)).join("");
    t.feed(text + "\x1b[H");
    if (alt) t.feed("\x1b[?1049h");
    t.resize(20, 5);
    if (alt) t.feed("\x1b[?1049l");
    t.feed("!");
    eq(t.lineText(0), "!" + "A".repeat(19), "resize: cursor stays on A, alternate=" + alt);
    eq(t.scrollback.length, 0, "resize: the cursor row never enters history");
    t.resize(60, 5);
    eq(t.historyText().trimEnd(), "!" + text.slice(1), "resize: rows below the cursor return in order");
    t.resize(20, 5);
    t.feed("\x1b[2J");
    t.resize(60, 5);
    eq(t.historyText().trimEnd(), "", "resize: cleared rows never return");
  }

  const promptOnly = new TermCore(60, 5);
  promptOnly.feed("a".repeat(60) + "\x1b[5;1H\x1b]133;A\x07\x1b[H");
  promptOnly.resize(20, 5);
  promptOnly.resize(60, 5);
  eq(promptOnly.promptOf(4), 1, "resize: a prompt alone keeps its row");

  // Issue #327: the last column ceases to be padding once overwritten.
  for (const replacement of ["ABCDE", "ABC語", "ABCD "]) {
    const t = new TermCore(5, 4);
    t.feed("abcd界\x1b[H" + replacement);
    eq(t.historyText().trimEnd(), replacement + "界", "copy: keep the overwritten margin " + replacement);
    t.resize(10, 4);
    eq(t.lineText(0), replacement + "界", "resize: keep the overwritten margin " + replacement);
    if (replacement === "ABC語") eq(t.cell(4, 0).w, 0, "resize: keep the wide character's continuation");
    t.feed("!");
    eq(t.lineText(0), replacement + "!", "resize: insertion follows the overwritten margin");
  }
  {
    const t = new TermCore(5, 4);
    t.feed("abcd界\x1b[HX");
    t.resize(10, 4);
    eq(t.lineText(0), "Xbcd界", "resize: untouched padding still disappears");
  }
  for (const edit of ["\x1b[@", "\x1b[4hX"]) {
    const t = new TermCore(5, 4);
    t.feed("abcd界\x1b[H" + edit);
    t.resize(10, 4);
    eq(t.lineText(0), (edit === "\x1b[@" ? " " : "X") + "abcd界", "resize: insertion shifts text into the padding");
  }

  // DECSAVECURSOR can precede the switch to the alternate screen by a resize.
  for (const mode of [47, 1047]) {
    const t = new TermCore(60, 4);
    t.feed("\x1b[1;50H\x1b[?1048h\x1b[H");
    t.resize(20, 4);
    t.feed("\x1b[?" + mode + "h");
    t.resize(30, 4);
    t.feed("\x1b[?" + mode + "l\x1b[?1048l!");
    eq(t.lineText(0), " ".repeat(19) + "!", "resize: saved column fits the source row for ?" + mode);
  }

  // Another width folds the history's lines anew (#326); a row whose line
  // looks the same is not made again.
  const rz = new TermCore(20, 3);
  rz.feed("one two three four\r\nfive\r\nsix\r\nseven\r\neight\r\n");
  const rows = rz.scrollback.slice();
  rz.resize(10, 3);
  eq(rz.scrollbackText(), "one two th\nree four\nfive\nsix", "history: a narrower screen folds a long row, and shows all of it");
  ok(rows.slice(1).every((r, i) => rz.scrollback[i + 2] === r), "history: ... and leaves the rows that fit alone");
  rz.resize(30, 3);
  eq(rz.scrollbackText(), "one two three four\nfive\nsix", "history: a wider screen joins the row again");
  eq(rz.rowText(rz.scrollback[0]), "one two three four", "history: and the whole row is there again");
  eq(rz.visibleText(rz.scrollback.length).split("\n")[0], "one two three four", "history: the view reads it");

  { // What a row carries goes with its text: styles, wide characters, links, prompts, images.
    const t = new TermCore(12, 2);
    t.feed("\x1b]133;A\x07\x1b[31mabc\x1b[0m界defg界hi\r\n\x1b]133;A\x07\r\nz\r\n\r\n");
    t.scrollback[0].images = [{ id: 1, x: 3, c: 2, r: 1 }, { id: 2, x: 9, c: 1, r: 1 }];
    const before = JSON.stringify(t.scrollback.map((row) => [...row]));
    t.resize(4, 2);
    eq(t.scrollback.slice(0, 5).map((row) => t.rowText(row)).join("|"), "abc|界de|fg界|hi|", "history: a wide character is not cut in two");
    eq(t.scrollback[0].wrapPad + "," + t.scrollback[1][0].w + "," + t.scrollback[1][1].w, "1,2,0", "history: ... it moves with both its cells");
    ok(t.scrollback[0][0].s.fg !== null && t.scrollback[1][0].s.fg === null, "history: the style follows the text");
    eq([0, 1, 2, 3, 4].map((i) => t.promptOf(i)).join(""), "10001", "history: a prompt stays on its line's first row, with or without text");
    eq(JSON.stringify(t.scrollback.map((row) => (row.images || []).map((im) => [im.id, im.x]))).slice(0, 25), "[[],[[1,0]],[[2,2]],[],[]", "history: an image stays at its cell");
    t.resize(12, 2);
    eq(JSON.stringify(t.scrollback.map((row) => [...row])), before, "history: and back, it is as it was");
    eq(JSON.stringify(t.scrollback[0].images.map((im) => im.x)), "[3,9]", "history: ... the images too");
  }
  { // The blanks before a wrap are text, though the history does not keep them.
    const t = new TermCore(10, 2);
    t.feed("ab" + " ".repeat(8) + "cd\r\n\r\n\r\n");
    eq(t.scrollback[0].length, 2, "history: (the blanks at the wrap are not kept)");
    t.resize(20, 2);
    eq(t.rowText(t.scrollback[0]), "ab        cd", "history: the blanks at a wrap are there when it is joined");
  }
  { // A line that is on both sides of the edge between history and screen
    const t = new TermCore(6, 3);
    t.feed("0123456789abcdefghijkl\r\nend"); // 4 rows and "end": two are in the history
    eq(t.scrollback.length, 2, "history: (a line lies half in the history)");
    t.resize(10, 3);
    eq(t.scrollbackText() + "|" + t.lineText(0), "0123456789\nab|cdefghijkl", "history: its part in the history is folded by itself; no row comes back");
    eq(t.historyText().trimEnd(), "0123456789abcdefghijkl\nend", "history: ... and it is still one line");
    t.resize(5, 3);
    eq(t.historyText().trimEnd(), "0123456789abcdefghijkl\nend", "history: ... at any width");
  }
  { // A row goes on in the next one only as long as what it went on with is there (#333).
    const line = "0123456789abcdefghijklmnopqrstuvwxy"; // four rows of 10 columns
    const across = () => { const t = new TermCore(10, 3); t.feed(line); return t; }; // the first row is in the history
    const wider = (t) => { t.feed("\r\n\r\n\r\n\r\n"); t.resize(40, 3); return t.scrollbackText().split("\n").slice(0, 2).join("|"); };
    for (const [name, seq] of [
      ["Ctrl+L", "\x1b[H\x1b[2J"], ["home and erase below", "\x1b[H\x1b[J"], ["the row erased", "\x1b[H\x1b[2K"],
      ["its characters erased", "\x1b[H\x1b[10X"], ["written over", "\x1b[H"], ["a line put in", "\x1b[H\x1b[L"], ["scrolled down", "\x1b[H\x1bM"],
    ]) {
      const t = across();
      t.feed(seq + "NEW\x1b[K\r\n\x1b[J");
      eq(wider(t), "0123456789|NEW", "wrap: the history's last row does not join what came instead: " + name);
    }
    {
      const t = across();
      t.feed("\x1b[Habcdefghij\r\nklmnopqrst\r\nuvwxy\x1b[K");
      eq(wider(t), line + "|", "wrap: the same text painted again is still the rest of the line");
    }
    {
      const t = across();
      t.feed("\x1b[HabcNEW\x1b[K\r\n\x1b[J");
      eq(wider(t), "0123456789|abcNEW", "wrap: ... another text that begins like it is not");
    }
    {
      const t = across();
      t.feed("\x1b[Habc\x1b[K\r\n\x1b[J");
      eq(wider(t), "0123456789|abc", "wrap: ... nor is one that is only its beginning");
    }
    {
      const t = new TermCore(10, 3);
      t.feed("\r\n\r\n0123456789 \r\x1b[Kabc\r\n"); // a shell's way to make the line wrap
      eq(wider(t), "|", "wrap: (two blank rows come first)");
      ok(t.scrollbackText().includes("0123456789abc"), "wrap: a blank row that is written to for the first time goes on with the line");
    }
    { // Output without a newline at its end: the shell makes the row wrap with blanks, then erases from the next one's start.
      const zsh = (cols, L) => "x".repeat(L) + "\x1b[7m%\x1b[27m" + " ".repeat(cols - 1) + "\r \r\r\x1b[0m\x1b[JP> \x1b[K";
      const fish = (cols, L) => "x".repeat(L) + "~" + " ".repeat(cols - 1) + "\r \r\x1b[2KP> ";
      for (const [name, mark, end] of [["zsh", zsh, "%"], ["fish", fish, "~"]]) {
        const joined = [];
        for (let L = 1; L < 80; L++) for (const inHistory of [true, false]) {
          const t = new TermCore(80, 10);
          t.feed(mark(80, L) + "echo AFTER\r\nAFTER\r\n" + (inHistory ? "\r\n".repeat(20) : ""));
          t.resize(135, 10);
          const rows = (t.scrollbackText() + "\n" + t.screenText()).split("\n").map((r) => r.trimEnd());
          if (!rows.includes("x".repeat(L) + end) || !rows.includes("P> echo AFTER")) joined.push(L);
        }
        eq(joined.join(), "", "wrap: the prompt does not join output that ended without a newline: " + name);
      }
      const t = new TermCore(80, 10); // zsh paints its prompt again after a resize, from the row it is on
      t.feed(zsh(80, 3)); t.resize(135, 10); t.feed("\r\r\x1b[0m\x1b[JP> ");
      eq(t.lineText(0).trimEnd() + "|" + t.lineText(1).trimEnd(), "xxx%|P>", "wrap: ... and painting the prompt again does not erase that output");
    }
    {
      const t = across();
      t.feed("\x1b[?1049h\x1b[H\x1b[2Jprogram\x1b[?1049l");
      eq(wider(t), line + "|", "wrap: what a full-screen program does on its own screen does not matter");
    }
    { // on the screen alone
      const t = new TermCore(10, 5);
      t.feed("0123456789abc\x1b[2K\rNEW");
      t.resize(30, 5);
      eq(t.lineText(0) + "|" + t.lineText(1), "0123456789|NEW", "wrap: a row of the screen does not join what came instead either");
    }
    { // a wrap at the bottom of a scroll region
      const t = new TermCore(10, 5);
      t.feed("\x1b[2;4r\x1b[4;1H0123456789abc\x1b[r\x1b[H");
      t.resize(30, 5);
      eq(t.screenText().includes("0123456789abc"), true, "wrap: a line that wraps while its region scrolls is one line");
    }
  }
  { // Places on the screen are moved with their text too (#333).
    const t = new TermCore(20, 8);
    t.feed("0123456789abcdefXY\r\n界界界界界界Z\r\nend");
    const a = { line: 0, x: 16 }, b = { line: 1, x: 12 };
    const at = (p) => t.rowAtAbs(p.line - t.sbDropped)[p.x].t;
    t.resize(5, 8, [a, b]);
    eq([a.line, a.x, at(a), b.line, b.x, at(b)].join(), "3,1,X,6,4,Z", "history: a place on the screen follows its cell");
    t.resize(20, 8, [a, b]);
    eq([at(a), at(b), a.x, b.x].join(), "X,Z,16,12", "history: ... and back");
    const c = new TermCore(20, 3);
    c.feed("one\r\n0123456789abcdefXY\r\nend");
    const p = { line: 1, x: 16 };
    c.resize(5, 3, [p]);
    eq(c.rowAtAbs(p.line - c.sbDropped)[p.x].t + "," + (p.line < c.scrollback.length), "X,false", "history: ... also when rows go into the history");
    c.resize(4, 1, [p]);
    eq(c.rowAtAbs(p.line - c.sbDropped)[p.x].t + "," + (p.line < c.scrollback.length), "X,true", "history: ... and when its own does");
  }
  { // Places are moved with their text, and the known starts of older output with their lines.
    const t = new TermCore(20, 2);
    for (let i = 0; i < 10; i++) t.feed("line " + i + " 0123456789\r\n");
    t.setHistoryStart(500, null);
    t.histMarks.push({ line: 4, at: 900 });
    const place = { line: 6, x: 12 }, screen = { line: t.scrollback.length, x: 0 };
    const ch = (p) => t.scrollback[p.line - t.sbDropped][p.x].t;
    const was = ch(place);
    t.resize(10, 2, [place, screen]);
    eq(place.line + "," + place.x + "," + ch(place), "13,2," + was, "history: a place follows its cell into the folded row");
    eq(JSON.stringify(t.histMarks), '[{"line":0,"at":500},{"line":8,"at":900}]', "history: the places of older output stay at their lines");
    eq(t.histFrom, 500, "history: ... so the first line's is still known");
    t.resize(20, 2, [place]);
    eq(place.line + "," + place.x, "6,12", "history: and back");
  }
  { // Folding is not a reason to let lines go.
    const t = new TermCore(40, 2, { scrollbackLimit: 104 });
    for (let i = 0; i < 101; i++) t.feed("line " + i + " " + "x".repeat(25) + "\r\n");
    eq(t.scrollback.length, 100, "history: (it is all but full: folding the screen adds a few rows)");
    t.resize(10, 2);
    ok(t.scrollback.length > 300, "history: folded rows are more than the limit");
    t.setHistoryLimit(1000); t.setHistoryLimit(104);
    eq(t.rowText(t.scrollback[0]), "line 0 xxx", "history: ... and the oldest line is still there");
    t.feed("new\r\n".repeat(20));
    ok(t.historyHeld <= 104, "history: with new output the limit holds");
    ok(t.scrollback.length > 200, "history: ... and only about as many lines go as came: " + t.scrollback.length);
    t.feed("new\r\n".repeat(2000));
    ok(t.scrollback.length <= 106, "history: when all that was folded has gone, the limit is the limit: " + t.scrollback.length);
    t.clearView();
    eq(t.historyHeld, 0, "history: cleared, it holds nothing");
  }
  { // Whatever is printed and however the window changes, no text is lost,
    // none is doubled, and no row is wider than the screen.
    let seed = 326;
    const rnd = (n) => { seed = (seed * 1103515245 + 12345) & 0x7fffffff; return (seed >> 8) % n; };
    let bad = "";
    for (let k = 0; k < 400 && !bad; k++) {
      const t = new TermCore(4 + rnd(30), 2 + rnd(5));
      const want = [];
      for (let step = 0; step < 6 && !bad; step++) {
        for (let i = rnd(6); i >= 0; i--) {
          let line = "";
          for (let c = rnd(60); c > 0; c--) line += ["a", "b", " ", "界", "7"][rnd(5)];
          line += "."; // (blanks at a line's end are not kept)
          want.push(line);
          t.feed(line + "\r\n");
        }
        t.resize(3 + rnd(40), 2 + rnd(5));
        if (t.historyText().trimEnd() !== want.join("\n")) bad = "text, round " + k;
        if (t.scrollback.some((row) => row.length > t.cols || (row.wrapped || 0) > t.cols)) bad = "width, round " + k;
      }
    }
    eq(bad, "", "history: random output and sizes keep every character once, within the width");
  }

  // A combining character that arrives right after its row moved into
  // the history still lands on its base.
  const cb = new TermCore(10, 2);
  cb.feed("e");
  cb.sealScrollback();
  cb.feed("́");
  eq(cb.rowText(cb.scrollback[0]), "é", "history: a combining character follows its base into the history");

  // The time a line costs does not depend on how long the history is.
  const timeOf = (limit) => {
    const tc = new TermCore(80, 24, { scrollbackLimit: limit });
    let fill = "";
    for (let i = 0; i < limit + 100; i++) fill += "fill " + i + "\r\n";
    tc.feed(fill);
    let more = "";
    for (let i = 0; i < 20000; i++) more += "more " + i + "\r\n";
    const t0 = process.hrtime.bigint();
    tc.feed(more);
    return Number(process.hrtime.bigint() - t0) / 1e6;
  };
  timeOf(1000); // warm up
  const shortMs = timeOf(1000), longMs = timeOf(50000);
  ok(longMs < shortMs * 4 + 50, "history: 20,000 more lines cost about the same with 50,000 lines of history as with 1,000 (" +
     longMs.toFixed(0) + " ms vs " + shortMs.toFixed(0) + " ms)");
}

// The loading display (Issue #119): what it says for each state of a load.
{
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */");
  const hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  const h = new Function(html.slice(hBegin, hEnd) +
    "\nreturn { loadingView, loadSize, LOAD_SHOW_MS, LOAD_STALL_MS };")();
  const base = { phase: "connect", state: "busy", since: 1000, progressAt: 1000, open: false, bytes: 0, done: 0, error: "", note: "", shown: false, updating: false };
  const steps = (v) => ["connect", "receive", "draw"].map((p) => v.steps[p]).join(",");

  eq(h.loadingView(null, 5000).show, false, "loading: nothing is loading, nothing is shown");
  // A load that is quick is never announced.
  eq(h.loadingView(base, 1000 + h.LOAD_SHOW_MS - 1).show, false, "loading: not shown before the threshold");
  let v = h.loadingView(base, 1000 + h.LOAD_SHOW_MS);
  eq(v.show, true, "loading: shown from the threshold on");
  eq(v.state, "busy", "loading: busy");
  eq(steps(v), "now,todo,todo", "loading: the first step is the one in hand");
  ok(/Connecting/.test(v.title), "loading: says it is connecting (" + v.title + ")");
  eq(v.percent, null, "loading: no share while connecting");
  // Once on show it stays on show, whatever the clock of a new step says.
  eq(h.loadingView({ ...base, shown: true }, 1001).show, true, "loading: once shown, it stays");

  // The socket is open, the session has not answered yet.
  v = h.loadingView({ ...base, open: true }, 1500);
  ok(/waiting for the session/.test(v.title), "loading: connected, waiting for the session (" + v.title + ")");

  // The history is on its way: its size is said, and how long it has taken.
  v = h.loadingView({ ...base, phase: "receive", bytes: 217088, progressAt: 1300 }, 4400);
  eq(steps(v), "done,now,todo", "loading: receiving is the second step");
  ok(/Receiving the history/.test(v.title) && /212 KB/.test(v.title), "loading: the size of the history is said (" + v.title + ")");
  eq(v.note, "3 s", "loading: the time it has taken so far");
  eq(v.percent, null, "loading: one message has no share to show");

  // Drawing: the share that has been read.
  v = h.loadingView({ ...base, phase: "draw", done: 0.456, progressAt: 1900 }, 2000);
  eq(steps(v), "done,done,now", "loading: drawing is the third step");
  eq(v.percent, 46, "loading: the share drawn");
  ok(/46%/.test(v.title), "loading: …said in the title too (" + v.title + ")");

  // Nothing has moved for a long time: it says so, and that is another state.
  v = h.loadingView({ ...base, phase: "receive", bytes: 5000, progressAt: 2000 }, 2000 + h.LOAD_STALL_MS);
  eq(v.state, "stalled", "loading: no progress for a long time is a state of its own");
  ok(/No progress for 8 s/.test(v.note), "loading: …and says for how long (" + v.note + ")");
  eq(h.loadingView({ ...base, phase: "receive", progressAt: 2000 }, 1999 + h.LOAD_STALL_MS).state, "busy", "loading: not stalled before that");
  // An update of the server takes its time: that is not a stall.
  v = h.loadingView({ ...base, updating: true }, 1000 + h.LOAD_STALL_MS * 2);
  eq(v.state, "busy", "loading: an update is not a stall");
  ok(/being updated/.test(v.title), "loading: the update is said (" + v.title + ")");
  ok(/^Nothing typed here is sent\./.test(v.note), "loading: …and that nothing typed is sent meanwhile (" + v.note + ")");

  v = h.loadingView({ ...base, updating: true, tray: true }, 121000);
  ok(/Stop server.*Start server/.test(v.note) && /bt update status/.test(v.note), "loading: recovery after a long update");

  v = h.loadingView({ ...base, updating: true, tray: false }, 121000);
  ok(!/tray/.test(v.note) && /Ctrl\+C/.test(v.note) && /bt update status/.test(v.note), "loading: recovery without a tray");
  for (const tray of [true, false]) {
    v = h.loadingView({ ...base, state: "failed", wasUpdating: true, tray, note: "Gave up." }, 190000);
    ok(v.retry && /Gave up.*bt update status/.test(v.note) && (tray ? /Stop server/.test(v.note) : /Ctrl\+C/.test(v.note)),
      "loading: update recovery survives exhausted retries");
  }

  // A failure: shown at once, with what failed and where.
  v = h.loadingView({ ...base, phase: "receive", state: "failed", error: "The connection was lost.", note: "Trying again…" }, 1001);
  eq(v.show, true, "loading: a failure is shown at once");
  eq(v.state, "failed", "loading: failed");
  eq(steps(v), "done,failed,todo", "loading: the step that failed is marked");
  eq(v.title, "The connection was lost.", "loading: what failed");
  eq(v.note, "Trying again…", "loading: what happens next");
  eq(v.retry, true, "loading: a failure offers another try");
  eq(h.loadingView(base, 5000).retry, false, "loading: no button while it is going");

  // Done: every step ticked.
  v = h.loadingView({ ...base, phase: "draw", state: "done", shown: true }, 3000);
  eq(v.state, "done", "loading: done");
  eq(steps(v), "done,done,done", "loading: all steps done");

  eq(h.loadSize(900), "900 bytes", "loading: small sizes in bytes");
  eq(h.loadSize(262144), "256 KB", "loading: KB");
  eq(h.loadSize(4 * 1024 * 1024), "4.0 MB", "loading: MB");
}

// --- the product's search (Issue #140 B1; BT-009 FR-12) -----------------------
// TermFind searches the lines the page holds — the history and the screen —
// for plain text. A match is known by the line it starts on (counted from
// the session's first line, so that it stays the same line while the history
// grows and loses its oldest lines) and the cell it starts in.
if (!TermFind) { failures++; console.log("FAIL: TermFind is not there"); } else {
  const found = (t, needle, caseSensitive) => {
    const f = new TermFind();
    f.set(needle, !!caseSensitive);
    f.update(t);
    return f;
  };
  const list = (f) => { const out = []; for (let i = 0; i < f.count; i++) { const m = f.at(i); out.push(m.line + ":" + m.x); } return out.join(" "); };
  const marks = (f, t, from, n, cur) => f.marks(t, from, n, cur || null).map((m) => m.line + ":" + m.x0 + "-" + m.x1 + (m.cur ? "*" : "")).join(" ");

  { // plain text, on the screen
    const t = new TermCore(40, 6);
    t.feed("alpha\r\nbeta alpha\r\n");
    const f = found(t, "alpha");
    eq(list(f), "0:0 1:5", "find: every match, by line and cell");
    eq(marks(f, t, 0, 6), "0:0-5 1:5-10", "find: the cells of each match");
    eq(marks(f, t, 0, 6, { line: 1, x: 5 }), "0:0-5 1:5-10*", "find: the current match is told apart");
    eq(found(t, "").count, 0, "find: nothing is searched for nothing");
    eq(found(t, "gamma").count, 0, "find: no match");
    eq(list(found(t, "aa")), "", "find: no match across the end of a line");
  }
  { // case
    const t = new TermCore(40, 6);
    t.feed("Alpha alpha ALPHA\r\n");
    eq(found(t, "alpha").count, 3, "find: letters match whatever their case");
    eq(list(found(t, "alpha", true)), "0:6", "find: ... and exactly, when asked");
    eq(list(found(t, "ALPHA", false)), "0:0 0:6 0:12", "find: the text searched for may be in capitals");
  }
  { // matches do not overlap
    const t = new TermCore(40, 6);
    t.feed("aaaa\r\n");
    eq(list(found(t, "aa")), "0:0 0:2", "find: matches do not overlap");
  }
  { // a line that was wrapped is one line
    const t = new TermCore(10, 6);
    t.feed("0123456789abc\r\nxx89\r\nab\r\n");
    const f = found(t, "89ab");
    eq(list(f), "0:8", "find: a match goes on over the wrap of a line (and not over a line's end)");
    eq(marks(f, t, 0, 6), "0:8-10 1:0-2", "find: ... and is marked on both rows");
    eq(marks(f, t, 1, 5), "1:0-2", "find: ... also when only its second row is in view");
  }
  { // the spaces at a wrap are part of the line, also in the history
    const t = new TermCore(10, 3);
    t.feed("aaaa bbbb cccc\r\n");
    for (let i = 0; i < 6; i++) t.feed("\r\n");
    ok(t.scrollback.length >= 2, "find: (the wrapped line is in the history)");
    eq(list(found(t, "bbbb cccc")), "0:5", "find: a space right before the wrap is still there in the history");
    eq(list(found(t, "bbbbcccc")), "", "find: ... and is not left out");
  }
  { // wide characters
    const t = new TermCore(20, 4);
    t.feed("日本語abc\r\n");
    let f = found(t, "本語");
    eq(list(f), "0:2", "find: a wide character is two cells");
    eq(marks(f, t, 0, 4), "0:2-6", "find: ... and is marked as two");
    eq(list(found(t, "abc")), "0:6", "find: text after wide characters is at its cell");
    eq(found(t, "ａｂｃ").count, 0, "find: a full-width letter is not its half-width letter");
    // A wide character that did not fit at the end of the row went to
    // the next one; the cell left over is no part of the line.
    const n = new TermCore(5, 4);
    n.feed("abcd日本\r\n");
    eq(n.lineText(0) + "|" + n.lineText(1), "abcd|日本", "find: (the wide character went to the next row)");
    f = found(n, "d日");
    eq(list(f), "0:3", "find: a match over a wrap that a wide character made");
    eq(marks(f, n, 0, 4), "0:3-4 1:0-2", "find: ... marked without the cell left over");
  }
  { // a combining character stays with its letter
    const t = new TermCore(20, 4);
    t.feed("e\u0301x e\r\n");
    eq(list(found(t, "x")), "0:1", "find: a letter after a combining character is at its cell");
    eq(marks(found(t, "e\u0301"), t, 0, 4), "0:0-1", "find: a letter with its combining character is one cell");
  }
  { // colors make no difference
    const t = new TermCore(40, 4);
    t.feed("\x1b[31mred\x1b[0m \x1b[1;42mgre\x1b[4men\x1b[0m end\r\n");
    eq(list(found(t, "red green")), "0:0", "find: a match over text of several colors");
  }
  { // a row that was written again is not the wrapped line it was
    const t = new TermCore(10, 6);
    t.feed("0123456789ab");
    t.feed("\x1b[1;1H\x1b[2Kzz");
    eq(list(found(t, "zzab")), "", "find: an erased row no longer goes on into the next");
    eq(list(found(t, "ab")), "1:0", "find: (the next row is still there)");
  }
  { // a narrower window folds the history's lines anew: they are still found (#326)
    const t = new TermCore(10, 3);
    t.feed("0123456789abc\r\n");
    for (let i = 0; i < 6; i++) t.feed("\r\n");
    ok(t.scrollback.length >= 2, "find: (the wrapped line is in the history, where a row keeps its text)");
    t.resize(6, 3);
    eq(list(found(t, "89ab")), "1:2", "find: a line of the history is found where it is folded to");
    eq(list(found(t, "345")), "0:3", "find: ... at the start of it");
    eq(list(found(t, "4567")), "0:4", "find: ... and across the new wrap");
    t.resize(20, 3);
    eq(list(found(t, "89ab")), "0:8", "find: in a wider window it is one line again");
    // The live screen reflows instead of losing the end of the row (#324).
    const g = new TermCore(10, 6);
    g.feed("0123456789abc\r\n");
    g.resize(6, 6);
    eq(g.screenText(), "012345\n6789ab\nc\n\n\n", "resize: all cells are visible at the narrow width");
    eq(list(found(g, "5678")), "0:5", "find: across a new soft wrap");
    g.resize(20, 6);
    eq(list(found(g, "89ab")) + "|" + list(found(g, "abc")), "0:8|0:10", "find: widening rejoins the original text");
  }
  { // the history and the screen; new output; the oldest lines going
    const t = new TermCore(40, 5, { scrollbackLimit: 400 });
    for (let i = 0; i < 100; i++) t.feed("line " + i + " needle\r\n");
    const f = found(t, "needle");
    eq(f.count, 100, "find: the history and the screen are searched");
    eq(f.at(0).line + ":" + f.at(99).line, "0:99", "find: lines are counted from the first");
    const before = f.scanned;
    ok(before >= 100, "find: (the first search reads every line)");
    for (let i = 100; i < 110; i++) t.feed("line " + i + " needle\r\n");
    f.update(t);
    eq(f.count, 110, "find: new output is searched as it comes");
    ok(f.scanned - before <= 10 + 2 * t.rows, "find: ... and only the new lines are read (" + (f.scanned - before) + ")");
    eq(f.indexOf(105, 9), 105, "find: a match is found again by its line and cell");
    eq(f.indexOf(105, 8), -1, "find: ... and only there");
    eq(f.lastAtOrBefore(50, 0), 49, "find: the last match before a place");
    eq(f.lastAtOrBefore(50, 9), 50, "find: ... or at it");
    eq(f.lastAtOrBefore(-1, 0), -1, "find: ... none before the first");
    // Past the limit the oldest lines go, and their matches with them.
    for (let i = 110; i < 1000; i++) t.feed("line " + i + " needle\r\n");
    f.update(t);
    ok(t.sbDropped > 0, "find: (the oldest lines went)");
    eq(f.at(0).line, t.sbDropped, "find: the first match is on the oldest line still held");
    eq(f.count, t.scrollback.length + 4, "find: one match for every line held");
    let wrong = 0;
    for (let i = 0; i < f.count; i++) {
      const m = f.at(i);
      const idx = m.line - t.sbDropped;
      const row = idx < t.scrollback.length ? t.rowText(t.scrollback[idx]) : t.lineText(idx - t.scrollback.length);
      if (row !== "line " + m.line + " needle" || m.x !== row.indexOf("needle")) wrong++;
    }
    eq(wrong, 0, "find: every match is where its line says the text is");
    // The history is thrown away: nothing of it is found.
    t.clearView();
    f.update(t);
    eq(f.count, 0, "find: after Clear there is nothing");
    t.feed("needle again\r\n");
    f.update(t);
    eq(f.count, 1, "find: ... and what comes after is found");
  }
  { // a line that goes on from the history into the screen
    const t = new TermCore(10, 3);
    t.feed("x\r\ny\r\n0123456789ABCDEFGHIJabc");
    ok(t.scrollback.length === 1 || t.scrollback.length === 2, "find: (part of the line is in the history: " + t.scrollback.length + ")");
    const f = found(t, "9ABCDEFGHIJa");
    eq(f.count, 1, "find: a line that goes on from the history into the screen is one line");
    t.feed("9ABCDEFGHIJa\r\n");
    f.update(t);
    eq(f.count, 2, "find: ... and a later update does not count its match twice");
  }
  { // a full-screen program: the history and the program's screen
    const t = new TermCore(40, 5);
    for (let i = 0; i < 20; i++) t.feed("needle " + i + "\r\n");
    const f = found(t, "needle");
    const main = f.count;
    eq(main, 20, "find: (twenty lines before the program)");
    t.feed("\x1b[?1049h\x1b[2J\x1b[2;3Htui needle here");
    f.update(t);
    const history = t.scrollback.length;
    eq(f.count, history + 1, "find: under a full-screen program, the history and the program's screen");
    eq(f.at(f.count - 1).line + ":" + f.at(f.count - 1).x, (t.sbDropped + history + 1) + ":6", "find: ... the match on the program's screen is at its row and cell");
    t.feed("\x1b[?1049l");
    f.update(t);
    eq(f.count, main, "find: when the program has left, its screen is not searched any more");
  }
  { // another screen, another width: searched afresh
    const a = new TermCore(40, 5), b = new TermCore(40, 5);
    a.feed("needle\r\nneedle\r\n"); b.feed("needle\r\n");
    const f = found(a, "needle");
    eq(f.count, 2, "find: (two in the first screen)");
    f.update(b);
    eq(f.count, 1, "find: another screen is searched afresh");
    f.set("NEEDLE", true);
    f.update(b);
    eq(f.count, 0, "find: another text is searched afresh");
  }
  { // 50,000 lines (BT-009: within 0.2 s on the page; here only that it is far from slow)
    const t = new TermCore(100, 40);
    const body = "the quick brown fox jumps over the lazy dog 0123456789 ";
    for (let i = 0; i < 50040; i++) t.feed(body + i + (i % 100 === 0 ? " needle" : "") + "\r\n");
    ok(t.scrollback.length > 49000, "find: (a full history: " + t.scrollback.length + " lines)");
    const t0 = process.hrtime.bigint();
    const f = found(t, "needle");
    const ms = Number(process.hrtime.bigint() - t0) / 1e6;
    console.log("  (searching " + (t.scrollback.length + t.rows) + " lines took " + ms.toFixed(1) + " ms)");
    ok(f.count >= 490 && f.count <= 501, "find: a full history is searched (" + f.count + " matches)");
    ok(ms < 1000, "find: ... in " + ms.toFixed(0) + " ms");
    const t1 = process.hrtime.bigint();
    const many = found(t, "o");
    const ms2 = Number(process.hrtime.bigint() - t1) / 1e6;
    console.log("  (… and for a letter, " + many.count + " matches, " + ms2.toFixed(1) + " ms)");
    ok(many.count > 150000, "find: a text that is everywhere is counted, every match");
  }
}

// --- "Copy history" (Issue #140 B2; BT-009 FR-13) ------------------------------
// The text of everything a screen holds — the history and the screen —
// read from the rows' data, a wrapped line as the one line it is.
{
  const has = typeof TermCore.prototype.historyText === "function";
  ok(has, "copy history: TermCore.historyText is there");
  if (has) {
    let t = new TermCore(10, 3);
    for (let i = 1; i <= 6; i++) t.feed("line-" + i + "\r\n");
    eq(t.historyText().replace(/\n+$/, ""), "line-1\nline-2\nline-3\nline-4\nline-5\nline-6", "copy history: the history and the screen, in order");
    t = new TermCore(10, 4);
    t.feed("0123456789abc\r\nnext\r\n");
    eq(t.historyText().replace(/\n+$/, ""), "0123456789abc\nnext", "copy history: a wrapped line is one line");
    eq(t.screenText().replace(/\n+$/, ""), "0123456789\nabc\nnext", "copy history: (the screen's own text is the rows as they are)");
    t = new TermCore(10, 3);
    t.feed("aaaa bbbb cccc\r\n");
    for (let i = 0; i < 6; i++) t.feed("\r\n");
    eq(t.historyText().replace(/\n+$/, ""), "aaaa bbbb cccc", "copy history: a space right before the wrap stays, also from the history");
    t = new TermCore(5, 4);
    t.feed("abcd日本\r\n");
    eq(t.historyText().replace(/\n+$/, ""), "abcd日本", "copy history: the cell a wide character left over at the wrap is no text");
    t = new TermCore(20, 4);
    t.feed("text   \r\n\x1b[41m   \x1b[0m\r\nend\r\n");
    eq(t.historyText().replace(/\n+$/, ""), "text\n\nend", "copy history: no blanks after a line's last character");
    t = new TermCore(10, 3);
    for (let i = 1; i <= 5; i++) t.feed("old-" + i + "\r\n");
    t.feed("\x1b[?1049h\x1b[2J\x1b[1;1Hprogram");
    eq(t.historyText().replace(/\n+$/, ""), t.scrollbackText() + "\nprogram", "copy history: under a full-screen program, the history and the program's screen");
    t = new TermCore(10, 3);
    t.feed("0123456789abc\r\n");
    for (let i = 0; i < 6; i++) t.feed("\r\n");
    t.resize(6, 3);
    eq(t.historyText().replace(/\n+$/, ""), "0123456789abc", "copy history: a line folded by a narrower window is copied as one line");
    eq(new TermCore(10, 3).historyText().replace(/\n+$/, ""), "", "copy history: nothing printed, nothing copied");
  }
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */");
  const hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  const h = new Function(html.slice(hBegin, hEnd) + "\nreturn { historyCopyNote: typeof historyCopyNote === \"undefined\" ? null : historyCopyNote };")();
  ok(h.historyCopyNote, "copy history: historyCopyNote is there");
  if (h.historyCopyNote) {
    eq(h.historyCopyNote({ dropped: 0, unloaded: null }), "", "copy history: everything was copied, nothing to say");
    eq(h.historyCopyNote({ dropped: 0, unloaded: 0 }), "", "copy history: ... also when the server says there is nothing older");
    const dropped = h.historyCopyNote({ dropped: 12345, unloaded: null });
    ok(/12,345/.test(dropped) && /Not in the copy/.test(dropped), "copy history: the lines the page no longer holds are said: " + dropped);
    const unloaded = h.historyCopyNote({ dropped: 0, unloaded: 3 * 1048576 });
    ok(/3\.0 MB/.test(unloaded) && /Not in the copy/.test(unloaded) && /not loaded/.test(unloaded), "copy history: the history that is not loaded is said, with its size: " + unloaded);
    const both = h.historyCopyNote({ dropped: 7, unloaded: 2048 });
    ok(/\b7\b/.test(both) && /2 KB/.test(both), "copy history: both are said: " + both);
  }
}

// --- History that is not saved: the notices (Issue #140 B6; BT-009 FR-17) -------
// The bar that says the server has stopped keeping history (its disk is
// nearly full), or could not save output; and the line that stands in the
// history where "Show older history" comes to a stretch the store does
// not hold.
{
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */");
  const hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  const pick = (name) => "typeof " + name + " === \"undefined\" ? null : " + name;
  const h = new Function(html.slice(hBegin, hEnd) + "\nreturn { historyBarView: " + pick("historyBarView") + ", historyGap: " + pick("historyGap") +
    ", gapMarker: " + pick("gapMarker") + " };")();
  ok(h.historyBarView && h.historyGap && h.gapMarker, "not saved: historyBarView, historyGap and gapMarker are there");
  if (h.historyBarView && h.historyGap && h.gapMarker) {
    let v = h.historyBarView({ stopped: false, resumed: false, free: null, lost: 0 });
    eq(v.show, false, "not saved: nothing to say, no bar");
    v = h.historyBarView({ stopped: true, resumed: false, free: 300 * 1048576, lost: 0 });
    eq([v.show, v.close, v.kind].join("|"), "true|false|stopped", "not saved: while the server keeps no history the bar stays, and cannot be closed");
    ok(/not being saved/.test(v.text) && /disk/.test(v.text) && /300\.0 MB free/.test(v.text), "not saved: it says what is not saved, why, and how much room is left: " + v.text);
    ok(/by itself/.test(v.text), "not saved: ... and that saving comes back by itself");
    v = h.historyBarView({ stopped: true, resumed: false, free: null, lost: 0 });
    ok(v.show && !/free/.test(v.text) && /not being saved/.test(v.text), "not saved: a hello says only that it is stopped: no number: " + v.text);
    v = h.historyBarView({ stopped: false, resumed: true, free: 2 * 1073741824, lost: 0 });
    eq([v.show, v.close, v.kind].join("|"), "true|true|resumed", "not saved: saving again is said, and that bar can be closed");
    ok(/saved again/.test(v.text) && /in between/.test(v.text) && /not kept/.test(v.text), "not saved: ... with what happened to the output in between: " + v.text);
    v = h.historyBarView({ stopped: false, resumed: false, free: null, lost: 5 * 1048576 });
    eq([v.show, v.close, v.kind].join("|"), "true|true|lost", "not saved: output that could not be saved is said, in a bar that can be closed");
    ok(/5\.0 MB/.test(v.text) && /this tab/.test(v.text) && /could not be saved/.test(v.text), "not saved: ... with how much, and of which tab: " + v.text);
    v = h.historyBarView({ stopped: true, resumed: false, free: 100 * 1048576, lost: 3 * 1024 });
    eq([v.close, v.kind].join("|"), "false|stopped", "not saved: both: the bar stays");
    ok(/not being saved/.test(v.text) && /3 KB/.test(v.text), "not saved: ... and says both: " + v.text);
    v = h.historyBarView({ stopped: false, resumed: true, free: null, lost: 2048 });
    ok(/saved again/.test(v.text) && /2 KB/.test(v.text) && v.close, "not saved: saving again, and output lost: both are said: " + v.text);

    eq(JSON.stringify(h.historyGap("1000-5000", 5000)), JSON.stringify({ from: 1000, to: 5000, bytes: 4000 }), "not saved: the stretch the server names");
    eq(JSON.stringify(h.historyGap(" 0-12 ", 12)), JSON.stringify({ from: 0, to: 12, bytes: 12 }), "not saved: ... from the first byte");
    eq(h.historyGap(null, 5000), null, "not saved: no such header: no stretch");
    eq(h.historyGap("", 5000), null, "not saved: ... an empty one");
    eq(h.historyGap("abc", 5000), null, "not saved: a header that is not a stretch is none");
    eq(h.historyGap("5000-1000", 5000), null, "not saved: ... nor one that ends before it begins");
    eq(h.historyGap("1000-4000", 5000), null, "not saved: ... nor one that does not end where the piece asked for ends");
    const line = h.gapMarker(3 * 1048576);
    ok(/3\.0 MB/.test(line) && /not saved/.test(line), "not saved: the line that stands for the stretch says how much was not saved: " + JSON.stringify(line));
    ok(/\r\n$/.test(line) && line.indexOf("\x1b[") === 0, "not saved: ... a line of its own, in a colour");
    const t = new TermCore(40, 5, { scrollbackLimit: Infinity });
    t.feed(line);
    const rows = t.drainRows();
    ok(rows.length >= 1 && rows.map((r) => t.rowText(r)).join("").includes("not saved here"), "not saved: read by a screen, it is rows for the history");
    ok(rows[0][0].s.fg !== null, "not saved: ... in a colour of its own");
  }
}

// --- "Download history" (Issue #140 B5; BT-009 FR-16) ---------------------------
// The button's states, the file's name out of the server's answer, and
// what is said where the page cannot give everything.
{
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */");
  const hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  const pick = (name) => "typeof " + name + " === \"undefined\" ? null : " + name;
  const h = new Function(html.slice(hBegin, hEnd) + "\nreturn { downloadView: " + pick("downloadView") +
    ", downloadFailure: " + pick("downloadFailure") + ", historyCopyNote, olderBandView, findOlderView };")();
  ok(h.downloadView && h.downloadFailure, "download: downloadView and downloadFailure are there");
  if (h.downloadView && h.downloadFailure) {
    let v = h.downloadView({ said: false, busy: false, updating: false });
    eq(v.show, false, "download: a server that does not say where its history begins has no such file: no button");
    v = h.downloadView({ said: true, busy: false, updating: false });
    eq([v.show, v.press, v.label].join("|"), "true|true|Download history", "download: the button");
    ok(/text file/.test(v.title) && /server/.test(v.title), "download: its title says what it gives: " + v.title);
    v = h.downloadView({ said: true, busy: false, updating: true });
    eq([v.show, v.press, v.label].join("|"), "true|false|Download history", "download: not while the server is being updated");
    ok(/updated/.test(v.title), "download: ... and the title says why: " + v.title);
    v = h.downloadView({ said: true, busy: true, updating: false });
    eq([v.show, v.press, v.label].join("|"), "true|false|Preparing download…", "download: while the server is asked, the button waits");

    ok(/closed/.test(h.downloadFailure({ status: 404 })) && /404/.test(h.downloadFailure({ status: 404 })), "download: 404 is said: " + h.downloadFailure({ status: 404 }));
    ok(/starting or being updated/.test(h.downloadFailure({ status: 503 })), "download: 503 is said: " + h.downloadFailure({ status: 503 }));
    ok(/500/.test(h.downloadFailure({ status: 500 })), "download: another status is said with its number");
    ok(/could not be reached/.test(h.downloadFailure({ status: 0 })), "download: no answer is said");
    ok(/^History was not downloaded: /.test(h.downloadFailure({ status: 404 })), "download: every such note begins the same way");

    // Where the page cannot give everything, it points at the download.
    ok(/Download history/.test(h.olderBandView({ alt: false, top: true, scrolled: true, asked: false, oldest: 0, from: 5000, lines: 200000, limit: 200000, job: null, updating: false }).text),
      "download: the band at 200,000 lines points at it");
    ok(/Download history/.test(h.findOlderView({ needle: "x", seeking: false, oldest: 0, from: 5000, lines: 200000, limit: 200000, updating: false, outcome: "limit" }).note),
      "download: the search that ended at 200,000 lines points at it");
    ok(/Download history has all of it\.$/.test(h.historyCopyNote({ dropped: 0, unloaded: 3 * 1048576, download: true })), "download: Copy history points at it when history is not loaded");
    ok(/Download history has all of it\.$/.test(h.historyCopyNote({ dropped: 12, unloaded: 0, download: true })), "download: ... and when lines went at the limit");
    ok(!/Download/.test(h.historyCopyNote({ dropped: 12, unloaded: 0 })), "download: ... not with a server that has no such file");
    eq(h.historyCopyNote({ dropped: 0, unloaded: 0, download: true }), "", "download: nothing missing, nothing said");
  }
}

// --- A replay that begins in the middle of a line (Issue #140 B3 with A4) ------
// The server cuts the replay where a character begins, not where a line
// does. The lines put in front must join on to it: the screen says where
// its first whole line begins, the older output is asked for up to there,
// and the rows of the cut line are not kept.
{
  const has = typeof TermCore.prototype.prependHistory === "function" && "whole" in new TermCore(10, 3);
  ok(has, "seam: a screen notes where the first whole line of what it read begins (TermCore.whole)");
  if (has) {
    const rowsOf = (t) => t.scrollback.concat(t.grid).map((r) => t.rowText(r));
    const make = (text, cols = 20, rows = 4) => { const t = new TermCore(cols, rows); t.feed(text); return t; };
    let t = make("fghij\r\nline-2\r\nline-3\r\n");
    eq(JSON.stringify(t.whole), JSON.stringify({ line: 1, chars: 7 }), "seam: the first whole line begins behind the first line end: one row, 7 characters in");
    t = make("x".repeat(45) + "\r\nline-2\r\n");
    eq(JSON.stringify(t.whole), JSON.stringify({ line: 3, chars: 47 }), "seam: a cut line that is wrapped is as many rows as it takes");
    t = new TermCore(20, 4); t.feed("fgh"); t.feed("ij\r"); t.feed("\nline-2\r\n");
    eq(JSON.stringify(t.whole), JSON.stringify({ line: 1, chars: 7 }), "seam: ... counted over everything fed, however it was sliced");
    t = make("日本語\r\nline-2\r\n");
    eq(JSON.stringify(t.whole), JSON.stringify({ line: 1, chars: 5 }), "seam: ... in the text's own units");
    t = make("ab\ncd\r\nef\r\n");
    eq(JSON.stringify(t.whole), JSON.stringify({ line: 2, chars: 7 }), "seam: a line feed that leaves the cursor inside the line is not the start of one");
    t = make("\x1b[32mgreen\r\nplain\r\nmore\r\n");
    eq(JSON.stringify(t.whole), JSON.stringify({ line: 1, chars: 12 }), "seam: escape sequences are counted in");
    t = make("no line end at all");
    eq(t.whole, null, "seam: no line end: no whole line");
    t = make("\x1b[?1049h\x1b[2Jtui\r\nrow\r\n\x1b[?1049lshell\r\nnext\r\n");
    eq(t.whole, false, "seam: a replay that begins with a full-screen program begins at a place of its own: nothing is noted");
    t = make("abc\r\n\x1b[?1049htui\r\n\x1b[?1049lshell\r\n");
    eq(JSON.stringify(t.whole), JSON.stringify({ line: 1, chars: 5 }), "seam: (a full-screen program later does not change what was noted)");

    // The whole way: an output cut inside a line, the rest asked for up to
    // the first whole line, the rows of the cut line let go.
    let all = "";
    for (let i = 0; i < 400; i++) all += (i % 9 === 0 ? "\x1b[31mred-" + i + "\x1b[0m" : i % 5 === 0 ? "long-" + i + "-" + "abcdefghij".repeat(6) : "line-" + i + "-日本") + "\r\n";
    const whole = new TermCore(30, 10); whole.feed(all);
    for (const cut of [all.indexOf("line-203") + 4, all.indexOf("long-205") + 40, all.indexOf("red-207") - 2, all.indexOf("line-211")]) {
      const replay = all.slice(cut);
      const s = new TermCore(30, 10); s.feed(replay);
      const w = s.whole;
      ok(w && w.line >= 1, "seam: (the replay from " + cut + " has a whole line)");
      const held = s.scrollback.length;
      s.setHistoryStart(1000 + cut, { rows: w.line, bytes: w.chars });
      eq(s.histFrom, 1000 + cut + w.chars, "seam: the first line's place is the first whole line's (cut at " + cut + ")");
      eq(s.scrollback.length, held - w.line, "seam: ... and the rows of the cut line are gone");
      eq(s.sbDropped, 0, "seam: ... not as lines that went at the limit");
      const reader = new TermCore(30, 10, { scrollbackLimit: Infinity });
      reader.feed(all.slice(0, cut + w.chars));
      s.prependHistory(reader.drainRows(), 1000);
      eq(rowsOf(s).join("\n"), rowsOf(whole).join("\n"), "seam: the lines put in front join on: no line is in two halves (cut at " + cut + ")");
      eq(s.historyText(), whole.historyText(), "seam: ... the same text as the whole output read at once");
    }
    // The rows of the cut line are still on the screen (nothing has
    // scrolled yet): they stay, and the place is the replay's.
    t = make("fghij\r\nline-2\r\n", 20, 10);
    t.setHistoryStart(500, { rows: t.whole.line, bytes: t.whole.chars });
    eq(t.histFrom, 500, "seam: a cut line that is still on the screen stays: the place is where the replay begins");
    eq(rowsOf(t)[0], "fghij", "seam: ... with its row");
    // Without the note the place is the replay's, as before.
    t = make("fghij\r\n" + "line\r\n".repeat(20));
    t.setHistoryStart(500);
    eq(t.histFrom, 500, "seam: asked without it, the place is where the replay begins");
    eq(rowsOf(t)[0], "fghij", "seam: ... and nothing goes");
  }
}

// --- "Show older history" (Issue #140 B3; BT-009 FR-14) -------------------------
// Older output is read by a second emulator of the same width and its rows
// are put in front of the history. The screen knows where its first line
// begins in the session's output as long as it lets lines go only at a
// place it knows.
{
  const has = typeof TermCore.prototype.prependHistory === "function" && typeof TermCore.prototype.drainRows === "function";
  ok(has, "older: TermCore.prependHistory and drainRows are there");
  if (has) {
    const rowsOf = (t) => t.scrollback.concat(t.grid).map((r) => t.rowText(r));
    const cellsOf = (t) => JSON.stringify(t.scrollback.map((r) => r.map((c) => [c.t, c.w, c.s])));
    // The session's output, in three pieces that begin at the start of a line.
    const piece = (from, to) => {
      let s = "";
      for (let i = from; i < to; i++) {
        s += i % 7 === 0 ? "\x1b[31mred-" + i + "\x1b[0m\r\n"
          : i % 11 === 0 ? "wide-日本語-" + i + "\r\n"
          : i % 13 === 0 ? "long-" + i + "-" + "abcdefghij".repeat(5) + "\r\n"
          : i % 17 === 0 ? "\r\n"
          : "line-" + i + "\r\n";
      }
      return s;
    };
    const a = piece(0, 300), b = piece(300, 700), c = piece(700, 760);
    const whole = new TermCore(30, 10); whole.feed(a + b + c);
    const t = new TermCore(30, 10); t.feed(c);
    t.setHistoryStart(a.length + b.length);
    eq(t.histFrom, a.length + b.length, "older: the screen knows where its first line begins");
    const before = rowsOf(t), sbBefore = t.scrollback.length, added0 = t.sbAdded;
    const load = (text) => { const l = new TermCore(t.cols, t.rows, { scrollbackLimit: Infinity }); l.feed(text); return l.drainRows(); };
    let rows = load(b);
    const n1 = t.prependHistory(rows, a.length);
    eq(n1, rows.length, "older: prependHistory says how many lines it put in front");
    eq(rowsOf(t).slice(n1).join("\n"), before.join("\n"), "older: the lines that were there are the same, after the ones put in front");
    eq(t.scrollback.length, sbBefore + n1, "older: the history is longer by that many lines");
    eq(t.sbAdded, added0, "older: lines put in front are not lines that scrolled in (the view is counted from the end)");
    eq(t.sbDropped, -n1, "older: the line numbers of the lines that were there do not change");
    eq(t.histFrom, a.length, "older: the first line's place is the piece's");
    t.prependHistory(load(a), 0);
    eq(t.histFrom, 0, "older: ... down to the first output");
    eq(rowsOf(t).join("\n"), rowsOf(whole).join("\n"), "older: piece by piece, the lines are those of the whole output read at once");
    eq(cellsOf(t), cellsOf(whole), "older: ... with their colours and widths");
    eq(t.historyText(), whole.historyText(), "older: ... and a wrapped line is still one line");
    // The search reaches the lines put in front, and a match keeps its line number.
    if (TermFind) {
      const u = new TermCore(30, 10); u.feed(c); u.setHistoryStart(a.length + b.length);
      const f = new TermFind(); f.set("line-75", false); f.update(u);
      const was = f.at(0);
      u.prependHistory(load(b), a.length);
      f.update(u);
      ok(f.indexOf(was.line, was.x) >= 0, "older: a match that was there is still at its line number");
      f.set("line-303", false); f.update(u);
      eq(f.count, 1, "older: the search finds a line that was put in front");
      ok(f.at(0).line < 0, "older: ... at a line number before the first one of the replay");
    }

    // drainRows: every line of what was read, the empty ones too, and not the line the cursor waits on.
    let l = new TermCore(20, 5); l.feed("one\r\n\r\nthree\r\n");
    eq(l.drainRows().map((r) => l.rowText(r)).join("|"), "one||three", "older: drainRows gives the lines up to the cursor's (empty) line");
    l = new TermCore(20, 5); l.feed("one\r\ntwo");
    eq(l.drainRows().map((r) => l.rowText(r)).join("|"), "one|two", "older: ... and a last line that has no line end");
    l = new TermCore(20, 3, { scrollbackLimit: Infinity }); for (let i = 0; i < 9; i++) l.feed("r" + i + "\r\n");
    eq(l.drainRows().map((r) => l.rowText(r)).join("|"), "r0|r1|r2|r3|r4|r5|r6|r7|r8", "older: ... the history and the screen, in order");
    eq(l.scrollback.length, 0, "older: drainRows leaves nothing behind");
    l = new TermCore(20, 5); l.feed("shell\r\n\x1b[?1049h\x1b[2Jprogram");
    eq(l.drainRows().map((r) => l.rowText(r)).join("|"), "shell", "older: a piece that ends under a full-screen program gives the lines of the normal screen");

    // A place that is not known.
    let k = new TermCore(20, 5); k.feed("x\r\n"); k.setHistoryStart(null);
    eq(k.histFrom, null, "older: a server that does not say: the place is not known");
    k = new TermCore(20, 3, { scrollbackLimit: 16 }); for (let i = 0; i < 40; i++) k.feed("r" + i + "\r\n"); k.setHistoryStart(1000);
    eq(k.histFrom, null, "older: a replay whose first lines went at the limit does not begin where the server says");
    k = new TermCore(20, 3); k.feed("a\r\nb\r\nc\r\nd\r\n\x1b[3J"); k.setHistoryStart(1000);
    eq(k.histFrom, null, "older: ... nor one whose history was thrown away on the way");
    k = new TermCore(20, 3); k.feed("a\r\nb\r\nc\r\nd\r\n"); k.setHistoryStart(1000);
    eq(k.histFrom, 1000, "older: (a plain replay does)");
    k.feed("\x1b[3J");
    eq(k.histFrom, null, "older: the history thrown away later: the place is not known any more");
    k = new TermCore(20, 3); k.feed("a\r\nb\r\nc\r\nd\r\n"); k.setHistoryStart(1000); k.clearView();
    eq(k.histFrom, null, "older: ... the same after Clear");
    eq(k.prependHistory([[]], 500), 0, "older: nothing is put in front of a screen that does not know its place");

    // The limit: lines go at a place the screen knows, as long as there is one.
    const small = (limit) => { const x = new TermCore(20, 3, { scrollbackLimit: limit }); for (let i = 0; i < 20; i++) x.feed("new-" + i + "\r\n"); x.setHistoryStart(5000); return x; };
    const older = (name, n) => { const x = new TermCore(20, 3, { scrollbackLimit: Infinity }); for (let i = 0; i < n; i++) x.feed(name + i + "\r\n"); return x.drainRows(); };
    let m = small(100);
    m.prependHistory(older("mid-", 30), 4000);
    m.prependHistory(older("old-", 30), 3000);
    eq(m.scrollback.length, 18 + 60, "older: (two pieces in front of 18 lines)");
    for (let i = 20; i < 43; i++) m.feed("new-" + i + "\r\n");
    eq(m.rowText(m.scrollback[0]), "mid-0", "older: over the limit, the oldest piece goes whole");
    eq(m.histFrom, 4000, "older: ... and the first line's place is the next piece's");
    for (let i = 43; i < 80; i++) m.feed("new-" + i + "\r\n");
    eq(m.rowText(m.scrollback[0]), "new-0", "older: ... then the next piece, down to the replay");
    eq(m.histFrom, 5000, "older: ... whose place is known");
    for (let i = 80; i < 200; i++) m.feed("new-" + i + "\r\n");
    ok(m.scrollback.length <= 100, "older: the limit holds");
    eq(m.histFrom, null, "older: lines of the replay gone: the place is not known");
    eq(m.histMarks.length, 0, "older: ... and no place is remembered");

    // setHistoryLimit: seen history is not let go; back at the newest lines the limit is the usual one.
    m = small(40);
    m.setHistoryLimit(1000);
    m.prependHistory(older("mid-", 30), 4000);
    m.prependHistory(older("old-", 30), 3000);
    eq(m.scrollback.length, 78, "older: under the wide limit everything stays");
    m.setHistoryLimit(40);
    eq(m.rowText(m.scrollback[0]), "new-0", "older: back under the usual limit, whole pieces go until it holds");
    eq(m.histFrom, 5000, "older: ... and the place is known");
    // A piece that does not fit under the limit: its newest lines are kept.
    m = small(60);
    const fit = m.prependHistory(older("big-", 100), 1000);
    eq(m.scrollback.length, 60, "older: a piece larger than the room: the history is full");
    eq(fit, 42, "older: ... with the piece's newest lines");
    eq(m.rowText(m.scrollback[0]), "big-58", "older: ... (the newest ones)");
    eq(m.rowText(m.scrollback[41]), "big-99", "older: ... right before the lines that were there");
    eq(m.histFrom, null, "older: ... and its first line's place is not known");

    // A new attach: older lines held are taken over when the new replay begins at a place the old screen knows.
    const old = small(1000);
    old.prependHistory(older("mid-", 30), 4000);
    old.prependHistory(older("old-", 30), 3000);
    let fresh = small(1000);
    eq(fresh.carryOlder(old), 60, "older: a replay that begins where the last one began takes the older lines over");
    eq(fresh.rowText(fresh.scrollback[0]), "old-0", "older: ... all of them");
    eq(fresh.rowText(fresh.scrollback[60]), "new-0", "older: ... in front of its own");
    eq(fresh.histFrom, 3000, "older: ... with the place of the first");
    eq(fresh.sbDropped, -60, "older: ... and its own lines keep their numbers");
    fresh.setHistoryLimit(30);
    eq(fresh.histFrom, 5000, "older: ... and the places between (lines go piece by piece again)");
    fresh = new TermCore(20, 3, { scrollbackLimit: 1000 }); fresh.feed("mid-0\r\n"); fresh.setHistoryStart(4000);
    eq(fresh.carryOlder(old), 30, "older: a replay that begins at an older place the old screen knows takes what is before it");
    eq(fresh.rowText(fresh.scrollback[0]), "old-0", "older: ... (the piece before)");
    fresh = new TermCore(20, 3, { scrollbackLimit: 1000 }); fresh.feed("x\r\n"); fresh.setHistoryStart(5500);
    eq(fresh.carryOlder(old), 0, "older: a replay that begins somewhere else takes nothing over");
    eq(fresh.histFrom, 5500, "older: ... and begins where the server says");
    fresh = small(1000);
    eq(fresh.carryOlder(new TermCore(20, 3)), 0, "older: nothing to take over from an empty screen");
  }

  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */");
  const hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  const h = new Function(html.slice(hBegin, hEnd) +
    "\nreturn { olderBandView: typeof olderBandView === \"undefined\" ? null : olderBandView, olderLoadView: typeof olderLoadView === \"undefined\" ? null : olderLoadView," +
    " historyCopyNote, LOAD_SHOW_MS, LOAD_STALL_MS };")();
  ok(h.olderBandView && h.olderLoadView, "older: olderBandView and olderLoadView are there");
  if (h.olderBandView && h.olderLoadView) {
    const at = { alt: false, top: true, scrolled: true, asked: false, oldest: 0, from: 3 * 1048576, lines: 5000, limit: 200000, job: null, updating: false };
    const band = (more) => h.olderBandView(Object.assign({}, at, more));
    let v = band({});
    ok(v.show && v.kind === "more" && v.press, "older: at the first line, with older history on the server: the band, and it can be pressed");
    ok(/3\.0 MB/.test(v.text) && /Show older history/.test(v.text), "older: ... it says how much there is: " + v.text);
    eq(band({ top: false }).show, false, "older: not at the first line: no band");
    eq(band({ alt: true }).show, false, "older: under a full-screen program: no band");
    eq(band({ oldest: null }).show, false, "older: a server that does not say: no band");
    eq(band({ oldest: 3 * 1048576 }).show, false, "older: nothing older on the server: no band");
    eq(band({ scrolled: false, lines: 0 }).show, false, "older: a screen without history that was not scrolled: its first row stays free");
    eq(band({ scrolled: false, lines: 0, asked: true }).show, true, "older: ... asked for by scrolling up: the band");
    v = band({ from: null });
    ok(v.show && v.kind === "reload" && v.press, "older: the first line's place not known: the band offers to load the tab again");
    ok(!/MB/.test(v.text), "older: ... without an amount: " + v.text);
    v = band({ lines: 200000 });
    ok(v.show && v.kind === "limit" && !v.press, "older: at the hard limit: the band says so and cannot be pressed");
    ok(/200,000/.test(v.text), "older: ... with the number: " + v.text);
    v = band({ job: { state: "busy" } });
    ok(v.show && v.kind === "loading" && !v.press, "older: while loading: said, not pressable");
    v = band({ job: { state: "failed", error: "the server answered 500" } });
    ok(v.show && v.kind === "failed" && v.press, "older: failed: said, and it can be pressed again");
    ok(/could not be loaded/.test(v.text) && /500/.test(v.text) && /again/i.test(v.text), "older: ... with what went wrong: " + v.text);
    eq(band({ job: { state: "failed", error: "x" }, top: false }).show, true, "older: a failure stays on show when the view has moved");
    v = band({ updating: true });
    ok(v.show && v.kind === "updating" && !v.press, "older: while the server is being updated: said, not pressable");
    eq(band({ job: { state: "done" } }).kind, "more", "older: a load that is done is no load");

    const job = { state: "busy", phase: "receive", since: 1000, progressAt: 1000, got: 0, total: 0, done: 0, shown: false };
    eq(h.olderLoadView(null, 5000).show, false, "older: nothing is loading, nothing is shown");
    eq(h.olderLoadView(job, 1000 + h.LOAD_SHOW_MS - 1).show, false, "older: a load quicker than the threshold is not announced");
    v = h.olderLoadView(Object.assign({}, job, { got: 524288, total: 1048576, progressAt: 1250 }), 1300);
    ok(v.show && /Receiving older history/.test(v.title) && /512 KB/.test(v.title) && /1\.0 MB/.test(v.title), "older: receiving: how much has come, of how much: " + v.title);
    v = h.olderLoadView(Object.assign({}, job, { phase: "draw", done: 0.4, progressAt: 1250 }), 1300);
    ok(v.show && v.percent === 40 && /Reading older history/.test(v.title) && /40%/.test(v.title), "older: reading: the part done: " + v.title);
    v = h.olderLoadView(Object.assign({}, job, { shown: true }), 1000 + h.LOAD_STALL_MS);
    ok(v.state === "stalled" && /No progress/.test(v.note), "older: nothing has moved for 8 s: said as such");
    eq(h.olderLoadView(Object.assign({}, job, { state: "failed" }), 9000).show, false, "older: a failure is said in the band, not here");
    v = h.olderLoadView(Object.assign({}, job, { state: "done", shown: true }), 9000);
    ok(v.show && v.state === "done", "older: done, and announced before: it says so for a moment");
    const note = h.historyCopyNote({ dropped: 0, unloaded: null, older: true });
    ok(/Not in the copy/.test(note) && /on the server/.test(note) && !/MB|KB/.test(note), "older: Copy history says there is older history when its size is not known: " + note);
  }
}

// --- the search goes on into older history (Issue #140 B4; BT-009 FR-15) ----------
{
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */");
  const hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  const h = new Function(html.slice(hBegin, hEnd) + "\nreturn { findOlderView: typeof findOlderView === \"undefined\" ? null : findOlderView };")();
  ok(h.findOlderView, "find older: findOlderView is there");
  if (h.findOlderView) {
    const at = { needle: "text", oldest: 0, from: 3 * 1048576, lines: 5000, limit: 200000, seeking: false, outcome: "", updating: false };
    const view = (more) => h.findOlderView(Object.assign({}, at, more));
    let v = view({});
    ok(v.show && v.press && v.label === "Search older" && v.note === "", "find older: a text, and older history on the server: the button");
    eq(view({ needle: "" }).show, false, "find older: nothing to search for: no button");
    eq(view({ oldest: null }).show, false, "find older: a server that does not say: no button");
    eq(view({ oldest: 3 * 1048576 }).show, false, "find older: nothing older: no button");
    eq(view({ from: null }).show, false, "find older: the first line's place not known: no button");
    eq(view({ lines: 200000 }).show, false, "find older: the page holds all it can: no button");
    eq(view({ updating: true }).show, false, "find older: the server is being updated: no button");
    v = view({ seeking: true });
    ok(v.show && v.press && v.label === "Stop", "find older: while it searches the button stops it");
    ok(/Searching older history/.test(v.note) && /3\.0 MB/.test(v.note), "find older: ... and the note says how much is left: " + v.note);
    v = view({ seeking: true, lines: 200000, from: null });
    ok(v.show && v.label === "Stop", "find older: ... whatever the state of the history");
    v = view({ outcome: "start", oldest: 0, from: 0 });
    ok(!v.show && /first output/.test(v.note) && /Not found/.test(v.note), "find older: the first output reached: said: " + v.note);
    v = view({ outcome: "limit", lines: 200000, from: null });
    ok(!v.show && /200,000/.test(v.note) && /Not found/.test(v.note), "find older: the limit reached: said: " + v.note);
    v = view({ outcome: "failed" });
    ok(v.show && /could not be loaded/.test(v.note), "find older: a load that failed: said, and the button is there to go on");
    eq(view({ outcome: "stopped" }).note, "", "find older: stopped: nothing to say");
    eq(view({ outcome: "start" }).show, false, "find older: searched to the first output, and the lines went again at the limit: not offered once more for the same text");
    eq(view({ outcome: "limit" }).show, false, "find older: ... the same after the limit");
    eq(view({ outcome: "stopped" }).show, true, "find older: stopped: it can go on");
    eq(view({ outcome: "start", needle: "" }).note, "", "find older: no text: no note");
  }
}

// --- Keys with modifiers (Issue #173; BT-009 FR-21) ---
// What a key sends: tcKeySeq(key, { ctrl, alt, shift, meta }, appCursor).
// A string is sent; null is left to the input event (text, IME);
// undefined is left to the browser.
if (!tcKeySeq) { failures++; console.log("FAIL: tcKeySeq is not in the terminal core"); }
else {
  const none = {};
  const m = (names) => ({ ctrl: names.includes("C"), alt: names.includes("A"), shift: names.includes("S"), meta: names.includes("M") });
  // Without a modifier: as before.
  eq(tcKeySeq("ArrowUp", none, false), "\x1b[A", "key: Up");
  eq(tcKeySeq("ArrowLeft", none, true), "\x1bOD", "key: Left, application cursor keys");
  eq(tcKeySeq("Home", none, false), "\x1b[H", "key: Home");
  eq(tcKeySeq("End", none, true), "\x1bOF", "key: End, application cursor keys");
  eq(tcKeySeq("PageUp", none, false), "\x1b[5~", "key: PageUp");
  eq(tcKeySeq("Delete", none, false), "\x1b[3~", "key: Delete");
  eq(tcKeySeq("F1", none, false), "\x1bOP", "key: F1");
  eq(tcKeySeq("F5", none, false), "\x1b[15~", "key: F5");
  eq(tcKeySeq("F12", none, false), "\x1b[24~", "key: F12");
  eq(tcKeySeq("Enter", none, false), "\r", "key: Enter");
  eq(tcKeySeq("Backspace", none, false), "\x7f", "key: Backspace");
  eq(tcKeySeq("Tab", none, false), "\t", "key: Tab");
  eq(tcKeySeq("Escape", none, false), "\x1b", "key: Escape");
  // The modifier is 1 + Shift(1) + Alt(2) + Ctrl(4), the xterm way.
  eq(tcKeySeq("ArrowRight", m("C"), false), "\x1b[1;5C", "key: Ctrl+Right (a word to the right)");
  eq(tcKeySeq("ArrowLeft", m("C"), false), "\x1b[1;5D", "key: Ctrl+Left");
  eq(tcKeySeq("ArrowUp", m("S"), false), "\x1b[1;2A", "key: Shift+Up");
  eq(tcKeySeq("ArrowDown", m("A"), false), "\x1b[1;3B", "key: Alt+Down");
  eq(tcKeySeq("ArrowLeft", m("SA"), false), "\x1b[1;4D", "key: Shift+Alt+Left");
  eq(tcKeySeq("ArrowRight", m("CS"), false), "\x1b[1;6C", "key: Ctrl+Shift+Right");
  eq(tcKeySeq("ArrowUp", m("CA"), false), "\x1b[1;7A", "key: Ctrl+Alt+Up");
  eq(tcKeySeq("ArrowDown", m("CAS"), false), "\x1b[1;8B", "key: Ctrl+Alt+Shift+Down");
  // With a modifier the form is CSI whatever the cursor-key mode.
  eq(tcKeySeq("ArrowRight", m("C"), true), "\x1b[1;5C", "key: Ctrl+Right, application cursor keys");
  eq(tcKeySeq("Home", m("C"), true), "\x1b[1;5H", "key: Ctrl+Home, application cursor keys");
  eq(tcKeySeq("Home", m("S"), false), "\x1b[1;2H", "key: Shift+Home");
  eq(tcKeySeq("End", m("C"), false), "\x1b[1;5F", "key: Ctrl+End");
  eq(tcKeySeq("PageUp", m("C"), false), "\x1b[5;5~", "key: Ctrl+PageUp");
  eq(tcKeySeq("PageDown", m("A"), false), "\x1b[6;3~", "key: Alt+PageDown");
  eq(tcKeySeq("Delete", m("C"), false), "\x1b[3;5~", "key: Ctrl+Delete (delete a word)");
  eq(tcKeySeq("Delete", m("S"), false), "\x1b[3;2~", "key: Shift+Delete");
  eq(tcKeySeq("Insert", m("C"), false), "\x1b[2;5~", "key: Ctrl+Insert");
  eq(tcKeySeq("F1", m("S"), false), "\x1b[1;2P", "key: Shift+F1");
  eq(tcKeySeq("F4", m("C"), false), "\x1b[1;5S", "key: Ctrl+F4");
  eq(tcKeySeq("F5", m("C"), false), "\x1b[15;5~", "key: Ctrl+F5");
  eq(tcKeySeq("F12", m("SA"), false), "\x1b[24;4~", "key: Shift+Alt+F12");
  // The command key is no modifier of these keys.
  eq(tcKeySeq("ArrowLeft", m("M"), false), "\x1b[D", "key: Cmd+Left is Left");
  eq(tcKeySeq("ArrowLeft", m("MS"), false), "\x1b[1;2D", "key: Cmd+Shift+Left is Shift+Left");
  // Alt is the escape before the key, as with a letter.
  eq(tcKeySeq("Enter", m("A"), false), "\x1b\r", "key: Alt+Enter");
  eq(tcKeySeq("Backspace", m("A"), false), "\x1b\x7f", "key: Alt+Backspace (delete a word)");
  eq(tcKeySeq("b", m("A"), false), "\x1bb", "key: Alt+b");
  // What stays as it was.
  eq(tcKeySeq("Enter", m("S"), false), "\r", "key: Shift+Enter");
  eq(tcKeySeq("Enter", m("C"), false), "\r", "key: Ctrl+Enter");
  eq(tcKeySeq("Backspace", m("C"), false), "\x08", "key: Ctrl+Backspace");
  eq(tcKeySeq("Backspace", m("M"), false), "\x08", "key: Cmd+Backspace");
  eq(tcKeySeq("Tab", m("S"), false), "\x1b[Z", "key: Shift+Tab");
  eq(tcKeySeq("Escape", m("S"), false), "\x1b", "key: Shift+Escape");
  eq(tcKeySeq("a", m("C"), false), "\x01", "key: Ctrl+A");
  eq(tcKeySeq("[", m("C"), false), "\x1b", "key: Ctrl+[");
  eq(tcKeySeq(" ", m("C"), false), "\x00", "key: Ctrl+Space");
  eq(tcKeySeq("k", m("M"), false), "\x0b", "key: Cmd+K");
  eq(tcKeySeq("1", m("C"), false), undefined, "key: Ctrl+1 is the browser's");
  eq(tcKeySeq("=", m("C"), false), undefined, "key: Ctrl+= (zoom) is the browser's");
  eq(tcKeySeq("a", none, false), null, "key: a letter comes with the input event");
  eq(tcKeySeq("A", m("S"), false), null, "key: a capital comes with the input event");
  eq(tcKeySeq("Dead", none, false), null, "key: a dead key");
  eq(tcKeySeq("Process", none, false), null, "key: the IME's key");
  eq(tcKeySeq("Unidentified", none, false), null, "key: a key without a name");
  eq(tcKeySeq("Shift", m("S"), false), undefined, "key: a modifier alone");
  eq(tcKeySeq("CapsLock", none, false), undefined, "key: a key that sends nothing");
  // Shift+Insert pastes (the browser's paste event), as in other terminals.
  eq(tcKeySeq("Insert", m("S"), false), undefined, "key: Shift+Insert is left to the browser (paste)");
  eq(tcKeySeq("Insert", none, false), "\x1b[2~", "key: Insert");
}
// --- A paste of several lines is asked about (Issue #177; BT-009 FR-22) ---
// pasteAsks(text): how many lines the paste would hand to the program one
// by one — each ending in an Enter — or 0 when there is nothing to ask.
{
  const t = new TermCore(20, 5);
  ok(typeof t.pasteAsks === "function", "paste: pasteAsks is there");
  if (typeof t.pasteAsks === "function") {
    eq(t.pasteAsks("ls -la"), 0, "paste: one line without a newline is not asked about");
    eq(t.pasteAsks(""), 0, "paste: nothing is not asked about");
    eq(t.pasteAsks(null), 0, "paste: no text is not asked about");
    eq(t.pasteAsks("echo a\necho b"), 2, "paste: two lines");
    eq(t.pasteAsks("echo a\r\necho b\r\necho c"), 3, "paste: three lines, CRLF");
    eq(t.pasteAsks("echo a\recho b"), 2, "paste: two lines, CR");
    eq(t.pasteAsks("echo a\necho b\n"), 2, "paste: the newline at the end is no line of its own");
    eq(t.pasteAsks("rm -rf x\n"), 1, "paste: one line that ends in a newline runs as it is pasted");
    eq(t.pasteAsks("a\n\nb"), 3, "paste: an empty line in between is an Enter too");
    eq(t.pasteAsks("\n"), 1, "paste: a newline alone is an Enter");
    // The program takes pastes as pastes: nothing runs by itself.
    t.feed("\x1b[?2004h");
    eq(t.pasteAsks("echo a\necho b"), 0, "paste: not asked about with bracketed paste on");
    eq(t.pasteAsks("rm -rf x\n"), 0, "paste: not asked about with bracketed paste on (one line)");
    t.feed("\x1b[?2004l");
    eq(t.pasteAsks("echo a\necho b"), 2, "paste: asked about again once bracketed paste is off");
  }
}
// --- Links (Issue #175; BT-009 FR-23) ---
// tcFindUrls(text): the http(s) URLs in a line of text, [{ start, end, url }].
if (!tcFindUrls) { failures++; console.log("FAIL: tcFindUrls is not in the terminal core"); }
else {
  const urls = (text) => tcFindUrls(text).map((u) => u.url);
  const one = (text, url, name) => eq(JSON.stringify(urls(text)), JSON.stringify(url === null ? [] : [url]), "url: " + name);
  one("see https://example.com/a/b?x=1&y=2#frag for more", "https://example.com/a/b?x=1&y=2#frag", "in a sentence");
  one("http://localhost:17337/", "http://localhost:17337/", "the whole line, with a port");
  one("HTTPS://Example.COM/Path", "HTTPS://Example.COM/Path", "the scheme in capitals");
  eq(JSON.stringify(tcFindUrls("go to https://a.example/x now")), JSON.stringify([{ start: 6, end: 25, url: "https://a.example/x" }]), "url: where it is");
  eq(JSON.stringify(urls("https://a.example/1 and http://b.example/2")), JSON.stringify(["https://a.example/1", "http://b.example/2"]), "url: two in a line");
  // Where a URL ends: a blank, a quote, an angle bracket, a control character.
  one("<https://example.com/x>", "https://example.com/x", "in angle brackets");
  one("\"https://example.com/x\"", "https://example.com/x", "in double quotes");
  one("'https://example.com/x'", "https://example.com/x", "in single quotes");
  one("`https://example.com/x`", "https://example.com/x", "in backticks");
  one("https://example.com/x\tnext", "https://example.com/x", "before a tab");
  // What a sentence puts behind a URL is not the URL's.
  one("Read https://example.com/x.", "https://example.com/x", "a full stop behind it");
  one("https://example.com/x, then", "https://example.com/x", "a comma behind it");
  one("https://example.com/x; https", "https://example.com/x", "a semicolon behind it");
  one("Is it https://example.com/x?", "https://example.com/x", "a question mark behind it");
  one("https://example.com/x!!", "https://example.com/x", "exclamation marks behind it");
  one("https://example.com/x:", "https://example.com/x", "a colon behind it");
  one("https://example.com/a.b.c/d.html", "https://example.com/a.b.c/d.html", "dots inside it");
  one("https://example.com/?q=a,b;c", "https://example.com/?q=a,b;c", "commas and semicolons inside it");
  // Brackets: its own when they pair inside it, the sentence's otherwise.
  one("(see https://example.com/x)", "https://example.com/x", "in parentheses");
  one("(https://example.com/x).", "https://example.com/x", "in parentheses, with a full stop");
  one("https://en.wikipedia.org/wiki/Rust_(programming_language)", "https://en.wikipedia.org/wiki/Rust_(programming_language)", "parentheses of its own");
  one("(https://en.wikipedia.org/wiki/Rust_(programming_language))", "https://en.wikipedia.org/wiki/Rust_(programming_language)", "its own, and the sentence's");
  one("[link](https://example.com/x)", "https://example.com/x", "in a Markdown link");
  one("[https://example.com/x]", "https://example.com/x", "in square brackets");
  one("http://[::1]:8080/path", "http://[::1]:8080/path", "an IPv6 host");
  one("{\"url\":\"https://example.com/x\"}", "https://example.com/x", "in JSON");
  // Text in another script follows without a blank: it is not the URL's.
  one("\u8a73\u7d30\u306f https://example.com/x\u3092\u53c2\u7167", "https://example.com/x", "Japanese text right behind it");
  one("\u8a73\u7d30\u306fhttps://example.com/x\u3002", "https://example.com/x", "Japanese text right in front of it, a Japanese full stop behind");
  one("\uff08https://example.com/x\uff09", "https://example.com/x", "in full-width parentheses");
  // What is no link.
  one("http://", null, "the scheme alone");
  one("https:// example.com", null, "a blank after the scheme");
  one("https://.", null, "nothing that is a host");
  one("ftp://example.com/x file:///etc/passwd mailto:a@example.com javascript:alert(1)", null, "other schemes");
  one("xhttp://example.com", null, "the scheme as the end of a word");
  one("example.com/x and www.example.com", null, "no scheme");
  one("", null, "nothing");
}
// TermCore.linkAt(row, x): the link at a cell — `row` counts over the
// history and the screen — as { url, parts: [{ row, x0, x1 }] }, or null.
{
  const t = new TermCore(30, 6);
  ok(typeof t.linkAt === "function", "link: linkAt is there");
  if (typeof t.linkAt === "function") {
    const at = (row, x) => JSON.stringify(t.linkAt(row, x));
    t.feed("see https://example.com/x, ok\r\n");
    const want = JSON.stringify({ url: "https://example.com/x", parts: [{ row: 0, x0: 4, x1: 25 }] });
    eq(at(0, 4), want, "link: at its first cell");
    eq(at(0, 24), want, "link: at its last cell");
    eq(at(0, 3), "null", "link: the cell in front of it");
    eq(at(0, 25), "null", "link: the comma behind it");
    eq(at(1, 0), "null", "link: an empty row");
    eq(at(99, 0), "null", "link: a row that is not there");
    eq(at(0, 99), "null", "link: a cell that is not there");
    // Wide characters in front of it: the cells, not the characters.
    t.feed("\u65e5\u672c\u8a9e http://a.example/\u3092\r\n");
    eq(at(1, 7), JSON.stringify({ url: "http://a.example/", parts: [{ row: 1, x0: 7, x1: 24 }] }), "link: behind wide characters");
    eq(at(1, 24), "null", "link: the wide character behind it");
    eq(at(1, 2), "null", "link: a wide character in front of it");
    // A URL that was wrapped is one link, in two parts.
    t.feed("\r\n0123456789 https://example.com/a/long/path/to/it end\r\n");
    const wrapped = JSON.stringify({ url: "https://example.com/a/long/path/to/it", parts: [{ row: 3, x0: 11, x1: 30 }, { row: 4, x0: 0, x1: 18 }] });
    eq(at(3, 20), wrapped, "link: wrapped, asked on its first row");
    eq(at(4, 5), wrapped, "link: wrapped, asked on its second row");
    eq(at(4, 18), "null", "link: wrapped, behind its end");
    // …and not one link when the rows are two lines.
    const u = new TermCore(20, 4);
    u.feed("see https://example.\r\ncom/x\r\n");
    eq(JSON.stringify(u.linkAt(0, 6)), JSON.stringify({ url: "https://example", parts: [{ row: 0, x0: 4, x1: 19 }] }), "link: two lines are not joined");
    eq(JSON.stringify(u.linkAt(1, 1)), "null", "link: the second of two lines");
    // The history counts as well.
    const h = new TermCore(40, 2);
    h.feed("go https://old.example/1\r\nb\r\nc\r\nd");
    eq(h.scrollback.length, 2, "link: two rows went into the history");
    eq(JSON.stringify(h.linkAt(0, 5)), JSON.stringify({ url: "https://old.example/1", parts: [{ row: 0, x0: 3, x1: 24 }] }), "link: in the history");
  }
}
// OSC 8: a program says what its text links to.
{
  const t = new TermCore(40, 5);
  if (typeof t.linkAt === "function") {
    const at = (row, x) => JSON.stringify(t.linkAt(row, x));
    t.feed("a \x1b]8;;https://example.com/docs\x1b\\the docs\x1b]8;;\x1b\\ b\r\n");
    eq(t.lineText(0), "a the docs b", "osc8: the text is the text");
    const want = JSON.stringify({ url: "https://example.com/docs", parts: [{ row: 0, x0: 2, x1: 10 }] });
    eq(at(0, 2), want, "osc8: at its first cell");
    eq(at(0, 9), want, "osc8: at its last cell");
    eq(at(0, 1), "null", "osc8: in front of it");
    eq(at(0, 10), "null", "osc8: behind it (the link was closed)");
    // BEL ends the string as well; parameters (an id) are passed over.
    t.feed("\x1b]8;id=7:x=y;http://b.example/\x07here\x1b]8;;\x07\r\n");
    eq(at(1, 0), JSON.stringify({ url: "http://b.example/", parts: [{ row: 1, x0: 0, x1: 4 }] }), "osc8: BEL, and parameters");
    // Two links side by side are two.
    t.feed("\x1b]8;;http://one.example/\x1b\\AA\x1b]8;;http://two.example/\x1b\\BB\x1b]8;;\x1b\\\r\n");
    eq(at(2, 1), JSON.stringify({ url: "http://one.example/", parts: [{ row: 2, x0: 0, x1: 2 }] }), "osc8: the first of two");
    eq(at(2, 2), JSON.stringify({ url: "http://two.example/", parts: [{ row: 2, x0: 2, x1: 4 }] }), "osc8: the second of two");
    // Only http and https are links; the text stays text.
    t.feed("\x1b]8;;file:///etc/passwd\x1b\\F\x1b]8;;javascript:alert(1)\x1b\\J\x1b]8;;mailto:a@b.example\x1b\\M\x1b]8;;\x1b\\\r\n");
    eq(t.lineText(3), "FJM", "osc8: text of links that are none");
    eq(at(3, 0) + at(3, 1) + at(3, 2), "nullnullnull", "osc8: other schemes are no links");
    // What the program says wins over what the text looks like.
    const u = new TermCore(60, 3);
    u.feed("\x1b]8;;https://real.example/\x1b\\https://shown.example/\x1b]8;;\x1b\\\r\n");
    eq(JSON.stringify(u.linkAt(0, 3)), JSON.stringify({ url: "https://real.example/", parts: [{ row: 0, x0: 0, x1: 22 }] }), "osc8: the link is where the program says, not what the text says");
    // A link that goes on over a wrap is one link.
    const w = new TermCore(10, 3);
    w.feed("\x1b]8;;http://w.example/\x1b\\0123456789abcd\x1b]8;;\x1b\\ z");
    eq(JSON.stringify(w.linkAt(1, 1)), JSON.stringify({ url: "http://w.example/", parts: [{ row: 0, x0: 0, x1: 10 }, { row: 1, x0: 0, x1: 4 }] }), "osc8: over a wrap");
    // A link left open ends with a reset of the terminal, and erased cells are no link.
    const r = new TermCore(20, 3);
    r.feed("\x1b]8;;http://r.example/\x1b\\ab\x1bcxy");
    eq(JSON.stringify(r.linkAt(0, 0)), "null", "osc8: a reset ends an open link");
    const e = new TermCore(20, 3);
    e.feed("\x1b]8;;http://e.example/\x1b\\abcd\x1b]8;;\x1b\\\r\x1b[2K");
    eq(JSON.stringify(e.linkAt(0, 1)), "null", "osc8: an erased cell is no link");
  }
}
// --- The bell (Issue #174; BT-009 FR-24) ---
// TermCore.bells counts the bells that rang: a BEL in the text, not the
// BEL that ends an escape string.
{
  const t = new TermCore(20, 3);
  eq(t.bells, 0, "bell: none yet");
  t.feed("a\x07b");
  eq(t.bells, 1, "bell: a BEL in the text");
  eq(t.lineText(0), "ab", "bell: it prints nothing");
  t.feed("\x1b]0;title\x07");
  eq(t.bells, 1, "bell: the BEL that ends a string is none");
  t.feed("\x1b]0;title\x1b\\\x07\x07");
  eq(t.bells, 3, "bell: two after a string that ESC \\ ended");
  t.feed("\x1bc");
  eq(t.bells, 3, "bell: a reset of the terminal does not forget them");
  t.feed("\x1b[31m\x07");
  eq(t.bells, 4, "bell: after a control sequence");
  // Inside a control sequence a BEL is acted on, and the sequence goes on.
  t.feed("\x1b[\x0732mZ");
  eq(t.bells, 5, "bell: inside a control sequence");
  eq(t.cell(0, 0).t + "|" + t.cell(0, 0).s.fg, "Z|2", "bell: the control sequence around it is whole");
  // The same between ESC ( and the set it names.
  t.feed("\x1b(\x070q\x1b(B");
  eq(t.bells, 6, "bell: between ESC ( and its set");
  eq(t.lineText(0), "Z\u2500", "bell: the set is the one that follows it");
}
// How a sequence ends, and how it is cut off (BT-009 FR-54): the server reads
// the same inputs (rust/tests/sequence_ends.rs) and must come to the same.
// Each input whole and cut in two at every place.
for (const { name, text, row, bells, said } of JSON.parse(fs.readFileSync(path.join(__dirname, "sequence-ends.json"), "utf8"))) {
  const all = new Set();
  for (let at = 0; at < text.length; at++) {
    const t = new TermCore(20, 3);
    const got = [];
    t.doOsc = (payload) => got.push(payload);
    t.feed(text.slice(0, at)); t.feed(text.slice(at));
    all.add(JSON.stringify([t.lineText(0), t.bells, got, t.state]));
  }
  eq([...all].join(" / "), JSON.stringify([row, bells, said, "ground"]), "ends: " + name);
}
// --- shell integration: the prompts (OSC 133; BT-009 FR-26) -----------------
{
  const t = new TermCore(20, 4);
  eq(t.promptBefore(100), -1, "prompts: none before a shell says one");
  eq(t.promptAfter(-1), -1, "prompts: none after");
  const prompt = "\x1b]133;A\x07$ \x1b]133;B\x07";
  t.feed(prompt + "one\r\n\x1b]133;C\x07out 1\r\nout 2\r\n\x1b]133;D;0\x07");
  t.feed(prompt + "two\r\n\x1b]133;C\x07bad\r\n\x1b]133;D;3\x1b\\");
  t.feed(prompt + "three\r\n\x1b]133;C\x07x\r\n\x1b]133;D\x07" + prompt);
  // Rows (history first): 0 "$ one", 1 out 1, 2 out 2, 3 "$ two", 4 bad, 5 "$ three", 6 x, 7 "$ ".
  const total = t.scrollback.length + t.rows;
  eq(total, 8, "prompts: the rows of the test");
  const marks = [];
  for (let i = 0; i < total; i++) marks.push(t.promptOf(i));
  eq(marks.join(""), "10020101", "prompts: each prompt's row is marked, and the one whose command failed says so");
  eq(t.promptBefore(7), 5, "prompts: the one before a row");
  eq(t.promptBefore(5), 3, "prompts: before a prompt, the one before it");
  eq(t.promptBefore(1), 0, "prompts: the first");
  eq(t.promptBefore(0), -1, "prompts: none before the first");
  eq(t.promptAfter(0), 3, "prompts: the one after a row");
  eq(t.promptAfter(4), 5, "prompts: after an output row");
  eq(t.promptAfter(7), -1, "prompts: none after the last");
  eq(t.screenText().includes("133"), false, "prompts: the marks are not drawn");
  // A narrower and a wider screen keep the marks of the rows on it.
  t.resize(30, 4);
  eq(t.promptOf(t.scrollback.length + t.cy), 1, "prompts: kept over a resize");
  // A row that is erased whole is no prompt's row any more (a cleared screen).
  t.feed("\x1b[2J\x1b[H");
  eq(t.promptOf(t.scrollback.length), 0, "prompts: gone from a cleared screen");
  eq(t.promptBefore(t.scrollback.length + 1), 3, "prompts: those of the history stay (the screen's own went with it)");
  // The alternate screen has none, and a mark there marks nothing.
  t.feed("\x1b[?1049h\x1b]133;A\x07full screen");
  eq(t.promptOf(t.scrollback.length), 0, "prompts: none on the alternate screen");
  t.feed("\x1b[?1049l");
  // Not ours: other numbers, a letter with more to it.
  const u = new TermCore(20, 4);
  u.feed("\x1b]1337;A\x07\x1b]133;AB\x07\x1b]133\x07x");
  eq(u.promptOf(0), 0, "prompts: only OSC 133 ; A is one");
  // Extra fields are read past.
  u.feed("\r\n\x1b]133;A;cl=m;aid=1\x07> ");
  eq(u.promptOf(1), 1, "prompts: a mark with more fields");
}

// --- emulation gaps (Issue #179; BT-009 FR-27) ------------------------------
{
  // Origin mode (DECOM): rows are counted from the top of the scroll region,
  // and the cursor does not leave the region.
  const t = new TermCore(20, 10);
  const said = [];
  t.onResponse = (s) => said.push(s);
  t.feed("\x1b[3;6r");
  eq(t.cx + "," + t.cy, "0,0", "DECOM: off, the region's setting homes to the screen's first row");
  t.feed("\x1b[?6h");
  eq(t.cx + "," + t.cy, "0,2", "DECOM: setting it homes to the region's first row");
  t.feed("\x1b[2;5H");
  eq(t.cx + "," + t.cy, "4,3", "DECOM: CUP counts from the region's top");
  t.feed("\x1b[6n");
  eq(said.pop(), "\x1b[2;5R", "DECOM: the position reported counts from it too");
  t.feed("\x1b[99;1H");
  eq(t.cy, 5, "DECOM: CUP stops at the region's last row");
  t.feed("\x1b[1d");
  eq(t.cy, 2, "DECOM: VPA counts from the region's top");
  t.feed("\x1b[99d");
  eq(t.cy, 5, "DECOM: VPA stops at the region's last row");
  t.feed("\x1b[4;8r");
  eq(t.cx + "," + t.cy, "0,3", "DECOM: a new region homes to its first row");
  // Saved and restored with the cursor.
  t.feed("\x1b[2;2H\x1b7\x1b[?6l");
  eq(t.cx + "," + t.cy, "0,0", "DECOM: resetting it homes to the screen's first row");
  t.feed("\x1b[9;1H");
  eq(t.cy, 8, "DECOM: off, CUP counts from the screen's top");
  t.feed("\x1b8\x1b[1;1H");
  eq(t.cy, 3, "DECOM: restored with the cursor");
  t.feed("\x1bc\x1b[5;1H");
  eq(t.cy, 4, "DECOM: a reset turns it off");
  // A cursor saved in one region and restored in another is kept inside the one there is.
  const v = new TermCore(20, 10);
  v.feed("\x1b[3;6r\x1b[?6h\x1b7\x1b[7;9r\x1b8X");
  eq(v.cy + "|" + v.cell(0, 6).t + "|" + v.cell(0, 2).t, "6|X| ", "DECOM: a restored cursor is inside the region there is now");
  v.feed("\x1b[1;2r\x1b8Y");
  eq(v.cy + "|" + v.cell(0, 1).t, "1|Y", "DECOM: …at its last row when it was below it");
}
{
  // Tab stops: HTS sets one, TBC clears one or all; every 8 columns to begin with.
  const t = new TermCore(40, 4);
  const tabTo = (from) => { t.feed("\r\x1b[" + (from + 1) + "G\t"); return t.cx; };
  eq([tabTo(0), tabTo(7), tabTo(8), tabTo(35)].join(","), "8,8,16,39", "tabs: every 8 columns, and the last column after the last stop");
  t.feed("\r\x1b[4G\x1bH\x1b[12G\x1bH");
  eq([tabTo(0), tabTo(3), tabTo(8), tabTo(11)].join(","), "3,8,11,16", "tabs: HTS adds stops");
  t.feed("\r\x1b[9G\x1b[g");
  eq([tabTo(3), tabTo(11)].join(","), "11,16", "tabs: TBC clears the stop at the cursor");
  t.feed("\r\x1b[9G\x1b[0g");
  eq(tabTo(3), 11, "tabs: clearing where there is none changes nothing");
  // Forward and back by several stops.
  t.feed("\r\x1b[2I");
  eq(t.cx, 11, "tabs: CHT goes forward by stops");
  {
    // At the end of a row, with the wrap still to come, CHT moves nothing: the next character wraps.
    const w = new TermCore(4, 3);
    w.feed("abcd\x1b[IX");
    eq(w.lineText(0) + "|" + w.lineText(1), "abcd|X", "tabs: CHT at the last column leaves the wrap to come");
    w.feed("\r\n\x1b[2Gz\x1b[Iy");
    eq(w.lineText(2), " z y", "tabs: CHT that moves goes on from where it lands");
  }
  t.feed("\x1b[Z");
  eq(t.cx, 3, "tabs: CBT goes back by stops");
  t.feed("\x1b[5Z");
  eq(t.cx, 0, "tabs: CBT stops at the first column");
  t.feed("\x1b[3g");
  eq(tabTo(0), 39, "tabs: with all of them cleared a tab goes to the last column");
  t.feed("\r\x1b[6G\x1bH");
  eq([tabTo(0), tabTo(5)].join(","), "5,39", "tabs: one set after that is the only one");
  // A wider screen has the default stops in its new columns; a reset gives all of them back.
  t.resize(60, 4);
  eq(tabTo(41), 48, "tabs: the new columns of a wider screen have the default stops");
  t.feed("\x1bc");
  eq([tabTo(0), tabTo(5)].join(","), "8,8", "tabs: a reset gives the default stops back");
}
{
  // SO / SI: the characters come from G1 / G0.
  const t = new TermCore(20, 3);
  t.feed("\x1b)0q\x0eq\x0fq");
  eq(t.cell(0, 0).t + t.cell(1, 0).t + t.cell(2, 0).t, "q\u2500q", "SO/SI: SO calls G1 (line drawing here), SI calls G0 back");
  t.feed("\r\n\x0e\x1b7\x0f\x1b8q");
  eq(t.cell(0, 1).t, "\u2500", "SO/SI: which one is called is saved with the cursor");
  t.feed("\x1bc\x0eq");
  eq(t.cell(0, 0).t, "q", "SO/SI: after a reset G1 is plain again");
}
{
  // SGR 8 (concealed) and 28; SGR 5 (blinking) and 25.
  const t = new TermCore(20, 3);
  t.feed("a\x1b[8mb\x1b[28mc\x1b[5md\x1b[25me\x1b[8;5mf\x1b[0mg");
  const flags = (x) => (t.cell(x, 0).s.conceal ? "c" : "-") + (t.cell(x, 0).s.blink ? "b" : "-");
  eq([0, 1, 2, 3, 4, 5, 6].map(flags).join(" "), "-- c- -- -b -- cb --", "SGR 8/28 and 5/25 turn concealed and blinking on and off");
  eq(t.screenText().split("\n")[0], "abcdefg", "concealed text is still the screen's text");
  // Erased cells are neither.
  t.feed("\x1b[8;5m\x1b[2K");
  eq(flags(0), "--", "an erased cell is not concealed");
  // Two cells that differ only in being concealed do not share a style.
  const u = new TermCore(4, 2);
  u.feed("\x1b[8ma\x1b[0mb\r\n\r\n\r\n");
  eq(!!u.scrollback[0][0].s.conceal + "," + !!u.scrollback[0][1].s.conceal, "true,false", "concealed survives the history's shared styles");
}

{
  // The cursor's shape (DECSCUSR, CSI Ps SP q).
  const t = new TermCore(20, 3);
  const shape = () => t.cursorShape + (t.cursorBlink ? "+blink" : "");
  eq(shape(), "block+blink", "DECSCUSR: a blinking block to begin with");
  const seen = [];
  for (const n of ["0", "1", "2", "3", "4", "5", "6", ""]) { t.feed("\x1b[" + n + " q"); seen.push(shape()); }
  eq(seen.join(" "), "block+blink block+blink block underline+blink underline bar+blink bar block+blink", "DECSCUSR: 0-6, and none is 0");
  t.feed("\x1b[4 q\x1b[9 q");
  eq(shape(), "underline", "DECSCUSR: a number that is no shape changes nothing");
  // Not it: the same letter without the space, and with a prefix.
  t.feed("\x1b[6q\x1b[?6 q\x1b[>6 q");
  eq(shape(), "underline", "DECSCUSR: only CSI Ps SP q is it");
  t.feed("\x1b[6 qab");
  eq(t.cell(0, 0).t + t.cell(1, 0).t, "ab", "DECSCUSR: nothing is drawn for it");
  t.feed("\x1bc");
  eq(shape(), "block+blink", "DECSCUSR: a reset gives the blinking block back");
  // A sequence with another intermediate byte is not the plain one.
  t.feed("x\x1b[2$J");
  eq(t.cell(0, 0).t, "x", "a control sequence with an intermediate byte is not the one without it");
}
{
  // Focus reporting (?1004) and the application keypad (ESC = / ESC >, ?66).
  const t = new TermCore(20, 3);
  eq(t.focusReport + "," + t.appKeypad, "false,false", "focus reporting and the application keypad are off to begin with");
  t.feed("\x1b[?1004h\x1b=");
  eq(t.focusReport + "," + t.appKeypad, "true,true", "?1004h and ESC = turn them on");
  t.feed("\x1b[?1004l\x1b>");
  eq(t.focusReport + "," + t.appKeypad, "false,false", "?1004l and ESC > turn them off");
  t.feed("\x1b[?66h");
  eq(t.appKeypad, true, "?66h is the application keypad too");
  t.feed("\x1b[?66l");
  eq(t.appKeypad, false, "?66l turns it off");
  t.feed("\x1b[?1004h\x1b=\x1bc");
  eq(t.focusReport + "," + t.appKeypad, "false,false", "a reset turns both off");
  // What the keys of the keypad send in the application keypad mode.
  const pad = (code, key) => { const s = tcKeypadSeq(code, key); return s === undefined ? "-" : s.replace("\x1b", "ESC "); };
  eq(["0", "1", "5", "9"].map((d) => pad("Numpad" + d, d)).join(" "), "ESC Op ESC Oq ESC Ou ESC Oy", "keypad: the digits");
  eq([["NumpadDecimal", "."], ["NumpadDecimal", ","], ["NumpadEnter", "Enter"], ["NumpadMultiply", "*"], ["NumpadAdd", "+"],
      ["NumpadSubtract", "-"], ["NumpadDivide", "/"], ["NumpadComma", ","], ["NumpadEqual", "="]].map((k) => pad(k[0], k[1])).join(" "),
     "ESC On ESC On ESC OM ESC Oj ESC Ok ESC Om ESC Oo ESC Ol ESC OX", "keypad: the other keys");
  // With NumLock off the digit keys are the keys they say they are: not ours.
  eq([["Numpad8", "ArrowUp"], ["Numpad0", "Insert"], ["NumpadDecimal", "Delete"], ["Digit5", "5"], ["Enter", "Enter"], ["KeyA", "a"]].map((k) => pad(k[0], k[1])).join(" "),
     "- - - - - -", "keypad: the keys that are not the keypad's characters");
}

{
  // The width of characters (BT-009 FR-27 item 9): what Unicode's East
  // Asian Width says is wide or fullwidth takes two cells — emoji among
  // them — and marks that combine take none.
  const widths = (s) => { const t = new TermCore(40, 2); t.feed(s); return t.cx; };
  const wide = { "watch": "\u231A", "check mark": "\u2705", "sparkles": "\u2728", "star": "\u2B50", "rocket": "\u{1F680}",
                 "thumbs up": "\u{1F44D}", "melting face": "\u{1FAE0}", "yo-yo": "\u{1FA80}", "orange circle": "\u{1F7E0}",
                 "mahjong": "\u{1F004}", "squared CL": "\u{1F191}", "skin tone": "\u{1F3FD}", "hiragana": "\u3042", "hangul": "\uD55C",
                 "fullwidth A": "\uFF21", "CJK ext B": "\u{20000}" };
  for (const name of Object.keys(wide)) eq(widths(wide[name]), 2, "width: " + name + " takes two cells");
  const narrow = { "heart (text)": "\u2764", "sun (text)": "\u2600", "copyright": "\u00A9", "box drawing": "\u2500", "e acute": "\u00E9",
                   "soft hyphen": "\u00AD", "thermometer (text)": "\u{1F321}", "regional indicator": "\u{1F1EF}", "halfwidth katakana": "\uFF76" };
  for (const name of Object.keys(narrow)) eq(widths(narrow[name]), 1, "width: " + name + " takes one cell");
  // Marks that combine, joiners and selectors take none: they belong to the cell before.
  const t = new TermCore(40, 2);
  t.feed("e\u0301a\u0E01\u0E31b\u2764\uFE0Fc\u1112\u1161\u11ABd\u200Be");
  eq(t.cx, 10, "width: combining marks, a variation selector, Hangul vowels and finals, a zero width space take no cell");
  eq(t.cell(0, 0).t + "|" + t.cell(2, 0).t + "|" + t.cell(4, 0).t + "|" + t.cell(6, 0).t, "e\u0301|\u0E01\u0E31|\u2764\uFE0F|\u1112\u1161\u11AB", "width: they are kept with the character before them");
  // A sequence joined by ZWJ: each emoji in its own two cells, the joiner with the one before it
  // (the count a program makes with wcwidth, so that what follows stays in its column).
  const u = new TermCore(40, 2);
  u.feed("\u{1F468}\u200D\u{1F469}\u200D\u{1F467}x");
  eq(u.cx, 7, "width: three joined emoji take six cells");
  eq(u.cell(0, 0).t + "|" + u.cell(2, 0).t + "|" + u.cell(4, 0).t + "|" + u.cell(6, 0).t, "\u{1F468}\u200D|\u{1F469}\u200D|\u{1F467}|x", "width: the joiners stay with the emoji before them");
  eq(u.lineText(0), "\u{1F468}\u200D\u{1F469}\u200D\u{1F467}x", "width: the row's text is the sequence as it was written");
  // A flag: two regional indicators, a cell each.
  const v = new TermCore(40, 2);
  v.feed("\u{1F1EF}\u{1F1F5}x");
  eq(v.cx + "|" + v.lineText(0), "3|\u{1F1EF}\u{1F1F5}x", "width: a flag is two cells, and its text is whole");
}

// --- the page's settings: theme and text size (Issue #180; BT-009 FR-28) -----
{
  const html = fs.readFileSync(path.join(__dirname, "..", "src", "ui.html"), "utf8");
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */"), hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  const h = new Function(html.slice(hBegin, hEnd) + "\nreturn { themeFrom, fontSizeFrom, fontSizeStep, termPalette, FONT_SIZES };")();
  eq([h.themeFrom("light"), h.themeFrom("dark"), h.themeFrom(null), h.themeFrom("LIGHT"), h.themeFrom("blue"), h.themeFrom(undefined)].join(","),
     "light,dark,dark,dark,dark,dark", "settings: the theme is light only when it says light");
  eq(h.FONT_SIZES.join(","), "12,13,14,16,18,20", "settings: the sizes on offer");
  eq([h.fontSizeFrom("16"), h.fontSizeFrom(18), h.fontSizeFrom(null), h.fontSizeFrom("15"), h.fontSizeFrom("big"), h.fontSizeFrom("999"), h.fontSizeFrom("")].join(","),
     "16,18,14,14,14,14,14", "settings: a size that is not on offer is the usual one");
  eq([h.fontSizeStep(14, 1), h.fontSizeStep(14, -1), h.fontSizeStep(20, 1), h.fontSizeStep(12, -1), h.fontSizeStep(16, -1)].join(","),
     "16,13,20,12,14", "settings: a step up or down, and none past the ends");
  const dark = h.termPalette("dark"), light = h.termPalette("light");
  eq(dark.bg + " " + dark.fg, "#0c0f14 #d8dee9", "settings: the dark terminal is what it was");
  eq(dark.colors.join(","), "#0c0c0c,#c50f1f,#13a10e,#c19c00,#0037da,#881798,#3a96dd,#cccccc,#767676,#e74856,#16c60c,#f9f1a5,#3b78ff,#b4009e,#61d6d6,#f2f2f2",
     "settings: so are its 16 colours");
  eq(light.bg + " " + light.fg, "#ffffff #1f2328", "settings: the light terminal's ground and text");
  eq(light.colors.length, 16, "settings: the light terminal has 16 colours of its own");
  // Every colour of the light palette can be read on the light ground (and the text most of all).
  const lum = (hex) => { const c = [1, 3, 5].map((i) => parseInt(hex.slice(i, i + 2), 16) / 255).map((v) => v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4)); return 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]; };
  const contrast = (a, b) => { const x = lum(a), y = lum(b); return (Math.max(x, y) + 0.05) / (Math.min(x, y) + 0.05); };
  ok(contrast(light.fg, light.bg) >= 12, "settings: the light terminal's text stands out from its ground");
  ok(light.colors.every((c) => contrast(c, light.bg) >= 2.5), "settings: each of its 16 colours can be read on it: " + light.colors.map((c) => contrast(c, light.bg).toFixed(1)).join(" "));
  ok(dark.colors.slice(1).every((c) => contrast(c, dark.bg) >= 1.5), "settings: (the dark ones on the dark ground, as before)");
  eq(h.termPalette("nothing").bg, dark.bg, "settings: an unknown theme is the dark one");
}

// --- the keys for the tabs (Issue #181; BT-009 FR-29) -----------------------
{
  const html = fs.readFileSync(path.join(__dirname, "..", "src", "ui.html"), "utf8");
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */"), hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  const { tabKeyAction, tabKeyTarget } = new Function(html.slice(hBegin, hEnd) + "\nreturn { tabKeyAction, tabKeyTarget };")();
  const key = (key, code, mods) => tabKeyAction(Object.assign({ key, code, altKey: false, shiftKey: false, ctrlKey: false, metaKey: false }, mods));
  const AS = { altKey: true, shiftKey: true };
  eq([key("T", "KeyT", AS), key("t", "KeyT", AS), key("ArrowLeft", "ArrowLeft", AS), key("ArrowRight", "ArrowRight", AS)].join(","),
     "new,new,prev,next", "tab keys: Alt+Shift+T, Alt+Shift+Left and Right");
  eq([key("F", "KeyF", AS), key("f", "KeyF", AS), key("F", "KeyF", { ctrlKey: true, shiftKey: true }), key("F", "KeyF", { altKey: true })].map(String).join(","),
     "find,find,null,null", "tab keys: Alt+Shift+F is the list of the tabs (Issue #182)");
  // (Another layout's letter on the T key, and a T that is on another key.)
  eq([key("\u0415", "KeyT", AS), key("T", "KeyY", AS)].join(","), "new,new", "tab keys: the T key, or the letter T");
  eq([key("T", "KeyT", { altKey: true }), key("T", "KeyT", { shiftKey: true }), key("ArrowLeft", "ArrowLeft", { altKey: true }),
      key("ArrowRight", "ArrowRight", { shiftKey: true }), key("ArrowLeft", "ArrowLeft", { ctrlKey: true, shiftKey: true }),
      key("T", "KeyT", { altKey: true, shiftKey: true, ctrlKey: true }), key("ArrowLeft", "ArrowLeft", { altKey: true, shiftKey: true, metaKey: true }),
      key("ArrowUp", "ArrowUp", { altKey: true }), key("R", "KeyR", AS), key("Alt", "AltLeft", AS)].map(String).join(","),
     "null,null,null,null,null,null,null,null,null,null", "tab keys: no other key or set of modifiers is one");
  // The groups, and the sidebar (Issue #258).
  eq([key("ArrowUp", "ArrowUp", AS), key("ArrowDown", "ArrowDown", AS), key("B", "KeyB", AS), key("b", "KeyB", AS)].join(","),
     "prevgroup,nextgroup,sidebar,sidebar", "tab keys: Alt+Shift+Up and Down go to the group before and after; Alt+Shift+B shows or hides the sidebar");
  // Which tab is the one before / after, going round.
  eq([tabKeyTarget(["a", "b", "c"], "b", 1), tabKeyTarget(["a", "b", "c"], "c", 1), tabKeyTarget(["a", "b", "c"], "a", -1), tabKeyTarget(["a", "b", "c"], "b", -1)].join(","),
     "c,a,c,a", "tab keys: the next and the one before, round the ends");
  eq([tabKeyTarget(["a"], "a", 1), tabKeyTarget([], "a", 1), tabKeyTarget(["a", "b"], "zz", 1), tabKeyTarget(["a", "b"], "zz", -1), tabKeyTarget(["a", "b"], null, 1)].map(String).join(","),
     "null,null,a,b,a", "tab keys: nowhere to go with one tab or none; from a tab that is not in the row, the first or the last");
}

// --- the list of the tabs, filtered (Issue #182; BT-009 FR-30) --------------
{
  const html = fs.readFileSync(path.join(__dirname, "..", "src", "ui.html"), "utf8");
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */"), hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  const { sessionMatches, filterSessions, pickStep } = new Function(html.slice(hBegin, hEnd) + "\nreturn { sessionMatches, filterSessions, pickStep };")();
  const list = [
    { id: "a", name: "shell-1", user_name: "Build", cwd: "C:\\Work\\Alpha", profile: null },
    { id: "b", name: "shell-2", user_name: null, cwd: "/home/me/beta", profile: "PowerShell" },
    { id: "c", name: "shell-13", user_name: "deploy logs", cwd: "", profile: "" },
    { id: "d", name: "shell-4" },
  ];
  const ids = (query, extra) => filterSessions(list, query, extra).map((s) => s.id).join("");
  eq([ids(""), ids("   "), ids(undefined)].join(","), "abcd,abcd,abcd", "tab search: nothing asked, every tab");
  eq([ids("shell-2"), ids("13"), ids("3"), ids("1")].join(","), "b,c,c,ac", "tab search: by the label and its number");
  eq([ids("build"), ids("BUILD"), ids("logs")].join(","), "a,a,c", "tab search: by the name the user gave, whatever the case");
  eq([ids("alpha"), ids("work\\al"), ids("/home"), ids("beta")].join(","), "a,a,b,b", "tab search: by the directory");
  eq([ids("powershell"), ids("power 2"), ids("power 1")].join(","), "b,b,", "tab search: by the profile; every word must be there");
  eq([ids("deploy shell"), ids("logs deploy"), ids("deploy zzz")].join(","), "c,c,", "tab search: the words in any order");
  eq(ids("ops", (s) => (s.id === "d" ? "Ops team" : "")), "d", "tab search: by what the caller adds (the name of its group)");
  ok(sessionMatches(null, "") && !sessionMatches(null, "x") && sessionMatches({}, ""), "tab search: a session that is not there matches only nothing asked");
  // The row chosen, going down / up the rows (round the ends).
  eq([pickStep(["a", "b", "c"], "a", 1), pickStep(["a", "b", "c"], "c", 1), pickStep(["a", "b", "c"], "a", -1), pickStep(["a", "b", "c"], "zz", 1), pickStep(["a", "b", "c"], "zz", -1), pickStep(["a"], "a", 1), pickStep([], "a", 1)].map(String).join(","),
     "b,a,c,a,c,a,null", "tab search: the row below and above, round the ends");
}

// --- Markdown, for the reading view (Issue #183; BT-009 FR-31) --------------
{
  const html = fs.readFileSync(path.join(__dirname, "..", "src", "ui.html"), "utf8");
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */"), hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  const { mdInline, mdBlocks, mdLinkOk } = new Function(html.slice(hBegin, hEnd) + "\nreturn { mdInline, mdBlocks, mdLinkOk };")();
  // Review of PR #211: input that made the reading take a time that grew with the square of its length.
  {
    const timed = (f) => { const t0 = Date.now(); f(); return Date.now() - t0; };
    const link = (s) => mdInline(s).filter((x) => x.t === "link").map((x) => x.href).join(" ");
    eq(link("see https://a.test/x_(y)) and (https://b.test/q). https://c.test/(a)(b)!"), "https://a.test/x_(y) https://b.test/q https://c.test/(a)(b)", "md: the brackets of a URL (counted once)");
    eq(link("https://a.test/" + ")".repeat(50)), "https://a.test/", "md: brackets after a URL are not of it");
    const slow1 = timed(() => mdInline("https://a.test/" + ")".repeat(19000)));
    eq(slow1 < 300, true, "md: a URL followed by many brackets is read in linear time (" + slow1 + " ms)");
    const slow2 = timed(() => mdBlocks("```" + "a".repeat(120000) + "`"));
    eq(slow2 < 300, true, "md: a long line that begins like a fence is read in linear time (" + slow2 + " ms)");
    const kinds = (text) => mdBlocks(text).map((b) => b.t + (b.lang ? ":" + b.lang : "")).join(",");
    eq(kinds("```js\nx\n```") + "|" + kinds("~~~ py extra words\nx\n~~~") + "|" + kinds("```\nx") + "|" + kinds("```a`b`\nx") + "|" + kinds("```  \nx\n```"),
       "code:js|code:py|code|p|code", "md: what a fence is, as before");
  }
  // Review of PR #211: the end of a text that comes as pieces of bytes (a server that gives all of the history).
  {
    const { mdEndKeeper, mdAnchorIndex } = new Function(html.slice(hBegin, hEnd) + "\nreturn { mdEndKeeper, mdAnchorIndex };")();
    const enc = new TextEncoder(), dec = new TextDecoder();
    const endOf = (pieces, max) => { const k = mdEndKeeper(max); let most = 0; for (const p of pieces) { k.push(enc.encode(p)); most = Math.max(most, k.held()); } const e = k.finish(); return [dec.decode(e.bytes), e.cut, most]; };
    eq(JSON.stringify(endOf(["one\n", "two\n"], 8).slice(0, 2)), JSON.stringify(["one\ntwo\n", false]), "md end: all of it fits");
    eq(JSON.stringify(endOf([], 8).slice(0, 2)), JSON.stringify(["", false]), "md end: nothing");
    eq(JSON.stringify(endOf(["one\ntwo\nthree\n"], 8).slice(0, 2)), JSON.stringify(["three\n", true]), "md end: the cut is inside a line");
    eq(JSON.stringify(endOf(["one\ntwo\nthree\n"], 10).slice(0, 2)), JSON.stringify(["two\nthree\n", true]), "md end: the cut is where a line begins");
    eq(JSON.stringify(endOf(["junkjunk\n", "one\n", "two\n"], 8).slice(0, 2)), JSON.stringify(["one\ntwo\n", true]), "md end: pieces were let go, the line is whole");
    eq(JSON.stringify(endOf(["x\n\u3042\u3042\u3042\u3042\u3042\n"], 8).slice(0, 2)), JSON.stringify(["\u3042\u3042\n", true]), "md end: from a whole character");
    // Bytes, not UTF-16 units: 3 000 lines of 99 Japanese characters are 894 000 bytes.
    const jp = ("\u3042".repeat(99) + "\n").repeat(3000);
    const cutJp = endOf([jp], 512 * 1024);
    eq([cutJp[1], enc.encode(cutJp[0]).length <= 512 * 1024, cutJp[0].startsWith("\u3042".repeat(99) + "\n"), cutJp[0].length % 100].join(","), "true,true,true,0", "md end: counted in bytes, whole lines");
    // No more is held than about twice what is kept, however much comes.
    const many = Array.from({ length: 400 }, (_, i) => "line " + i + " " + "x".repeat(90) + "\n");
    const held = endOf(many, 1000);
    eq([held[1], held[2] <= 2200, held[0].endsWith("line 399 " + "x".repeat(90) + "\n"), held[0].startsWith("line ")].join(","), "true,true,true,true", "md end: what is held stays small (" + held[2] + ")");
    // The block the view began in is found again after blocks in front were dropped.
    eq([mdAnchorIndex(["a", "b", "c"], "b", 1), mdAnchorIndex(["b", "c", "d"], "b", 1), mdAnchorIndex(["x", "b", "y", "b", "z"], "b", 3), mdAnchorIndex(["x", "b", "y", "b", "z"], "b", 2), mdAnchorIndex(["b", "c"], "b", 0), mdAnchorIndex(["c", "d", "b"], "b", 0), mdAnchorIndex(["c"], "b", 1)].join(","),
       "1,0,3,1,0,2,-1", "md: the block that was at the top is found again");
  }
  // What was understood, written short.
  const inl = (nodes) => nodes.map((n) => n.t === "text" ? n.v : n.t === "code" ? "{" + n.v + "}"
    : n.t === "strong" ? "<b>" + inl(n.c) + "</b>" : n.t === "em" ? "<i>" + inl(n.c) + "</i>" : n.t === "del" ? "<s>" + inl(n.c) + "</s>"
    : n.t === "link" ? "<a " + n.href + ">" + inl(n.c) + "</a>" : "?" + n.t).join("");
  const blk = (blocks) => blocks.map((b) => b.t === "h" ? "h" + b.n + ":" + inl(b.c)
    : b.t === "p" ? (b.pre ? "pre:" : "p:") + b.lines.map((l) => (b.pre ? l : inl(l))).join("|")
    : b.t === "code" ? "code(" + b.lang + "):" + b.text.replace(/\n/g, "\\n")
    : b.t === "ul" ? "ul[" + b.items.map(blk).join(";") + "]"
    : b.t === "ol" ? "ol" + b.start + "[" + b.items.map(blk).join(";") + "]"
    : b.t === "quote" ? "quote[" + blk(b.c) + "]"
    : b.t === "table" ? "table[" + b.head.map(inl).join("|") + ";" + b.align.join("") + ";" + b.rows.map((r) => r.map(inl).join("|")).join("/") + "]"
    : b.t === "hr" ? "hr" : "?" + b.t).join(" ");
  const I = (s) => inl(mdInline(s));
  const B = (s) => blk(mdBlocks(s));

  // In a line.
  eq(I("plain text, 2 * 3 * 4 and a_b_c"), "plain text, 2 * 3 * 4 and a_b_c", "md inline: plain text; stars with spaces and underscores in words are themselves");
  eq(I("a `code *x*` b ``with ` tick`` c"), "a {code *x*} b {with ` tick} c", "md inline: code, and nothing is looked for in it");
  eq(I("**bold** and __bold__, *it* and _it_, ~~gone~~"), "<b>bold</b> and <b>bold</b>, <i>it</i> and <i>it</i>, <s>gone</s>", "md inline: strong, emphasis, struck");
  eq(I("**bold with *it* in** it"), "<b>bold with <i>it</i> in</b> it", "md inline: one in another");
  eq(I("**not closed and *nor this"), "**not closed and *nor this", "md inline: what is not closed is text");
  eq(I("see [the docs](https://example.com/a?b=1) now"), "see <a https://example.com/a?b=1>the docs</a> now", "md inline: a link");
  eq(I("[**bold** link](http://x.test)"), "<a http://x.test><b>bold</b> link</a>", "md inline: a link's text is read too");
  eq(I("[bad](javascript:alert(1)) [file](file:///etc/passwd) [rel](../x)"), "[bad](javascript:alert(1)) [file](file:///etc/passwd) [rel](../x)", "md inline: only http and https are links");
  eq(I("go to https://example.com/x_y(z), then http://a.test."), "go to <a https://example.com/x_y(z)>https://example.com/x_y(z)</a>, then <a http://a.test>http://a.test</a>.", "md inline: a bare address, without the stop after it");
  eq(I("(https://example.com/a)"), "(<a https://example.com/a>https://example.com/a</a>)", "md inline: a bare address in brackets");
  eq(I("\\*not it\\* and \\`not code\\` and a \\ alone"), "*not it* and `not code` and a \\ alone", "md inline: a backslash before a mark");
  eq(I("<b>html</b> &amp; <script>x</script>"), "<b>html</b> &amp; <script>x</script>", "md inline: HTML is text");
  ok(mdLinkOk("https://a.test/") && mdLinkOk("HTTP://A.TEST") && !mdLinkOk("javascript:x") && !mdLinkOk(" https://a.test") && !mdLinkOk("data:text/html,x") && !mdLinkOk("//a.test") && !mdLinkOk(""),
     "md: which addresses may be links");

  // Blocks.
  eq(B("# One\n## Two ##\n###### Six\n####### seven\n#not"), "h1:One h2:Two h6:Six p:####### seven|#not", "md: headings");
  eq(B("  ## Indented *heading*"), "h2:Indented <i>heading</i>", "md: a heading that is indented (an agent's output is)");
  eq(B("one\ntwo\n\nthree"), "p:one|two p:three", "md: paragraphs keep their lines");
  eq(B("  one\n  two"), "p:one|two", "md: prose loses its indent");
  eq(B("total 8\ndrwxr-xr-x  2 me  staff   64 Jan  1 10:00 dir\n-rw-r--r--  1 me  staff  120 Jan  1 10:00 file"),
     "pre:total 8|drwxr-xr-x  2 me  staff   64 Jan  1 10:00 dir|-rw-r--r--  1 me  staff  120 Jan  1 10:00 file", "md: lines set in columns stay as they are");
  eq(B("```js\nconst a = 1;\n  # not a heading\n```\nafter"), "code(js):const a = 1;\\n  # not a heading p:after", "md: a fenced block");
  eq(B("  ~~~\n  in\n    deeper\n  ~~~"), "code():in\\n  deeper", "md: a fence that is indented: its indent is taken off the lines");
  eq(B("```\nnot closed\n\nstill code"), "code():not closed\\n\\nstill code", "md: a fence that is not closed runs to the end");
  eq(B("````\n```\ninner\n```\n````"), "code():```\\ninner\\n```", "md: a longer fence holds a shorter one");
  eq(B("- one\n- two\n  more of two\n- three"), "ul[p:one;p:two|more of two;p:three]", "md: a list");
  eq(B("* a\n+ b\n\u2022 c"), "ul[p:a;p:b;p:c]", "md: the other bullets");
  eq(B("1. one\n2. two\n\n7) seven"), "ol1[p:one;p:two] ol7[p:seven]", "md: numbered lists, and where they start");
  eq(B("- one\n  - inner a\n  - inner b\n- two\n  1. first\n  2. second"), "ul[p:one ul[p:inner a;p:inner b];p:two ol1[p:first;p:second]]", "md: lists in lists");
  eq(B("- item\n\n  its second paragraph\n\n- next\nnot in the list"), "ul[p:item p:its second paragraph;p:next] p:not in the list", "md: an item of two paragraphs, and the end of a list");
  eq(B("- with code:\n  ```\n  x = 1\n  ```"), "ul[p:with code: code():x = 1]", "md: a fenced block in an item");
  eq(B("- a\n1. b"), "ul[p:a] ol1[p:b]", "md: another kind of list is another list");
  eq(B("-not a list\n2 * 3\n1.5 is a number"), "p:-not a list|2 * 3|1.5 is a number", "md: what only looks like an item");
  eq(B("> quoted\n> **more**\n>\n> - item\nafter"), "quote[p:quoted|<b>more</b> ul[p:item]] p:after", "md: a quote, with blocks in it");
  eq(B("---\n***\n_ _ _\n--\ntext\n---------------"), "hr hr hr p:--|text hr", "md: rules");
  eq(B("| Name | Count |\n|:-----|------:|\n| `a` | 1 |\n| b | 2 |\nafter"), "table[Name|Count;lr;{a}|1/b|2] p:after", "md: a table, its alignment");
  eq(B("a | b\n:-: | ---\n1 | 2\n3"), "table[a|b;c-;1|2] p:3", "md: a table without its outer bars; a line without a bar ends it");
  eq(B("| a | b |\n|---|---|\n| only one |\n| x \\| y | z | extra |"), "table[a|b;--;only one|/x | y|z]", "md: rows are as wide as the head; a bar after a backslash is text");
  eq(B("a | b\nno table"), "p:a | b|no table", "md: a bar alone makes no table");
  // The tables an agent draws with lines (they are text in a terminal).
  eq(B("\u250c\u2500\u2500\u2500\u252c\u2500\u2500\u2500\u2510\n\u2502 A \u2502 B \u2502\n\u251c\u2500\u2500\u2500\u253c\u2500\u2500\u2500\u2524\n\u2502 1 \u2502 2 \u2502\n\u251c\u2500\u2500\u2500\u253c\u2500\u2500\u2500\u2524\n\u2502 3 \u2502 long\u2502\n\u2502   \u2502 cell\u2502\n\u2514\u2500\u2500\u2500\u2534\u2500\u2500\u2500\u2518\nafter"),
     "table[A|B;--;1|2/3|long cell] p:after", "md: a table drawn with lines; a cell over two lines is one cell");
  eq(B("\u2502 just a bar"), "pre:\u2502 just a bar", "md: a line with a bar and no frame is no table");
  eq(B("<div>html</div>\n<script>alert(1)</script>"), "p:<div>html</div>|<script>alert(1)</script>", "md: HTML is text");
  eq(B(""), "", "md: nothing");
  eq(B("\n\n  \n"), "", "md: blank lines only");
  eq(B("text\r\n# crlf\r\n"), "p:text h1:crlf", "md: lines that end in CR LF");
  // Long text is read in a time that grows with it (no pattern that goes back and back).
  {
    const big = ("word ".repeat(20) + "\n").repeat(5000) + "*".repeat(5000) + "\n" + "[".repeat(5000) + "\n" + "`".repeat(5001) + "\n" + "| ".repeat(5000);
    const t0 = Date.now();
    const blocks = mdBlocks(big);
    ok(blocks.length >= 1 && Date.now() - t0 < 3000, "md: 500 KiB with hard lines is read in under 3 s (took " + (Date.now() - t0) + " ms)");
  }
}

// --- the server's tables of widths are the page's (Issue #179) --------------
{
  const html = fs.readFileSync(path.join(__dirname, "..", "src", "ui.html"), "utf8");
  const cBegin = html.indexOf("/* === TERM-CORE-BEGIN === */"), cEnd = html.indexOf("/* === TERM-CORE-END === */");
  const { TC_WIDTH_ZERO, TC_WIDTH_WIDE } = new Function(html.slice(cBegin, cEnd) + "\nreturn { TC_WIDTH_ZERO, TC_WIDTH_WIDE };")();
  const rust = fs.readFileSync(path.join(__dirname, "..", "rust", "src", "width_table.rs"), "utf8");
  const table = (name) => {
    const m = new RegExp("pub const " + name + ": &\\[\\(u32, u32\\)\\] = &\\[([^\\]]*)\\];").exec(rust);
    return m ? (m[1].match(/0x[0-9a-f]+/g) || []).map((v) => parseInt(v, 16)) : null;
  };
  eq(JSON.stringify(table("ZERO")), JSON.stringify(Array.from(TC_WIDTH_ZERO)), "width tables: the server's table of the characters of no column is the page's");
  eq(JSON.stringify(table("WIDE")), JSON.stringify(Array.from(TC_WIDTH_WIDE)), "width tables: the server's table of the wide characters is the page's");
}

// --- the title a program gave its terminal, on the tab (Issue #184) ---------
{
  const html = fs.readFileSync(path.join(__dirname, "..", "src", "ui.html"), "utf8");
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */"), hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  const h = new Function(html.slice(hBegin, hEnd) + "\nreturn { sessionTitle, sessionHeld, sessionTabParts, sessionOptionLabel, sessionTabTip, sessionMatches };")();
  const plain = { id: "a", name: "shell-3", user_name: null, alive: true, title: "vim README.md" };
  const named = { id: "b", name: "shell-4", user_name: "Build", alive: true, title: "make -j8", profile: "PowerShell" };
  eq([h.sessionTitle(plain), h.sessionTitle({ title: "  spaced  " }), h.sessionTitle({}), h.sessionTitle({ title: 5 }), h.sessionTitle(null)].join("|"), "vim README.md|spaced|||", "title: a session's title, or none");
  // What a Windows console gives a program that set no title — the path of the shell's program — is no title.
  eq(["C:\\Program Files\\PowerShell\\7\\pwsh.exe", "C:/Windows/system32/cmd.exe", "c:\\x\\node.EXE", "\\\\server\\share\\tools\\sh.exe", "  D:\\a.exe "].map((title) => h.sessionTitle({ title })).join("|"), "||||", "title: the path of a program is none");
  eq(["vim C:\\a.exe", "C:\\Windows\\system32\\cmd.exe - ping", "node.exe", "C:\\dir\\file.txt", "/usr/bin/zsh", "C:\\a.exe\nx"].map((title) => h.sessionTitle({ title })).join("|"),
     "vim C:\\a.exe|C:\\Windows\\system32\\cmd.exe - ping|node.exe|C:\\dir\\file.txt|/usr/bin/zsh|C:\\a.exe\nx", "title: what only has a path in it is a title");
  eq(h.sessionTabTip({ name: "shell-2", alive: true, title: "C:\\Program Files\\PowerShell\\7\\pwsh.exe" }), "shell-2", "title: the tooltip has no such title either");
  // A console that runs with the administrator's rights says so in front of the path (in the language of the system).
  eq(["Administrator: C:\\Program Files\\PowerShell\\7\\pwsh.exe", "\u7ba1\u7406\u8005: C:\\Windows\\system32\\cmd.exe", "Administrator:  C:\\x\\sh.exe"].map((title) => h.sessionTitle({ title })).join("|"), "||", "title: ... nor is the path with the administrator's mark in front of it");
  eq(["Administrator: C:\\Windows\\cmd.exe - ping", "Administrator: build", "a/b: C:\\x.exe", "one: two: C:\\x.exe"].map((title) => h.sessionTitle({ title })).join("|"), "Administrator: C:\\Windows\\cmd.exe - ping|Administrator: build|a/b: C:\\x.exe|one: two: C:\\x.exe", "title: ... while other titles with a mark in front are titles");
  // A title with more than one path in it is a title (cmd.exe's, while it runs a program).
  eq(["C:\\Windows\\cmd.exe - C:\\tools\\ping.exe", "\\\\srv\\share\\a.exe C:\\b.exe", "C:\\a.exe:D:\\b.exe"].map((title) => h.sessionTitle({ title })).join("|"), "C:\\Windows\\cmd.exe - C:\\tools\\ping.exe|\\\\srv\\share\\a.exe C:\\b.exe|C:\\a.exe:D:\\b.exe", "title: more than one path is a title");
  // The search looks in the title that is shown: not in a program's path.
  eq([h.sessionMatches({ name: "shell-1", title: "C:\\OnlyProgram\\pwsh.exe" }, "onlyprogram"), h.sessionMatches({ name: "shell-1", title: "vim OnlyProgram.md" }, "onlyprogram")].join("|"), "false|true", "title: the search does not find a title that is not shown");
  const described = { ...named, subtitle: "#8121 主担当" };
  eq(h.sessionOptionLabel(described), "Build - #8121 主担当 · shell-4", "subtitle: name first, number last");
  eq(h.sessionOptionLabel({ ...described, alive: false }), "Build - #8121 主担当 · shell-4 (exited)", "subtitle: exit state last");
  ok(h.sessionMatches(described, "主担当"), "subtitle: searchable");
  eq(JSON.stringify(h.sessionTabParts(plain)), JSON.stringify({ label: "shell-3", user: "", title: "vim README.md", state: "" }), "title: a tab without a name shows it after its number");
  eq(JSON.stringify(h.sessionTabParts(named)), JSON.stringify({ label: "shell-4", user: "Build", title: "", state: "" }), "title: a tab with a name shows the name, not the title");
  eq(JSON.stringify(h.sessionTabParts({ name: "shell-5", alive: false })), JSON.stringify({ label: "shell-5", user: "", title: "", state: " (exited)" }), "title: a session without one (an older server's) is as it was");
  // On hold after a restart of the server: not over, and the tooltip says why (BT-003 FR-86).
  const waits = { name: "shell-6", alive: false, held: "its terminal does not answer" };
  eq([h.sessionOptionLabel(waits), h.sessionHeld(waits), h.sessionHeld({ ...waits, alive: true }), h.sessionHeld({ alive: false }), h.sessionHeld(null)].join("|"), "shell-6 (on hold)|its terminal does not answer|||", "held: a tab on hold has not exited");
  ok(h.sessionTabTip(waits).startsWith("shell-6 (on hold) — On hold: its terminal does not answer. ") && /Restart the server .* close the tab/.test(h.sessionTabTip(waits)), "held: the tooltip says why, and what can be done");
  // The name first, the number last, the state after both (Issue #256).
  eq([h.sessionOptionLabel({ ...named, alive: false }), h.sessionOptionLabel({ name: "shell-5", alive: false }), h.sessionOptionLabel({ name: "shell-6", user_name: "  ", alive: true })].join("|"),
     "Build · shell-4 (exited)|shell-5 (exited)|shell-6", "order: name, number, state; without a name the number alone");
  // The number and the name are what the tab is called: the title is never in that.
  eq([h.sessionOptionLabel(plain), h.sessionOptionLabel(named)].join("|"), "shell-3|Build · shell-4", "title: what a tab is called has no title in it");
  eq([h.sessionTabTip(plain), h.sessionTabTip(named), h.sessionTabTip({ name: "shell-5", alive: false, profile: "" })].join("|"),
     "shell-3 — vim README.md|Build · shell-4 (PowerShell) — make -j8|shell-5 (exited)", "title: the tooltip says it, after the profile");
  ok(h.sessionMatches(plain, "readme") && h.sessionMatches(named, "MAKE build") && !h.sessionMatches(plain, "make"), "title: the list of the tabs is filtered by it too");
}

// --- two panes side by side (Issue #185; BT-009 FR-33) ----------------------
{
  const html = fs.readFileSync(path.join(__dirname, "..", "src", "ui.html"), "utf8");
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */"), hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  const h = new Function(html.slice(hBegin, hEnd) + "\nreturn { tabKeyAction, splitRatioFrom, splitRatioAt, splitRatioStep, sidePaneCan, SPLIT_MIN, SPLIT_MAX };")();
  const key = (key, code, mods) => h.tabKeyAction(Object.assign({ key, code, altKey: false, shiftKey: false, ctrlKey: false, metaKey: false }, mods));
  eq([key("P", "KeyP", { altKey: true, shiftKey: true }), key("p", "KeyP", { altKey: true, shiftKey: true }), key("P", "KeyP", { altKey: true }), key("P", "KeyP", { ctrlKey: true, shiftKey: true })].map(String).join(","),
     "pane,pane,null,null", "split: Alt+Shift+P goes to the other pane");
  // The share of the width the left pane has: what was kept, or half.
  eq([h.splitRatioFrom("0.3"), h.splitRatioFrom("0.5"), h.splitRatioFrom(null), h.splitRatioFrom(""), h.splitRatioFrom("wide"), h.splitRatioFrom("0.01"), h.splitRatioFrom("7"), h.splitRatioFrom("NaN")].join(","),
     "0.3,0.5,0.5,0.5,0.5," + h.SPLIT_MIN + "," + h.SPLIT_MAX + ",0.5", "split: the kept share, held between the least and the most; half when there is none");
  ok(h.SPLIT_MIN > 0 && h.SPLIT_MIN < 0.5 && h.SPLIT_MAX === 1 - h.SPLIT_MIN, "split: neither pane can be dragged away");
  // Where the border is dragged to: x within the box that holds the panes.
  eq([h.splitRatioAt(500, 0, 1000), h.splitRatioAt(350, 100, 1000), h.splitRatioAt(-50, 0, 1000), h.splitRatioAt(5000, 0, 1000), h.splitRatioAt(10, 0, 0)].join(","),
     "0.5,0.25," + h.SPLIT_MIN + "," + h.SPLIT_MAX + ",0.5", "split: the share at a place, held as the kept one is");
  eq([h.splitRatioStep(0.5, 1), h.splitRatioStep(0.5, -1), h.splitRatioStep(h.SPLIT_MAX, 1), h.splitRatioStep(h.SPLIT_MIN, -1)].join(","),
     "0.52,0.48," + h.SPLIT_MAX + "," + h.SPLIT_MIN, "split: a step by the keyboard");
  // Which session may be shown to the side: an open one that is not the one on the left.
  const list = [{ id: "a" }, { id: "b" }];
  eq([h.sidePaneCan(list, "a", "b"), h.sidePaneCan(list, "a", "a"), h.sidePaneCan(list, "a", "zz"), h.sidePaneCan(list, null, "b"), h.sidePaneCan(list, "a", null), h.sidePaneCan([], "a", "b")].join(","),
     "true,false,false,false,false,false", "split: the side pane shows another open tab, never the one on the left");
}

// --- a program sets the clipboard: OSC 52 (Issue #186; BT-009 FR-34) --------
{
  const html = fs.readFileSync(path.join(__dirname, "..", "src", "ui.html"), "utf8");
  const cBegin = html.indexOf("/* === TERM-CORE-BEGIN === */"), cEnd = html.indexOf("/* === TERM-CORE-END === */");
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */"), hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  const core = new Function(html.slice(cBegin, cEnd) + "\nreturn { TermCore, TC_OSC52_MAX };")();
  const h = new Function(html.slice(hBegin, hEnd) + "\nreturn { osc52From, osc52Said };")();
  const b64 = (s) => Buffer.from(s, "utf8").toString("base64");
  // What the terminal hands over, for a stream fed in pieces of `step`.
  const copied = (stream, step) => {
    const t = new core.TermCore(40, 5);
    const got = [], answered = [];
    t.onClipboard = (text) => got.push(text);
    t.onResponse = (s) => answered.push(s);
    for (let i = 0; i < stream.length; i += step) t.feed(stream.slice(i, i + step));
    return { got, answered, screen: t.screenText().split("\n")[0] };
  };
  for (const step of [1, 3, 4096]) {
    const r = copied("a\x1b]52;c;" + b64("hello") + "\x07b\x1b]52;p;" + b64("second \u65e5\u672c\u8a9e\n2 lines") + "\x1b\\c", step);
    eq(JSON.stringify(r.got), JSON.stringify(["hello", "second \u65e5\u672c\u8a9e\n2 lines"]), "osc52: the text a program sets, ended by BEL or ST (pieces of " + step + ")");
    eq(r.screen, "abc", "osc52: nothing of it is drawn (pieces of " + step + ")");
  }
  // Which clipboard is named does not matter; base64 without its padding is read.
  eq(JSON.stringify(copied("\x1b]52;;" + b64("x") + "\x07\x1b]52;s0;" + b64("yy") + "\x07\x1b]52;c;" + b64("zz").replace(/=+$/, "") + "\x07", 4096).got), JSON.stringify(["x", "yy", "zz"]), "osc52: any selection name; padding or none");
  // A program is never told what the clipboard holds.
  const asked = copied("\x1b]52;c;?\x07\x1b]52;;?\x1b\\", 4096);
  eq(JSON.stringify([asked.got, asked.answered]), "[[],[]]", "osc52: asking for the clipboard is not answered");
  // What is not base64, or is empty, sets nothing (the clipboard is not emptied by a program).
  eq(JSON.stringify(copied("\x1b]52;c;not base64!\x07\x1b]52;c;\x07\x1b]52;c\x07\x1b]52\x07\x1b]520;c;" + b64("no") + "\x07\x1b]5;c;" + b64("no") + "\x07", 4096).got), "[]", "osc52: bad or empty data, and other sequences, set nothing");
  // A long text is whole; one that is too long is dropped whole, and what follows is read.
  const long = "0123456789".repeat(5000);
  eq(copied("\x1b]52;c;" + b64(long) + "\x07", 4096).got[0] === long, true, "osc52: 50,000 characters are handed over whole");
  const tooLong = copied("\x1b]52;c;" + "QUJD".repeat(core.TC_OSC52_MAX / 4 + 10) + "\x07after\x1b]52;c;" + b64("ok") + "\x07", 65536);
  eq(JSON.stringify([tooLong.got, tooLong.screen]), JSON.stringify([["ok"], "after"]), "osc52: more than the most is not cut short and handed over: it is dropped");
  // Without anyone to hand it to, nothing happens.
  { const t = new core.TermCore(20, 3); t.feed("\x1b]52;c;" + b64("x") + "\x07ok"); eq(t.screenText().split("\n")[0], "ok", "osc52: a terminal nobody listens to reads on"); }
  // The setting: off unless it was turned on.
  eq([h.osc52From("on"), h.osc52From("off"), h.osc52From(null), h.osc52From(""), h.osc52From("true"), h.osc52From("ON")].join(","), "true,false,false,false,false,false", "osc52: allowed only when it was turned on");
  eq([h.osc52Said(1), h.osc52Said(1234), h.osc52Said(0)].join("|"), "A program copied 1 character to the clipboard.|A program copied 1,234 characters to the clipboard.|A program copied 0 characters to the clipboard.", "osc52: what is said when it was done");
}

// --- images: iTerm2's inline images, by the server's reference (Issue #188; BT-009 FR-45) ---
{
  const html = fs.readFileSync(path.join(__dirname, "..", "src", "ui.html"), "utf8");
  const cBegin = html.indexOf("/* === TERM-CORE-BEGIN === */"), cEnd = html.indexOf("/* === TERM-CORE-END === */");
  const core = new Function(html.slice(cBegin, cEnd) + "\nreturn { TermCore, tcImageBox, TC_IMAGE_ROWS_MAX };")();
  const box = (pw, ph, w, h, keep, room) => { const b = core.tcImageBox(pw, ph, w, h, keep, 80, 24, 10, 20, room === undefined ? 80 : room); return b.c + "x" + b.r; };
  // The cell is 10 x 20 pixels; the screen 80 x 24.
  eq(box(100, 100, "auto", "auto", true), "10x5", "image: its own size, in cells");
  eq(box(101, 101, "auto", "auto", true), "11x6", "image: a cell that is begun is taken whole");
  eq(box(1, 1, "auto", "auto", true), "1x1", "image: at the least one cell");
  eq(box(1600, 400, "auto", "auto", true), "80x10", "image: wider than the screen, it is made smaller with its ratio");
  eq(box(1600, 400, "auto", "auto", true, 20), "20x3", "image: no wider than the room right of the cursor");
  eq(box(100, 100, "20", "auto", true), "20x10", "image: a width in cells; the height follows");
  eq(box(100, 100, "auto", "3", true), "6x3", "image: a height in cells; the width follows");
  eq(box(100, 100, "300px", "auto", true), "30x15", "image: a width in pixels");
  eq(box(100, 100, "50%", "auto", true), "40x20", "image: a share of the screen's width");
  eq(box(100, 100, "auto", "50%", true), "24x12", "image: a share of the screen's height");
  eq(box(100, 100, "40", "5", true), "10x5", "image: both given, the ratio kept: it fits inside");
  eq(box(100, 100, "40", "5", false), "40x5", "image: both given, the ratio not kept: it fills");
  eq(box(100, 100000, "auto", "auto", true), "1x" + core.TC_IMAGE_ROWS_MAX, "image: no more rows than the most");
  eq(box(100, 100, "0", "junk", true), "10x5", "image: a size that is none is its own");
  // In the terminal.
  const mk = () => { const t = new core.TermCore(80, 24); t.onCellSize = () => [10, 20]; return t; };
  const ref = (id, pw, ph, rest) => "\x1b]7373;bt;image;" + id + ";" + pw + ";" + ph + ";" + (rest || "auto;auto;1;0") + "\x07";
  const shown = (t, abs) => JSON.stringify((t.imagesAt(abs) || []).map((im) => [im.id, im.x, im.c, im.r]));
  {
    const t = mk();
    t.feed("ab" + ref(7, 100, 100) + "c\r\nd");
    eq(shown(t, 0), "[[7,2,10,5]]", "image: it is on the row and at the column the cursor was");
    eq([t.cy, t.cx].join(","), "5,1", "image: the cursor went to its last row, right of it, and on from there");
    eq(t.screenText().split("\n").slice(0, 6).join("|"), "ab||||            c|d", "image: its cells are blank; the text goes on right of it");
    eq(shown(t, 1), "[]", "image: only its first row holds it");
  }
  {
    // At the bottom the screen scrolls, and the image goes into the history with its row.
    const t = mk();
    t.feed("\x1b[23;1Hx" + ref(8, 100, 100));
    eq([t.cy, t.scrollback.length].join(","), "23,3", "image: the rows it needs are scrolled in");
    eq(shown(t, 22 ), "[[8,1,10,5]]", "image: it is where its row is now");
    t.feed("\r\n".repeat(30));
    eq(shown(t, 22), "[[8,1,10,5]]", "image: in the history it is still on its row");
  }
  {
    // (PR #220, review.) While the alternate screen is shown, an image of the history
    // that reaches down onto the screen is not drawn there; back on the main screen it is.
    const t = mk();
    t.feed("\x1b[23;1Hx" + ref(8, 100, 100));
    const im = t.imagesAt(22)[0];
    eq([t.scrollback.length, t.imageHidden(22, im)].join(","), "3,false", "image: on the main screen it is drawn");
    t.feed("\r\n".repeat(21));
    const sb = t.scrollback.length; // (the image's row is the last but one of the history: 4 of its 5 rows are on the screen)
    eq([sb, shown(t, 22), t.imageHidden(22, im)].join(" "), "24 [[8,1,10,5]] false", "image: partly in the history, on the main screen it is drawn");
    t.feed("\x1b[?1049h");
    eq(t.imageHidden(22, im), true, "image: one of the history is not drawn over the alternate screen");
    eq(t.imageHidden(10, { r: 5 }), false, "image: one that is all in the history still is");
    t.feed(ref(9, 100, 100));
    eq(t.imageHidden(sb, t.imagesAt(sb)[0]), false, "image: the alternate screen's own are drawn");
    t.feed("\x1b[?1049l");
    eq(t.imageHidden(22, im), false, "image: back on the main screen it is drawn again");
  }
  {
    const image = id => ref(id, 8, 8, "auto;auto;1;1");
    const t = new TermCore(20, 5);
    t.feed("a".repeat(19) + image(1) + "bc" + image(2));
    t.resize(40, 5);
    eq(JSON.stringify(t.imagesAt(0)?.map(im => [im.id, im.x])), "[[1,19],[2,21]]", "resize: merged rows retain both image anchors");
    t.resize(20, 5);
    eq(t.imagesAt(1)?.[0].x, 1, "resize: an image follows the split back to its column");
    const bottom = new TermCore(60, 5);
    bottom.feed("a".repeat(60) + "\x1b[5;1H" + image(3) + "\x1b[H");
    bottom.resize(20, 5);
    bottom.resize(60, 5);
    eq(bottom.imagesAt(4)?.[0].id, 3, "resize: an image alone keeps its row");
  }
  {
    // doNotMoveCursor: the cursor stays.
    const t = mk();
    t.feed("ab" + ref(9, 100, 100, "auto;auto;1;1") + "c");
    eq([t.cy, t.cx, shown(t, 0)].join(" "), "0 3 [[9,2,10,5]]", "image: told to stay, the cursor stays");
  }
  {
    // What takes the row away takes the image: erasing the row or the screen; text over it does not.
    const t = mk();
    t.feed(ref(1, 100, 100) + "\x1b[1;1Htext over it");
    eq(shown(t, 0), "[[1,0,10,5]]", "image: text written over it leaves it");
    t.feed("\x1b[1;5H\x1b[K");
    eq(shown(t, 0), "[[1,0,10,5]]", "image: a part of its row erased leaves it");
    t.feed("\x1b[1;1H\x1b[K");
    eq(shown(t, 0), "[]", "image: its row erased from its start to its end, it is gone");
  }
  {
    const t = mk();
    t.feed(ref(1, 100, 100) + "\x1b[1;1H\x1b[2K");
    eq(shown(t, 0), "[]", "image: its row erased whole, it is gone");
    t.feed(ref(2, 100, 100) + "\x1b[2J");
    eq(shown(t, 0), "[]", "image: the screen erased, it is gone");
    t.feed("\x1b[H" + ref(3, 100, 100) + "\x1b[?1049h");
    eq(shown(t, 0), "[]", "image: the alternate screen has its own rows");
    t.feed("\x1b[H" + ref(4, 50, 50) + "\x1b[?1049l");
    eq(shown(t, 0), "[[3,0,10,5]]", "image: back on the main screen it is there, and the other screen's is not");
    t.resize(100, 30);
    eq(shown(t, 0), "[[3,0,10,5]]", "image: another size of the screen keeps it");
  }
  {
    // What could not be shown is told to the page; a reference that is none does nothing.
    const t = mk();
    const refused = [];
    t.onImageRefused = (why) => refused.push(why);
    t.feed("a\x1b]7373;bt;image;0;big\x07b\x1b]7373;bt;image;0;type\x07" + ref("x", 1, 1) + ref(5, 0, 1) + ref(-1, 1, 1) + "\x1b]7373;bt;image;5\x07c");
    eq(JSON.stringify(refused), JSON.stringify(["big", "type"]), "image: why one was not shown");
    eq([shown(t, 0), t.cx, t.screenText().split("\n")[0]].join(" "), "[] 3 abc", "image: a reference that is none is nothing");
    // (No more on one row than a row can take.)
    const many = mk();
    many.feed(ref(1, 10, 10, "auto;auto;1;1").repeat(40));
    eq((many.imagesAt(0) || []).length, 16, "image: no more than 16 begin on one row");
  }
}

// --- files dropped on a tab are uploaded (Issue #189; BT-009 FR-37) ----------
{
  const html = fs.readFileSync(path.join(__dirname, "..", "src", "ui.html"), "utf8");
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */"), hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  const h = new Function(html.slice(hBegin, hEnd) + "\nreturn { dragHasFiles, uploadPlan, uploadSaid, uploadProgress };")();
  eq([h.dragHasFiles(["Files"]), h.dragHasFiles(["text/plain", "Files"]), h.dragHasFiles(["text/plain"]), h.dragHasFiles([]), h.dragHasFiles(null)].join(","), "true,true,false,false,false", "upload: a drag of files, and one of something else");
  const check = { dir: "C:\\work", there: true, exists: ["old.txt"], invalid: ["a:b"], max: 100 };
  const plan = h.uploadPlan([{ name: "new.txt", size: 5 }, { name: "old.txt", size: 5 }, { name: "a:b", size: 5 }, { name: "huge.bin", size: 101 }, { name: "fits.bin", size: 100 }, { name: "photos", size: 0 }], ["photos"], check);
  eq(JSON.stringify(plan), JSON.stringify({ send: ["new.txt", "fits.bin"], ask: ["old.txt"], skip: [{ name: "a:b", why: "name" }, { name: "huge.bin", why: "too-big" }, { name: "photos", why: "folder" }] }),
     "upload: what is sent, what is asked about, what is left out and why");
  eq(JSON.stringify(h.uploadPlan([{ name: "old.txt", size: 500 }], [], check)), JSON.stringify({ send: [], ask: [], skip: [{ name: "old.txt", why: "too-big" }] }), "upload: one that is too big is not asked about");
  eq(h.uploadSaid(3, [], "C:\\work"), "Uploaded 3 files to C:\\work.", "upload: said when all went");
  // What is selected, as text and as HTML (BT-009 FR-40).
  {
    const s = new Function(html.slice(hBegin, hEnd) + "\nreturn { selRowCells, selText, selHtml, selOffsetCol, selBox, selBoxLines, selStreamLines, selOnFrom };")();
    const plain = { fg: null, bg: null };
    const cell = (t, st, w) => ({ t, w: w || 1, s: Object.assign({}, plain, st || {}) });
    const row = (text, st) => Array.from(text).map((ch) => cell(ch, st));
    // A row with a wide character: "a\u3042b" is a, \u3042 (2 cells), b.
    const wide = [cell("a"), cell("\u3042", null, 2), { t: "", w: 0, s: plain }, cell("b"), cell(" "), cell(" ")];
    const said = (cells) => cells.map((c) => c.t).join("");
    eq(said(s.selRowCells(wide, 0, 6)) + "|" + said(s.selRowCells(wide, 1, 3)) + "|" + said(s.selRowCells(wide, 2, 4)) + "|" + said(s.selRowCells(wide, 3, 9)) + "|" + said(s.selRowCells(undefined, 0, 2)),
       "a\u3042b  |\u3042|b|b     |  ", "sel: the cells of a row between two columns (a wide character where it begins)");
    eq([s.selOffsetCol(wide, 0), s.selOffsetCol(wide, 1), s.selOffsetCol(wide, 2), s.selOffsetCol(wide, 3), s.selOffsetCol(wide, 99)].join(","), "0,1,3,4,6", "sel: the column at a place in the row's text");
    eq(JSON.stringify(s.selBox({ row: 7, col: 9 }, { row: 3, col: 2 })), JSON.stringify({ r1: 3, r2: 7, c1: 2, c2: 10 }), "sel: a box, whichever corner it began at");
    eq(JSON.stringify(s.selBox({ row: 3, col: 2 }, { row: 3, col: 2 })), JSON.stringify({ r1: 3, r2: 3, c1: 2, c2: 3 }), "sel: a box of one cell");
    const rows = [row("alpha  one "), row("beta   two "), row("gamma  tri "), row("           ")];
    const rowOf = (r) => rows[r];
    eq(s.selText(s.selBoxLines(rowOf, { r1: 0, r2: 2, c1: 7, c2: 11 })), "one\ntwo\ntri", "sel: a box of text, without the spaces lines end in");
    eq(s.selText(s.selBoxLines(rowOf, { r1: 0, r2: 3, c1: 0, c2: 4 })), "alph\nbeta\ngamm", "sel: empty lines at the end are left out");
    eq(s.selText(s.selBoxLines(rowOf, { r1: 1, r2: 3, c1: 5, c2: 7 })), "", "sel: a box of spaces has no text");
    eq(s.selText(s.selStreamLines(rowOf, 11, { row: 0, col: 7 }, { row: 2, col: 5 })), "one\nbeta   two\ngamma", "sel: from a place to a place, as text flows");
    eq(s.selText(s.selStreamLines(rowOf, 11, { row: 1, col: 0 }, { row: 1, col: 4 })), "beta", "sel: within one row");
    // HTML: a <pre> with a span for every run of one look; markup is text; the 16 colours are the theme's.
    const look = { fg: "#d8dee9", bg: "#0c0f14", font: 'ui-monospace, "Cascadia Mono", monospace', color: (v, bold) => (v === null || v === undefined ? null : typeof v === "number" ? "P" + (bold && v < 8 ? v + 8 : v) : v) };
    const coloured = [cell("o", { fg: 2 }), cell("k", { fg: 2 }), cell(" "), cell("<", { fg: "#ff0000", bold: true }), cell("b", { fg: "#ff0000", bold: true }), cell(">", { fg: "#ff0000", bold: true }), cell("&", { bg: 4, italic: true, underline: true, strike: true }), cell("r", { fg: 1, bg: 7, reverse: true }), cell("d", { dim: true }), cell("h", { conceal: true, fg: 3 }), cell(" ", { bg: 1 }), cell(" ")];
    const pre = '<pre style="font-family:ui-monospace, &quot;Cascadia Mono&quot;, monospace;white-space:pre;background-color:#0c0f14;color:#d8dee9;padding:0.5em 0.6em;margin:0;">';
    eq(s.selHtml([coloured], look), pre
      + '<span style="color:P2;">ok</span> <span style="color:#ff0000;font-weight:bold;">&lt;b&gt;</span>'
      + '<span style="background-color:P4;font-style:italic;text-decoration:underline line-through;">&amp;</span>'
      + '<span style="color:P7;background-color:P1;">r</span><span style="opacity:0.6;">d</span>h</pre>', "sel: HTML of one line");
    eq(s.selHtml([row("a b"), row("   "), row("c  "), row("  ")], look), pre + "a b\n\nc</pre>", "sel: HTML of lines (spaces at the ends and empty lines at the end are left out)");
    eq(s.selHtml([[cell("x", { reverse: true })]], look), pre + '<span style="color:#0c0f14;background-color:#d8dee9;">x</span></pre>', "sel: reverse of the plain look");
    eq(s.selHtml([], look), pre + "</pre>", "sel: HTML of nothing");
    eq([s.selOnFrom("on"), s.selOnFrom("off"), s.selOnFrom(null), s.selOnFrom("yes")].join(","), "true,false,false,false", "sel: the switches are off unless stored on");
  }
  // Typing into several tabs at once (BT-009 FR-39).
  {
    const c = new Function(html.slice(hBegin, hEnd) + "\nreturn { castTargets, castSaid, castMarked, castShown, CAST_SET_MAX };")();
    {
      // (PR #231, review.) No more tabs are marked than the server passes input to
      // (itself and 32 others): a mark past that is refused, and the set stays as it was.
      eq(c.CAST_SET_MAX, 33, "cast: the most tabs of a set");
      const many = Array.from({ length: 33 }, (_, i) => "t" + i);
      const full = c.castMarked(new Set(), many, true);
      eq([full.set.size, full.refused].join(), "33,false", "cast: 33 tabs can be marked");
      const over = c.castMarked(full.set, ["x"], true);
      eq([over.set.size, over.set.has("x"), over.refused].join(), "33,false,true", "cast: the 34th is refused, the set is as it was");
      eq(c.castMarked(full.set, ["t0", "t1"], true).refused, false, "cast: marking what is marked is no more tabs");
      const group = c.castMarked(new Set(many.slice(0, 30)), ["a", "b", "c", "d"], true);
      eq([group.set.size, group.refused].join(), "30,true", "cast: a group that would not all fit is not marked in part");
      const less = c.castMarked(full.set, ["t0"], false);
      eq([less.set.size, less.set.has("t0"), less.refused].join(), "32,false,false", "cast: a mark is taken away at any time");
      // A server that passes no input on shows no tab as typed into together.
      const s = { id: "a", alive: true };
      eq([c.castShown(new Set(["a"]), s, true), c.castShown(new Set(["a"]), s, false), c.castShown(new Set(["b"]), s, true), c.castShown(new Set(["a"]), { id: "a", alive: false }, true)].join(),
         "true,false,false,false", "cast: a tab shows the mark only where the server takes such input, it is marked, and its shell lives");
    }
    const list = [{ id: "a", name: "shell-1", alive: true }, { id: "b", name: "shell-2", user_name: "build", alive: true }, { id: "c", name: "shell-3", alive: false }, { id: "d", name: "shell-4", alive: true }];
    const set = (...ids) => new Set(ids);
    eq(c.castTargets(set("a", "b", "d"), list, "a").join(","), "b,d", "cast: the others of the set, in the order of the tabs");
    eq(c.castTargets(set("a", "b", "c"), list, "a").join(","), "b", "cast: not one whose shell has ended");
    eq(c.castTargets(set("b", "d"), list, "a").join(","), "", "cast: the shown tab is not of the set: it alone");
    eq(c.castTargets(set("a", "gone"), list, "a").join(","), "", "cast: one that is not there is none");
    eq(c.castTargets(set(), list, "a").join(",") + "|" + c.castTargets(set("a", "b"), list, null).join(","), "|", "cast: no set, no tab");
    eq(JSON.stringify(c.castSaid(set("a", "b", "d"), list, "a")), JSON.stringify({ show: true, on: true, text: "Typing into 3 tabs: shell-1, build · shell-2, shell-4" }), "cast: said while it is on");
    eq(JSON.stringify(c.castSaid(set("b", "d"), list, "a")), JSON.stringify({ show: true, on: false, text: "Typing into this tab only (2 other tabs are typed into together)" }), "cast: said in a tab outside the set");
    eq(JSON.stringify(c.castSaid(set("a"), list, "a")), JSON.stringify({ show: true, on: false, text: "Typing into this tab only (no other tab is marked yet)" }), "cast: one tab alone");
    eq(JSON.stringify(c.castSaid(set("b"), list, "a")), JSON.stringify({ show: true, on: false, text: "Typing into this tab only (1 other tab is marked)" }), "cast: one other tab alone");
    eq(JSON.stringify(c.castSaid(set("a", "c"), list, "a")), JSON.stringify({ show: true, on: false, text: "Typing into this tab only (no other tab is marked yet)" }), "cast: the other has ended");
    eq(JSON.stringify(c.castSaid(set(), list, "a")), JSON.stringify({ show: false, on: false, text: "" }), "cast: nothing said without a set");
    const many = Array.from({ length: 9 }, (_, i) => ({ id: "s" + i, name: "shell-" + (i + 1), alive: true }));
    eq(c.castSaid(new Set(many.map((s) => s.id)), many, "s0").text, "Typing into 9 tabs: shell-1, shell-2, shell-3, shell-4, shell-5, shell-6 and 3 more", "cast: a long list is cut");
  }
  // Before a tab in which a program runs is closed (BT-009 FR-38).
  const closeAsk = new Function(html.slice(hBegin, hEnd) + "\nreturn closeAsk;")();
  eq(JSON.stringify(closeAsk("build · shell-3", true)), JSON.stringify({ title: "A program is running in build · shell-3", note: "Closing the tab ends it. What it has printed is kept under Past sessions." }), "close: what is asked");
  eq(JSON.stringify(closeAsk("", false)), JSON.stringify({ title: "A program is running in this tab", note: "Closing the tab ends it." }), "close: a server that keeps nothing");
  eq(h.uploadSaid(1, [], "/srv/app"), "Uploaded 1 file to /srv/app.", "upload: one file");
  eq(h.uploadSaid(1, [{ name: "photos", why: "folder" }, { name: "huge.bin", why: "too-big" }], "/w"), "Uploaded 1 file to /w. Not uploaded: photos (a folder), huge.bin (larger than 1 GiB).", "upload: what did not go, and why");
  eq(h.uploadSaid(0, [{ name: "a", why: "exists" }, { name: "b", why: "name" }, { name: "c", why: "cancelled" }, { name: "d", why: "directory" }, { name: "e", why: "no-directory" }, { name: "f", why: "failed" }, { name: "g", why: "whatever" }], "/w"),
     "Nothing was uploaded: a (already there), b (its name cannot be used here), c (cancelled), d (a folder of that name is there), e (the directory is gone), and 2 more.", "upload: nothing went; the reasons, five at the most");
  eq(h.uploadSaid(0, [], "/w"), "Nothing was uploaded.", "upload: nothing to send");
  // (PR #228, review.) The tab went to another directory between the question and the upload.
  eq(h.uploadSaid(1, [{ name: "b.txt", why: "moved" }], "/w"), "Uploaded 1 file to /w. Not uploaded: b.txt (the tab is in another directory now: drop it again).", "upload: the directory changed meanwhile");
  eq(h.uploadProgress(2, 5, "a.bin", 0.337), "Uploading 2 of 5: a.bin (33%)", "upload: how far it is");
  eq(h.uploadProgress(1, 1, "a.bin", 1), "Uploading a.bin (100%)", "upload: one file");
}

// --- Patterns in the search (Issue #193; BT-009 FR-12, 版 38) ---
// The search's own matcher: it never goes back over the text, so the time a
// pattern takes grows with the length of the line and no faster — whatever
// the pattern is. (The browser's RegExp can take for ever, and cannot be stopped.)
{
  const re = new Function(src + "\nreturn { tcReCompile: typeof tcReCompile === 'undefined' ? null : tcReCompile, tcReExec: typeof tcReExec === 'undefined' ? null : tcReExec, tcReEach: typeof tcReEach === 'undefined' ? null : tcReEach };")();
  if (!re.tcReCompile || !re.tcReExec) { failures++; console.log("FAIL: the pattern matcher is not there"); } else {
    // Every match of the pattern in the text, as the search takes them: one after the other, none empty.
    const all = (pattern, text, exact) => {
      const prog = re.tcReCompile(pattern, !!exact), out = [];
      let at = 0;
      while (at <= text.length) {
        const m = re.tcReExec(prog, text, at);
        if (!m) break;
        if (m[1] === m[0]) { at = m[0] + 1; continue; }
        out.push(text.slice(m[0], m[1]));
        at = m[1];
      }
      return out.join("|");
    };
    const why = (pattern) => { try { re.tcReCompile(pattern, false); return "ok"; } catch (e) { return e.message; } };
    eq(all("abc", "xabcabcx"), "abc|abc", "re: letters");
    eq(all("a.c", "abc a-c ac a\u3042c"), "abc|a-c|a\u3042c", "re: . is any one character");
    eq(all(".", "a\ud83d\ude00b"), "a|\ud83d\ude00|b", "re: a character outside the first plane is one character");
    eq(all("[abc]+", "xxabcaxxb"), "abca|b", "re: a class");
    eq(all("[a-c0-9_]+", "ab_19-zc"), "ab_19|c", "re: ranges in a class");
    eq(all("[^a-c ]+", "abxyz c!"), "xyz|!", "re: a class of what is not");
    eq(all("[\\]\\-a]+", "a]-b"), "a]-", "re: escapes in a class");
    eq(all("[]a]+|[^]a]", "]a b"), "]a| |b", "re: ] first in a class is itself");
    eq(all("\\d+", "ab 123 4"), "123|4", "re: \\d");
    eq(all("\\w+", "foo_1 bar-baz"), "foo_1|bar|baz", "re: \\w");
    eq(all("\\s+", "a  b\tc"), "  |\t", "re: \\s");
    eq(all("\\D+|\\S\\W", "12ab3"), "ab", "re: the classes of what is not");
    eq(all("[\\d.]+", "v1.25.3-rc"), "1.25.3", "re: a class name in a class");
    eq(all("^ab", "abab") + "/" + all("ab$", "abab") + "/" + all("^ab$", "ab") + "/" + all("^$", ""), "ab/ab/ab/", "re: the start and the end of the line");
    eq(all("\\bcat\\b", "cat concat cat's"), "cat|cat", "re: the edge of a word");
    eq(all("\\Bcat", "cat concat"), "cat", "re: not the edge of a word");
    eq(all("cat|dog|bird", "a dog, a bird"), "dog|bird", "re: either");
    eq(all("a(b|c)d", "abd acd aed"), "abd|acd", "re: a group");
    eq(all("(?:ab)+", "ababab ab"), "ababab|ab", "re: a group that is repeated");
    eq(all("(?<name>x)y", "xy"), "xy", "re: a named group");
    eq(all("ab*", "a ab abbb"), "a|ab|abbb", "re: *");
    eq(all("ab+", "a ab abbb"), "ab|abbb", "re: +");
    eq(all("colou?r", "color colour"), "color|colour", "re: ?");
    eq(all("a{3}", "aaaaaaa"), "aaa|aaa", "re: {n}");
    eq(all("a{2,}", "a aa aaaa"), "aa|aaaa", "re: {n,}");
    eq(all("a{1,2}", "aaaaa"), "aa|aa|a", "re: {n,m}");
    eq(all("x{0}y", "xy"), "y", "re: {0}");
    eq(all("a{,2}", "a{,2}") + "/" + all("a{x", "a{x"), "a{,2}/a{x", "re: a { that begins no count is itself");
    eq(all("<.+>", "<a> <b>") + "/" + all("<.+?>", "<a> <b>"), "<a> <b>/<a>|<b>", "re: as much as it can, or as little");
    eq(all("a*?b", "aab") + "/" + all("a??b", "ab") + "/" + all("a{1,3}?", "aaa"), "aab/ab/a|a|a", "re: the other repeats, as little as they can");
    eq(all("a|ab", "ab") + "/" + all("ab|a", "ab"), "a/ab", "re: of two that match, the one written first");
    eq(all("\\.\\*\\+\\?\\(\\)\\[\\]\\{\\}\\|\\^\\$\\\\\\/", "x.*+?()[]{}|^$\\/x"), ".*+?()[]{}|^$\\/", "re: every sign, escaped, is itself");
    eq(all("\\x41\\u3042\\u{1F600}\\t", "A\u3042\ud83d\ude00\t", true), "A\u3042\ud83d\ude00\t", "re: characters by their numbers");
    eq(all("a*", "baab"), "aa", "re: an empty match is none");
    eq(all("", "abc"), "", "re: an empty pattern matches nothing");
    // Letters: whatever their case, unless told otherwise. (The search folds the line; the pattern is folded here.)
    eq(all("Error: [A-Z]+", "error: abc"), "error: abc", "re: letters match whatever their case (the text is in small letters)");
    eq(all("Error", "error Error", true), "Error", "re: ... and exactly, when asked");
    eq(all("[a-z]+", "abC", true), "ab", "re: a class, exactly");
    // What is not a pattern says why.
    ok(/not closed/.test(why("(ab")) && /not closed/.test(why("[ab")), "re: ( and [ that are not closed: " + why("(ab") + " / " + why("[ab"));
    ok(/\)/.test(why("ab)")), "re: ) without (: " + why("ab)"));
    ok(/nothing to repeat/.test(why("*a")) && /nothing to repeat/.test(why("a|+")) && /nothing to repeat/.test(why("(?:)*") === "ok" ? "nothing to repeat" : why("(?:)*")), "re: a repeat of nothing: " + why("*a"));
    ok(/nothing to repeat/.test(why("a**")) && /nothing to repeat/.test(why("^*")), "re: a repeat of a repeat, of a place: " + why("a**") + " / " + why("^*"));
    ok(/end/.test(why("ab\\")), "re: \\ at the end: " + why("ab\\"));
    ok(/not supported/.test(why("(a)\\1")) && /not supported/.test(why("a(?=b)")) && /not supported/.test(why("(?<=a)b")) && /not supported/.test(why("a(?!b)")), "re: what needs going back is not supported: " + why("(a)\\1") + " / " + why("a(?=b)"));
    ok(/order/.test(why("a{3,2}")) && /order/.test(why("[z-a]")), "re: counts and ranges out of order: " + why("a{3,2}") + " / " + why("[z-a]"));
    ok(/too large/.test(why("(a{1000}){1000}")) && /too large/.test(why("a{100000}")), "re: a pattern that would be too large: " + why("(a{1000}){1000}"));
    eq(why("a{1000}") + why("(ab|cd){20,40}x") + why("\\p"), "okokok", "re: what is large enough, and a letter escaped for nothing");
    // No pattern takes long: those that stop the browser's RegExp for minutes are read in a blink.
    const timed = (pattern, text) => { const prog = re.tcReCompile(pattern, false); const t0 = Date.now(); let n = 0, at = 0; for (;;) { const m = re.tcReExec(prog, text, at); if (!m) break; n++; at = m[1] > m[0] ? m[1] : m[0] + 1; if (at > text.length) break; } return [Date.now() - t0, n]; };
    const as = "a".repeat(5000);
    for (const [pattern, text] of [["(a+)+$", as + "!"], ["(a*)*b", as], ["(a|aa)+$", as + "!"], ["(a|a)*c", as], ["a*a*a*a*a*b", as], ["(.*)*x", as], ["(a?){60}a{60}", as], ["(x+x+)+y", "x".repeat(5000)], ["^(([a-z])+.)+[A-Z]([a-z])+$", as + "!"]]) {
      const [ms, n] = timed(pattern, text);
      ok(ms < 1500, "re: " + pattern + " on " + text.length + " characters takes no time to speak of (" + ms + " ms, " + n + " matches)");
      ok(text.length >= 5000, "re: " + pattern + " is timed on a line of 5,000 characters (" + text.length + ")");
    }
    // --- PR #233, review ---
    // A number that is none is no character: it says so.
    ok(/hex/.test(why("\\xG0")) && /hex/.test(why("\\x4")) && /hex/.test(why("\\u12")) && /hex/.test(why("\\u{}")) && /hex/.test(why("\\u{110000}")) && /hex/.test(why("\\u{41")) && /hex/.test(why("[\\xZZ]")),
       "re: \\x and \\u with what is no number: " + why("\\xG0") + " / " + why("\\u{110000}"));
    eq(why("\\x41\\u0041\\u{1F600}\\u{10FFFF}"), "ok", "re: ... and with one, as before");
    // A count is a count however long its numbers are.
    ok(/too large/.test(why("a{10000000000000000000000}")) && /too large/.test(why("a{1,10000000000000000000000}")) && /too large/.test(why("a{00000000000000000000000001001}")),
       "re: a count of many digits is too large: " + why("a{10000000000000000000000}"));
    eq(why("a{0000000000000000000000000002}") + "/" + all("a{0000000000000000000000000002}", "aaa"), "ok/aa", "re: ... or the number it is");
    ok(/nothing to repeat/.test(why("{10000000000000000000000}")) && /nothing to repeat/.test(why("a|{2}")) && /too large/.test(why("a{10000000000000000000000,1}")), "re: a long count with nothing before it: " + why("{10000000000000000000000}"));
    // The name of a group is a name.
    ok(/name/.test(why("(?<>a)")) && /name/.test(why("(?<1a>a)")) && /name/.test(why("(?<a b>a)")), "re: a group's name that is none: " + why("(?<>a)"));
    eq(why("(?<n_1>a)") + "/" + all("(?<year>\\d+)-", "2026-12"), "ok/2026-", "re: ... and one that is");
    // What is repeated and is nothing is not written out a thousand million times.
    {
      const t0 = Date.now();
      eq(why("(?:(?:(?:){1000}){1000}){1000}") + "/" + all("(?:(?:(?:){1000}){1000}){1000}a", "ba") + "/" + all("(?:){1000}a", "ba") + "/" + all("(){3,}b|(?:)*c", "abc"), "ok/a/a/b|c", "re: a repeat of nothing is nothing");
      ok(/too large/.test(why("((((a{10}){10}){10}){10}){10}")), "re: what would be too large is refused before it is written out: " + why("((((a{10}){10}){10}){10}){10}"));
      ok(Date.now() - t0 < 1000, "re: ... in no time (" + (Date.now() - t0) + " ms)");
    }
    // The pattern itself has an end: its length, and how deep its groups go.
    ok(/too large/.test(why("a".repeat(5000))) && why("a".repeat(4096)) === "ok", "re: a pattern of more than 4,096 characters: " + why("a".repeat(5000)));
    ok(/too large/.test(why("(".repeat(300) + "a" + ")".repeat(300))) && why("(".repeat(100) + "a" + ")".repeat(100)) === "ok", "re: groups more than 100 deep: " + why("(".repeat(300) + "a" + ")".repeat(300)));
    // A class holds its characters as ranges that are apart: one that names a character a thousand times is no larger.
    {
      const sets = (pattern) => re.tcReCompile(pattern, true).sets.map((s) => Array.from(s.ranges).map((c) => String.fromCodePoint(c)).join("")).join("/");
      eq(sets("[" + "b".repeat(3000) + "]"), "bb", "re: a character named again and again is one range");
      eq(sets("[c-ka-fzxy0]"), "00akxz", "re: ranges that touch or lie over one another are one");
      eq(all("[c-ka-fzxy0]+", "0abk-lxyz!") + "/" + all("[^c-ka-fzxy0]+", "0abk-lxyz!"), "0abk|xyz/-l|!", "re: ... and take what they took");
      const prog = re.tcReCompile("[" + "b".repeat(3000) + "]", false), line = "a".repeat(5000), t0 = Date.now();
      for (let i = 0; i < 200; i++) re.tcReExec(prog, line, 0);
      ok(Date.now() - t0 < 1500, "re: a long class is looked up, not read through (" + (Date.now() - t0) + " ms for 200 lines of 5,000)");
    }
    // The text is searched as it is (not in small letters): what a word is, is said of the character that is there.
    eq(all("^\\w$", "\u212a") + "/" + all("^\\b.\\b$", "\u212a") + "/" + all("[\\w]", "\u212a") + "/" + all("\\W", "\u212a") + "/" + all("\\Bk", "\u212ak"), "///\u212a/\u212a", "re: the Kelvin sign is no word character, though it is a k in small letters (so there is no edge of a word in front of it: \\Bk takes it)");
    eq(all("k+", "\u212akK") + "/" + all("[j-l]+", "\u212akK") + "/" + all("k+", "\u212akK", true), "\u212akK/\u212akK/k", "re: ... and as a letter it is a k, unless asked exactly");
    eq(all("error: \\w+", "ERROR: Abc error: X") + "/" + all("\\bE\\w+", "ERROR Error e"), "ERROR: Abc|error: X/ERROR|Error", "re: letters in either case, in the text as it is");
    // The matches of a line, one after the other: the line is not read again from each of them to its end.
    if (!re.tcReEach) { failures++; console.log("FAIL: tcReEach is not there"); } else {
      const each = (pattern, text, eager) => { const prog = re.tcReCompile(pattern, false), out = []; prog.work = 0; re.tcReEach(prog, text, (a, b) => out.push(a + "-" + b), eager); return { out: out.join(" "), work: prog.work }; };
      const line = "a".repeat(5000);
      for (const pattern of ["a.*z|a", "a(?:.*z)?", "(a.*z|a)", "a[^z]*z|a|b"]) {
        const got = each(pattern, line, false);
        eq(got.out.split(" ").length, 5000, "re: " + pattern + " — every a of the line is a match");
        ok(got.work <= 30 * line.length, "re: " + pattern + " — the line is read a few times, not once for each match (" + got.work + " places for " + line.length + " characters)");
      }
      eq(each("a.*z|a", "aaz aa", false).out, "0-3 4-5 5-6", "re: ... and where the longer way is there, it is taken");
      // What can still come to a match is known beforehand or learnt on the way: the matches are the same.
      let seed = 12345;
      const rnd = (n) => { seed = (seed * 1103515245 + 12345) & 0x7fffffff; return seed % n; };
      const pieces = ["a", "b", "ab", ".", "a*", "b+", "a?", "(a|b)", "(ab)*", "[ab]", "[^a]", "a.*b", "^", "$", "\\b", "(a*)*", "b{2,3}", "a+?", "(?:)", "\\w", "\\Wa"];
      let differ = "";
      for (let n = 0; n < 4000 && !differ; n++) {
        let pattern = "";
        for (let k = 1 + rnd(4); k > 0; k--) pattern += pieces[rnd(pieces.length)] + (rnd(5) === 0 ? "|" : "");
        let text = "";
        for (let k = rnd(14); k > 0; k--) text += "ab  c\ud83d\ude00"[rnd(7)];
        let lazy, eager;
        try { lazy = each(pattern, text, false).out; eager = each(pattern, text, true).out; } catch (e) { continue; }
        if (lazy !== eager) differ = pattern + " on " + JSON.stringify(text) + ": " + lazy + " / " + eager;
      }
      eq(differ, "", "re: the matches are the same whether or not it is known beforehand what can still match");
      // (The number of the places read does not run out, however long the page is open.)
      const prog = re.tcReCompile("(a*)*b|(?:a|)+c", false);
      prog.gen = 2147483640;
      const out = [];
      re.tcReEach(prog, "aaab aac", (a, b) => out.push(a + "-" + b));
      eq(out.join(" "), "0-4 5-8", "re: after a very long time of searching, as on the first day");
    }
  }
  // The search with a pattern: the same matches, cells and lines as with a text.
  if (TermFind) {
    const found = (t, needle, exact) => { const f = new TermFind(); f.set(needle, !!exact, true); f.update(t); return f; };
    const list = (f) => { const out = []; for (let i = 0; i < f.count; i++) { const m = f.at(i); out.push(m.line + ":" + m.x); } return out.join(" "); };
    const marks = (f, t, from, n) => f.marks(t, from, n, null).map((m) => m.line + ":" + m.x0 + "-" + m.x1).join(" ");
    const t = new TermCore(40, 6);
    t.feed("error: E42 at line 7\r\nwarn:  W7\r\n\u65e5\u672c\u8a9e 12 ab\r\nERROR: e9\r\n");
    const f = found(t, "[ew]\\d+");
    eq(list(f), "0:7 1:7 3:7", "find re: every match, by line and cell (letters whatever their case)");
    eq(marks(f, t, 0, 6), "0:7-10 1:7-9 3:7-9", "find re: the cells of each match");
    eq(list(found(t, "[ew]\\d+", true)), "3:7", "find re: exactly, when asked");
    eq(marks(found(t, "\\d+ a"), t, 0, 6), "0:8-12 2:7-11", "find re: cells after wide characters");
    eq(marks(found(t, "\u672c."), t, 0, 6), "2:2-6", "find re: wide characters are one character each");
    eq(list(found(t, "^\\w+:")), "0:0 1:0 3:0", "find re: the start of a line");
    eq(list(found(t, "\\d$")), "0:19 1:8 3:8", "find re: the end of a line (not the blanks after it)");
    eq(found(t, "x*").count + found(t, "").count, 0, "find re: an empty match is none");
    const bad = found(t, "(ab");
    eq([bad.count, /not closed/.test(bad.error || ""), found(t, "ab").error || "", (() => { const g = new TermFind(); g.set("(ab", false, false); g.update(t); return g.error || ""; })()].join("|"), "0|true||", "find re: what is no pattern finds nothing and says why; a text is never a pattern");
    // The same text as a text and as a pattern are two searches.
    const g = new TermFind(); g.set("e.", false, false); g.update(t);
    eq(g.count, 0, "find re: off, the signs are themselves");
    eq(g.set("e.", false, true), true, "find re: turning it on is another search");
    g.update(t);
    eq(g.count > 0, true, "find re: ... with other matches");
    // A line that was wrapped is one line.
    const w = new TermCore(10, 4);
    w.feed("abcdefghijKLMNOP\r\nxyz\r\n");
    eq(list(found(w, "h.jk.m")), "0:7", "find re: a match across a wrap");
    eq(marks(found(w, "h.jk.m"), w, 0, 4), "0:7-10 1:0-3", "find re: ... is marked on both rows");
    eq(found(w, "p$").count + found(w, "^k").count * 10, 1, "find re: the line's end is its last row's; a row that goes on begins no line");
    // 50 000 lines.
    const big = new TermCore(80, 24, { scrollbackLimit: 60000 });
    let chunk = "";
    for (let i = 0; i < 50000; i++) chunk += "line " + i + " some text that is searched: value=" + (i * 7 % 1000) + " status " + (i % 17 === 0 ? "ERROR" : "ok") + "\r\n";
    big.feed(chunk);
    const t0 = Date.now();
    const many = found(big, "value=\\d+ status (error|warn)");
    const took = Date.now() - t0;
    eq(many.count, Math.ceil(50000 / 17), "find re: 50 000 lines, every match");
    ok(took < 3000, "find re: 50 000 lines are searched in " + took + " ms");
    console.log("  (a pattern over 50 000 lines: " + took + " ms)");
  }
}

// --- Fingers (Issue #194; BT-009 FR-41, FR-19, FR-20) ---
{
  const html = require("fs").readFileSync(require("path").join(__dirname, "..", "src", "ui.html"), "utf8");
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */"), hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  let t = null;
  try { t = new Function(html.slice(hBegin, hEnd) + "\nreturn { touchScrolls, touchSpeed, touchGlide, touchTabPress };")(); } catch (e) { failures++; console.log("FAIL: the helpers for fingers are not there: " + e.message); }
  if (t) {
    // A finger scrolls once it has gone 8 px up or down, and more so than sideways.
    eq([t.touchScrolls(0, 7), t.touchScrolls(0, 8), t.touchScrolls(0, -8), t.touchScrolls(3, -12), t.touchScrolls(12, 9), t.touchScrolls(-9, 9), t.touchScrolls(30, 0)].join(","), "false,true,true,true,false,false,false", "touch: up or down by 8 px is a scroll; sideways is none");
    // The speed the finger left with: over its last 100 ms; none if it rested first.
    const at = (pairs) => pairs.map(([t0, y]) => ({ t: t0, y }));
    eq(t.touchSpeed(at([[0, 0], [50, 50], [100, 100]]), 105), 1, "touch: the speed over the last 100 ms (px / ms)");
    eq(t.touchSpeed(at([[0, 0], [400, 10], [450, -40], [500, -90]]), 500), -1, "touch: ... of the end of the move alone");
    eq(t.touchSpeed(at([[0, 0], [50, 50], [100, 100]]), 300), 0, "touch: a finger that rested before it left has none");
    eq(t.touchSpeed(at([[0, 0]]), 0) + t.touchSpeed([], 0) + t.touchSpeed(at([[0, 0], [100, 5]]), 100), 0, "touch: one place, no place, hardly a move: none");
    eq(t.touchSpeed(at([[0, 0], [10, 500]]), 10), 6, "touch: the speed has a most");
    // The glide: slower and slower, and over.
    let v = 2, px = 0, ms = 0;
    for (let i = 0; i < 1000 && v !== 0; i++) { const g = t.touchGlide(v, 16); ok(Math.abs(g.v) < Math.abs(v), "touch: the glide slows (" + i + ")"); px += g.px; v = g.v; ms += 16; if (i > 3) break; }
    for (let i = 0; i < 1000 && v !== 0; i++) { const g = t.touchGlide(v, 16); px += g.px; v = g.v; ms += 16; }
    ok(v === 0 && ms > 500 && ms < 2500 && px > 400 && px < 700, "touch: a glide from 2 px/ms goes on for " + ms + " ms and " + Math.round(px) + " px");
    eq(t.touchGlide(-1, 16).px < 0, true, "touch: the glide goes the way the finger went");
    eq(JSON.stringify(t.touchGlide(0.04, 16).v) + JSON.stringify(t.touchGlide(0, 16)), '0{"px":0,"v":0}', "touch: too slow is over");
    // A finger on a tab: (how far it went, how long it is down, was it lifted) → what it is.
    eq([t.touchTabPress(0, 100, false), t.touchTabPress(9, 499, false), t.touchTabPress(11, 100, false), t.touchTabPress(11, 600, false), t.touchTabPress(3, 500, false), t.touchTabPress(3, 900, true), t.touchTabPress(6, 900, true)].join(","),
      "wait,wait,scroll,scroll,lift,hold,drag", "touch: a finger on a tab waits, scrolls the row, lifts the tab after 0.5 s, drags it after 6 px");
  }
}

// --- New output, for screen readers (Issue #195; BT-009 FR-42) ---
{
  const html = require("fs").readFileSync(require("path").join(__dirname, "..", "src", "ui.html"), "utf8");
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */"), hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  let s = null;
  try { s = new Function(html.slice(hBegin, hEnd) + "\nreturn { sayNext, sayJoin, sayOnFrom };")(); } catch (e) { failures++; console.log("FAIL: the helpers for reading output out are not there: " + e.message); }
  if (s) {
    const said = (lines, prev, typed, known) => s.sayNext(lines, prev, typed, known).join("|");
    // What was not said yet: the rest of the line that was the last, and the lines after it.
    eq(said(["$ make", "cc a.c", "cc b.c", "$ "], "$ make", false, true), "cc a.c|cc b.c|$", "say: the lines after the one that was said");
    eq(said(["Downloading... done", "ok"], "Downloading...", false, true), "done|ok", "say: what was added to the line that was said");
    eq(said(["50%"], "10%", false, true), "50%", "say: a line that was written over is said again");
    eq(said(["same"], "same", false, true), "", "say: nothing new, nothing said");
    eq(said(["a", "", "   ", "b"], "", false, false), "a|b", "say: empty lines are not said");
    eq(said(["one  ", "two"], "", false, false), "one|two", "say: without the blanks at a line's end");
    // What is typed is heard as it is typed: the line typed on is not said.
    eq(said(["$ ls"], "$ ", true, true), "", "say: the echo of what is typed is not said");
    eq(said(["$ ls", "a.txt", "$ "], "$ ", true, true), "a.txt|$", "say: ... the output of the command is");
    // The line that was said is not there any more (the screen was cleared): what there is.
    eq(said(["$ "], "old", false, false), "$", "say: after a clear, the lines of the screen");
    eq(said(["typed here"], "", true, false), "typed here", "say: ... which were not typed on");
    // Much output: how much, and its last lines.
    const many = []; for (let i = 1; i <= 100; i++) many.push("line " + i);
    eq(said(["$ x"].concat(many), "$ x", false, true), "100 lines of output. The last ones:|line 96|line 97|line 98|line 99|line 100", "say: of much output, the number of its lines and the last five");
    eq(s.sayNext(["p"].concat(many.slice(0, 20)), "p", false, true).length + "/" + s.sayNext(["p"].concat(many.slice(0, 21)), "p", false, true).length, "20/6", "say: twenty lines are said, twenty-one are much");
    eq(said([], "", false, true) + said(null, "", false, false), "", "say: no lines");
    // The rows of a screen as lines: a wrapped line is one.
    const t = new TermCore(10, 6);
    t.feed("abcdefghijKLMNOP\r\nxyz\r\n\r\nlast");
    const rows = t.scrollback.concat(t.grid.slice(0, t.cy + 1));
    const j = s.sayJoin(rows, 10);
    eq(j.lines.join("|") + "/" + j.last, "abcdefghijKLMNOP|xyz||last/4", "say: rows to lines (a wrapped line is one), and the row the last line begins at");
    const w = new TermCore(10, 6);
    w.feed("0123456789abc");
    const jw = s.sayJoin(w.grid.slice(0, w.cy + 1), 10);
    eq(jw.lines.join("|") + "/" + jw.last, "0123456789abc/0", "say: the last line begins at its first row");
    eq(JSON.stringify(s.sayJoin([], 10)), '{"lines":[],"last":-1}', "say: no rows");
    // On, unless turned off.
    eq([s.sayOnFrom(null), s.sayOnFrom("on"), s.sayOnFrom("off"), s.sayOnFrom("")].join(","), "true,true,false,true", "say: on unless stored off");
  }
}

// --- The keys of the page, and changing them (Issue #196; BT-009 FR-43) ---
{
  const html = require("fs").readFileSync(require("path").join(__dirname, "..", "src", "ui.html"), "utf8");
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */"), hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  let k = null;
  // (Without a navigator: Node has one of its own, whose platform is a
  // Mac's on a Mac — and the keys would be named as there. On a Mac's and
  // on another keyboard, each is asked for by name below.)
  const helpersFor = (navigator) => new Function("navigator", html.slice(hBegin, hEnd) + "\nreturn { KEY_ACTIONS, keyCombos, keyComboWhyNot, keyActionOf, keysFrom, keysStored, keySet, keyShown, keyShownOn, keyAltName, menuKeyOf, keysOf, tabKeyAction };")(navigator);
  try { k = helpersFor(undefined); } catch (e) { failures++; console.log("FAIL: the helpers for the keys are not there: " + e.message); }
  if (k) {
    const ev = (key, code, mods) => Object.assign({ key, code, altKey: false, shiftKey: false, ctrlKey: false, metaKey: false }, mods);
    const A = { altKey: true, shiftKey: true }, C = { ctrlKey: true, shiftKey: true };
    // A key event as combinations: by the key's place (a letter, a digit) and by what it types.
    eq(k.keyCombos(ev("T", "KeyT", A)).join("|"), "Alt+Shift+T", "keys: a letter with modifiers");
    eq(k.keyCombos(ev("\u00fe", "KeyT", A)).join("|"), "Alt+Shift+T|Alt+Shift+\u00de", "keys: on another layout, the place of the key and what it types");
    eq(k.keyCombos(ev("ArrowLeft", "ArrowLeft", A)).join("|") + "/" + k.keyCombos(ev("PageUp", "PageUp", { shiftKey: true })).join("|"), "Alt+Shift+ArrowLeft/Shift+PageUp", "keys: named keys");
    eq(k.keyCombos(ev("f", "KeyF", { ctrlKey: true, shiftKey: true, metaKey: false })).join("|") + "/" + k.keyCombos(ev("F", "KeyF", { metaKey: true, shiftKey: true })).join("|"), "Ctrl+Shift+F/Shift+Meta+F", "keys: the modifiers in one order");
    eq(k.keyCombos(ev(" ", "Space", { ctrlKey: true })).join("|") + "/" + k.keyCombos(ev("5", "Digit5", { altKey: true })).join("|") + "/" + k.keyCombos(ev("F5", "F5", {})).join("|"), "Ctrl+Space/Alt+5/F5", "keys: the space bar, a digit, a function key");
    eq(k.keyCombos(ev("Shift", "ShiftLeft", { shiftKey: true })).length + k.keyCombos(ev("Control", "ControlLeft", { ctrlKey: true })).length + k.keyCombos(ev("Dead", "KeyA", {})).length + k.keyCombos(ev("Process", "KeyA", {})).length, 0, "keys: a modifier alone, a dead key, a key of the input method: none");
    // The keys as they come: what each does.
    const d = k.keysFrom(null);
    const act = (e, keys) => k.keyActionOf(e, keys || d);
    eq([act(ev("T", "KeyT", A)), act(ev("ArrowLeft", "ArrowLeft", A)), act(ev("ArrowRight", "ArrowRight", A)), act(ev("f", "KeyF", A)), act(ev("P", "KeyP", A))].join(","), "new,prev,next,find,pane", "keys: the keys for the tabs");
    eq([act(ev("F", "KeyF", C)), act(ev("f", "KeyF", { metaKey: true, shiftKey: true })), act(ev("PageUp", "PageUp", { shiftKey: true })), act(ev("PageDown", "PageDown", { shiftKey: true })), act(ev("ArrowUp", "ArrowUp", C)), act(ev("ArrowDown", "ArrowDown", C)), act(ev("C", "KeyC", C)), act(ev("V", "KeyV", C)), act(ev("v", "KeyV", { metaKey: true, shiftKey: true }))].join(","),
      "search,search,pageup,pagedown,promptup,promptdown,copy,paste,paste", "keys: the search, the view, the prompts, copy and paste");
    eq([act(ev("t", "KeyT", { altKey: true })), act(ev("T", "KeyT", { altKey: true, shiftKey: true, ctrlKey: true })), act(ev("f", "KeyF", { ctrlKey: true })), act(ev("PageUp", "PageUp", {})), act(ev("a", "KeyA", {}))].join(","), ",,,,", "keys: other keys do nothing of the page's");
    eq(k.KEY_ACTIONS.map((a) => a.id).join(","), "new,prev,next,prevgroup,nextgroup,sidebar,find,pane,search,pageup,pagedown,promptup,promptdown,copy,paste", "keys: the actions, in the order they are listed");
    // tabKeyAction is what it was (the keys for the tabs alone), and follows a change.
    eq([k.tabKeyAction(ev("T", "KeyT", A)), k.tabKeyAction(ev("F", "KeyF", C)), k.tabKeyAction(ev("PageUp", "PageUp", { shiftKey: true }))].join(","), "new,,", "keys: tabKeyAction answers for the tabs' keys only");
    // What may be a key of the page.
    const why = (combo) => k.keyComboWhyNot(combo);
    eq([why("Ctrl+Alt+N"), why("Alt+Shift+T"), why("F5"), why("Shift+F5"), why("Shift+PageUp"), why("Ctrl+Space"), why("Meta+K"), why("Alt+ArrowUp"), why("Ctrl+Shift+C")].join("|"), "||||||||", "keys: with Ctrl, Alt or Meta, a function key, Shift and a key that moves: may be one");
    ok(/typing/.test(why("A")) && /typing/.test(why("Shift+A")) && /typing/.test(why("5")) && /typing/.test(why("Space")) && /typing/.test(why("Shift+;")), "keys: what types a character may not: " + why("A"));
    ok(/program/.test(why("Enter")) && /program/.test(why("Tab")) && /program/.test(why("ArrowUp")) && /program/.test(why("PageUp")) && /program/.test(why("Shift+Enter")) && /program/.test(why("Shift+Tab")), "keys: a key the program needs as it is may not: " + why("Enter"));
    ok(/copy|paste/i.test(why("Ctrl+C")) && /copy|paste/i.test(why("Ctrl+V")) && /copy|paste/i.test(why("Meta+C")) && /copy|paste/i.test(why("Meta+V")), "keys: Ctrl+C and Ctrl+V are kept: " + why("Ctrl+C"));
    ok(why("") !== "" && why("Ctrl+") !== "" && why("Ctrl+Shift") !== "", "keys: no key is none");
    // Changing one.
    let r = k.keySet(d, "new", "Ctrl+Alt+N");
    eq([r.ok, act(ev("n", "KeyN", { ctrlKey: true, altKey: true }), r.keys), act(ev("T", "KeyT", A), r.keys), JSON.stringify(k.keysStored(r.keys))].join("|"), 'true|new||{"new":"Ctrl+Alt+N"}', "keys: a changed key does it, the old one no more; only what was changed is stored");
    eq(k.keysOf(d, "search").join(",") + "/" + k.keysOf(r.keys, "new").join(","), "Ctrl+Shift+F,Shift+Meta+F/Ctrl+Alt+N", "keys: the keys of an action");
    const taken = k.keySet(r.keys, "find", "Ctrl+Alt+N");
    ok(!taken.ok && /New tab/.test(taken.why) && taken.keys === r.keys, "keys: a key another action has is refused, and says which: " + taken.why);
    const same = k.keySet(r.keys, "new", "Ctrl+Alt+N");
    ok(same.ok, "keys: its own key again is no clash");
    const also = k.keySet(d, "find", "Shift+Meta+F");
    ok(!also.ok && /Search/.test(also.why), "keys: ... nor is one of several keys of another free: " + also.why);
    const bad = k.keySet(d, "new", "A");
    ok(!bad.ok && /typing/.test(bad.why), "keys: what may not be one is refused: " + bad.why);
    const none = k.keySet(d, "new", "");
    eq([none.ok, act(ev("T", "KeyT", A), none.keys), JSON.stringify(k.keysStored(none.keys)), k.keysOf(none.keys, "new").length].join("|"), 'true||{"new":""}|0', "keys: an action may have no key");
    const free = k.keySet(none.keys, "find", "Alt+Shift+T");
    ok(free.ok && act(ev("T", "KeyT", A), free.keys) === "find", "keys: the key that was given up is free");
    const back = k.keySet(r.keys, "new", null);
    eq([back.ok, JSON.stringify(k.keysStored(back.keys)), act(ev("T", "KeyT", A), back.keys)].join("|"), "true|{}|new", "keys: back to what it was");
    const clash = k.keySet(free.keys, "new", null);
    ok(!clash.ok && /Find a tab/.test(clash.why), "keys: ... unless another action has that key meanwhile: " + clash.why);
    // What is stored is read with care.
    eq(JSON.stringify(k.keysStored(k.keysFrom('{"new":"Ctrl+Alt+N","find":"","nonsense":"Ctrl+Q","prev":"A","next":5,"pane":"Ctrl+Alt+N"}'))), '{"new":"Ctrl+Alt+N","find":""}', "keys: what is stored: known actions, keys that may be ones, no key twice");
    // (PR #236, review.) What is stored is read as a whole: two actions that took each other's keys keep them.
    eq(JSON.stringify(k.keysStored(k.keysFrom('{"new":"Alt+Shift+ArrowLeft","prev":"Alt+Shift+T"}'))), '{"new":"Alt+Shift+ArrowLeft","prev":"Alt+Shift+T"}', "keys: two keys that were exchanged are kept");
    eq(JSON.stringify(k.keysStored(k.keysFrom('{"prev":"Alt+Shift+T","new":"Alt+Shift+ArrowLeft"}'))), '{"prev":"Alt+Shift+T","new":"Alt+Shift+ArrowLeft"}', "keys: ... in whatever order they are stored");
    eq(JSON.stringify(k.keysStored(k.keysFrom('{"new":"Alt+Shift+ArrowLeft"}'))), "{}", "keys: a key that another action has (and keeps) is left out");
    eq(JSON.stringify(k.keysStored(k.keysFrom('{"prev":"","new":"Alt+Shift+ArrowLeft"}'))), '{"prev":"","new":"Alt+Shift+ArrowLeft"}', "keys: ... but not one the other action gave up");
    eq(JSON.stringify(k.keysStored(k.keysFrom('{"new":"Ctrl+Alt+N","pane":"Ctrl+Alt+N","find":"Ctrl+Alt+N"}'))), '{"new":"Ctrl+Alt+N"}', "keys: of those that want one key, the first has it");
    eq(JSON.stringify(k.keysStored(k.keysFrom("not json"))) + JSON.stringify(k.keysStored(k.keysFrom("[1]"))) + JSON.stringify(k.keysStored(k.keysFrom(""))), "{}{}{}", "keys: what is no such thing is nothing");
    // As it is shown.
    eq([k.keyShown("Alt+Shift+ArrowLeft"), k.keyShown("Shift+PageUp"), k.keyShown("Ctrl+Shift+F"), k.keyShown("Shift+Meta+F"), k.keyShown("Ctrl+Space"), k.keyShown("")].join("|"), "Alt+Shift+\u2190|Shift+PageUp|Ctrl+Shift+F|Shift+Cmd+F|Ctrl+Space|None", "keys: as they are shown");
    // The names of the keys are those of the keyboard (Issue #246): on a Mac's, Alt is Option. Nothing else differs.
    eq(["Alt+Shift+T", "Alt+Shift+ArrowLeft", "Ctrl+Alt+N", "Alt+F5", "Ctrl+Shift+F", "Shift+Meta+F", "Shift+PageUp", ""].map((c) => k.keyShownOn(c, true)).join("|"), "Option+Shift+T|Option+Shift+\u2190|Ctrl+Option+N|Option+F5|Ctrl+Shift+F|Shift+Cmd+F|Shift+PageUp|None", "keys: as they are shown on a Mac");
    eq(["Alt+Shift+T", "Alt+Shift+ArrowLeft", "Ctrl+Alt+N", "Shift+Meta+F", ""].map((c) => k.keyShownOn(c, false)).join("|"), "Alt+Shift+T|Alt+Shift+\u2190|Ctrl+Alt+N|Shift+Cmd+F|None", "keys: …and anywhere else, as they were");
    eq(k.KEY_ACTIONS.flatMap((a) => a.keys).filter((c) => /Alt/.test(k.keyShownOn(c, true))).join(","), "", "keys: no key of the page is shown with \"Alt\" on a Mac");
    eq(k.KEY_ACTIONS.flatMap((a) => a.keys).map((c) => k.keyShown(c)).join("|"), k.KEY_ACTIONS.flatMap((a) => a.keys).map((c) => k.keyShownOn(c, false)).join("|"), "keys: without a navigator, the keyboard is not a Mac's");
    eq([k.keyAltName(true), k.keyAltName(false), k.keyAltName()].join(","), "Option,Alt,Alt", "keys: the name of the Alt key");
    // The key for the menu of a tab, on a Mac (Issue #353).
    const press = (key, ...mods) => ({ key, ctrlKey: mods.includes("ctrl"), altKey: mods.includes("alt"), shiftKey: mods.includes("shift"), metaKey: mods.includes("meta") });
    eq([press("Enter", "ctrl"), press("Enter"), press("Enter", "ctrl", "shift"), press("Enter", "ctrl", "alt"), press("Enter", "ctrl", "meta"), press("Enter", "meta"), press(" ", "ctrl"), press("F10", "shift")].map((e) => k.menuKeyOf(e, true)).join(","), "true,false,false,false,false,false,false,false", "keys: Ctrl+Return, and it alone, opens the menu of a tab on a Mac");
    eq([k.menuKeyOf(press("Enter", "ctrl"), false), k.menuKeyOf(press("Enter", "ctrl")), helpersFor({ platform: "MacIntel" }).menuKeyOf(press("Enter", "ctrl"))].join(","), "false,false,true", "keys: …and nowhere else");
    // The keyboard is told by navigator.platform.
    const on = (platform) => { const h = helpersFor({ platform }); return [h.keyShown("Alt+Shift+T"), h.keyAltName(), /Ctrl, (\w+) or Cmd/.exec(h.keyComboWhyNot("A"))[1]].join(","); };
    eq(["MacIntel", "iPad", "iPhone", "Win32", "Linux x86_64", "", undefined].map(on).join("|"), "Option+Shift+T,Option,Option|Option+Shift+T,Option,Option|Option+Shift+T,Option,Option|Alt+Shift+T,Alt,Alt|Alt+Shift+T,Alt,Alt|Alt+Shift+T,Alt,Alt|Alt+Shift+T,Alt,Alt", "keys: a Mac's keyboard by navigator.platform, any other otherwise");
    ok(/Ctrl, Option or Cmd/.test(k.keyComboWhyNot("A", true)) && /Ctrl, Option or Cmd/.test(k.keyComboWhyNot("Enter", true)) && !/Alt/.test(k.keyComboWhyNot("A", true) + k.keyComboWhyNot("Enter", true)), "keys: why a key may not be one, in a Mac's words");
    ok(/Ctrl, Alt or Cmd/.test(k.keyComboWhyNot("A", false)) && /Ctrl, Alt or Cmd/.test(k.keyComboWhyNot("Enter")), "keys: …and in the words it had");
    // What is written and kept is the same everywhere: a key set on a Mac is "Alt+…".
    eq(k.keyCombos({ key: "\u02c7", code: "KeyT", altKey: true, shiftKey: true })[0], "Alt+Shift+T", "keys: Option+Shift+T on a Mac (it types another character there) is the key written Alt+Shift+T");
  }
}

// --- Pinned tabs, and a tab's own colour (BT-009 FR-44; Issue #197) ---
{
  const html = require("fs").readFileSync(require("path").join(__dirname, "..", "src", "ui.html"), "utf8");
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */"), hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  let p = null;
  try { p = new Function(html.slice(hBegin, hEnd) + "\nreturn { tabMarksKnown, tabColorName, tabPinClamp, sessionTabTip, TAB_COLOR_NAMES };")(); } catch (e) { failures++; console.log("FAIL: the helpers for pinned tabs are not there: " + e.message); }
  if (p) {
    const eq = (got, want, what) => { if (JSON.stringify(got) !== JSON.stringify(want)) { failures++; console.log("FAIL: " + what + ": " + JSON.stringify(got) + " is not " + JSON.stringify(want)); } };
    // A server that tells of pins says so in its list.
    eq([p.tabMarksKnown([{ id: "a", pinned: false, color: null }]), p.tabMarksKnown([{ id: "a" }]), p.tabMarksKnown([]), p.tabMarksKnown(null)], [true, false, false, false], "which server knows pins");
    // The colour a tab shows: its own before its group's.
    eq(p.TAB_COLOR_NAMES, ["blue", "green", "yellow", "orange", "red", "pink", "purple", "grey"], "the colours");
    eq([p.tabColorName({ color: "red" }, { color: "blue" }), p.tabColorName({ color: null }, { color: "blue" }), p.tabColorName({ color: "mauve" }, { color: "green" }),
      p.tabColorName({ color: "pink" }, null), p.tabColorName({}, null), p.tabColorName(null, null)], ["red", "blue", "green", "pink", null, null], "the colour of a tab");
    // Where a move ends: the pinned stay first.
    const list = [{ id: "a", pinned: true }, { id: "b", pinned: true }, { id: "c", pinned: false }, { id: "d", pinned: false }, { id: "e", pinned: false }];
    eq([p.tabPinClamp(list, ["a"], null), p.tabPinClamp(list, ["a"], "e"), p.tabPinClamp(list, ["a"], "c"), p.tabPinClamp(list, ["b"], "a")], ["c", "c", "c", "a"], "a pinned tab stays among the pinned");
    eq([p.tabPinClamp(list, ["e"], "a"), p.tabPinClamp(list, ["e"], "b"), p.tabPinClamp(list, ["c"], "a"), p.tabPinClamp(list, ["e"], "d"), p.tabPinClamp(list, ["c"], null)], ["c", "c", "d", "d", null], "a tab that is not pinned stays behind them");
    eq([p.tabPinClamp(list, ["c", "d"], "a"), p.tabPinClamp(list, ["c", "d", "e"], "b"), p.tabPinClamp(list, ["d", "e"], "c")], ["e", null, "c"], "so does a group");
    const all = [{ id: "a", pinned: true }, { id: "b", pinned: true }];
    eq([p.tabPinClamp(all, ["a"], null), p.tabPinClamp(all, ["b"], "a")], [null, "a"], "with every tab pinned");
    const none = [{ id: "a" }, { id: "b" }, { id: "c" }];
    eq([p.tabPinClamp(none, ["c"], "a"), p.tabPinClamp(none, ["a"], null), p.tabPinClamp(none, ["a"], "zz")], ["a", null, "zz"], "without pins: as it was said");
    // The tooltip says a tab is pinned.
    const tip = p.sessionTabTip({ id: "a", name: "shell-1", user_name: null, alive: true, pinned: true });
    eq([/ — pinned$/.test(tip), / — pinned/.test(p.sessionTabTip({ id: "a", name: "shell-1", user_name: null, alive: true, pinned: false }))], [true, false], "the tooltip of a pinned tab");
  }
}

// --- the groups in the sidebar (Issue #258; BT-009 FR-46 to FR-49) ----------
{
  const hBegin = html.indexOf("/* === UI-HELPERS-BEGIN === */"), hEnd = html.indexOf("/* === UI-HELPERS-END === */");
  let h = null;
  try {
    h = new Function(html.slice(hBegin, hEnd) + "\nreturn { profileScope, viewOf, viewChoice, DEFAULT_GROUP_ID, groupsShown, groupsPlain, sideRows, groupLanding, tabAfterCloseIn, groupKeyTarget, rowTidy, rowWithMove, rowWithGroupMove, sideDropTab, groupExited, sideWidthFrom, sideOpenFrom };")();
  } catch (e) { failures++; console.log("FAIL: the helpers for the sidebar are not there: " + e.message); }
  if (h) {
    const g = (id, sessions, more) => Object.assign({ id, name: id.toUpperCase(), color: "blue", collapsed: false, sessions, last_active: null }, more || {});
    const S = (...ids) => ids.map((id) => ({ id, alive: true }));
    const text = (rows) => rows.map((r) => (r.id ? r.id : "[" + r.group + "]")).join(" ");
    eq(h.DEFAULT_GROUP_ID, "default", "sidebar: the id of the default group");
    const seats = S("a","b","c");
    seats[0].profile_ref = {source:"managed",key:"work"};
    seats[1].profile_ref = {source:"config",key:"work"};
    const mixed = [g("default", ["b"]),g("project", ["a","c"],{collapsed:true,last_active:"c"}),g("empty",[])];
    const original = JSON.stringify(mixed);
    const scope = h.profileScope(seats, mixed, "work");
    eq(scope.sessions.map(s=>s.id).join(), "a", "view matches source and key");
    eq(scope.groups.map(g=>g.id).join(), "project,empty", "only genuinely empty groups survive");
    eq(h.groupLanding(scope.groups[0]), "a", "hidden last_active cannot be a landing target");
    eq(h.profileScope(seats,mixed,"none","b").sessions.map(s=>s.id).join(), "b,c", "only current exception added");
    eq(JSON.stringify(mixed), original, "view does not mutate shared groups");
    eq(JSON.stringify(h.viewChoice("config:work")), JSON.stringify({profile_source:"config",profile:"work"}), "config assignment");
    eq(h.viewChoice("none"), null, "explicit unassigned");
    eq(h.viewChoice("all"), null, "all creates unassigned");
    eq(h.viewChoice("work").profile_id, "work", "managed by stable ID");

    // Which groups have a heading: all of them, but the default group while it is empty.
    const two = [g("default", ["a"]), g("x", ["b", "c"])];
    eq(h.groupsShown(two).map((x) => x.id).join(","), "default,x", "sidebar: every group with sessions has a heading");
    eq(h.groupsShown([g("default", []), g("x", ["b"]), g("y", [])]).map((x) => x.id).join(","), "x,y", "sidebar: the default group has none while it is empty; an empty group of another kind has one");
    // One group to show: no heading — a plain list.
    eq([h.groupsPlain([g("default", ["a", "b"])]), h.groupsPlain([g("default", []), g("x", ["a"])]), h.groupsPlain(two), h.groupsPlain([]), h.groupsPlain([g("default", []), g("x", [])]), h.groupsPlain([g("default", [])])].join(","),
       "true,true,false,true,false,true", "sidebar: one group with sessions is a plain list; an empty group that is the only one keeps its heading (it is deleted from there)");

    // The rows: a heading, then the group's sessions.
    eq(text(h.sideRows(S("a", "b", "c"), two, "a")), "[default] a [x] b c", "sidebar: the rows of two groups");
    eq(text(h.sideRows(S("a", "b"), [g("default", ["a", "b"])], "a")), "a b", "sidebar: one group: its sessions, and no heading");
    eq(text(h.sideRows(S("a", "b", "c"), [g("default", ["a"]), g("x", ["b", "c"], { collapsed: true }), g("y", [])], "a")), "[default] a [x] [y]", "sidebar: a folded group is its heading; an empty group has one too");
    eq(text(h.sideRows(S("a", "b", "c"), [g("default", ["a"]), g("x", ["b", "c"], { collapsed: true })], "c")), "[default] a [x] c", "sidebar: the session on show stays visible in a folded group");
    eq(text(h.sideRows(S("a", "b"), [g("default", ["a", "b"], { collapsed: true })], null)), "a b", "sidebar: a plain list is never folded away");
    eq(text(h.sideRows(S("a", "b", "c"), [g("default", ["a", "gone"]), g("x", ["b"])], "a")), "[default] a [x] b c", "sidebar: a session the groups do not name yet is listed last; one that is gone is not listed");
    eq(text(h.sideRows(S("a", "b"), [], "a")), "a b", "sidebar: a server without groups: the sessions");
    // While a group is named, the headings are there whatever the list.
    eq(text(h.sideRows(S("a"), [g("default", []), g("x", ["a"])], "a", true)), "[x] a", "sidebar: the only group has its heading while it is named");
    // A server from before the default group: its groups keep their headings, and fold; the tabs of no group come after.
    eq(h.groupsPlain([g("x", ["a", "b"])]), false, "sidebar: the one group of an older server is not a plain list");
    eq(text(h.sideRows(S("a", "b", "c"), [g("x", ["a", "b"], { collapsed: true })], "c")), "[x] c", "sidebar: an older server's folded group is folded");
    eq(h.sideRows(S("a"), two, "a").filter((r) => r.id).map((r) => r.group).join(","), "default", "sidebar: a row says its group");

    // Where a page lands in a group: the session looked at last, else the first.
    eq([h.groupLanding(g("x", ["a", "b"], { last_active: "b" })), h.groupLanding(g("x", ["a", "b"])), h.groupLanding(g("x", ["a", "b"], { last_active: "gone" })), h.groupLanding(g("x", [])), h.groupLanding(null)].map(String).join(","),
       "b,a,a,null,null", "sidebar: the landing of a group");

    // After a close: the next one in the group, else the one before; the group empty: the group used last.
    const three = [g("default", ["a", "b", "c"]), g("x", ["d"], { last_active: "d" }), g("y", ["e", "f"], { last_active: "f" }), g("z", [])];
    eq([h.tabAfterCloseIn(three, "a", []), h.tabAfterCloseIn(three, "c", []), h.tabAfterCloseIn(three, "b", ["y"])].join(","), "b,b,c", "close: the next session of the group, else the one before it");
    eq([h.tabAfterCloseIn(three, "d", ["x", "y", "default"]), h.tabAfterCloseIn(three, "d", ["z", "gone"]), h.tabAfterCloseIn(three, "d", [])].join(","), "f,a,a",
       "close: the last session of a group: the group used last that has sessions, where it was left; none: the first group that has any");
    eq([h.tabAfterCloseIn([g("default", ["a"]), g("x", [])], "a", ["x"]), h.tabAfterCloseIn([], "a", []), h.tabAfterCloseIn(three, "nope", ["y"])].map(String).join(","), "null,null,f",
       "close: the last session of all: none; a session of no group: the group used last");

    // The key for the next group, and the one before.
    eq([h.groupKeyTarget(three, "default", 1), h.groupKeyTarget(three, "x", 1), h.groupKeyTarget(three, "y", 1), h.groupKeyTarget(three, "default", -1), h.groupKeyTarget(three, "y", -1)].join(","),
       "d,f,a,f,d", "group keys: round the groups that have sessions, landing where each was left");
    eq([h.groupKeyTarget([g("default", ["a"]), g("x", [])], "default", 1), h.groupKeyTarget([], null, 1), h.groupKeyTarget(three, null, 1), h.groupKeyTarget(three, "z", -1)].map(String).join(","),
       "null,null,a,f", "group keys: nowhere to go with one group; from no group, the first or the last");

    // The row as the server will have it: after a move, pinned first in each group.
    const list = [{ id: "a", pinned: true }, { id: "b" }, { id: "c" }, { id: "d" }, { id: "e", pinned: true }];
    const row = [g("default", ["a", "b", "c"]), g("x", ["e", "d"])];
    const said = (r) => (r ? r.groups.map((x) => x.id + ":" + x.sessions.join("")).join(" ") + " | " + r.sessions.map((s) => s.id).join("") : "null");
    const single = [g("default", ["a"]), g("x", ["b"]), g("empty", [])];
    eq(said(h.rowWithMove(S("a", "b"), single, "b", null, "default")), "default:ab empty: | ab", "move: only the vacated group disappears");
    eq(said(h.rowWithMove(S("a", "b"), single, "a", null, "x")), "default: x:ba empty: | ba", "move: default survives");
    eq(said(h.rowWithMove(list, row, "c", "b", "default")), "default:acb x:ed | acbed", "move: within its group");
    eq(said(h.rowWithMove(list, row, "b", null, "x")), "default:ac x:edb | acedb", "move: to the end of another group");
    eq(said(h.rowWithMove(list, row, "b", "e", "x")), "default:ac x:ebd | acebd", "move: not in front of a pinned session");
    eq(said(h.rowWithMove(list, row, "a", null, "x")), "default:bc x:ead | bcead", "move: a pinned session is behind the pinned ones of its new group");
    eq(said(h.rowWithMove(list, row, "b", "b", "default")), "default:abc x:ed | abced", "move: in front of itself is where it is");
    eq([said(h.rowWithMove(list, row, "b", "d", "default")), said(h.rowWithMove(list, row, "b", null, "nope")), said(h.rowWithMove(list, row, "nope", null, "x"))].join(","), "null,null,null", "move: a place that is not in the group, a group or a session that is not there");
    eq(said(h.rowWithGroupMove(list, row, "x", "default")), "x:ed default:abc | edabc", "move: a group in front of another");
    eq(said(h.rowWithGroupMove(list, row, "default", null)), "x:ed default:abc | edabc", "move: a group to the end");
    eq([said(h.rowWithGroupMove(list, row, "x", "nope")), said(h.rowWithGroupMove(list, row, "nope", null))].join(","), "null,null", "move: a group that is not there");
    eq(said(h.rowTidy([{ id: "n" }].concat(list), row)), "default:abc x:ed | abcedn", "a session no group names yet is last");

    // Where a dragged session is dropped: `at` is the first row whose middle is below the pointer.
    const rows = h.sideRows(S("a", "b", "c", "d"), [g("default", ["a", "b"]), g("x", ["c"], { collapsed: true }), g("y", ["d"]), g("z", [])], "a");
    eq(text(rows), "[default] a b [x] [y] d [z]", "(the rows of the drops)");
    const drop = (at) => { const p = h.sideDropTab(rows, at, [g("default", ["a", "b"]), g("x", ["c"]), g("y", ["d"]), g("z", [])]); return p.into + "<" + p.before; };
    eq([drop(0), drop(1), drop(2), drop(3), drop(4), drop(5), drop(6), drop(7)].join(" "),
       "default<a default<a default<b default<null x<null y<d y<null z<null",
       "drop: in front of a session is into its group; on a heading is behind the group above (a folded or an empty one too); above everything is the first place");

    // What a folded group says of its sessions.
    eq(h.groupExited(g("x", ["a", "b", "c", "gone"]), [{ id: "a", alive: false }, { id: "b", alive: true }, { id: "c", alive: false }]), 2, "sidebar: how many sessions of a group have ended");

    // The sidebar's width, and whether it is shown.
    eq([h.sideWidthFrom(null, 1100), h.sideWidthFrom("300", 1100), h.sideWidthFrom("50", 1100), h.sideWidthFrom("900", 1100), h.sideWidthFrom("x", 1100), h.sideWidthFrom("400", 500)].join(","),
       "240,300,160,480,240,250", "sidebar: its width is the stored one, no narrower than 160 and no wider than 480 or half the window");
    eq([h.sideOpenFrom(null, 1100), h.sideOpenFrom("hidden", 1100), h.sideOpenFrom("shown", 1100), h.sideOpenFrom(null, 600), h.sideOpenFrom("shown", 600)].join(","),
       "true,false,true,false,false", "sidebar: shown unless it was hidden; in a narrow window it starts hidden");
  }
}

// Experiments (BT-006 FR-35; Issue #225): what belongs to one is in the page only while it is on.
{
  const from = html.indexOf("// --- experiments (BT-006 FR-35)"), to = html.indexOf("function closeSettings(");
  ok(from >= 0 && to > from, "experiments: the code is there");
  const panel = []; // the rows in front of the keys
  const document = {
    getElementById: (id) => id === "setkeys" ? { before: (row) => panel.push(row) } : panel.find((row) => row.id === id) || null,
    createElement: () => { const row = { remove: () => panel.splice(panel.indexOf(row), 1) }; return row; },
  };
  const h = new Function("document", html.slice(from, to) + "\nreturn { experimentOn, noteExperiments };")(document);
  const now = () => h.experimentOn("sample") + ":" + panel.map((row) => row.textContent).join("|");
  const after = (on) => { h.noteExperiments(on); return now(); };
  eq(now(), "false:", "experiments: off until the server says otherwise");
  eq(after(undefined), "false:", "experiments: a server that says nothing has none on");
  eq(after(["another"]), "false:", "experiments: one the page does not know shows nothing");
  eq(after(["another", "sample"]), "true:Sample experiment", "experiments: on, and its row is there");
  eq(after(["sample"]), "true:Sample experiment", "experiments: said again, there is still one row");
  eq(after([]), "false:", "experiments: off, and the row is gone");
  eq(after(["sample"]) + " " + after(undefined), "true:Sample experiment false:", "experiments: a hello that names none turns it off");
}

console.log(failures === 0 ? "\nALL UNIT TESTS PASSED" : "\n" + failures + " UNIT TEST(S) FAILED");
process.exit(failures === 0 ? 0 : 1);
