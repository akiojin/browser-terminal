<h1 align="center">browser-terminal</h1>

<p align="center"><strong>A local terminal for AI agents to run commands and read output in your browser.</strong></p>

<p align="center">
  <a href="https://github.com/akiojin/browser-terminal/actions/workflows/release.yml"><img alt="Checks and release candidate of develop" src="https://github.com/akiojin/browser-terminal/actions/workflows/release.yml/badge.svg?branch=develop&event=push"></a>
  <a href="https://github.com/akiojin/browser-terminal/releases/latest"><img alt="Latest stable release" src="https://img.shields.io/github/v/release/akiojin/browser-terminal"></a>
  <a href="LICENSE"><img alt="MIT license" src="https://img.shields.io/badge/license-MIT-blue"></a>
  <a href="#quick-start"><img alt="Windows, macOS and Linux" src="https://img.shields.io/badge/platforms-Windows%20%7C%20macOS%20%7C%20Linux-475569"></a>
</p>

<p align="center">
  <a href="#quick-start"><strong>Quick start</strong></a> ·
  <a href="docs/images/session.gif">Watch Codex run tests (GIF)</a> ·
  <a href="#features">Features</a> ·
  <a href="#agent-api-when-api_enabled--true">Agent API</a> ·
  <a href="#why-this-exists-terminal-access-for-muse">Why Muse needed it</a>
</p>

[![PowerShell on Windows in browser-terminal. The Project and Website groups contain four sessions. The Tests tab shows a Git diff summary and passing unit tests.](docs/images/browser-terminal.png)](docs/images/session.gif)

- **Browser control.** An agent can type commands and read the output as DOM text.
- **Optional agent API.** Create sessions, run commands and fetch just the new output.
- **Persistent sessions.** Name and group tabs. Close the browser and the shells keep running on the server.
- **One Rust binary.** The server includes the page and runs real shells on Windows, macOS and Linux.

## Quick start

### Let your AI set it up

Using an AI coding assistant such as Claude Code, Cursor, Codex or GitHub
Copilot? Paste this into one that can use your local terminal and browser.

```text
Set up browser-terminal on this machine for me: https://github.com/akiojin/browser-terminal - follow docs/AI_SETUP.md in that repository.
```

Your assistant follows the [setup guide](docs/AI_SETUP.md) to install bt,
start it in the background and enable start at login on Windows and macOS.
It runs a command in a new session and gives you the local URL.

### Or do it yourself

