// The page's way back to its tab when the connection breaks (BT-009
// FR-50, Issue #365), run against a server made up here.
//
// The code is the page's own, cut out of src/ui.html as it stands: the
// recovery, connect(), sendInput(), what is typed into the hidden field,
// the poll of the list, choosing a tab, leaveClosedTab(), retryNow() and the
// page around a side pane. What they use of the rest of the page is given below by name — a name that
// is not in the list is an error, not a silent stub. Time is the test's.
const fs = require("fs");
const path = require("path");
const html = fs.readFileSync(path.join(__dirname, "..", "src", "ui.html"), "utf8");

let failures = 0;
function eq(actual, expected, name) {
  const a = JSON.stringify(actual), e = JSON.stringify(expected);
  if (a === e) console.log("PASS: " + name);
  else { failures++; console.log("FAIL: " + name + "\n  expected: " + e + "\n  actual:   " + a); }
}
const ok = (cond, name) => eq(!!cond, true, name);

function cut(from, to) {
  const a = html.indexOf(from), b = html.indexOf(to, a);
  if (a < 0 || b < 0 || html.indexOf(from, a + 1) >= 0) { console.error("FAIL: not found once in src/ui.html: " + from); process.exit(1); }
  return html.slice(a, b);
}
const HELPERS = cut("/* === UI-HELPERS-BEGIN === */", "/* === UI-HELPERS-END === */");
const PAGE = cut("let reconnectTimer = null;", "// Typing into several tabs at once (BT-009 FR-39)") +
  cut("function sendInput(data, typed, auto, asked) {", "function sendResize(cols, rows) {") +
  cut("function leaveClosedTab(sock) {", "function landAfterClose() {") +
  cut("function expectReplay(hello) {", "// `pieces`: see replayPieces") +
  cut('ime.addEventListener("input", () => {', "// --- the clipboard ----") +
  cut("function inputOwner() {", "function operationHeaders(id) {") +
  cut("function switchToSession(id, chosen = true) {", "function openNewSession(profile, cwdOf, group) {") +
  cut("async function refreshSessions() {", "// Poll the session list so the tabs follow") +
  cut("const KEEPS_TOLD_KEY =", "function closeSettings(refocus) {") +
  cut("function retryNow() {", 'document.getElementById("errreconnect").onclick');

