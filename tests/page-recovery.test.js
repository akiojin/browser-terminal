// The page's way back to its tab when the connection breaks (BT-009
// FR-50, Issue #365), run against a server made up here.
//
// The code is the page's own, cut out of src/ui.html as it stands: the
// recovery, connect(), sendInput(), leaveClosedTab() and retryNow(). What
// they use of the rest of the page is given below by name — a name that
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
  cut("function sendInput(data, typed, auto) {", "function sendResize(cols, rows) {") +
  cut("function leaveClosedTab(sock) {", "function landAfterClose() {") +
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
        const hello = server.hello ? server.hello(tab) : tab;
        this.say({ type: "session", id: tab.id, name: tab.name, alive: hello.alive, run: hello.run, assignment: hello.assignment, kept: hello.kept, replay_bytes: 0 });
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
    PANE: !!options.pane, outer: [], toOuter(m) { page.outer.push(m); },
    sessionId: "aaaa0001", token: "", newSessionWanted: false, newProfile: null, newCwdOf: null, newGroup: null,
    ws: null, inputSocket: null, lastHello: null, sessionList: [], pastList: [], pastSupported: true, pastPreviewOff: false,
    load: null, term: { cols: 80, rows: 24, feed: noop, setHistoryStart: noop }, viewOffset: 0, screenSession: "aaaa0001",
    currentLabel: "", currentUserName: null, currentCwd: "", activeToSay: null, ime: { value: "", focus: noop },
    castIds: new Set(), castSupported: false, sayTyped: false, boxSel: null, olderAsked: false, errorAlertArmed: false,
    closeFailureText: null, lastErrorText: "", awaitingReplay: false, replayRestored: false, olderAfterAttach: null, helloHistory: { from: 0, oldest: 0 },
    closedTabPending: null, sessionListShown: 0, sessionListSeq: 0, LAST_SESSION_KEY: "last",
    status: "", setStatus(text) { page.status = text; },
    loadFail(error, note) { if (!page.load || page.load.state !== "failed") page.load = { state: "failed", error: "", note: "" }; if (!page.load.error) page.load.error = error; if (note !== undefined) page.load.note = note; },
    loadDone() { page.load = null; }, loadReset() { page.load = null; }, loadUpdating() { page.load = { state: "busy", updating: true }; },
    authQuery: () => "", signedOut: 0, notLetIn() { page.signedOut++; },
    async fetchWithin(url) {
      if (page.slow) await page.slow;
      if (!server.up) throw new Error("unreachable");
      if (server.status !== 200) return answer(server.status, server.updating ? { updating: true } : {});
      if (url.startsWith("/past-sessions")) return answer(200, { sessions: server.past });
      server.lists++;
      return answer(200, server.tabs, server.held ? { "x-bt-restore-pending": "1" } : {});
    },
    async refreshPast() { try { const r = await page.fetchWithin("/past-sessions"); if (!r.ok) return false; page.pastList = (await r.json()).sessions; return true; } catch { return false; } },
    // (The poll of the list, as refreshSessions does it.)
    async refreshSessions() {
      const gen = api.attachGen;
      try { const r = await page.fetchWithin("/sessions"); if (!r.ok) return false; page.sessionList = await r.json(); api.seatPolled(page.sessionList, gen); return true; } catch { return false; }
    },
    historyPositions: () => ({ from: 0, oldest: 0 }), pickRecoverySession: null, measure: () => ({ cols: 80, rows: 24 }),
    headerControlFocused: () => false, updateRecovery: () => "", inView: () => true, viewLanding: (list) => (list[0] || {}).id || null,
    errorBarAfterEvent: () => "", newScreen: () => page.term, castTargets: () => [], castEligible: () => true,
    readOnlySession: () => false, ownsLock: () => false, tabAfterClose: () => null, liveGroups: () => [], showedNone: 0,
  };
  for (const name of ["loadBegin", "loadStep", "paintLoading", "requestRender", "loadProfiles", "noteActive", "rememberView", "setCwd", "updateTitle", "applyErrorBar",
    "resetOutputQueue", "keepScreen", "cancelOlder", "noteHistoryHello", "sendResize", "showScreen", "paintHistoryBar", "renderTabs", "enqueueAction", "takeOutput",
    "tabNote", "noteUpdateNotice", "pasteAnswered", "boxClear", "paintCast", "noteHistoryRetention", "noteHistoryLost"]) page[name] = noop;
  const helpers = new Function(HELPERS + "\nreturn { pickRecoverySession, reconnectDelayMs, seatSame, seatVerdict, seatNotice };")();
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
    "\nreturn { connect, retryNow, sendInput, seatSet, seatTake, seatKeep, seatUsed, seatPolled, seatSay, fallbackAttach, dropSocket, get attachGen() { return attachGen; }," +
    " get seat() { return seat; }, get state() { return seatState; }, get why() { return seatWhy; }, get back() { return seatBack; }, get slow() { return seatSlow; }, get updating() { return serverUpdating(); } }; }")(scope);
  // The page polls the list every five seconds, seen or not.
  timers.set(nextTimer++, { at: now + 5000, every: 5000, run: () => { page.refreshSessions(); } });
  const choose = (id) => { api.seatSet({ id, shown: false }); page.sessionId = id; page.errorAlertArmed = true; api.connect(); };
  const connected = () => (page.ws && page.ws.readyState === 1 && page.inputSocket === page.ws ? page.ws.tab : null);
  const show = async (hidden) => { page.document.hidden = hidden; for (const f of page.document.listeners) f(); await settle(); };
  if (options.start !== false) { api.connect(); await wait(10); }
  return { server, page, api, wait, choose, connected, show, sockets };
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
    for (const why of ["ended", "other", "restarting", "stopped", "absent", "starting", "silent", ""]) {
      const n = h.seatNotice(why, true);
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
    eq([t.connected(), t.api.state, t.page.load], ["aaaa0001", "", null], "break: back on the same tab, nothing left to say");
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
    t.server.status = 200;
    t.server.tab("aaaa0001").alive = false;
    await t.wait(10000);
    eq([t.connected(), t.api.why], [null, "stopped"], "start pending: the page waits with the last screen");
    ok(!t.server.attaches.includes("bbbb0002"), "start pending: no other tab");
    t.server.tab("aaaa0001").alive = true;
    await t.wait(6000);
    eq(t.connected(), "aaaa0001", "started: back");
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
  // One connection at a time, whatever overlaps.
  {
    const t = await open();
    t.server.up = false; t.server.cut(); t.server.resumable = null;
    await t.wait(40000);
    t.server.up = true;
    await t.show(true); await t.show(false); await t.show(true); await t.show(false);
    t.page.refreshSessions(); t.page.refreshSessions();
    await t.wait(10000);
    eq([t.connected(), t.sockets.filter((s) => s.readyState < 2).length], ["aaaa0001", 1], "looks that overlap end in one connection");
  }
  // The connection is refused while the list is answered.
  {
    const t = await open();
    t.server.refuse = true; t.server.cut(); t.server.resumable = null;
    await t.wait(300000);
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

  if (failures) { console.error("\n" + failures + " FAILED"); process.exit(1); }
  console.log("\nALL RECOVERY TESTS PASSED");
})().catch((e) => { console.error("FAIL: " + (e && e.stack || e)); process.exit(1); });
