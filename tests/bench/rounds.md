# Windows process rounds (#214)

Use Python 3.11+ on the server host. The default config under
`%APPDATA%\browser-terminal` must have a loopback-accessible port and a token.
Use the installed server's PID. The script checks that it owns the configured
listener. Run from the repo root with new output filenames.

```powershell
python -m pip install psutil websockets
python tests/bench/rounds.py --pid <server-pid> --mode observe --windows 18 --out observe.jsonl
python tests/bench/rounds.py --pid <server-pid> --mode idle --windows 3 --out idle.jsonl
python tests/bench/rounds.py --pid <server-pid> --mode heavy --windows 3 --out heavy.jsonl
```

- **observe** samples the live process. Only history file lengths are inspected.
  A window with no growth is an idle candidate. At least eight seconds with growth
  indicates sustained output. Other windows are mixed, and changes to the file set
  or truncation mark a transition. Validate the workload separately. Buffered writes
  can lag terminal output. A live idle measurement requires connected, quiet sessions.
- **idle** provides a controlled reference if ongoing work cannot be paused. A
  separate instance of the same executable starts with an empty store, no tray
  and one connected shell. The process exits after measurement. Keep this
  reference separate from live idle data.
- **heavy** adds one temporary session to the live server. Run only where this
  is acceptable and the default shell is PowerShell. After the 4 s startup period,
  the client requests alternate-screen output with 28 changing lines of 100
  characters per frame and a 33 ms pause, at 120 × 36. Sampling begins 3 s later.
  The command is time-limited. The script deletes only the session it created.
  Check for nonzero sustained WebSocket traffic in every window.

Each JSONL file starts with metadata. Subsequent rows cover ten 1 s samples.
`cpu` is the change in process user + kernel time divided by elapsed time and
logical processor count, expressed as a percentage of the host. `ws` is working
set and `private` is private bytes, both in MiB. Pairs are [mean, peak].
`growth` counts bytes added to open history files, and `received` counts binary
WebSocket bytes for the dedicated client. For each condition report the mean of
the window means, largest window mean and largest sample per metric. Compare
like workloads, session counts and tray settings. No pass threshold is implied.