// A server with tabs, and a page that is open on one of them.
async function open(options = {}) {
  const server = {
    up: true, status: 200, updating: false, refuse: false,
    tabs: [{ id: "aaaa0001", name: "one", alive: true, run: "run-a", assignment: 0 }, { id: "bbbb0002", name: "two", alive: true, run: "run-b", assignment: 0 }],
    past: [], inputs: [], attaches: [], lists: 0, resumable: null,
    tab(id) { return this.tabs.find((t) => t.id === id); },
    close(id, reason) { // its shell ends, or its tab is closed elsewhere
      this.tabs = this.tabs.filter((t) => t.id !== id);
      this.past.push({ id });
      this.resumable = null;
      for (const s of sockets.filter((x) => x.readyState === 1 && x.tab === id)) { s.say({ type: "closed", reason }); s.end(); }
    },
    cut() { for (const s of sockets.filter((x) => x.readyState < 2)) { if (s.tab) this.resumable = { id: s.tab, client: s.client, seq: s.seq }; s.end(); } },
  };
  Object.assign(server, options.server);
  const sockets = [];
  // --- time
  let now = 1000, nextTimer = 1;
  const timers = new Map();
  const settle = async () => { for (let i = 0; i < 40; i++) await Promise.resolve(); };
  const wait = async (ms) => {
    const until = now + ms;
    for (;;) {
      await settle();
      let first = null;
      for (const [id, t] of timers) if (t.at <= until && (!first || t.at < first[1].at)) first = [id, t];
      if (!first) break;
      now = Math.max(now, first[1].at);
      if (first[1].every) first[1].at += first[1].every; else timers.delete(first[0]);
      first[1].run();
    }
    now = until;
    await settle();
  };
  // --- the server's end of a WebSocket
  class Socket {
    constructor(url) {
      const q = new URLSearchParams(url.slice(url.indexOf("?") + 1));
      this.readyState = 0; this.asked = q.get("session"); this.client = q.get("client"); this.tab = null; this.seq = 0;
      const since = q.get("since");
      sockets.push(this);
      server.attaches.push(this.asked);
      timers.set(nextTimer++, { at: now, run: () => {
        if (this.readyState !== 0) return;
        if (!server.up || server.refuse || server.status !== 200) { this.end(); return; }
        this.readyState = 1;
        this.onopen && this.onopen();
        const tab = server.tab(this.asked);
        const r = server.resumable;
        if (tab && since !== null && r && r.id === tab.id && r.client === this.client && r.seq === Number(since)) {
          this.tab = tab.id; this.seq = r.seq;
          this.onmessage && this.onmessage({ data: JSON.stringify({ type: "stream", from: r.seq }) });
          return;
        }
        this.onmessage && this.onmessage({ data: '{"type":"stream","from":0}' });
        if (!tab) { this.say({ type: "error", code: "no_such_session", message: "no such session" }); this.end(); return; }
        this.tab = tab.id;
        if (server.reads) return; // (the state of its terminal is still being made out: no hello yet)
        const hello = server.hello ? server.hello(tab) : tab;
        this.say({ type: "session", id: tab.id, name: tab.name, alive: hello.alive, run: hello.run, assignment: hello.assignment, kept: hello.kept, held: hello.held, absence: hello.absence, keeps: hello.keeps, replay_bytes: 0 });
      } });
    }
    say(msg) { this.seq++; this.onmessage && this.onmessage({ data: JSON.stringify(msg) }); }
    end() { if (this.readyState === 3) return; this.readyState = 3; this.onclose && this.onclose({}); }
    close() { this.readyState = 3; if (this.tab) this.tab = null; }
    send(text) { const m = JSON.parse(text); if (m.type === "input" && this.readyState === 1) server.inputs.push([this.tab, m.data]); }
  }
  Socket.OPEN = 1; Socket.CONNECTING = 0;
  const answer = (status, body, headers = {}) => ({ ok: status === 200, status, headers: { get: (h) => headers[h] || null }, json: async () => JSON.parse(JSON.stringify(body)) });
  const noop = () => {};
  const page = {
    location: { protocol: "http:", host: "h", search: "", pathname: "/", replace: noop },
    history: { replaceState: noop },
    document: { hidden: false, activeElement: null, listeners: [], addEventListener(type, f) { if (type === "visibilitychange") this.listeners.push(f); }, getElementById: () => ({}) },
    crypto: globalThis.crypto, WebSocket: Socket,
    performance: { now: () => now },
    setTimeout: (run, ms) => { timers.set(nextTimer, { at: now + (ms || 0), run }); return nextTimer++; },
    clearTimeout: (id) => { timers.delete(id); },
    sessionStorage: options.storage || { getItem: () => null, setItem: noop, removeItem: noop },
    localStorage: { setItem: noop },
    PANE: !!options.pane, notes: [], tabNote(text, own) { page.notes.push(own ? text : "(not in a pane) " + text); }, outer: [], toOuter(m) { page.outer.push(m); },
    settings: {}, settingStored: (key) => page.settings[key], storeSetting(key, value) { page.settings[key] = value; },
    sessionId: "aaaa0001", token: "", newSessionWanted: false, newProfile: null, newCwdOf: null, newGroup: null,
    ws: null, inputSocket: null, lastHello: null, sessionList: [], pastList: [], pastSupported: true, pastPreviewOff: false,
    load: null, term: { cols: 80, rows: 24, feed: noop, setHistoryStart: noop }, viewOffset: 0, screenSession: "aaaa0001",
    currentLabel: "", currentUserName: null, currentCwd: "", activeToSay: null,
    ime: { value: "", focus: noop, on: {}, addEventListener(type, f) { this.on[type] = f; } }, composing: false, preeditText: "",
    sideId: null, groupsOff: true, groupList: [], groupRecent: [], groupsKnown: false, activePending: null, serverHasTray: false, currentAlive: false,
    castIds: new Set(), castSupported: false, sayTyped: false, boxSel: null, olderAsked: false, errorAlertArmed: false,
    closeFailureText: null, lastErrorText: "", awaitingReplay: false, replayPieces: null, replayRestored: false, olderAfterAttach: null, helloHistory: { from: 0, oldest: 0 },
    closedTabPending: null, sessionListShown: 0, sessionListSeq: 0, sessionListHeard: 0, LAST_SESSION_KEY: "last",
    status: "", setStatus(text) { page.status = text; },
    loadFail(error, note) { if (!page.load || page.load.state !== "failed") page.load = { state: "failed", error: "", note: "" }; if (!page.load.error) page.load.error = error; if (note !== undefined) page.load.note = note; },
    loadDone() { page.load = null; }, loadReset() { page.load = null; }, loadUpdating() { page.load = { state: "busy", updating: true }; },
    authQuery: () => "", signedOut: 0, notLetIn() { page.signedOut++; },
    async fetchWithin(url) {
      if (page.slow) await page.slow;
      // (As the page's own: given up on after eight seconds.)
      if (server.silent) await new Promise((_, no) => { page.setTimeout(() => no(new Error("timeout")), 8000); });
      if (!server.up) throw new Error("unreachable");
      if (server.status !== 200) return answer(server.status, server.updating ? { updating: true } : {});
      if (url.startsWith("/past-sessions")) return answer(200, { sessions: server.past });
      server.lists++;
      const said = answer(200, page.late ? structuredClone(server.tabs) : server.tabs, server.held ? { "x-bt-restore-pending": "1" } : {});
      if (page.late) await page.late; // (as it was when it was asked for)
      return said;
    },
    async refreshPast() { try { const r = await page.fetchWithin("/past-sessions"); if (!r.ok) return false; page.pastList = (await r.json()).sessions; return true; } catch { return false; } },
    showScreen() { page.load = null; },
    historyPositions: () => ({ from: 0, oldest: 0 }), pickRecoverySession: null, measure: () => ({ cols: 80, rows: 24 }),
    headerControlFocused: () => false, updateRecovery: () => "", inView: () => true, viewLanding: (list) => (list[0] || {}).id || null,
    errorBarAfterEvent: () => "", newScreen: () => page.term, castTargets: () => [], castEligible: () => true,
    readOnlySession: () => false, inputReadOnly: () => false, ownsLock: () => false, tabAfterClose: () => null, liveGroups: () => [], showedNone: 0,
  };
  for (const name of ["loadBegin", "loadStep", "paintLoading", "requestRender", "loadProfiles", "noteActive", "rememberView", "setCwd", "updateTitle", "applyErrorBar",
    "resetOutputQueue", "noteTerminalHold", "takeTerminalStep", "takeTerminalState", "keepScreen", "cancelOlder", "noteHistoryHello", "noteExperiments", "sendResize", "forgetScreens", "updateControlStates", "sideChosen", "groupOf", "closeSide", "landAfterClose", "paintHistoryBar", "renderTabs", "enqueueAction", "takeOutput",
    "noteUpdateNotice", "pasteAnswered", "boxClear", "paintCast", "noteHistoryRetention", "noteHistoryLost"]) page[name] = noop;
  const helpers = new Function(HELPERS + "\nreturn { pickRecoverySession, reconnectDelayMs, seatSame, seatVerdict, seatHeld, seatNotice, SEAT_KEPT, sessionHeld, heldNote };")();
  Object.assign(page, helpers);
  const scope = new Proxy(page, {
    has: (_, name) => name !== Symbol.unscopables,
    get(target, name) {
      if (name === Symbol.unscopables) return undefined;
      if (name in target) return target[name];
      if (name in globalThis) return globalThis[name];
      throw new ReferenceError("the page uses " + String(name) + ", which this test does not give it");
    },
    set(target, name, value) { target[name] = value; return true; },
  });
  const api = new Function("scope", "with (scope) { " + PAGE +
    "\nreturn { connect, retryNow, sendInput, switchToSession, refreshSessions, seatSet, seatTake, seatKeep, seatSay, get attachGen() { return attachGen; }, get pasteHeld() { return pasteHeld; }, set pasteHeld(held) { pasteHeld = held; }, set closing(id) { seatClosing = id; }," +
    " get seat() { return seat; }, get state() { return seatState; }, get why() { return seatWhy; }, get back() { return seatBack; }, get slow() { return seatSlow; }, get updating() { return serverUpdating(); } }; }")(scope);
  // The page polls the list every five seconds, seen or not.
  timers.set(nextTimer++, { at: now + 5000, every: 5000, run: () => { api.refreshSessions(); } });
  const choose = (id) => api.switchToSession(id);
  // As the browser does it: the text lands in the field, then the event.
  const type = (text) => { page.ime.value += text; page.ime.on.input(); };
  const compose = (text) => { page.ime.on.compositionstart({}); page.composing = true; page.ime.on.compositionend({ data: text }); };
  const connected = () => (page.ws && page.ws.readyState === 1 && page.inputSocket === page.ws ? page.ws.tab : null);
  const show = async (hidden) => { page.document.hidden = hidden; for (const f of page.document.listeners) f(); await settle(); };
  if (options.start !== false) { api.connect(); await wait(10); }
  return { server, page, api, wait, choose, type, compose, connected, show, sockets };
}

