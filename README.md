# browser-terminal

A tiny local web terminal: a small Node.js server runs a real shell on a PTY
and serves one web page, so you can operate that shell from a browser tab.

It was designed so that an AI agent can drive a terminal through a browser —
typing commands into a real terminal view and reading the output as real DOM
text — on machines where the agent cannot operate the OS terminal app
directly. Humans can of course use it as a plain browser terminal too.

- Runs on the Node.js you already have (18+, 20 LTS recommended). No other
  runtime to install. macOS / Windows / Linux.
- Multiple independent sessions: one browser tab = one terminal session.
  Sessions live on the server side, so closing a tab does not kill the shell;
  reopen the page and reattach, with the scrollback replayed.
- Sessions can be named (the **Rename** button in the header): the name
  leads the browser tab title — `name · shell-N` — so tabs stay
  distinguishable; unnamed sessions lead with their current folder name.
- Sessions persist across server restarts: names, working directories
  and scrollback are restored from `sessions.json` in the config dir,
  with a fresh shell per session (see "Session persistence" below).
- Output is rendered as DOM text (not a canvas). ANSI colors are supported,
  and the text itself stays in the DOM so it can be selected, searched and
  read reliably.
- Optional agent API (off by default): create sessions, inject commands, and
  read back a plain-text (ANSI-stripped) transcript with incremental `seq`
  offsets.

See [docs/design.md](docs/design.md) for the design notes (Japanese).

> An earlier Rust implementation is preserved on the `rust-impl` branch.

## Why this exists: terminal access for Muse

