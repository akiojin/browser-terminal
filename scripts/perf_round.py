"""Windows bt process round (#214). Requires Python 3.11+, Node, pwsh shell,
the local default config with agent API enabled, and a trusted checkout.
    python -m pip install psutil==7.2.2 websockets==16.0
    python scripts/perf_round.py 0.5.4 > round.json
Creates and closes one dedicated session (normal past-session retention applies).
No output text or session identifiers are included in the report.

Each phase has 30 one-second samples and three consecutive 10 s windows.
cpu = process user + kernel time as % of total logical CPU capacity.
ws and private = working set and private bytes in MiB. peak is the largest
sample. worst_window is the 1-based index of the highest mean per metric.
received counts binary WebSocket payload bytes. changed counts other sessions
whose transcript sequence or presence differed across the phase boundaries.
Idle means silence on the probe connection only. Other sessions stay active.
"""
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
from time import perf_counter as clock, sleep
import tomllib
from datetime import datetime
from urllib.request import build_opener, ProxyHandler, Request

SECONDS = 30
WINDOW = 10
ROOT = Path(__file__).resolve().parents[1]


def workload(mode):
    # Bound the producer even if the observer disconnects.
    end = clock() + SECONDS + 4
    print("BT_LOAD_STARTED", flush=True)
    if mode == "tests":
        while clock() < end:
            result = subprocess.check_output(
                ["node", "tests/term-core.test.js"], cwd=ROOT, timeout=10)
            for line in result.splitlines():
                if clock() >= end:
                    break
                sys.stdout.buffer.write(line + b"\r\n")
                sys.stdout.buffer.flush()
                sleep(0.025)
    elif mode == "heavy":
        frame = 0
        while clock() < end:
            row = f"{frame:08d} " + chr(65 + frame % 26) * 110
            print("\033[H" + "\r\n".join([row] * 40), end="", flush=True)
            frame += 1
            sleep(1 / 30)
    print("BT_LOAD_DONE", flush=True)


def drain(ws, deadline, marker=None):
    size = 0
    tail = b""
    while (remaining := deadline - clock()) > 0:
        try:
            data = ws.recv(timeout=remaining)
        except TimeoutError:
            break
        if isinstance(data, bytes):
            size += len(data)
            if marker:
                tail += data
                if marker in tail:
                    return size
                tail = tail[-len(marker):]
    if marker:
        raise RuntimeError(f"Missing workload marker {marker!r}")
    return size


def measure(ws, process, cores):
    def cpu():
        t = process.cpu_times()
        return t.user + t.system

    previous = cpu()
    start = last = clock()
    samples = []
    for i in range(1, SECONDS + 1):
        size = drain(ws, start + i)
        current = cpu()
        now = clock()
        mem = process.memory_info()
        if not process.is_running() or abs(now - last - 1) > 0.2:
            raise RuntimeError("Process changed or sample timing exceeded tolerance")
        samples.append(dict(seconds=now-last, cpu=100*(current-previous)/(now-last)/cores,
                            ws=mem.rss/2**20, private=mem.private/2**20, received=size))
        previous, last = current, now
    return samples


def summary(samples):
    result = {}
    for key in ("cpu", "ws", "private"):
        weights = [s["seconds"] if key == "cpu" else 1 for s in samples]
        result[key] = dict(mean=sum(s[key]*w for s, w in zip(samples, weights))/sum(weights),
                           peak=max(s[key] for s in samples))
    result["received"] = sum(s["received"] for s in samples)
    return result


def worst_windows(windows):
    return {key: 1 + max(range(len(windows)), key=lambda i: windows[i][key]["mean"])
            for key in ("cpu", "ws", "private")}


def run(version):
    import psutil
    from websockets.sync.client import connect

    config = tomllib.loads((Path(os.environ["APPDATA"]) / "browser-terminal/config.toml").read_text())
    host = f"127.0.0.1:{int(config['port'])}"
    headers = {"Authorization": "Bearer " + config["token"]}
    client = build_opener(ProxyHandler({}))

    def api(path, method="GET"):
        request = Request(f"http://{host}/{path}", headers=headers, method=method)
        with client.open(request, timeout=5) as response:
            if method == "GET":
                return json.load(response)

    def activity():
        # Query sequence counters only, outside the timed intervals.
        return {s["id"]: api(f"api/transcript?session={s['id']}&since=9007199254740991")["seq"]
                for s in api("api/sessions") if s["id"] != sid}

    info = api("version")
    if info["name"] != "browser-terminal" or info["version"] != version:
        raise RuntimeError("Unexpected /version")
    process = psutil.Process(info["pid"])
    cores = psutil.cpu_count()
    report = dict(server=info, host=socket.gethostname(), cores=cores, phases={})
    existing = {s["id"] for s in api("api/sessions")}
    with connect(f"ws://{host}/ws?session=new&name=perf-round", proxy=None,
                 additional_headers=headers, compression=None) as ws:
        hello = json.loads(ws.recv(timeout=10))
        sid = hello["id"]
        if hello["type"] != "session" or not sid or sid in existing:
            raise RuntimeError("Expected a new session")
        try:
            ws.send(json.dumps(dict(type="resize", cols=120, rows=40)))
            drain(ws, clock()+4)
            for mode in ("idle", "tests", "heavy"):
                before = activity()
                if mode != "idle":
                    def quote(path):
                        return "'" + str(path).replace("'", "''") + "'"
                    command = f"& {quote(sys.executable)} {quote(Path(__file__).resolve())} --load {mode}\r"
                    ws.send(json.dumps(dict(type="input", data=command)))
                    drain(ws, clock()+15, b"BT_LOAD_STARTED")
                    drain(ws, clock()+2)
                started = datetime.now().astimezone().isoformat(timespec="seconds")
                samples = measure(ws, process, cores)
                after = activity()
                windows = [summary(samples[i:i+WINDOW]) for i in range(0, SECONDS, WINDOW)]
                report["phases"][mode] = dict(
                    start=started, others=len(before),
                    changed=sum(before.get(k) != after.get(k) for k in before.keys() | after.keys()),
                    windows=windows, worst_window=worst_windows(windows),
                    overall=summary(samples), samples=samples)
                print(mode, started, summary(samples), file=sys.stderr, flush=True)
                if mode != "idle":
                    drain(ws, clock()+12, b"BT_LOAD_DONE")
                    drain(ws, clock()+1)
                if any(bool(s["received"]) != (mode != "idle") for s in samples):
                    raise RuntimeError(f"Unexpected output rate during {mode}")
        finally:
            if process.is_running() and api("version") == info:
                api("sessions/" + sid, "DELETE")
    return report


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "--load":
        workload(sys.argv[2])
    elif len(sys.argv) == 2:
        print(json.dumps(run(sys.argv[1]), indent=2))
    else:
        sys.exit("Usage: python scripts/perf_round.py VERSION")
