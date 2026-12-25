// The page across a self-update (Issue #81; BT-002 FR-32, FR-33; BT-004
// FR-13), in a real browser against a real install.
//
//   node update-ui.js <http://host:port> <token> <new version> [failed]
//
// Started by `rust/tests/update_e2e.rs`, which sets everything else up: an
// install with the old version running, a release service that offers the
// new one. The sessions run the machine's PowerShell, as a user's do, or on
// POSIX the bash that the caller gave a prompt of its own.
//
// The page opens two tabs and types into each. The update is then applied
// through the server's endpoint, as the command line does. The page must
// say that an update is under way, keep both tabs under their ids, come
// back by itself to the tab it was on, and show the history and a shell
// that answers.
//
// How the restore line renders is reported, not asserted — as in U17 of
// ui.js: the line's boundary homes the cursor, so on the page it is
// written over the screen's second and third row. Each tab therefore runs
// two commands, and the second one's output is the history looked for.
//
// With `failed`, the caller has arranged for the update to fail: the page
// must come back just the same, on the old version.
//
// Exit code 0: everything held. 1: a check failed (the reason is printed).
'use strict';

const { sleep } = require('./lib');
const { launchBrowser, allLines, tabs, waitTabs, attached, runInTab, RESTORE_LINE } = require('./ui');

const [base, token, wanted, mode] = process.argv.slice(2);
const failed = mode === 'failed';

function check(ok, what) {
  if (!ok) throw new Error(what);
}