This tool was built for [Muse](https://muse.ai), Meta's personal AI agent.
Muse helps with work on the user's own machines, but two hard constraints
leave it with no way to run a shell command there:

- **Muse cannot operate terminal apps.** Its computer control explicitly
  excludes terminal and scripting apps (Terminal.app and the like), so even
  on a Mac it can otherwise see and control, there is no terminal it is
  allowed to type into.
- **Muse cannot reach the machine's localhost from its own browser.**
  Muse's cloud browser, and any fresh browser window it opens, runs in
  Muse's environment — `127.0.0.1` there is not the user's machine. The
  browser-terminal page only works when it is open inside the *user's own*
  browser, on the machine itself.

browser-terminal bridges that gap. Start the server on the machine and
open its page in the user's Chrome; from then on Muse can drive that
machine's terminal through the page, in either of two ways:

- **Through the Chrome extension** — Muse running on the user's Chrome
  works directly in the browser-terminal tab.
- **Through the desktop app** — Muse in the Mac app operates the user's
  Chrome (opening the browser-terminal tab itself) and works through it.

The access token is entered by the user: when the page asks for the
token, the user types it. Muse never holds or handles the token value.

## Security model

This tool exposes a shell. It is built to be safe by default:

- **Localhost only.** The server binds to `127.0.0.1`. There is no LAN or
  internet exposure in v1. Do not put it behind a public reverse proxy.
- **Token required everywhere.** The UI, the WebSocket and the API all
  require an access token (`Authorization: Bearer <token>` header, or
  `?token=` for the page/WebSocket). A token is generated on first run and
  stored in the config file, which is created with `0600` permissions.
  Treat the token like a password.
- **sudo is yours to type.** The server never stores, handles or injects
  passwords. If a command asks for a sudo password, the PTY presents the
  prompt and a human types the password at the terminal, as usual.
- **Audit log.** Every command line submitted (via the UI or the API) is
  appended with a timestamp to `audit.log` next to the config file.
  Command output is not logged.
- **Agent API is opt-in.** `/api/*` returns 404 unless `api_enabled = true`
  is set in the config.

## Install

### Easiest: let an AI agent do it

Paste this into Claude Code, Cursor, Codex or another coding assistant:

```
Set up browser-terminal on this machine for me: https://github.com/akiojin/browser-terminal — follow docs/install-prompt.md in that repository.
```

The prompt in [docs/install-prompt.md](docs/install-prompt.md) makes the agent
clone, install, start the server, verify it, and report back.

### Manual

#### 1. Prerequisites

- Node.js 18+ (20 LTS recommended), npm, and git. Check with
  `node --version` and `npm --version`.
- `npm install` pulls in `node-pty` (native PTY module). Prebuilt binaries
  cover common platforms; if one is unavailable for yours, the module builds
  from source and needs the usual native toolchain (macOS: Xcode Command
  Line Tools; Windows: Visual Studio Build Tools; Linux: make, g++,
  python3).

#### 2. Install

```sh
git clone https://github.com/akiojin/browser-terminal.git ~/tools/browser-terminal
cd ~/tools/browser-terminal
npm install
```

#### 3. Start

```sh
npm start
# or: node src/server.js [--config /path/to/config.toml]
```

On first run the server creates a config file (permissions `0600`) with a
generated access token, repairs the `node-pty` spawn-helper permissions if
needed, runs a one-shot PTY spawn self-check, and prints something like:

```
created config at /home/you/.config/browser-terminal/config.toml
pty spawn self-check: ok
browser-terminal listening on http://127.0.0.1:17337/?token=<your token>
config: /home/you/.config/browser-terminal/config.toml
```

- The URL contains your token. Treat it like a password: do not post it
  anywhere public. If you lose it, read the `token` value from the config
  file and open `http://127.0.0.1:17337/?token=<token>`.
- A startup line `repaired node-pty spawn-helper permissions: ...` is the
  automatic repair doing its job (see Troubleshooting) — not an error.
- If the startup log says `pty spawn self-check FAILED`, sessions will not
  start. Go to Troubleshooting before anything else.
- The server also starts the tray app (see [Tray app](#8-tray-app-macos-menu-bar--windows-system-tray)):
  a `tray: started with the server` line follows the listening line, and
  the tray ends when the server stops. A `tray: not started (...)` line
  instead says why not (disabled in config, `BT_NO_TRAY` set, or the
  tray's dependencies missing — run `npm install`). A tray that fails
  to start never takes the server down.
- To run it in the background instead: `nohup npm start > server.log 2>&1 &`

Config file location (default):

- Linux: `~/.config/browser-terminal/config.toml`
  (or `$XDG_CONFIG_HOME/browser-terminal/config.toml`)
- macOS: `~/Library/Application Support/browser-terminal/config.toml`
- Windows: `%APPDATA%\browser-terminal\config.toml`

The items you are most likely to touch are `port` (default `17337`),
`token`, and `api_enabled` (default `false`). The full list is in
[Configuration](#configuration) below. Changes need a server restart.

#### 4. Verify (do not skip)

1. Open the printed URL in a browser tab. A shell prompt appears and you
   can type commands. That is the install working end to end.
2. The startup output contains `pty spawn self-check: ok` (POSIX; the
   self-check is skipped on Windows).
3. Optional, from a terminal — HTTP auth behaves as expected. Read the
   token from the config file first:

   ```sh
   curl -o /dev/null -w '%{http_code}\n' http://127.0.0.1:17337/
   # -> 401
   curl -o /dev/null -w '%{http_code}\n' -H "Authorization: Bearer <token>" http://127.0.0.1:17337/
   # -> 200
   curl http://127.0.0.1:17337/sessions -H "Authorization: Bearer <token>"
   # -> JSON list containing the session you opened in step 1
   ```

4. Optional, macOS / Linux — exercise the PTY spawn directly, from the
   cloned directory:

   ```sh
   node -e "const p=require('node-pty');const sh=process.env.SHELL||'/bin/sh';const t=p.spawn(sh,['-c','echo SPAWN_OK'],{name:'xterm-256color',cols:80,rows:24,cwd:process.env.HOME,env:process.env});t.onData(d=>process.stdout.write(d));t.onExit(e=>{console.log('EXIT',e.exitCode)})"
   ```

   Success = `SPAWN_OK` and `EXIT 0`.

If the page loads but stays "disconnected" with no prompt, session
creation is failing. The error stays visible in the page's error bar —
read it, check the startup log's self-check line, and see Troubleshooting.

Once it works: open the URL again in another tab (or use "New session")
for a second, independent terminal. Use the session dropdown to reattach
to an existing session; closing a tab does not kill its shell.

Shell used per session:

- macOS / Linux: `$SHELL`, falling back to zsh, then bash. Sessions are
  started as login + interactive shells, so login-shell startup files
  (`~/.zprofile`, `~/.bash_profile`, Homebrew's `shellenv`, ...) are read
  just like in a desktop terminal.
- Windows: `pwsh` if installed, otherwise Windows PowerShell (PTY via
  ConPTY, Windows 10 1809+).

#### 5. Stop

- Foreground: Ctrl+C in the terminal running `npm start`.
- Background: end the `node src/server.js` process, e.g.
  `pkill -f "src/server.js"` (macOS / Linux).
- Stopping the server ends the sessions' shells (and any programs
  running in them). The sessions themselves are restored on the next
  start — see "Session persistence" below.

#### 6. Update

browser-terminal is versioned (`version` in `package.json`) and
released through GitHub Releases. The tray app checks for a newer
release (every hour by default) and shows **Update available:
vX.Y.Z** in its menu when there is one. Nothing is downloaded or
restarted automatically — applying is always your click:

- From the tray menu: pick **Update available: vX.Y.Z**. The tray
  downloads the release bundle, verifies it, swaps the code in,
  restarts the server, and confirms the server reports the new
  version on `GET /version`. If the new server does not come up, the
  previous version is restored automatically. The tray then restarts
  itself into the new code. Once the new version has answered, the
  update is final, and the restart is settled separately: the same
  process must answer two checks about 10 seconds apart; if it does
  not, the start is retried once (through the login autostart unit
  when one is registered). If no server can be kept up, the update
  is still recorded as succeeded, and `node src/tray.js status`
  says `restart could not be confirmed` next to it — start the app
  again by hand; the restart steps (plan, PIDs, each check) are in
  `update.log` next to the config file. Note: restarting the server ends the
  shells and any programs running in them; the sessions (names, cwd,
  scrollback) are restored by the new server.
- Headless: `node src/tray.js update` checks, and
  `node src/tray.js update apply` applies the same way.

Automatic checks can be turned off in `config.toml`
(`update_check = false`; see Configuration). The release procedure
for maintainers is in [docs/releasing.md](docs/releasing.md).

From a git checkout you can still update by hand instead:

```sh
cd ~/tools/browser-terminal
npm run update
```

This is `git pull` and `npm install` as a single command. The install
step is part of the update, not an optional extra: new code can bring
new dependencies (the tray's `systray2`, for example), and a checkout
updated by pull alone leaves them missing — the tray then cannot
start. (The server notices this at startup and logs the remedy:
`tray: not started (systray2 is not installed; run \`npm install\` ...)`.)

Then restart the server.

#### 7. Run it as a background service (optional)

To start browser-terminal automatically at login, register it as a
per-user OS service:

```sh
cd ~/tools/browser-terminal
npm run service -- install     # write the unit file and load the service
npm run service -- status      # show whether the unit file is installed
npm run service -- uninstall   # unload the service and remove the unit
```

Add `--dry-run` to `install` / `uninstall` to print the unit file and
the commands without changing anything. On macOS this writes a
LaunchAgent (`~/Library/LaunchAgents/com.browser-terminal.plist`,
logs to `~/Library/Logs/browser-terminal.log`); on Linux a systemd user
unit (`~/.config/systemd/user/browser-terminal.service`, enabled with
`systemctl --user enable --now`). Windows is not automated — the
command prints Task Scheduler guidance instead. On Windows, use the
tray's **Start at login** (next section) instead: that route *is*
automated there.

#### 8. Tray app (macOS menu bar / Windows system tray)

The tray app keeps browser-terminal visible and controllable while it
resides in the background:

```sh
cd ~/tools/browser-terminal
npm run tray            # tray icon; no argument = GUI mode
```

The tray and the server are one application in one process:
`npm run tray` (or `npm start`, or the login autostart) starts the
server core in-process and attaches the tray icon to it. Starting
the app starts the server; **Quit stops the server and ends the
app** — there is no separate server process that keeps running
behind your back. There is only ever one instance: the first owns
the lock and later instances exit quietly. To run headless without
the tray, set `tray_enabled = false` in the config or `BT_NO_TRAY=1`
in the environment.

The tray icon itself is drawn by a small native helper process. If
that helper exits, the server is unaffected: the exit is recorded in
`tray.log` next to the config file and the tray is restarted once;
if the restart fails the app simply continues without a tray.
Tray-side failures (a menu action or refresh that throws) are
recorded in the same `tray.log` instead of taking the process down.

The menu shows whether the server is running (and on which port),
conveys it through the Start/Stop items (the inapplicable one is
greyed out) and offers:

- **Open in browser** — opens `http://127.0.0.1:17337/?token=<token>`
  in the default browser, reading the token from the config file, so
  no manual token entry is needed (also from a brand-new browser
  window, where no earlier tab holds the token).
- **Copy token** — copies the token to the clipboard.
- **Start server / Stop server** — when the OS service registration
  exists, these delegate to it (launchctl / Task Scheduler /
  systemd); otherwise the tray starts the server detached itself
  (logging to `server.log` next to the config file) and stops it
  directly. On Windows the detached start goes through the VBS
  launcher described below (`wscript.exe`, hidden): a node process
  spawned from a terminal stays attached to that terminal's
  console, so starting via the launcher is what keeps the app
  alive after the terminal is closed.
- **Start at login** — registers the OS unit to run the *tray app* at
  login (the tray then starts the server). On macOS / Linux this
  uses the same unit file as `npm run service`, so the two never
  register twice; a legacy registration that runs the server
  directly is converted to the tray one when you enable it from
  the tray. On Windows it creates a Task Scheduler logon task
  named `browser-terminal` whose action runs a small VBS launcher
  (`start-browser-terminal.vbs`, written next to the config file)
  through `wscript.exe` — Task Scheduler cannot hide a console
  window by itself, and the launcher starts node hidden and
  console-less. The wrapper file is written as UTF-16LE with a
  BOM — wscript decodes a BOM-less script as the system ANSI code
  page, which would garble an install path containing non-ASCII
  characters. If creating the task is refused (some machines
  deny `schtasks /create` by policy), it falls back to the
  per-user registry Run key
  (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, value
  `browser-terminal`) launching the same wrapper; either
  registration counts as on, turning it off removes both, and a
  Run-key-only registration is never treated as a service —
  Start/Stop use the direct detached start described above.
- **Update available: vX.Y.Z** — appears only when the periodic
  update check (GitHub Releases, every hour by default) finds a
  newer version. Picking it applies the update as described in
  "6. Update" above; while it runs the item reads **Updating…**.

The same actions are available headless (no GUI), which is also how
they are tested:

```sh
node src/tray.js status                 # state + version, without the token
node src/tray.js open                   # open in the default browser
node src/tray.js copy-token             # copy the token
node src/tray.js start | stop           # start (verifies the port answers) / stop the server
node src/tray.js autostart [on|off]     # show / set login autostart
node src/tray.js update                 # check for a newer release
node src/tray.js update apply           # download + install it
```

The tray is a thin frontend over `src/tray-core.js`, with the GUI
behind a swappable backend (`src/tray-protocol.js`). On macOS the
backend is a small native menu bar helper written in Swift
(`native/macos/BtTray.swift`, source in the repo), which Node drives
over a JSON-lines protocol. Release distributions bundle a universal
(arm64 + x86_64) build of it, produced by CI
(`.github/workflows/tray-helper-macos.yml`); from a plain checkout
the tray compiles the source locally with `swiftc` (part of the
Xcode Command Line Tools) into `~/.cache/browser-terminal/` and
reuses it until the source changes. Windows and Linux use
`systray2` (a single small library with prebuilt tray binaries —
no Electron); its bundled darwin helper is x86_64-only, which is
why macOS does not use it. The token is never printed or logged
by the tray.

The tray icon follows each platform's convention. On macOS it is
a *template image* (`assets/tray-icon-macos.png`): the glyph in a
rounded-rectangle frame (a tiny terminal window), black in the
alpha channel only, 36x36 px shown at 18x18 pt, which the
Swift helper marks `isTemplate = true` so the system renders it
monochrome and inverts it for light/dark menu bars like other
menu bar icons. Windows (`assets/tray-icon.ico`) and Linux
(`assets/tray-icon.png`) keep the colour icon. All three are
generated — do not edit them by hand:

```sh
node scripts/generate-tray-icons.js   # regenerate assets/tray-icon*
```

`tests/tray-icons.test.js` pins these properties (template =
black + alpha only, colour icons stay colour), so a regeneration
that breaks the convention fails the test suite.

### Troubleshooting

- **`pty spawn self-check FAILED: ... posix_spawnp failed.` in the
  startup log; the page stays "disconnected" and its error bar shows the
  spawn error.**
  `node-pty`'s spawn-helper lost its executable bit during `npm install`.
  This happens when npm's install scripts were approved only after the
  install had already run (common with supply-chain-protected npm setups
  and agent-driven installs). The server repairs the bits automatically
  at startup and logs `repaired node-pty spawn-helper permissions: ...`,
  so first try simply restarting the server. If the self-check still
  fails, check and fix by hand, then restart:

  ```sh
  ls -l node_modules/node-pty/prebuilds/*/spawn-helper   # want -rwxr-xr-x
  chmod +x node_modules/node-pty/prebuilds/*/spawn-helper
  ```

  (After a manual `chmod`, already-running servers pick the fix up on the
  next spawn — no restart needed for that part.)

- **`failed to bind 127.0.0.1:17337: ... EADDRINUSE` at startup.**
  Something already uses the port — often another browser-terminal.
  Stop it, or set a different `port` in the config file and restart.

- **The browser gets a 401 / the page will not open.**
  The token in the URL is missing or wrong. Use the exact URL printed at
  startup, or read `token` from the config file (see step 3).

- **`npm install` fails while building `node-pty`.**
  No prebuilt binary matched your platform and the native toolchain is
  missing. Install it (see Prerequisites) and run `npm install` again.

- **Windows: `Failed to start session: spawn shell failed: File not found`.**
  The shell could not be resolved to an executable. The server resolves
  the Windows shell to an absolute path on its own (`where pwsh`, then
  `where powershell`, then the stock `%SystemRoot%` location), so on a
  current build just restart the server. If it still fails, set `shell`
  in the config to the absolute path of `powershell.exe` (see
  Configuration) and restart.

## Configuration

```toml
port = 17337              # fixed port
token = "..."             # generated on first run; keep secret
bind = "127.0.0.1"        # v1: localhost only
api_enabled = false       # enable the agent API
tray_enabled = true       # start the tray app with the server (see Tray app)
# shell = "/bin/zsh"      # optional shell override
                          # (Windows: absolute path, e.g.
                          #  "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe")
scrollback_bytes = 262144 # raw scrollback kept per session
persist_sessions = true   # restore sessions after a server restart (see below)
# machine_label = "7th"   # name shown first in tab titles and in the
                          # header, so tabs from several machines stay
                          # tellable apart (default: the OS hostname)
# audit_log = "audit.log" # path (relative to the config dir)
idle_timeout_minutes = 0  # close sessions with no input/output this long; 0 = never
update_check = true       # tray checks GitHub Releases for new versions
update_interval_hours = 1  # how often it checks (minimum 1)
update_channel = "stable"  # "stable" (default): full releases only.
  # The tray's "Developer mode" toggle flips this between "stable"
  # and "rc": developer mode on = release candidates are offered too.
                           # "rc": release candidates are offered too
```

The UI header shows the attached session's current working directory
(`cwd: ...`), and the session list endpoints report it as `cwd`. The
server reads it from the OS (Linux `/proc`, macOS `lsof`) and from
OSC 7 sequences when the shell emits them.

### Session names and persistence

The **Rename** button in the header gives the attached session a
user name (at most 64 characters; an empty name clears it). The name
is stored server-side (`user_name` in the session list), leads the
session selector entry — `name (shell-1)` — and leads the browser
tab title: `name · shell-1`. Unnamed sessions title their tabs with
the current folder name instead, so tabs stay tellable apart either
way. The machine name (`machine_label`, or the hostname when unset)
leads even that — `7th · name · shell-1` — and is also shown in the
header, so with browser-terminal open on several machines at once a
tab always says whose shell it is.

With `persist_sessions = true` (the default), the server mirrors the
session list — ids, labels, user names, working directories and a
tail of each scrollback (up to 256 KB) — to `sessions.json` in the
config directory. On startup it restores those sessions: same ids
and names, scrollback replayed with the marker line
`--- session restored after restart; the previous shell and its programs ended ---`,
and a **fresh shell** spawned in the recorded directory. A session
whose shell had already exited restores as an exited entry (history
only). Killing a session removes it from the persisted state, so it
stays gone. Set `persist_sessions = false` to keep sessions purely
in memory, as before. Note the honest limit: a program that was
running inside a shell does not survive the server's restart — what
persists is the workspace around it.

The store protects itself against a bad load (Issue #61): every save
keeps the previous generation as `sessions.json.bak`, and if
`sessions.json` exists but cannot be read or parsed at startup, the
original file is first moved aside to
`sessions.json.corrupt-<timestamp>` — never overwritten — and the
backup generation is restored instead. Every startup records the
restore outcome (how many sessions, or why none) in `audit.log` in
the config directory.

## Agent API (when `api_enabled = true`)

All endpoints require the token.

```sh
# create a session
curl -X POST http://127.0.0.1:17337/api/sessions \
  -H "Authorization: Bearer <token>" -d '{"name":"work"}'

# list sessions
curl http://127.0.0.1:17337/api/sessions -H "Authorization: Bearer <token>"

# run a command in a session (returns the transcript seq at injection time)
curl -X POST http://127.0.0.1:17337/api/exec \
  -H "Authorization: Bearer <token>" \
  -d '{"session":"<id>","command":"echo hello && pwd"}'

# read new output since a seq (plain text, ANSI stripped)
curl "http://127.0.0.1:17337/api/transcript?session=<id>&since=<seq>" \
  -H "Authorization: Bearer <token>"
```

## Status

Prototype (v0.2, Node.js rewrite). Implemented: PTY sessions with
per-session state, multi-session + reattach with scrollback replay,
cell-grid terminal UI (DOM text) with ANSI colors and alternate-screen
support, direct key input with IME composition and paste, token auth,
optional agent API, audit log, the attached session's cwd in the UI
header, an optional session idle timeout (`idle_timeout_minutes`), and
OS service registration helpers for launchd / systemd
(`npm run service -- install`), and a tray app for the macOS menu bar
/ Windows system tray (`npm run tray`) with server start/stop, login
autostart toggle, token-URL browser open and token copy.

Not yet (v2 candidates): mouse reporting in the UI, in-UI indicators
for running state / sudo password wait.

## License

MIT
