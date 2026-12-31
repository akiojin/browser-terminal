# Set up browser-terminal for a user

Work on the user's machine under their account. You need a local shell and
access to their browser. A browser in a remote workspace cannot reach the
user's localhost. Keep bt on loopback. Setup does not require enabling the agent API.

## 1. Choose the stable release

Detect the OS and CPU architecture on the target machine. Use the OS
architecture on Windows and check for Apple silicon on macOS even if the
shell runs under Rosetta.

From the [latest stable release](https://github.com/akiojin/browser-terminal/releases/latest),
download `SHA256SUMS` and the binary with the matching filename suffix into
a fresh directory.

| Platform | Filename suffix |
| --- | --- |
| Windows x64 | `x86_64-pc-windows-msvc.exe` |
| macOS on Apple silicon | `aarch64-apple-darwin` |
| macOS on Intel | `x86_64-apple-darwin` |
| Linux x86-64 with glibc | `x86_64-unknown-linux-gnu` |

Compare the binary's SHA-256 with the entry for its exact filename in
`SHA256SUMS` before renaming it. Use `Get-FileHash` on Windows,
`shasum -a 256` on macOS or `sha256sum` on Linux. Stop and report the
problem if no binary matches or verification fails.

## 2. Install and start bt

Check for an existing server first. **If upgrading a running copy, get
the user's consent before proceeding.** The `--yes` flag accepts a restart
that ends running shells. Restored tabs get fresh shells. If the
installer says that it cannot verify PTY supervisor state, programs in
the tabs go on without the server: ask the user to choose **Quit** in
bt's tray menu, which ends them, and run the installer again. Never
delete the `pty-supervisor` directory.

Run the commands below in the download directory. The installer places
the binary in a slot, creates the launcher and starts the server in the
background. Running the binary without `install` would leave the server
attached to the terminal window. Closing it would stop the server and its
shells.

### Windows (PowerShell)

Rename the verified download to `browser-terminal.exe`.

```powershell
.\browser-terminal.exe install --yes
```

### macOS and Linux

Rename the verified download to `browser-terminal`.

```sh
chmod +x ./browser-terminal
./browser-terminal install --yes
```

If installation fails, stop and report the error. If another program
owns the port, leave it running.

## 3. Check start at login

On Windows and macOS the installer registers bt for the current user.
Check the result with the installed launcher.

**Windows (PowerShell)**

```powershell
& "$env:LOCALAPPDATA\browser-terminal\bt.exe" autostart
```

**macOS**

```sh
~/.local/share/browser-terminal/bt autostart
```

Expect `autostart: on`. If the check fails or reports a different state,
include that in your report. **Linux** supports background startup during
installation but has no built-in start at login.

## 4. Verify the local page and sign in

Send an HTTP GET to <http://127.0.0.1:17337/> on the user's machine.
Check for the browser-terminal page or its token form. The form can return
HTTP 401. If the server is unreachable or a different service answers,
stop and report the problem.

Open the same URL in the user's browser. If the token form appears,
read the `token` field locally from the user's `config.toml` and enter it
directly into that form.

| OS | Default config file |
| --- | --- |
| Windows | `%APPDATA%\browser-terminal\config.toml` |
| macOS | `~/Library/Application Support/browser-terminal/config.toml` |
| Linux | `$XDG_CONFIG_HOME/browser-terminal/config.toml` if `XDG_CONFIG_HOME` is nonempty, otherwise `~/.config/browser-terminal/config.toml` |

Never print the token in chat, tool output or logs. Avoid capturing the
config file, form or authenticated URL in screenshots or transcripts.
If your tools cannot transfer the value privately, pause for the user
to enter it.

## 5. Test a session and report the result

Click **+** to create a new session. Run `pwd` in PowerShell or a Unix shell,
or `cd` in cmd.exe. Read the directory from the terminal output and check
that the prompt returns. Seeing the command echoed alone is insufficient.

Include these details in your reply.

- The clean URL <http://127.0.0.1:17337/>.
- Whether a new session returned the working directory.
- The verified start-at-login status, or that Linux lacks built-in support.
- The resolved path to the config file containing the token. Omit its value.
- Any failed or incomplete steps.