async function api(method, path, body) {
  const res = await fetch(`${base}${path}`, {
    method,
    headers: { authorization: `Bearer ${token}`, 'content-type': 'application/json' },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  let json = null;
  try { json = await res.json(); } catch (_) { /* no body */ }
  return { status: res.status, json };
}

async function waitLine(page, line, what) {
  const deadline = Date.now() + 30000;
  let last = [];
  while (Date.now() < deadline) {
    last = await allLines(page);
    if (last.includes(line)) return last;
    await sleep(100);
  }
  throw new Error(`${what}: no line reading "${line}"; the screen: ${JSON.stringify(last.filter((l) => l))}`);
}

// Run `echo` in the attached tab so that `word` is printed on a line of
// its own (the command line itself spells it in two halves).
function say(page, word) {
  const half = Math.ceil(word.length / 2);
  return runInTab(page, `echo ('${word.slice(0, half)}'+'${word.slice(half)}')`, word);
}

async function main() {
  const browser = await launchBrowser();
  try {
    const page = await browser.newPage({ viewport: { width: 1200, height: 800 } });
    const pageErrors = [];
    page.on('pageerror', (e) => pageErrors.push(String(e.message)));
    await page.goto(`${base}/?token=${encodeURIComponent(token)}&session=new`);

    // Two tabs, each with something on its screen.
    const first = await attached(page, null);
    await say(page, 'tabone');
    await say(page, 'oneagain');
    await page.click('#new');
    const second = await attached(page, null, first);
    await waitTabs(page, (t) => t.length === 2 && t[1].active);
    await say(page, 'tabtwo');
    await say(page, 'twoagain');
    const before = (await tabs(page)).map((t) => [t.id, t.text]);

    // Everything the connection status announces from here on.
    await page.evaluate(() => {
      window.__said = [];
      window.__exited = false;
      const row = document.getElementById('tabs');
      new MutationObserver(() => {
        if (row.querySelector('.tab.exited')) window.__exited = true;
      }).observe(row, { childList: true, subtree: true, attributes: true, attributeFilter: ['class'] });
      const status = document.getElementById('connection');
      new MutationObserver(() => window.__said.push(status.textContent)).observe(status, { childList: true });
    });

    // Apply, as the command line does: ask, then go on with the ticket.
    const asked = await api('POST', '/update/apply', {});
    check(asked.json && asked.json.state === 'confirm', `apply did not ask for confirmation: ${JSON.stringify(asked)}`);
    check(asked.json.ticket.sessions.length === 2, `the ticket lists ${asked.json.ticket.sessions.length} sessions`);
    const went = await api('POST', '/update/apply', { version: asked.json.version, ticket: asked.json.ticket.token });
    check(went.status === 202, `apply did not go on: ${JSON.stringify(went)}`);

    // The page says so…
    await page.waitForFunction(() => window.__said.some((s) => s.startsWith('updating')), null, { timeout: 30000 });
    // …and comes back by itself, to the tab it was on.
    const serving = failed ? await versionBefore : wanted;
    const deadline = Date.now() + 120000;
    for (;;) {
      let version = null;
      try { version = (await api('GET', '/version')).json.version; } catch (_) { /* nobody answers right now */ }
      const back = await page.evaluate((id) =>
        sessionId === id && ws && ws.readyState === 1 && !serverUpdating() && document.getElementById('connection').textContent.startsWith('connected'), second);
      if (version === serving && back) break;
      check(Date.now() < deadline, `the page did not come back to ${second} on v${serving}; it says: ${JSON.stringify(await page.evaluate(() => [sessionId, document.getElementById('connection').textContent, window.__said]))}`);
      await sleep(200);
    }

    check(!await page.evaluate(() => window.__exited), 'a tab was shown as exited during handover');
    const said = await page.evaluate(() => window.__said);
    // Never "no such session", never an error, never given up on.
    check(!said.some((s) => /^error|no such session|no session/.test(s)), `the page reported a failure on the way: ${JSON.stringify(said)}`);
    check(await page.evaluate(() => fallbackCount === 0 && !deadSession), 'the page counted the update as a lost session');
    // The same tabs, same ids, same names, same order — each alive.
    const after = await tabs(page);
    check(JSON.stringify(after.map((t) => [t.id, t.text])) === JSON.stringify(before), `the tabs changed: ${JSON.stringify(after)} (were ${JSON.stringify(before)})`);
    check(after.every((t) => t.state === 'live') && after[1].active, `a tab is not a live tab: ${JSON.stringify(after)}`);
    check(new URL(page.url()).searchParams.get('session') === second, `the address bar names ${page.url()}`);
    // No session was started in place of one, none became a past session.
    const listed = (await api('GET', '/sessions')).json;
    check(listed.length === 2 && listed.every((s) => s.alive), `the server lists ${JSON.stringify(listed)}`);
    const past = (await api('GET', '/past-sessions')).json;
    check(past.sessions.length === 0, `a tab became a past session: ${JSON.stringify(past)}`);

    // The history is there, the restore line at most once, and the shell
    // answers.
    const markers = [];
    for (const [id, typed] of [[second, 'twoagain'], [first, 'oneagain']]) {
      if (id === first) {
        await page.click(`#tabs .tab[data-id="${first}"]`);
        await attached(page, first);
      }
      const lines = await waitLine(page, typed, `tab ${id} after the update: its history`);
      await sleep(1500);
      const shown = (await allLines(page)).filter((l) => l === RESTORE_LINE).length;
      check(shown <= 1, `tab ${id} shows the restore line ${shown} times: ${JSON.stringify(lines.filter((l) => l))}`);
      markers.push(shown);
      await say(page, `after${typed}`);
      check((await allLines(page)).includes(typed), `tab ${id}: the history went away when the shell was used`);
    }
    check(pageErrors.length === 0, `the page raised script errors: ${JSON.stringify(pageErrors)}`);
    console.log(JSON.stringify({ ok: true, tabs: before, restore_lines_rendered: markers, said }));
  } finally {
    await browser.close().catch(() => {});
  }
}

// The version that answers before the update: what a failed update comes back to.
const versionBefore = api('GET', '/version').then((r) => r.json.version);

main().then(() => process.exit(0), (e) => {
  console.error(`update-ui: ${e.message}`);
  process.exit(1);
});
