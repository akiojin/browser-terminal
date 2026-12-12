"""R1 process counters on Windows. See tests/bench/rounds.md."""
import argparse
import datetime as dt
import json
import os
from pathlib import Path
import secrets
import socket
import statistics
import subprocess
import tempfile
import threading
from contextlib import contextmanager
import time
import tomllib
import urllib.request

import psutil
from websockets.sync.client import connect


def stamp():
    return dt.datetime.now().astimezone().isoformat(timespec="seconds")


def counters(process):
    if not process.is_running():
        raise RuntimeError("Server stopped or PID changed")
    with process.oneshot():
        cpu = process.cpu_times()
        mem = process.memory_info()
        return time.monotonic(), cpu.user + cpu.system, mem.wset, mem.private


def sizes(directory):
    # File lengths only. No other session's terminal data is read.
    result = {}
    for path in directory.glob("open-*.log"):
        try:
            result[path.name] = path.stat().st_size
        except FileNotFoundError:
            pass  # Tab closed between listing and stat.
    return result


def observe(process, directory, windows, emit):
    logical = psutil.cpu_count()
    start = time.monotonic()
    old = counters(process)
    files = sizes(directory)
    for w in range(windows):
        samples = []
        changed = False
        at = stamp()
        for i in range(1, 11):
            time.sleep(max(0, start + w * 10 + i - time.monotonic()))
            new = counters(process)
            elapsed = new[0] - old[0]
            cpu = (new[1] - old[1]) * 100 / elapsed / logical
            current = sizes(directory)
            changed |= current.keys() != files.keys() or any(current[k] < files[k] for k in current.keys() & files.keys())
            growth = sum(max(0, current[k] - files[k]) for k in current.keys() & files.keys())
            samples.append([cpu, new[2] / 2**20, new[3] / 2**20, growth])
            files, old = current, new
        active = sum(row[3] > 0 for row in samples)
        phase = "transition" if changed else "idle" if not active else "active" if active >= 8 else "mixed"
        row = dict(at=at, phase=phase, output_seconds=active, growth=sum(s[3] for s in samples))
        for col, name in enumerate(("cpu", "ws", "private")):
            values = [s[col] for s in samples]
            row[name] = [round(statistics.mean(values), 5), round(max(values), 5)]
        emit(row)


@contextmanager
def target(pid, isolated):
    product = psutil.Process(pid)
    if not isolated:
        yield product, Path(os.environ["APPDATA"]) / "browser-terminal"
        return
    # A second server with its own config, sessions, port and no tray.
    with tempfile.TemporaryDirectory(prefix="bt-idle-") as d:
        home = Path(d)
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        config = home / "config.toml"
        config.write_text(f'port = {port}\ntoken = "{secrets.token_hex(24)}"\n'
                          'bind = "127.0.0.1"\ntray_enabled = false\n', encoding="utf-8")
        child = subprocess.Popen([product.exe(), "--config", str(config)], cwd=home.parent,
                                 env=dict(os.environ, BT_NO_TRAY="1", BT_CONF_DIR=d),
                                 creationflags=subprocess.CREATE_NO_WINDOW)
        try:
            process = psutil.Process(child.pid)
            for _ in range(100):
                if any(c.status == "LISTEN" and c.laddr.port == port for c in process.net_connections("tcp")):
                    break
                time.sleep(0.1)
            yield process, home
        finally:
            child.terminate()
            child.wait(timeout=10)
            time.sleep(1)  # Windows releases child console handles asynchronously.


def exercise(args, port, cfg, request, process, home, emit):
    # Only interact with a session created by this connection.
    existing = {s["id"] for s in request("sessions")}
    headers = {"Authorization": "Bearer " + cfg["token"]}
    with connect(f"ws://127.0.0.1:{port}/ws?session=new&name=R1-benchmark",
                 proxy=None, additional_headers=headers, close_timeout=3) as ws:
        hello = json.loads(ws.recv(timeout=10))
        if hello.get("type") != "session" or not hello.get("id") or hello["id"] in existing:
            raise RuntimeError("Expected a fresh session")
        sid = hello["id"]
        try:
            received = [0]

            def drain():
                for message in ws:
                    if isinstance(message, bytes):
                        received[0] += len(message)

            threading.Thread(target=drain, daemon=True).start()
            ws.send(json.dumps(dict(type="resize", cols=120, rows=36)))
            time.sleep(4)
            if args.mode == "heavy":
                # 28 x 100 changing cells at up to 30 frames/s. Bounded even on disconnect.
                command = (
                    "$e=[char]27; $t=[Diagnostics.Stopwatch]::StartNew(); $i=0; "
                    '[Console]::Write("$e[?1049h"); try { while ($t.Elapsed.TotalSeconds -lt '
                    + str(args.windows * 10 + 6) + ') { '
                    '$r=([string][char](65+($i++%26)))*100; '
                    '[Console]::Write("$e[H"+(($r+"`r`n")*28)); Start-Sleep -Milliseconds 33 '
                    '} } finally { [Console]::Write("$e[?1049l") }'
                )
                ws.send(json.dumps(dict(type="input", data=command + "\r")))
                time.sleep(3)
            previous = received[0]

            def measured(row):
                nonlocal previous
                row["received"] = received[0] - previous
                previous = received[0]
                emit(row)
                if args.mode == "heavy" and row["received"] < 100000:
                    raise RuntimeError("Benchmark output missing or too slow")
                if args.mode == "idle" and row["received"]:
                    raise RuntimeError("Unexpected output in idle window")

            observe(process, home / "history", args.windows, measured)
        finally:
            request("sessions/" + sid, "DELETE")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--pid", required=True, type=int)
    parser.add_argument("--windows", type=int, default=3)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--mode", choices=["observe", "idle", "heavy"], default="observe")
    args = parser.parse_args()
    if not 1 <= args.windows <= 360 or (args.mode == "heavy" and args.windows > 6):
        parser.error("1..360 windows (maximum 6 for heavy)")
    with target(args.pid, args.mode == "idle") as (process, home):
        run(args, process, home)


def run(args, process, home):
    cfg = tomllib.loads((home / "config.toml").read_text("utf-8-sig"))
    port = cfg.get("port", 17337)
    listeners = [c for c in process.net_connections("tcp") if c.status == "LISTEN"]
    if not any(c.laddr.port == port for c in listeners):
        raise RuntimeError("PID does not own the configured port")

    def request(path, method="GET"):
        req = urllib.request.Request(f"http://127.0.0.1:{port}/{path}", method=method,
                                     headers={"Authorization": "Bearer " + cfg["token"]})
        with urllib.request.urlopen(req, timeout=5) as res:
            return json.load(res)

    with args.out.open("x", encoding="utf-8") as f:
        def emit(row):
            print(json.dumps(row), file=f, flush=True)

        emit(dict(at=stamp(), host=os.environ["COMPUTERNAME"], pid=process.pid,
                  logical=psutil.cpu_count(), version=request("version")["version"],
                  sessions=len(request("sessions")), windows=args.windows, mode=args.mode))
        if args.mode == "observe":
            observe(process, home / "history", args.windows, emit)
        else:
            exercise(args, port, cfg, request, process, home, emit)


if __name__ == "__main__":
    main()