Download the binary for your OS from the [latest stable release](https://github.com/akiojin/browser-terminal/releases/latest).
Rename it as shown below and run the commands in the download folder.

**Use `install` so you can close the terminal after setup.** It starts the
server in the background and registers it at login on Windows and macOS.
Linux has no built-in login registration. Running the binary without
`install` keeps the server in that window. Closing it or pressing Ctrl+C
stops the server and its shells.

#### Windows (PowerShell)

Rename the file ending in `x86_64-pc-windows-msvc.exe` to `browser-terminal.exe`.

```powershell
.\browser-terminal.exe install
```

#### macOS

Choose `aarch64-apple-darwin` for Apple silicon or `x86_64-apple-darwin` for Intel.
Rename the file to `browser-terminal`.

```sh
chmod +x ./browser-terminal
./browser-terminal install
```

#### Linux (x86-64)

Rename the file ending in `x86_64-unknown-linux-gnu` to `browser-terminal`.

```sh
chmod +x ./browser-terminal
./browser-terminal install
```

#### Open your first session

Open <http://127.0.0.1:17337/> on the same machine. Enter the token from
[`config.toml`](#build-and-run) when prompted, then click **+** and run
`pwd` in PowerShell or a Unix shell to check that you get a directory back.

## Features

A tiny local web terminal: a small server runs real shells on PTYs and
serves one web page, so you can operate those shells from a browser tab.

It was designed so that an AI agent can drive a terminal through a browser —
typing commands into a real terminal view and reading the output as real DOM
text — on machines where the agent cannot operate the OS terminal app
directly. Humans can of course use it as a plain browser terminal too.

- Output is rendered as DOM text (not a canvas). ANSI colours are supported,
  and the text itself stays in the DOM so it can be selected, searched and
  read reliably.
- Optional agent API (off by default): create sessions, inject commands, and
  read back a plain-text (ANSI-stripped) transcript with incremental `seq`
  offsets.
- One self-contained program, written in Rust (`rust/`). Windows (ConPTY),
  macOS and Linux (POSIX pty). The page is compiled into the release build.
- Several independent sessions, listed as tabs in a sidebar left of the
  terminal (the button at the left of the toolbar, or **Alt+Shift+B**, hides
  the sidebar and shows it again; the browser remembers it, and its width).
  Sessions live on
  the server side, so closing the browser does not end the shell; open the
  page again and it attaches, with the history replayed. A tab that is
  closed is kept as a past session and can be opened again.
- Double-click the active tab or press F2 to edit its name. To add a second
  line for the task, right-click the tab and choose **Edit name and subtitle…**.
  With a subtitle, the sidebar shows the name, subtitle and shell number in
  that order. Clearing the subtitle restores the usual `build box · shell-17`
  label. Past sessions keep both fields.
- Tabs can be put in any order: drag a tab up or down the list (or press
  Ctrl+Shift+↑ / ↓ on the focused tab). The order is kept by the server:
  every page shows it, and it is still there after a restart or an update.
- Every tab is in a group. To begin with there is one, the default group
  (*General*), and the sidebar is a plain list. Right-click a tab to move
  it to a new group or to another one, or drag it there; *New group* at the
  bottom of the sidebar makes an empty one. With more than one group, each
  has a coloured heading: click it to fold the group away or open it (each
  group on its own), drag it to move the whole group, right-click it to
  name it (**Rename group…**) or colour it, to open a new session in it, or
  to take it away. **Ungroup** closes no tab: its tabs go to the default
  group. **Delete group and close all tabs…** closes them, after asking.
  The default group can be renamed and recoloured but not deleted. Other
  groups disappear when their last tab moves out, closes or exits. An empty
  group you create stays available until you use it or delete it. **+** opens
  a session in the current group.
- The menu of a tab or of a group's heading opens from the keyboard too:
  with the focus on it, press Shift+F10 or the menu key — on a Mac,
  Ctrl+Return.
- Each group remembers the session that was looked at last in it: opening
  a folded group, or going to a group with **Alt+Shift+↑** / **↓**, lands
  there. A folded group's heading says how many sessions it has, and how
  many of them have ended. Groups, their folding and what they remember are
  kept by the server too, across restarts and updates; which group a window
  is in is that window's own, so two windows can be in two groups.
  - Coming from a version in which a tab could be in no group: the groups
    are as they were (names, colours, tabs, order), and the tabs that were
    in none are in the default group.
  - Going back to an earlier version needs nothing: it reads the saved
    sessions of this one as they are (the default group shows there as an
    ordinary group named *General*; what the groups remember is dropped).
  - The first start of this version also keeps the index of the saved
    sessions as it was before, beside it:
    `sessions.index.json.before-default-group` (only for a store in the
    split form, `sessions.index.json` with `history/`; a single-file
    `sessions.json` of an older version is left where it was by its own
    migration; if the copy cannot be made, the start says so in its log
    and goes on). It is a record of how the tabs were arranged then, not
    a backup of the sessions: sessions made later are not in it, and the
    history of a tab closed later is no longer where it points. To use it
    — only to get that arrangement back, with the earlier version — stop
    the server, set the current `sessions.index.json` aside, copy the
    kept file in its place, and start the earlier version; tabs opened
    since then are not listed by it.
- On Windows and macOS, the programs in your tabs go on running while bt
  restarts, updates itself or crashes. The page comes back to the same
  tabs, and what the programs printed meanwhile is there. **Quit** in the
  tray menu, a sign-out and a shutdown still end them; the tabs come back
  with a fresh shell. (Windows may have ended bt and the programs already
  when you cancel a sign-out or a shutdown halfway: open bt again then.) A new install does this from the first tab (after a
  switch from the Node version, from the first tab opened then). Coming
  from v0.5.6 or older, the programs still end at that update and at the
  one after it. To run the installer again over an existing bt, choose
  **Quit** first, also before you install an older version by hand:
  v0.5.6 and older would start a second shell for each tab.
- Names, working directories and history are kept in the config directory
  in any case, also where a program could not be kept.
- The mouse reaches full-screen programs that ask for it (xterm mouse
  reports: clicks, drags, moves and the wheel), so what they draw can be
  clicked. Hold Shift to select text with the mouse instead.

What the product is to do is written in [specs/](specs/README.md); how the
implementation does it, in [rust/README.md](rust/README.md). The first
design notes are in [docs/design.md](docs/design.md) (Japanese).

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
- **A browser is asked once.** When the page has been opened with the
  token, the server gives that browser a cookie (`HttpOnly`; a digest of
  the token, not the token), and a reload, a new tab or a restart of the
  browser needs no token. The cookie counts only for the server's own
  page, not for the API. Change `token` in the config and restart: every
  browser is asked again.
- **sudo is yours to type.** The server does not save or inject interactive sudo passwords. If a command asks for a sudo password, the PTY presents the
  prompt and a human types the password at the terminal, as usual.
- **Audit log.** Every command line submitted (via the UI or the API) is
  appended with a timestamp to `audit.log` next to the config file.
  Command output is not logged.
- **Agent API is opt-in.** `/api/*` returns 404 unless `api_enabled = true`
  is set in the config.

## Build and run

```sh
cd rust
cargo build --release
./target/release/browser-terminal            # or: --config <path-to-config.toml>
```

On first run the server writes its config file — with a generated token —
and listens on `127.0.0.1:17337`. Open `http://127.0.0.1:17337/` in a
browser on the same machine and enter the token when the page asks for it.
The page that asks says where the token is found on this machine: the
tray's **Copy token**, `browser-terminal copy-token`, or the `token` value
in the config file, whose path it shows. A browser is asked once.

Opening the page without a session ID starts no session. It shows the last tab
you viewed in this window’s selected view. If that tab is unavailable, it tries
the last tab shown in this browser, then the first open tab in the view.
Only tabs in the selected view qualify. If none match, the page stays empty.
A session starts when you ask for one: the `+`
button, or the page opened with `?session=new`. (So the tray's "Open in
browser" can be used as often as you like; it adds no sessions.)

The config file is `config.toml` in the config directory:

| OS | Config directory |
|---|---|
| Windows | `%APPDATA%\browser-terminal` |
| macOS | `~/Library/Application Support/browser-terminal` |
| Linux | `$XDG_CONFIG_HOME/browser-terminal` (`~/.config/browser-terminal`) |

`sessions.json` (the saved sessions) and `audit.log` are kept beside it.

What the server says about itself is in `logs/bt.log` there (at most about
4 MB, with the file before it). "Developer mode" in the tray menu makes it
say more, and adds a "Developer" submenu that opens it; neither needs a
restart. It never holds what is typed or shown in a terminal, nor the
token.

The launcher (`bt`, `btw.exe`), the install layout with its two slots, and
the self-update are described in [rust/README.md](rust/README.md).

Run one server per config directory. Even with different ports or config
file names, two servers would restore the same work and overwrite each
other's saves. Use separate directories for separate instances. Older
builds launched directly can bypass the writer lock and run a job twice.
If the directory is busy, quit the instance holding it before retrying.
Do not remove the lock file.

On Windows and macOS, the programs in your tabs run in a process of their
own for each tab.
While bt is not running, `browser-terminal supervisor list` shows those
that go on without it, `supervisor stop <id>` ends one, and
`supervisor quit` ends them all. If bt cannot tell what became of a
terminal, it starts no second shell for it: the page shows which tabs
wait and why. If the last **Quit** could not be confirmed, the tray shows
**Restore on hold**.
Leave the `pty-supervisor` directory in the config directory as it is.

For a manual rollback, stop the installed host and run `browser-terminal update rollback` with the same config. Review the affected session count before typing `ROLLBACK`. Older versions may start the default shell. Saving there can drop assignments and reset numbers to 0 even after upgrading again, allowing stale commands that omit the number.

## Configuration

```toml
port = 17337              # fixed port
token = "..."             # generated on first run; keep secret
bind = "127.0.0.1"        # localhost only
api_enabled = false       # enable the agent API
# shell = "/bin/zsh"      # optional shell override
                          # (Windows: absolute path, e.g.
                          #  "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe")
scrollback_bytes = 262144 # history kept per session
persist_sessions = true   # restore sessions after a server restart
# machine_label = "7th"   # machine name in the server hello (default: OS hostname)
# audit_log = "audit.log" # path (relative to the config directory)

# Profiles: more shells to open a tab with, by name. With any, a small
# button beside "+" lists them. The top-left view sets the default for "+".
# [[profiles]]
# name = "Ubuntu"
# program = "wsl.exe"
# args = ["-d", "Ubuntu"]  # optional; without it PowerShell, cmd and the
#                          # POSIX shells get what `shell` would give them
# cwd = "C:\\work"         # optional start directory
```

The agent API opens a session with a profile by its name: `POST /api/sessions` with `{"profile": "Ubuntu"}`. Use a unique name, `{"profile_source":"config","profile":"Ubuntu"}` for a config entry, or `{"profile_id":"<managed-id>"}` for a managed profile. Omit the selection for the default shell. The API cannot edit definitions or supply environment overrides.

Open **Settings → Session profiles** to create a profile, then use the menu beside **+** to open a session with it. Config entries are read-only. New variables are write-only by default. You can reveal a revealable variable individually. Making it write-only is permanent. Remove and recreate it with a new value to choose again. **Set empty** supplies an empty string, **Remove** restores normal inheritance and **Exclude from child** removes an inherited variable. Select WSL forwarding individually.

Editing a definition affects future launches. Deleting it leaves running processes and their credentials intact. Revoke credentials with their issuer. A missing managed profile pauses startup on restore. Right-click the tab and choose **Start with profile…** to select another profile or the default shell. A locked tab requires the owner's key.

**Choose a view for each window.** The top-left selector appears when you have a profile and stays visible when you hide the sidebar. It filters the tabs and sets the default for **+**, **Alt+Shift+T** and **New session in this group**.

| View | Tabs shown | New sessions |
| --- | --- | --- |
| All sessions (initial) | All | Default shell |
| Unassigned | Tabs without a profile | Default shell |
| A profile | Tabs assigned to it | That profile |

Use the arrow next to **+** to override the default once, including **Default shell** for an unassigned session. If the selected profile becomes **Unavailable**, choose another view to re-enable **+**. If the last profile is deleted while **Unassigned** is selected, you can still switch back to **All sessions** to see the remaining tabs. API requests with an omitted or null profile still use the default shell.

Each window remembers its view and last tab per view across reloads. A view with no matching tabs opens an empty screen. Bookmark the URL after switching views. The `view` parameter takes precedence over the saved view and accepts `all`, `none`, a managed profile ID, or `config:Ubuntu` for a config entry named Ubuntu.

The hidden-tab count shows new output and bells. Click it to search all tabs. Opening a hidden tab from search or a direct link shows its actual assignment under **Outside view** and keeps your creation default. Switching views removes hidden targets from multi-tab input. Opening an outside tab clears all marks.

Groups can mix profiles. Filters preserve membership, order, folded state and the group's last selection. Empty groups you created stay visible. Moving tabs uses the full order. **Delete group** closes every tab in the group, including hidden tabs. Check the total, hidden count and number of tabs running programs before confirming. If any locked tab needs a key, nothing closes. Take over or release those locks first. **Ungroup** keeps tabs open and moves them to the default group. Neither action is available for the default group. Navigation and closing a tab stay within the view.

For scripts, `DELETE /groups/:id` now works only on empty groups (409 otherwise). To keep tabs open, use `POST /groups/:id/ungroup`. To close them, review `GET /groups/:id/delete-preview` and send its single-use `confirmation` within five minutes to `POST /groups/:id/close` with any required operation `keys` indexed by session ID in the JSON body. After a refusal, review a fresh preview.

**Apply changes to a running session.** A **Changed** label means the profile's launch settings have changed. Right-click the tab, choose **Restart or change profile…**, then select the same profile to apply the edits, a different profile, or **Default shell** to remove the assignment. Check the session ID, old and new assignments, and folder before confirming. Restarting stops running work. The session keeps its ID, history, group and lock. Only the lock owner can restart a locked session.

The same profile keeps the current directory. A different profile uses its configured folder if set, otherwise the current directory. An unavailable folder falls back to home. If the program or home fallback is unusable, or saving fails before shutdown, the old shell keeps running. Wait for an update handover to finish before restarting.

With persistence disabled or session saving blocked, assignment changes last only until the server stops. When saving is blocked, bt leaves the store untouched and records only pending session IDs in `restart-pending.json` beside it. If that file is unreadable, bt holds all sessions that would start automatically and tries to preserve the damaged file and rebuild the list. Check directory permissions and free space if recovery fails.

**Resume an interrupted restart.** A **Start pending** tab waits for you, even after a server restart or update. Right-click it and choose **Start with profile…** to review and start that session. After a takeover, the new owner must do this. Other pending sessions stay on hold.

Managed profiles store environment values in `profiles.json` next to the config. Protect this file like your token. Only the selected child process receives the overrides. Programs can print values into terminal history, Past sessions and transcripts. Run install and start the server from an unassigned session or external terminal. Older installers or modified environments can pass profile values to the server.

**New tab in this directory** opens a tab in the source tab’s folder and group, regardless of the selected view. A managed source uses the latest definition of the same profile ID. This starts another agent if that profile runs one. Creation fails if the profile is unavailable. Config and unassigned sources open an unassigned default shell. In the agent API, use `{"cwd_of": "<session id>"}` for the folder and specify the profile separately.

Every key, and how keys written by earlier versions are treated, is in
[specs/BT-006](specs/BT-006-config-and-compatibility.md).

The look of the page is a setting of the browser, not of the server: the **Settings** button in the toolbar chooses a dark or a light theme and the terminal's text size, and the browser remembers them. Tabs have keys: **Alt+Shift+T** opens a new tab, **Alt+Shift+←** / **→** go to the tab before / after (through all groups), **Alt+Shift+↑** / **↓** go to the group before / after, **Alt+Shift+B** hides or shows the sidebar, and **Alt+Shift+F** (or the **Tabs** button) lists the open tabs with a filter by name, number or directory — Up / Down choose one, Enter goes to it (these keys are the page's; a program in the terminal does not get them). The past sessions have the same filter.

A tab shows the title the program in it gives its terminal (OSC 0 / 2: what `ssh`, `vim` or a shell's prompt set) — after its number while the tab has no name of its own, and in its tooltip always. The number and a name you give are never replaced by it.

On a Mac, the key written **Alt** here is **Option**: the page names it so there (*Option+Shift+T* for a new tab, and so on), and the keys are the same keys.

Hold **Alt** (Option on a Mac) and drag to select a box (while a program has the mouse — vim, tmux — hold **Shift** too, as for any selection). In **Settings**, *Copy on select* copies what you select as soon as you let the mouse button go, and *Copy with colours* makes a copy carry its colours as HTML beside the plain text, for pasting into a document or a mail. Both are off at first.

To type into several tabs at once, right-click each tab and choose *Type into this tab too* (or right-click a group's label: *Type into all tabs of the group*). While one of the marked tabs is shown, what you type, paste or send with **Ctrl-C** / **Ctrl-D** goes to all of them; a bar above the terminal says which (*Typing into 3 tabs: …*) and **Stop** ends it. In a tab that is not marked, you type into that tab alone. The marks are this page's and are gone when it is opened again. Keys are encoded for the program in the tab that is shown.

Closing a tab in which a program is still running asks first (*A program is running in …*); a tab whose shell is waiting at its prompt closes at once, as before. Either way, what the tab printed is kept under **Past sessions** — except for a new tab into which nothing was typed: it holds nothing but its shell's prompt, and is not kept.

Drop files on the terminal to upload them into the directory the tab is in (the one in the header). A file that is there already is replaced only if you say so; folders are not sent; a file can be up to 1 GiB. Nothing is typed into the terminal.

Programs can show images with iTerm2's inline image sequence (`OSC 1337 ; File=…`: what `imgcat` and `wezterm imgcat` write): PNG, JPEG, GIF and WebP, up to 8 MiB each. The image scrolls with the text and is there again when the page is reloaded; the server keeps it in memory only (32 MiB a tab, the oldest go first), so after a restart of the server its place is an empty frame. Sixel and the kitty protocol are not supported.

On a Windows host the console (ConPTY) knows nothing of the image, so a tool has to make room for it itself. In PowerShell:

```powershell
function Show-Image($Path, $Rows = 12) {
  $e = [char]27
  [Console]::Write(("`n" * $Rows) + "$e[${Rows}A " + "$e]1337;File=inline=1;height=$Rows;doNotMoveCursor=1:" +
    [Convert]::ToBase64String([IO.File]::ReadAllBytes((Resolve-Path $Path).Path)) + [char]7 + "`r$e[${Rows}B")
}
```

A program in the terminal can put text on your clipboard (OSC 52 — what `vim` or `tmux` over `ssh` use to copy to the machine you sit at) once you allow it: **Settings → Programs may copy**. It is off by default, a program can never read the clipboard, and the page says each time a program copied.

**Split** shows two tabs side by side: right-click a tab and choose *Show to the side* (or press **Split** and pick one). Each pane is a whole terminal with its own size; click a pane, or press **Alt+Shift+P**, to type in it; drag the border between them. Closing the side pane (×, or **Split** again) leaves its tab open.

**Read** in the toolbar shows the tab's output as a document instead of a terminal: Markdown in it is drawn (headings, lists, tables, code blocks, links), which is what an agent's answers are written in. It reads the end of the history (the last 512 KB), follows new output, and Esc goes back to the terminal; while it is open, nothing typed goes to the program.

## Agent API (when `api_enabled = true`)

All endpoints require the token.

Keep the selected session’s `assignment` and pass it unchanged as `expected_assignment` to `POST /api/exec`. Only the initial number 0 may be omitted. On HTTP 409, verify the target again before sending any input.

**Migration for `POST /api/exec`** — include `expected_session` and
`expected_name` with every command. Keep them from the session you chose
in the creation response or session list. The server checks the destination
`session` against that ID and the current display name (`user_name` when set,
otherwise `name`) against that name. Missing or invalid identifiers return
400. A mismatch returns 409 without sending input. Recheck the intended
session before retrying.

When creating a session, you can supply an optional `subtitle` alongside the
fixed session label (`name`). Both the creation response and the session list
include `subtitle` (`null` when absent). To update just the subtitle, send
`PATCH /sessions/<id>` with `{"subtitle":"Review"}`. Like the editable display
name, it is trimmed, stripped of control characters and limited to 64 Unicode
characters. An empty string or `null` clears it.

```sh
# create a session
curl -X POST http://127.0.0.1:17337/api/sessions \
  -H "Authorization: Bearer <token>" -d '{"name":"work","subtitle":"Review #8121"}'
# … in a group ("group": the id of one of GET /groups; without it: the default
# group, "default"). No window is moved to a session made this way.
curl -X POST http://127.0.0.1:17337/api/sessions \
  -H "Authorization: Bearer <token>" -d '{"name":"work","group":"<group id>"}'

# list sessions
curl http://127.0.0.1:17337/api/sessions -H "Authorization: Bearer <token>"

# Pin the expected ID and name when selecting the session.
# Use user_name when set, otherwise name. A rename invalidates the old name.
curl -X POST http://127.0.0.1:17337/api/exec \
  -H "Authorization: Bearer <token>" \
  -d '{"session":"<id>","expected_session":"<selected-id>","expected_name":"<selected-name>","command":"echo hello && pwd"}'

# read new output since a seq (plain text, ANSI stripped)
curl "http://127.0.0.1:17337/api/transcript?session=<id>&since=<seq>" \
  -H "Authorization: Bearer <token>"

# the commands of a session, each with its exit code (needs shell integration, below)
curl "http://127.0.0.1:17337/api/commands?session=<id>&since=<n>" \
  -H "Authorization: Bearer <token>"
# -> {"session":"…","name":"…","alive":true,"integrated":true,
#     "commands":[{"n":7,"state":"done","exit":0,"command":"cargo test","output":"…","truncated":false}]}
```

### Session locks

Locks help people and agents sharing a server avoid accidental changes.
Everyone with access can still view output and move tabs between groups.
Right-click a tab and choose **Lock session…** to name the owner. Use a
separate owner for each agent conversation. **Take over…** shows the ID,
name, current owner and last operation. Only the person using the page
should confirm a takeover and give a reason. The old key stops working
immediately. **Release lock…** removes the lock. There is no timeout.

For an agent, send `POST /api/sessions/<id>/lock` with `{"owner":"line A"}`
and your normal bearer token. Keep the returned `key` private. Send it in
the `X-BT-Operation-Key` header to run `/api/exec`, rename, close, kill, reopen or delete a
locked session. Release it with `DELETE /api/sessions/<id>/lock` and the
same header. A 409 with `code: locked` means stop and report the conflict.
Agents must never use the page to take over or automatically reacquire a lock.

The server saves a hash of the key with the session. The page holds its key
in memory only, so after a reload use the confirmation dialog to take over.
Closing a locked tab keeps its protected history even if unused. Protected
history does not expire. Reopening carries the key to the new session ID.
An explicit kill discards the session. Lock changes and refusals are audited.

For WebSocket input, include the operation key for each locked destination
in the frame, e.g. `{"type":"input","data":"ls\r","keys":{"<session-id>":"<key>"}}`.
Raw text and binary frames carry no keys. If a destination requires a key
and it is missing or stale, the server rejects the whole frame, including
any `also` destinations, and replies `{"type":"input-rejected","code":"locked"}`.
The connection can still read output. Never retry rejected text automatically.

### Shell integration (OSC 133)

A shell that marks its prompts and commands with OSC 133 gets two things: the page marks each prompt's row and `Ctrl+Shift+Up` / `Ctrl+Shift+Down` scroll from prompt to prompt, and `/api/commands` tells an agent when a command it sent has ended and with which exit code (`state` is `typing`, `running` or `done`; poll with `since`). `integrated` is `false` until the shell has said a mark. The product does not touch your shell's configuration; these are examples to put in it:

```powershell
# PowerShell ($PROFILE)
function prompt {
  $code = if ($?) { 0 } elseif ($global:LASTEXITCODE) { $global:LASTEXITCODE } else { 1 }
  $e = [char]27; $b = [char]7
  "$e]133;D;$code$b$e]133;A$b" + "PS $($executionContext.SessionState.Path.CurrentLocation)> " + "$e]133;B$b"
}
```

```bash
# bash (~/.bashrc; PS0 needs bash 4.4 or newer)
PS0='\e]133;C\a'
PROMPT_COMMAND='printf "\e]133;D;%s\a" "$?"'"${PROMPT_COMMAND:+; $PROMPT_COMMAND}"
PS1='\[\e]133;A\a\]'"$PS1"'\[\e]133;B\a\]'
```

```zsh
# zsh (~/.zshrc)
precmd()  { print -Pn "\e]133;D;%?\a\e]133;A\a" }
preexec() { print -n "\e]133;C\a" }
PS1="$PS1%{"$'\e]133;B\a'"%}"
```

The command text is read from what the shell echoes, so it is a best effort (a shell that redraws the line while you type may leave only part of it); the exit code and the boundaries do not depend on it. The list is kept for the last 100 commands of an open tab and starts empty after a restart.
## Tests

```sh
cd rust && cargo test                        # the product's own tests
cd rust/conformance && npm ci && node run.js # the conformance harness: the built server over HTTP,
                                             # WebSocket and a headless browser
node tests/term-core.test.js                 # the page's terminal emulator (src/ui.html)
node tests/page-recovery.test.js             # the page's way back to its tab after a break
npm ci && npm run test:e2e                   # the page in a real browser, against the built server
```

The harness and the page's tests are Node-run development tools; the
product itself needs no Node.

## History

Up to v0.4 the product was a Node.js server (`src/server.js`, with a tray
app and an updater of its own). It was replaced by the Rust implementation
and removed from this tree; the last commit that has it is tagged
`node-final`.

## License

MIT