(async () => {
  // The rules by themselves.
  {
    const h = new Function(HELPERS + "\nreturn { seatSame, seatVerdict, seatNotice, loadingView };")();
    const kept = { id: "a", shown: true, alive: true, run: "r1", assignment: 0, kept: true, any: false };
    const plain = { ...kept, kept: false };
    const now = { id: "a", alive: true, run: "r1", assignment: 0 };
    eq(h.seatVerdict(kept, [now]), "attach", "verdict: the same start of the shell");
    eq(h.seatVerdict(kept, [{ ...now, run: "r2" }]), "other", "verdict: another start under the same id");
    eq(h.seatVerdict(kept, [{ ...now, assignment: "x" }]), "other", "verdict: another assignment");
    eq(h.seatVerdict(kept, [{ id: "a", alive: true }]), "other", "verdict: a server that cannot tell is not taken for the same start");
    eq(h.seatVerdict({ ...kept, run: undefined }, [{ id: "a", alive: true }]), "other", "verdict: …nor is one that never could");
    eq(h.seatVerdict({ ...kept, any: true }, [{ ...now, run: "r2" }]), "attach", "verdict: …unless the user asked for it");
    eq(h.seatVerdict(plain, [{ ...now, run: "r2", assignment: "x" }]), "attach", "verdict: a tab whose shell ends with the server is gone back to, with its new shell");
    eq(h.seatVerdict(plain, [{ ...now, alive: false }]), "stopped", "verdict: no shell in it now");
    eq(h.seatVerdict({ ...plain, alive: false }, [{ ...now, alive: false }]), "attach", "verdict: it was on show without a shell already");
    eq(h.seatVerdict(plain, [{ ...now, alive: false, restarting: true }]), "restarting", "verdict: its shell is being restarted");
    eq([h.seatVerdict(plain, [{ id: "b", alive: true }]), h.seatVerdict(plain, []), h.seatVerdict(plain, null)], ["absent", "absent", "absent"], "verdict: not in the list");
    eq(h.seatVerdict({ ...plain, any: true }, [{ ...now, alive: false }]), "attach", "verdict: …which the user may ask to see as it is");
    const none = { id: "a", alive: false, run: "r9", assignment: 0 };
    eq([h.seatVerdict(kept, [none]), h.seatVerdict({ ...kept, any: true }, [none]), h.seatVerdict({ ...kept, alive: false }, [none])], ["gone", "attach", "attach"], "verdict: a kept tab without a shell has no other one either");
    ok(!/another shell/i.test(h.seatNotice("gone", true, true).title) && !/by itself/.test(h.seatNotice("gone", true, true).note), "notice: …and it is not said to come back");
    const held = { id: "a", alive: false, held: "its holder does not answer", run: "r9", assignment: 0 };
    eq([h.seatVerdict(kept, [held]), h.seatVerdict(plain, [held])], ["held", "held"], "verdict: on hold is neither another shell nor none");
    eq(h.seatVerdict({ ...plain, shown: false, alive: false }, [held]), "held", "verdict: …nor for a tab that was never on show");
    eq([h.seatVerdict({ ...kept, any: true }, [held]), h.seatVerdict({ ...plain, alive: false }, [held])], ["attach", "attach"], "verdict: …and is shown as it is where that is asked for, or was on show");
    ok(/may still be running/.test(h.seatNotice("held", true, true).note), "notice: what is on hold is not said to be over");
    ok(/last screen/.test(h.seatNotice("ended", true, true).note) && !/last screen/.test(h.seatNotice("ended", true, false).note), "notice: a last screen only where there was one");
    for (const why of ["ended", "other", "restarting", "stopped", "gone", "held", "absent", "starting", "signin", "silent", ""]) {
      const n = h.seatNotice(why, true, true);
      ok(n.title && n.note, "notice: " + (why || "(none)") + " says what and what now");
    }
    ok(/Past sessions/.test(h.seatNotice("ended", true).note) && !/Past sessions/.test(h.seatNotice("ended", false).note), "notice: Past sessions only where the server keeps them");
    const failed = { phase: "connect", state: "failed", since: 0, progressAt: 0, error: "x", note: "" };
    eq([h.loadingView(failed, 1).retry, h.loadingView({ ...failed, final: true }, 1).retry], [true, false], "notice: Try again, but not for a session that has ended");
  }

  // A break the server lived through: the stream goes on.
  {
    const t = await open();
    eq(t.connected(), "aaaa0001", "open: the page is on its tab");
    t.server.cut();
    await t.wait(1000);
    eq([t.connected(), t.api.state, t.page.load, t.page.notes], ["aaaa0001", "", null, []], "break: back on the same tab, nothing left to say");
    ok(t.sockets[1].seq > 0 && t.sockets.length === 2, "break: the stream went on where it stopped");
  }

  // A long stop without notice: past every quick try, and no click.
  for (const [name, ms] of [["30 s", 30000], ["over 180 s", 200000], ["an hour", 3600000]]) {
    const t = await open();
    t.server.up = false; t.server.resumable = null; t.server.cut(); t.server.resumable = null;
    await t.wait(ms);
    eq([t.connected(), t.api.state, t.page.sessionId], [null, "lost", "aaaa0001"], "stop of " + name + ": the page stays on its tab");
    ok(t.page.load && t.page.load.state === "failed" && !/Gave up/.test(t.page.load.note), "stop of " + name + ": it says so, and has not given up (" + (t.page.load || {}).note + ")");
    eq(t.api.sendInput("lost words", true), false, "stop of " + name + ": what is typed meanwhile is not taken");
    t.server.up = true;
    t.server.tab("aaaa0001").run = "run-a2"; // (its shell ended with the server)
    await t.wait(6000);
    eq([t.connected(), t.server.inputs], ["aaaa0001", []], "stop of " + name + ": back by itself, nothing sent again");
    ok(t.server.attaches.every((id) => id === "aaaa0001"), "stop of " + name + ": no other tab was asked for");
  }

  // What is typed while the connection is gone is not sent later: not with
  // the next key, not when a composition is confirmed.
  for (const [name, away, resumed] of [["the stream goes on", 1000, true], ["a new attach", 1000, false], ["a tab kept over 30 s", 30000, false]]) {
    const t = await open({ server: { tabs: [{ id: "aaaa0001", name: "one", alive: true, run: "run-a", assignment: 0, kept: away > 20000 }] } });
    t.type("a");
    t.page.ime.value = "left"; // (a field with something in it when the connection breaks)
    t.server.up = false; t.server.cut();
    if (!resumed) t.server.resumable = null;
    eq(t.page.ime.value, "", "typed while away, " + name + ": nothing stays in the field at the break");
    await t.wait(100);
    t.type("rm -rf work");
    eq(t.page.ime.value, "", "typed while away, " + name + ": …nor of a word typed after it");
    t.compose("\u524a\u9664");
    eq(t.page.ime.value, "", "typed while away, " + name + ": …nor of a composition");
    await t.wait(away);
    t.server.up = true;
    await t.wait(9000);
    eq(t.connected(), "aaaa0001", "typed while away, " + name + ": back");
    ok(t.page.notes.length === 1 && /^What was typed .* was not sent/.test(t.page.notes[0]), "typed while away, " + name + ": that it was not sent is said, once");
    t.type("l");
    t.compose("\u3042");
    eq(t.server.inputs, [["aaaa0001", "a"], ["aaaa0001", "l"], ["aaaa0001", "\u3042"]], "typed while away, " + name + ": only what is typed afterwards is sent");
  }
  // …with an empty field at the break, whenever it is typed, and however.
  for (const pane of [false, true]) for (const [name, act] of [["a word", (t) => t.type("rm x")], ["a composition", (t) => t.compose("\u524a")], ["a key", (t) => t.api.sendInput("\r", true)], ["nothing", () => {}], ["an answer of the page's own", (t) => t.api.sendInput("\x1b[I", false, true)]]) {
    for (const [when, resumed, ms] of [["at once", true, 0], ["at once, new attach", false, 0], ["after 25 s", false, 25000]]) {
      const t = await open({ pane });
      t.server.up = false; t.server.cut();
      if (!resumed) t.server.resumable = null;
      await t.wait(ms);
      act(t);
      await t.wait(100);
      t.server.up = true;
      await t.wait(9000);
      const said = /nothing|own/.test(name) ? 0 : 1;
      eq([t.connected(), t.page.notes.filter((n) => /^What was typed/.test(n)).length, t.page.notes.length, t.server.inputs.length], ["aaaa0001", said, said, 0],
        (pane ? "pane: " : "") + name + " " + when + " after the break: " + (said ? "said once after the return" : "nothing to say"));
    }
  }
  // …and it stays said where the hello brings something else to say.
  for (const pane of [false, true]) for (const typed of [false, true]) {
    const t = await open({ pane });
    const absence = { from: 0, to: typed ? 300000 : 32000, kept: ["one"], ended: [] };
    t.server.hello = (is) => ({ ...is, absence, keeps: true });
    const name = (pane ? "pane, " : "") + (typed ? "typed" : "nothing typed") + " while there was no server";
    t.server.up = false; t.server.cut(); t.server.resumable = null;
    await t.wait(100);
    if (typed) t.type("rm x");
    t.server.up = true;
    await t.wait(9000);
    const seen = t.page.notes[t.page.notes.length - 1] || "";
    eq([t.connected(), /^What was typed .* was not sent\./.test(seen), seen.includes("bt was not running for " + (typed ? "5 minutes," : "less than a minute,")), /keep running/.test(seen)],
      ["aaaa0001", typed, !pane, false], name + ": what the notice says in the end");
    t.server.cut(); t.server.resumable = null;
    await t.wait(9000);
    const next = t.page.notes.slice(-1)[0] || "";
    eq([/now keep running/.test(next), t.page.notes.filter((n) => /not running/.test(n)).length], [!pane, pane ? 0 : 1], name + ": the rest with the next hello, and nothing twice");
  }
  for (const pane of [false, true]) {
    // On hold by then, and opened by hand.
    const t = await open({ pane });
    t.server.tabs[0].kept = true; t.server.cut(); t.server.resumable = null;
    await t.wait(1000);
    t.server.up = false; t.server.cut(); t.server.resumable = null;
    await t.wait(100);
    t.type("rm x");
    t.server.hello = (is) => ({ ...is, alive: false, held: "its holder does not answer" });
    t.server.up = true;
    await t.wait(9000);
    t.api.retryNow();
    await t.wait(2000);
    const seen = t.page.notes[t.page.notes.length - 1] || "";
    eq([t.connected(), /^What was typed .* was not sent\./.test(seen), /does not answer/.test(seen)], ["aaaa0001", true, !pane], (pane ? "pane: " : "") + "on hold after the break: what was not sent stays said");
  }
  {
    // A quit: the tab is there again with the next server, and its shell is another.
    const t = await open();
    const tab = t.server.tabs[0];
    tab.kept = true; t.server.cut(); t.server.resumable = null;
    await t.wait(1000);
    t.sockets.find((s) => s.tab === "aaaa0001" && s.readyState === 1).say({ type: "renewed" });
    t.server.up = false; t.server.cut(); t.server.resumable = null;
    await t.wait(60000);
    tab.run = "run-a2"; t.server.up = true;
    await t.wait(6000);
    eq([t.connected(), t.server.inputs], ["aaaa0001", []], "a kept tab after a quit: gone back to when the next server has started it");
  }
  {
    // A composition that the break came into, confirmed after the return.
    const t = await open();
    t.page.ime.on.compositionstart({}); t.page.composing = true;
    t.server.cut(); t.server.resumable = null;
    await t.wait(1000);
    eq([t.connected(), t.page.notes], ["aaaa0001", []], "a composition over the break: back");
    t.page.ime.on.compositionend({ data: "\u524a" });
    eq([t.server.inputs, t.page.notes.length], [[], 1], "a composition over the break: not sent, and said");
    t.api.sendInput("l", true);
    t.page.ime.on.compositionstart({}); t.page.sessionList = []; t.page.ime.on.compositionend({ data: "x" });
    eq(t.page.notes.length, 1, "…and not said of anything later");
  }
  {
    // A composition dropped for another reason says nothing at a later break.
    const t = await open();
    t.page.ime.on.compositionstart({}); t.page.composing = true;
    t.server.tab("aaaa0001").assignment = "x";
    await t.api.refreshSessions();
    t.page.ime.on.compositionend({ data: "x" });
    t.server.cut();
    await t.wait(1000);
    eq([t.connected(), t.server.inputs, t.page.notes], ["aaaa0001", [], []], "a composition dropped while connected: no word of a break");
  }
  {
    // On hold after the server is back: the last screen stays, until it is
    // found again or the user asks for the tab as it is.
    const t = await open();
    const tab = t.server.tab("aaaa0001");
    tab.kept = true; t.server.cut(); t.server.resumable = null;
    await t.wait(1000);
    eq(t.connected(), "aaaa0001", "a kept tab: back, and known for one");
    t.server.cut(); t.server.resumable = null;
    Object.assign(tab, { alive: false, held: "its holder does not answer", run: "run-x", kept: undefined });
    await t.wait(60000);
    eq([t.connected(), t.api.why, t.page.load.error], [null, "held", "This tab is on hold."], "on hold: the page waits and says so");
    Object.assign(tab, { alive: true, held: undefined, run: "run-a", kept: true });
    await t.wait(6000);
    eq(t.connected(), "aaaa0001", "on hold: back when it was found again");
    t.server.cut(); t.server.resumable = null;
    Object.assign(tab, { alive: false, held: "its holder does not answer", run: "run-x", kept: undefined });
    // (The list said it runs; the hello knows better.)
    const list = { ...tab, alive: true, held: undefined, run: "run-a" };
    t.server.tabs[0] = list; t.server.hello = () => tab;
    await t.wait(1000);
    eq([t.connected(), t.api.why], [null, "held"], "on hold: the same where only the hello says so");
    t.server.tabs[0] = tab;
    t.api.retryNow();
    await t.wait(100);
    eq(t.connected(), "aaaa0001", "on hold: Try again opens it as it is");
    t.server.cut(); t.server.resumable = null;
    await t.wait(1000);
    eq(t.connected(), "aaaa0001", "on hold: …and from then on the page goes back to it as it is");
  }
  for (const [what, now, why] of [["on hold", { held: "its holder does not answer" }, "held"], ["without a shell", { profile_pending: true }, "gone"]]) {
    // Try again, with an answer to the poll between the connection and its hello.
    const t = await open();
    const tab = t.server.tab("aaaa0001");
    tab.kept = true; t.server.cut(); t.server.resumable = null;
    await t.wait(1000);
    t.server.cut(); t.server.resumable = null;
    Object.assign(tab, { alive: false, run: "run-x", kept: undefined }, now);
    await t.wait(60000);
    eq([t.connected(), t.api.why], [null, why], "a kept tab " + what + ": said as it is");
    t.server.hello = (is) => { t.page.ws && t.api.refreshSessions(); return is; };
    t.api.retryNow();
    const polled = t.api.refreshSessions();
    await t.wait(100); await polled;
    eq(t.connected(), "aaaa0001", "a kept tab " + what + ": Try again opens it, whatever the poll says meanwhile");
  }
  {
    // A restart begins between the connection and its hello, and the poll says so.
    const t = await open();
    const tab = t.server.tab("aaaa0001");
    tab.kept = true; t.server.cut(); t.server.resumable = null;
    await t.wait(1000);
    const Socket = t.page.WebSocket;
    t.page.WebSocket = class extends Socket {
      constructor(url) {
        super(url);
        t.page.WebSocket = Socket;
        Object.assign(tab, { alive: false, restarting: true, run: "run-x", kept: undefined });
        t.api.refreshSessions();
      }
    };
    t.server.hello = (is) => { Object.assign(tab, { alive: true, restarting: undefined, run: "run-a2", kept: true }); return { ...is, alive: false, run: "run-x", kept: undefined }; };
    t.server.cut(); t.server.resumable = null;
    await t.wait(1000);
    t.server.hello = null;
    await t.wait(6000);
    eq([t.connected(), t.page.WebSocket === Socket], ["aaaa0001", true], "a kept tab: a restart that begins on the way back is gone back to");
  }
  {
    // Only the hello knows that no shell is there.
    const t = await open();
    const tab = t.server.tab("aaaa0001");
    tab.kept = true; t.server.cut(); t.server.resumable = null;
    await t.wait(1000);
    t.server.hello = (is) => ({ ...is, alive: false, run: "run-x", kept: undefined });
    t.server.cut(); t.server.resumable = null;
    await t.wait(1000);
    eq([t.connected(), t.api.why], [null, "gone"], "a kept tab without a shell: the same where only the hello says so");
  }
  {
    // A tab that was not known for a kept one, and only the hello says that it waits.
    const t = await open();
    t.server.hello = (is) => ({ ...is, alive: false, held: "its holder does not answer" });
    t.server.cut(); t.server.resumable = null;
    await t.wait(1000);
    eq([t.connected(), t.api.why], [null, "held"], "on hold: said also of a tab that was not known to be kept");
  }
  {
    // Another shell, on somebody's word: the server says so, and closes.
    const t = await open();
    const tab = t.server.tab("aaaa0001");
    tab.kept = true; t.server.cut(); t.server.resumable = null;
    await t.wait(1000);
    tab.run = "run-a2"; tab.assignment = "x";
    t.sockets.find((s) => s.tab === "aaaa0001" && s.readyState === 1).say({ type: "renewed" });
    t.server.cut(); t.server.resumable = null;
    await t.wait(1000);
    eq(t.connected(), "aaaa0001", "a kept tab: the new shell that was asked for is gone back to");
    tab.run = "run-a3";
    t.server.cut(); t.server.resumable = null;
    await t.wait(1000);
    eq([t.connected(), t.api.why], [null, "other"], "a kept tab: not one that nobody spoke of");
  }
  {
    // The same without a new connection: nothing could keep the tab, and it has
    // got a shell that ends with the server.
    const t = await open();
    const tab = t.server.tabs[0];
    tab.kept = true; t.server.cut(); t.server.resumable = null;
    await t.wait(1000);
    tab.run = "run-a2"; tab.kept = false;
    t.sockets.find((s) => s.tab === "aaaa0001" && s.readyState === 1).say({ type: "renewed" });
    await t.wait(6000);
    tab.run = "run-a3";
    t.server.cut(); t.server.resumable = null;
    await t.wait(1000);
    eq(t.connected(), "aaaa0001", "a tab that is kept no more: gone back to after the next break");
  }
  {
    // A paste that waits for its answer was for the session that is gone.
    const t = await open();
    const said = [];
    t.api.pasteHeld = { text: "a\nb" };
    t.page.pasteAnswered = (send) => { said.push(send); t.api.pasteHeld = null; };
    t.server.tabs.shift(); t.server.cut(); t.server.resumable = null;
    await t.wait(1000);
    eq([said, t.connected()], [[false], null], "a paste that is asked about: dropped when its session goes away");
  }
  {
    // …nor do the words of a list that was asked for before.
    const t = await open();
    const tab = t.server.tabs[0];
    tab.kept = true; t.server.cut(); t.server.resumable = null;
    await t.wait(1000);
    let arrive;
    t.page.late = new Promise((r) => { arrive = r; });
    const old = t.api.refreshSessions();
    await t.wait(10);
    t.page.late = null;
    tab.run = "run-a2"; tab.kept = false;
    t.sockets.find((s) => s.tab === "aaaa0001" && s.readyState === 1).say({ type: "renewed" });
    arrive(); await old;
    await t.api.refreshSessions();
    tab.run = "run-a3";
    t.server.cut(); t.server.resumable = null;
    await t.wait(1000);
    eq(t.connected(), "aaaa0001", "a tab that is kept no more: a list from before that word is not believed");
  }
  {
    // Another tab picked after typing: the note is not about that one.
    const t = await open();
    t.server.refuse = true; t.server.cut(); t.server.resumable = null;
    await t.wait(1000);
    t.type("rm x");
    t.server.refuse = false;
    t.choose("bbbb0002");
    await t.wait(100);
    t.server.cut();
    await t.wait(3000);
    eq([t.connected(), t.page.notes], ["bbbb0002", []], "typed while away, then another tab picked: no note there, nor after a later break");
  }
  {
    // (Nor what is typed before the session is there for the first time, as ever.)
    const t = await open({ start: false });
    t.api.connect();
    t.type("l");
    await t.wait(10);
    t.type("s");
    eq(t.server.inputs, [["aaaa0001", "s"]], "typed before the first hello: not sent with the next key either");
  }

  // Hidden: no look until it is seen again, then at once.
  {
    const t = await open();
    t.server.up = false; t.server.cut(); t.server.resumable = null;
    await t.show(true);
    await t.wait(60000);
    t.server.up = true;
    const asked = t.server.attaches.length;
    await t.wait(60000);
    eq([t.connected(), t.server.attaches.length], [null, asked], "hidden: the page waits");
    await t.show(false);
    await t.wait(10);
    eq(t.connected(), "aaaa0001", "seen again: back at once, before any poll");
  }

  // Its shell ends while the connection is gone.
  {
    const t = await open();
    t.server.up = false; t.server.cut();
    await t.wait(2000);
    t.server.close("aaaa0001", "exit");
    t.server.up = true;
    await t.wait(60000);
    eq([t.api.state, t.page.load.error, t.page.sessionId], ["ended", "This session has ended.", "aaaa0001"], "ended while away: said");
    ok(!t.server.attaches.includes("bbbb0002"), "ended while away: no other tab is put in its place");
    eq([t.api.sendInput("rm -rf x\r", true), t.server.inputs], [false, []], "ended while away: what is typed reaches no tab");
    const asked = t.server.attaches.length;
    await t.wait(60000);
    t.api.retryNow();
    await t.wait(1000);
    eq(t.server.attaches.length, asked, "ended while away: nothing is asked for any more");
    t.choose("bbbb0002");
    await t.wait(10);
    eq([t.connected(), t.api.state], ["bbbb0002", ""], "ended while away: the user's choice is opened");
  }

  {
    // The tab picked then cannot be reached at first.
    const t = await open();
    t.server.cut();
    t.server.close("aaaa0001", "exit");
    await t.wait(2000);
    t.server.refuse = true;
    t.choose("bbbb0002");
    await t.wait(40000);
    eq([t.api.state, t.api.seat.id], ["lost", "bbbb0002"], "ended, and the tab picked then is out of reach: that one is waited for");
    t.server.refuse = false;
    await t.wait(6000);
    eq(t.connected(), "bbbb0002", "…and opened when it can be");
  }

  // …or right after it is back, before the user goes on in it.
  {
    const t = await open();
    t.server.cut();
    await t.wait(1000);
    eq([t.connected(), t.api.back], ["aaaa0001", true], "back: not gone on in yet");
    t.server.close("aaaa0001", "exit");
    await t.wait(10000);
    eq([t.api.state, t.page.sessionId, t.server.attaches.includes("bbbb0002")], ["ended", "aaaa0001", false], "ended right after: said, and no other tab");
  }
  {
    const t = await open();
    t.server.cut();
    await t.wait(1000);
    t.api.sendInput("exit\r", true);
    eq(t.api.back, false, "back: gone on in");
    t.server.close("aaaa0001", "exit");
    await t.wait(10);
    eq([t.api.state, !!t.page.closedTabPending], ["", true], "ended in front of the user: the neighbour takes over, as ever (FR-49)");
  }
  {
    const t = await open();
    t.server.cut();
    await t.wait(1000);
    t.api.sendInput("\x1b[I", false, true);
    eq(t.api.back, true, "back: what the page sends by itself is not the user going on");
  }

  {
    // After a restart of the server too: the new shell ends at once.
    const t = await open();
    t.server.up = false; t.server.cut(); t.server.resumable = null;
    await t.wait(20000);
    t.server.up = true; t.server.tab("aaaa0001").run = "run-a2";
    await t.wait(6000);
    eq([t.connected(), t.api.back], ["aaaa0001", true], "back with a new shell: not gone on in yet");
    t.server.close("aaaa0001", "exit");
    await t.wait(6000);
    eq([t.api.state, t.server.attaches.includes("bbbb0002")], ["ended", false], "…and ended: said, and no other tab");
  }

  // Not in the list for a while, and not among the past sessions.
  {
    const t = await open();
    const [mine, other] = t.server.tabs;
    t.server.cut(); t.server.resumable = null;
    t.server.tabs = [other];
    await t.wait(90000);
    eq([t.api.state, t.api.why, t.page.sessionId, t.page.load.error], ["lost", "absent", "aaaa0001", "The server does not list this tab now."], "not listed: the page stays, and says so");
    ok(!t.server.attaches.includes("bbbb0002") && !t.server.attaches.includes("new"), "not listed: no other tab, no new shell");
    t.server.tabs = [mine, other];
    await t.wait(6000);
    eq(t.connected(), "aaaa0001", "listed again: back");
  }

  // 503, and a tab without a shell.
  {
    const t = await open();
    t.server.cut(); t.server.resumable = null;
    t.server.status = 503;
    await t.wait(60000);
    eq([t.api.state, t.page.load.error], ["lost", "The server is not ready yet."], "503: waited for, and said");
    t.server.up = false;
    await t.wait(6000);
    eq(t.page.load.error, "The server did not answer.", "…then silent: said as it is now");
    t.server.up = true;
    await t.wait(6000);
    eq(t.page.load.error, "The server is not ready yet.", "…and 503 again");
    t.server.status = 200;
    t.server.tab("aaaa0001").alive = false;
    await t.wait(10000);
    eq([t.connected(), t.api.why], [null, "stopped"], "start pending: the page waits with the last screen");
    {
      const u = await open();
      u.server.cut(); u.server.resumable = null;
      u.server.tab("aaaa0001").alive = false;
      await u.wait(1000);
      u.api.retryNow();
      await u.wait(100);
      eq(u.connected(), "aaaa0001", "start pending: Try again opens it as it is");
    }
    ok(!t.server.attaches.includes("bbbb0002"), "start pending: no other tab");
    t.server.tab("aaaa0001").alive = true;
    await t.wait(6000);
    eq(t.connected(), "aaaa0001", "started: back");
  }

  // A server that does not answer at all: each request outlasts the poll.
  {
    const t = await open();
    const [mine, other] = t.server.tabs;
    t.server.cut(); t.server.resumable = null;
    t.server.tabs = [other];
    await t.wait(30000);
    eq(t.page.load.error, "The server does not list this tab now.", "not listed, then silence: what it said last");
    t.server.silent = true;
    await t.wait(20000);
    eq(t.page.load.error, "The server did not answer.", "…is not said any longer");
    t.server.silent = false; t.server.tabs = [mine, other];
    await t.wait(6000);
    eq(t.connected(), "aaaa0001", "…and back");
  }
  {
    // A request that fails late does not cover what a newer one said.
    const t = await open();
    t.server.refuse = true; t.server.cut(); t.server.resumable = null;
    await t.wait(30000);
    t.server.tabs = [t.server.tabs[1]];
    t.server.silent = true;
    t.api.refreshSessions();
    t.server.silent = false;
    await t.api.refreshSessions();
    await t.wait(100);
    eq(t.page.load.error, "The server does not list this tab now.", "a newer answer is shown");
    t.page.document.hidden = false;
    const said = [];
    const fail = t.page.loadFail;
    t.page.loadFail = (error, note) => { said.push(error); fail(error, note); };
    await t.wait(9000);
    ok(said.every((e) => e === "The server does not list this tab now."), "…and an older request that fails after it changes nothing (" + said + ")");
  }

  {
    // (Nor what the last of the quick tries said.)
    const t = await open();
    t.server.refuse = true; t.server.cut(); t.server.resumable = null;
    await t.wait(9800);
    t.server.silent = true; // (the polls at 10 s and 15 s; the last quick try is at 15.5 s)
    await t.wait(5400);
    t.server.silent = false; t.server.tabs = [t.server.tabs[1]];
    const said = [];
    const fail = t.page.loadFail;
    t.page.loadFail = (error, note) => { said.push(error); fail(error, note); };
    await t.wait(4500);
    eq([...new Set(said)], ["The server does not list this tab now."], "an older request that fails after the last quick try changes nothing");
  }

  // A tab whose shell outlives the server: only the same start.
  for (const [name, change] of [["another start", (s) => { s.run = "run-x"; }], ["another assignment", (s) => { s.assignment = "x"; }], ["a server that does not tell", (s) => { delete s.run; }]]) {
    const t = await open({ server: { tabs: [{ id: "aaaa0001", name: "one", alive: true, run: "run-a", assignment: 0, kept: true }] } });
    t.server.up = false; t.server.cut(); t.server.resumable = null;
    await t.wait(3000);
    change(t.server.tab("aaaa0001"));
    t.server.up = true;
    const asked = t.server.attaches.length;
    await t.wait(60000);
    eq([t.connected(), t.api.why, t.server.attaches.length], [null, "other", asked], "kept, " + name + ": not gone back to by itself, not even asked for");
    t.api.retryNow();
    await t.wait(1000);
    eq(t.connected(), "aaaa0001", "kept, " + name + ": opened when the user asks");
  }
  {
    // It changed between the list and the hello.
    const t = await open({ server: { tabs: [{ id: "aaaa0001", name: "one", alive: true, run: "run-a", assignment: 0, kept: true }] } });
    t.server.cut(); t.server.resumable = null;
    t.server.hello = (tab) => ({ ...tab, run: "run-late" });
    await t.wait(700);
    eq([t.connected(), t.page.ws, t.api.why], [null, null, "other"], "kept, another start by the time of the hello: let go");
    eq(t.api.sendInput("x", true), false, "…and nothing is typed into it");
    t.server.hello = null;
    await t.wait(6000);
    eq(t.connected(), "aaaa0001", "…the poll finds the right one again");
  }
  {
    const t = await open({ server: { tabs: [{ id: "aaaa0001", name: "one", alive: true, run: "run-a", assignment: 0, kept: true }] } });
    t.server.up = false; t.server.cut(); t.server.resumable = null;
    await t.wait(200000);
    t.server.up = true;
    await t.wait(6000);
    eq(t.connected(), "aaaa0001", "kept, the same start after 200 s: back by itself");
  }
  for (const told of [false, true]) {
    // The user closes it here, on the way back or just after it.
    const t = await open();
    t.server.cut(); t.server.resumable = null;
    t.server.reads = !told;
    await t.wait(700);
    eq([!!t.page.ws, t.api.back], [true, told], "on the way back" + (told ? ", and there" : ""));
    t.api.closing = "aaaa0001";
    t.server.close("aaaa0001", "tab");
    await t.wait(10);
    eq([t.api.state === "ended", !!t.page.closedTabPending], [false, true], "closed from this window: the neighbour takes over");
  }
  {
    // Closed elsewhere while this page waits for its hello.
    const t = await open();
    t.server.cut(); t.server.resumable = null;
    t.server.reads = true;
    await t.wait(700);
    eq([!!t.page.ws, t.api.state], [true, "lost"], "connected, and not told of the tab yet");
    t.server.close("aaaa0001", "tab");
    await t.wait(20000);
    eq([t.page.sessionId, t.api.state, t.page.load.error], ["aaaa0001", "ended", "This session has ended."], "closed before its hello came: said, and no other tab in its place");
  }

  {
    // The user has its shell started anew (BT-011 FR-14): the page follows.
    for (const seen of [true, false]) {
      const t = await open({ server: { tabs: [{ id: "aaaa0001", name: "one", alive: true, run: "run-a", assignment: 0, kept: true }] } });
      t.server.tab("aaaa0001").restarting = true;
      if (seen) await t.api.refreshSessions(); // (as "tabs_moved" has it done)
      t.server.cut(); t.server.resumable = null;
      if (!seen) await t.wait(600);
      Object.assign(t.server.tab("aaaa0001"), { restarting: false, run: "run-b", assignment: "x" });
      await t.wait(9000);
      eq(t.connected(), "aaaa0001", "kept, restarted by the user (" + (seen ? "seen before" : "seen after") + " the break): the new shell is shown");
    }
    for (const run of ["run-a", "run-b"]) {
      // (Over while the page stayed connected.)
      const t = await open({ server: { tabs: [{ id: "aaaa0001", name: "one", alive: true, run: "run-a", assignment: 0, kept: true }] } });
      t.server.tab("aaaa0001").restarting = true;
      await t.api.refreshSessions();
      Object.assign(t.server.tab("aaaa0001"), { restarting: false, run });
      await t.api.refreshSessions();
      eq([t.api.seat.any, t.api.seat.run], [false, run], "kept, a restart that is over (" + run + "): that start only, from then on");
    }
  }

  // The user picks another tab while the page is looking.
  {
    const t = await open();
    t.server.cut(); t.server.resumable = null;
    let go;
    t.page.slow = new Promise((r) => { go = r; });
    await t.wait(600); // (the look is on its way, and its answer is not)
    t.page.slow = null;
    t.choose("bbbb0002");
    await t.wait(10);
    go();
    await t.wait(20000);
    eq([t.connected(), t.page.sessionId, t.server.attaches.filter((x) => x === "bbbb0002").length], ["bbbb0002", "bbbb0002", 1], "another tab chosen meanwhile: the late answer is void");
  }
  {
    // …and while it asks whether the tab is a past session.
    const t = await open();
    t.server.cut();
    t.server.close("aaaa0001", "exit");
    let go;
    const ask = t.page.refreshPast;
    t.page.refreshPast = async () => { await new Promise((r) => { go = r; }); return ask(); };
    await t.wait(600);
    t.choose("bbbb0002");
    await t.wait(10);
    go();
    await t.wait(1000);
    eq([t.connected(), t.api.state, t.page.load, t.page.status], ["bbbb0002", "", null, "connected — two"], "another tab chosen while the past sessions are asked for: it is not taken away again");
  }
  {
    // Past sessions that take longer than the poll's five seconds.
    const t = await open();
    t.server.up = false; t.server.cut();
    await t.wait(20000);
    t.server.close("aaaa0001", "exit");
    t.server.up = true;
    const ask = t.page.refreshPast;
    t.page.refreshPast = () => new Promise((r) => t.page.setTimeout(() => r(ask()), 7000));
    await t.wait(15000);
    eq(t.api.state, "ended", "a slow answer about the past sessions is waited for");
  }
  {
    // A list that asks for the restore to be looked at first.
    const t = await open();
    t.server.held = true; t.server.cut(); t.server.resumable = null;
    let shown = 0;
    t.page.document.getElementById = (id) => ({ appendChild() {}, showModal() { shown++; } });
    t.page.document.createElement = () => ({});
    await t.wait(60000);
    eq([shown, t.connected(), t.server.attaches.length], [1, null, 1], "restore on hold: shown once, nothing attached");
  }
  // One connection at a time, whatever overlaps.
  {
    const t = await open();
    t.server.up = false; t.server.cut(); t.server.resumable = null;
    await t.wait(40000);
    t.server.up = true;
    await t.show(true); await t.show(false); await t.show(true); await t.show(false);
    t.api.refreshSessions(); t.api.refreshSessions();
    await t.wait(10000);
    eq([t.connected(), t.sockets.filter((s) => s.readyState < 2).length], ["aaaa0001", 1], "looks that overlap end in one connection");
  }
  // The connection is refused while the list is answered.
  {
    const t = await open();
    t.server.refuse = true; t.server.cut(); t.server.resumable = null;
    await t.wait(300000);
    ok(/^Nothing typed here is sent/.test(t.page.load.note), "refused for 5 minutes: it says that nothing typed is sent (" + t.page.load.note + ")");
    ok(t.server.attaches.length > 20 && t.server.attaches.every((id) => id === "aaaa0001"), "refused for 5 minutes: still tried, for the same tab (" + t.server.attaches.length + " tries)");
    t.server.refuse = false;
    await t.wait(6000);
    eq(t.connected(), "aaaa0001", "let in again: back");
  }

  // An update that was announced goes as before (BT-002 FR-32).
  {
    const t = await open();
    t.sockets[0].say({ type: "updating" });
    t.server.up = false; t.server.cut(); t.server.resumable = null;
    await t.wait(170000);
    eq([t.api.updating, t.page.sessionId], [true, "aaaa0001"], "update: waited for");
    t.server.up = true; t.server.tab("aaaa0001").run = "run-a2";
    await t.wait(1500);
    eq(t.connected(), "aaaa0001", "update: back within a second or so");
  }
  {
    const t = await open();
    t.sockets[0].say({ type: "updating" });
    t.server.up = false; t.server.cut(); t.server.resumable = null;
    await t.wait(400000);
    t.server.up = true;
    await t.wait(6000);
    eq(t.connected(), "aaaa0001", "update that took longer than it is waited for: back all the same");
  }

  // The sign-in ran out: asked for again, and the page after it goes back.
  {
    const kept = {};
    const storage = { getItem: (k) => kept[k] ?? null, setItem: (k, v) => { kept[k] = v; }, removeItem: (k) => { delete kept[k]; } };
    const tabs = () => [{ id: "aaaa0001", name: "one", alive: true, run: "run-a", assignment: 0, kept: true }, { id: "bbbb0002", name: "two", alive: true, run: "run-b", assignment: 0 }];
    const t = await open({ storage, server: { tabs: tabs() } });
    t.server.cut(); t.server.resumable = null; t.server.status = 401;
    await t.wait(1000);
    ok(t.page.signedOut > 0 && !t.server.attaches.includes("bbbb0002"), "401: the sign-in is asked for");
    t.api.seatKeep(); // (as notLetIn does)
    for (const [name, run, want] of [["the same start", "run-a", "aaaa0001"], ["another start", "run-z", null]]) {
      const again = { ...kept };
      const s = { getItem: (k) => again[k] ?? null, setItem: storage.setItem, removeItem: (k) => { delete again[k]; } };
      const u = await open({ storage: s, start: false, server: { tabs: tabs() } });
      u.server.tab("aaaa0001").run = run;
      const before = u.api.seatTake();
      u.api.seatSet(before); u.api.seatSay("lost", "");
      u.api.connect();
      await u.wait(30000);
      eq([u.connected(), Object.keys(again)], [want, []], "signed in again, " + name + ": " + (want ? "back" : "held"));
    }
  }

  // A page opened on an id that is gone has shown nothing: it lands on an open tab.
  {
    const t = await open({ start: false });
    t.page.sessionId = "dead0000";
    t.api.connect();
    await t.wait(10000);
    eq(t.connected(), "aaaa0001", "opened on an id that is gone: an open tab, as before");
  }

  // A side pane: it shows its tab and no other, and says when it has lost it.
  {
    const t = await open({ pane: true, start: false });
    t.api.seatSet(t.api.seatTake());
    t.api.connect();
    await t.wait(10);
    t.server.up = false; t.server.cut();
    await t.wait(1000);
    eq(t.page.outer.at(-1), { type: "away", id: "aaaa0001", away: true }, "pane: the page around it is told");
    t.server.close("aaaa0001", "exit");
    t.server.up = true;
    await t.wait(20000);
    eq([t.api.state, t.server.attaches.includes("bbbb0002"), t.page.outer.at(-1).away], ["ended", false, true], "pane: ended — it stays, on no other tab");
  }
  {
    const t = await open({ pane: true, start: false });
    t.api.seatSet(t.api.seatTake());
    t.api.connect();
    await t.wait(10);
    t.server.cut();
    await t.wait(1000);
    t.api.sendInput("x", true);
    eq([t.connected(), t.page.outer.at(-1).away], ["aaaa0001", false], "pane: back and gone on in — closed again as any pane is");
  }

  // The page around a side pane: the pane stays while it has something to
  // say, or what is typed would go to the tab on the left.
  {
    const code = cut("function closeSide(refocus) {", "function focusSide() {") + cut("function sideKeep() {", "function paintSplitControl() {") +
      "const heard = " + cut('(e) => {\n  const msg = e.data;\n  if (e.origin', "\nif (PANE) ime.addEventListener").replace(/\);\s*$/, ";");
    const frame = {};
    const outer = {
      sideId: "bbbb0002", sideAway: false, sideWanted: null, sessionId: "aaaa0001", PANE: false, SIDE_KEY: "k", location: { origin: "o" }, window: { focus() {} },
      sessionList: [{ id: "aaaa0001" }, { id: "bbbb0002" }], sideFrame: { contentWindow: frame }, document: { activeElement: null }, ime: { focus() {} },
      sessionStorage: { removeItem() {} }, sidePane: { classList: { remove() {} } }, panesEl: { classList: { remove() {} } }, paneSplit: {}, splitBtn: { setAttribute() {} },
      sidePaneCan: (list, shown, id) => id !== shown && list.some((s) => s.id === id),
    };
    for (const name of ["applySplit", "paintTabMarks", "paintSide", "runTabKey", "refreshSessions", "paintSideFocus", "openSide"]) outer[name] = () => {};
    const o = new Function("o", "with (o) { " + code + "\nreturn { sideKeep, heard }; }")(outer);
    const say = (msg, source = frame) => o.heard({ origin: "o", source, data: { bt: "pane", ...msg } });
    say({ type: "away", id: "bbbb0002", away: true });
    outer.sessionList = [{ id: "aaaa0001" }];
    o.sideKeep();
    eq(outer.sideId, "bbbb0002", "around a pane: it stays while its tab is away");
    say({ type: "away", id: "bbbb0002", away: false }, {});
    o.sideKeep();
    eq(outer.sideId, "bbbb0002", "around a pane: only the pane itself says so");
    say({ type: "away", id: "bbbb0002", away: false });
    o.sideKeep();
    eq([outer.sideId, outer.sideAway], [null, false], "around a pane: it goes with its tab otherwise");
  }

  if (failures) { console.error("\n" + failures + " FAILED"); process.exit(1); }
  console.log("\nALL RECOVERY TESTS PASSED");
})().catch((e) => { console.error("FAIL: " + (e && e.stack || e)); process.exit(1); });
