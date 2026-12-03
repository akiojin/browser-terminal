// Session persistence (Issue #44) and session user names (Issue #43).
//
// Sessions used to live only in the server's memory, so every restart
// — most painfully an update apply — wiped names, working directories
// and scrollback. This module is the on-disk half of the fix: it
// serializes session records to a JSON file in the config dir and
// reads them back defensively.
//
// Honest scope: a running program cannot survive its server process.
// What persists is the workspace — which sessions existed, what the
// user named them, where they were, and what they had printed. On
// restore the server spawns a FRESH shell in the recorded cwd and
// appends the restore suffix (restoreSuffix: the boundary reset
// and marker) to the replayed scrollback so the user can
// see exactly where the old shell ended.
'use strict';

const fs = require('fs');
const path = require('path');
const { trimScrollback } = require('./scrollback');

// How much of a session's scrollback is written to disk. Matches the
// default in-memory scrollback cap; the tail is kept (see
// scrollback.js for why the cut point matters).
const PERSIST_SCROLLBACK_BYTES = 256 * 1024;

// User names land in tab titles, menus and logs; keep them short.
const MAX_USER_NAME_LENGTH = 64;

// The byte sequence that opens a restored session's replay. The
// persisted scrollback can end in ANY parser state — a shell
// killed while it was emitting leaves an unterminated string
// sequence (PowerShell/PSReadLine emits an OSC title on every
// prompt render), an open ?2026 synchronized frame, a scroll
// region, or the alternate screen active — and anything appended
// raw is parsed as part of that dangling construct, so the marker
// below never rendered (Issue #53: present in the replay bytes,
// invisible on screen). The prefix forces the parser back to the
// ground state on the main screen before the marker text:
//   BEL        terminates an OSC (and is eaten as the designator
//              byte by a dangling charset sequence)
//   ESC \ (ST) terminates DCS/SOS/PM/APC strings and aborts a
//              dangling CSI or escape sequence
//   ?2026l     closes a synchronized-output frame left open
//   ?1049l     leaves the alt screen — the program that owned it
//              ended with the old server, and the fresh shell (and
//              this marker) live on the main screen
//   DECSTBM    resets a scroll region the dead program set
// Each is a no-op for a parser already in the ground state on the
// main screen, so a clean tail is unaffected.
const RESTORE_BOUNDARY = '\x07\x1b\\\x1b[?2026l\x1b[?1049l\x1b[r';

// Appended to a restored session's scrollback, styled like the
// server's other bracketed notes ([process exited] etc.).
const RESTORE_MARKER =
  RESTORE_BOUNDARY +
  '\r\n\x1b[33m--- session restored after restart; the previous shell and its programs ended ---\x1b[0m\r\n';

// The bytes appended after a restored session's persisted
// scrollback when the replay is assembled. A snapshot can catch
// the shell mid-echo, so the persisted stream may end on a
// half-typed input line with no trailing newline. RESTORE_MARKER
// opens with the boundary reset, which homes the cursor — the
// marker's own leading CRLF therefore never finishes the dangling
// line, and the marker is written over that line's row, its
// leftover tail glued behind the marker text (Issue #59, observed
// on the real machine as "--- ... ended ---6.ps1'Stop-Transcript'").
// A CRLF inserted BEFORE the boundary is still processed in the
// old stream's state and completes the dangling line first, so
// the marker starts at a line head. A stream already ending in a
// newline gets the plain marker — no extra blank line.
function restoreSuffix(scrollback) {
  const n = scrollback ? scrollback.length : 0;
  const midLine = n > 0 && scrollback[n - 1] !== 0x0a; // '\n'
  return Buffer.from((midLine ? '\r\n' : '') + RESTORE_MARKER, 'utf8');
}

// Normalize a user-supplied session name: trim, strip control
// characters (they would corrupt titles and the audit log), cap the
// length. Anything unusable becomes null ("no name").
function sanitizeUserName(value) {
  if (typeof value !== 'string') return null;
  const clean = Array.from(value.replace(/\p{Cc}/gu, '').trim());
  if (clean.length === 0) return null;
  return clean.slice(0, MAX_USER_NAME_LENGTH).join('');
}

// The tail of `buf` that may be persisted: at most
// PERSIST_SCROLLBACK_BYTES, cut where a VT parser would be in the
// ground state so the restore replays cleanly.
function capPersistScrollback(buf) {
  if (!buf || buf.length <= PERSIST_SCROLLBACK_BYTES) return buf || Buffer.alloc(0);
  return trimScrollback(buf, PERSIST_SCROLLBACK_BYTES);
}

// Records in memory: { id, name, userName, cwd, created_at, alive,
// scrollback: Buffer }. On disk the scrollback is base64 and the user
// name is snake_case, matching the wire format of the session list.
function serializeSessions(records) {
  const sessions = (records || []).map((r) => ({
    id: r.id,
    name: r.name,
    user_name: r.userName || null,
    cwd: r.cwd || null,
    created_at: r.created_at || null,
    alive: r.alive !== false,
    scrollback: capPersistScrollback(r.scrollback).toString('base64'),
  }));
  return JSON.stringify({ version: 1, sessions }, null, 2) + '\n';
}

// Parse a persisted file's text. Returns an array of records, or null
// when the file as a whole is unusable (corrupt JSON, wrong shape) —
// the caller then starts fresh. Individual malformed records are
// dropped rather than sinking the rest, and every field is
// re-validated: the file is user-writable, so treat it as untrusted.
function parseSessions(text) {
  let raw;
  try {
    raw = JSON.parse(text);
  } catch (_) {
    return null;
  }
  if (!raw || typeof raw !== 'object' || !Array.isArray(raw.sessions)) return null;
  const out = [];
  for (const r of raw.sessions) {
    if (!r || typeof r !== 'object') continue;
    if (typeof r.id !== 'string' || r.id.length === 0) continue;
    if (typeof r.name !== 'string' || r.name.length === 0) continue;
    if (typeof r.scrollback !== 'string') continue;
    out.push({
      id: r.id,
      name: r.name,
      userName: sanitizeUserName(r.user_name),
      cwd: typeof r.cwd === 'string' && r.cwd.length > 0 ? r.cwd : null,
      created_at: typeof r.created_at === 'string' ? r.created_at : null,
      alive: r.alive !== false,
      scrollback: capPersistScrollback(Buffer.from(r.scrollback, 'base64')),
    });
  }
  return out;
}

// Atomic write: serialize to a sibling tmp file, then rename over the
// target, so a crash mid-write never leaves a torn sessions.json.
function saveStore(filePath, records, fsImpl) {
  const f = fsImpl || fs;
  const tmp = `${filePath}.tmp`;
  f.writeFileSync(tmp, serializeSessions(records), { mode: 0o600 });
  f.renameSync(tmp, filePath);
}

// Load and parse the store; null when the file is missing or corrupt.
function loadStore(filePath, fsImpl) {
  const f = fsImpl || fs;
  let text;
  try {
    text = f.readFileSync(filePath, 'utf8');
  } catch (_) {
    return null;
  }
  return parseSessions(text);
}

// Where the store lives: the config dir, next to config.toml.
function storePath(configDir) {
  return path.join(configDir, 'sessions.json');
}

module.exports = {
  PERSIST_SCROLLBACK_BYTES,
  MAX_USER_NAME_LENGTH,
  RESTORE_BOUNDARY,
  RESTORE_MARKER,
  restoreSuffix,
  sanitizeUserName,
  capPersistScrollback,
  serializeSessions,
  parseSessions,
  saveStore,
  loadStore,
  storePath,
};
