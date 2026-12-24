#!/usr/bin/env python3
"""Measures aterm server memory with 10 full panes.

Starts an isolated server (its own socket and session file under /tmp), opens 10
panes at 77x205 that replay gen.py output (48,800 scrollback lines in total),
marks 3 seen, archives those 3, closes 3 more, and prints the server's RSS
after each step.

Usage: run.py [--runs N] [--max-loaded-mib MIB] [--footprint-dir DIR] ATERM_BINARY
"""

import argparse
import json
import os
import platform
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROWS, COLS = 77, 205
PANE_LINES = [10_000, 10_000, 10_000, 10_000, 3_000, 2_000, 1_500, 1_200, 700, 400]
STAGES = ["idle", "loaded", "seen", "archived", "closed"]


def rss_mib(pid):
    """Resident set size, from /proc on Linux and from ps elsewhere."""
    status = f"/proc/{pid}/status"
    if os.path.exists(status):
        for line in open(status):
            if line.startswith("VmRSS:"):
                return int(line.split()[1]) / 1024
    out = subprocess.run(["ps", "-o", "rss=", "-p", str(pid)], capture_output=True, text=True)
    return int(out.stdout.strip()) / 1024


def cpu_seconds(pid):
    """User plus system CPU time the server has used so far."""
    stat = f"/proc/{pid}/stat"
    if os.path.exists(stat):
        fields = open(stat).read().rsplit(")", 1)[1].split()
        return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")
    out = subprocess.run(["ps", "-o", "time=", "-p", str(pid)], capture_output=True, text=True)
    # [[DD-]HH:]MM:SS[.ss]
    days, _, clock = out.stdout.strip().rpartition("-")
    total = float(days or 0) * 86400
    seconds = 0.0
    for part in clock.split(":"):
        seconds = seconds * 60 + float(part)
    return total + seconds


def save_footprint(pid, directory, name):
    """On macOS, keeps `footprint` output, which splits out MALLOC_SMALL and friends."""
    if not directory or not shutil.which("footprint"):
        return
    os.makedirs(directory, exist_ok=True)
    out = subprocess.run(["footprint", str(pid)], capture_output=True, text=True)
    with open(os.path.join(directory, f"{name}.txt"), "w") as f:
        f.write(out.stdout + out.stderr)


class Server:
    def __init__(self, binary, workdir):
        sock = os.path.join(workdir, "s.sock")
        env = dict(
            os.environ,
            ATERM_SOCKET=sock,
            ATERM_SESSION_FILE=os.path.join(workdir, "session.json"),
            SHELL="/bin/sh",
        )
        self.proc = subprocess.Popen(
            [binary, "server", "--fresh"],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        deadline = time.time() + 10
        while not os.path.exists(sock):
            if time.time() > deadline:
                raise RuntimeError("server did not create its socket")
            time.sleep(0.05)
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.connect(sock)
        self.reader = self.sock.makefile("r")
        self.next_id = 0

    def call(self, method, **params):
        self.next_id += 1
        request = {"id": self.next_id, "method": method, "params": params}
        self.sock.sendall((json.dumps(request) + "\n").encode())
        while True:
            message = json.loads(self.reader.readline())
            if message.get("id") == self.next_id:
                if "error" in message and message["error"]:
                    raise RuntimeError(f"{method}: {message['error']}")
                return message.get("result")

    def stop(self):
        try:
            self.call("server.stop")
            self.proc.wait(timeout=10)
        except Exception:
            self.proc.kill()


def scrollback(server, pane):
    result = server.call("pane.read", pane=pane, format="ansi", scrollback=10**9)
    return result["scrollback"]


def run_once(binary, data, footprint_dir, run):
    workdir = tempfile.mkdtemp(prefix="aterm-bench-", dir="/tmp")
    server = Server(binary, workdir)
    pid = server.proc.pid
    rss = {"idle": rss_mib(pid)}
    try:
        cpu0 = cpu_seconds(pid)
        panes = []
        for path in data:
            command = f"cat '{path}'; exec sleep 100000"
            info = server.call("pane.create", command=command, rows=ROWS, cols=COLS, cwd=HERE)
            panes.append(info["id"])

        # Wait until every line has reached the server, so the number covers the work.
        deadline = time.time() + 120
        while True:
            got = [scrollback(server, p) for p in panes]
            if got == PANE_LINES or time.time() > deadline:
                break
            time.sleep(0.25)
        time.sleep(0.5)
        rss["loaded"] = rss_mib(pid)
        cpu = cpu_seconds(pid) - cpu0
        save_footprint(pid, footprint_dir, f"run{run}-loaded")

        for p in panes[1:4]:
            server.call("pane.set_seen", pane=p, seen=True)
        time.sleep(0.5)
        rss["seen"] = rss_mib(pid)

        for p in panes[1:4]:
            server.call("pane.archive", pane=p)
        time.sleep(0.5)
        rss["archived"] = rss_mib(pid)

        for p in (panes[0], panes[4], panes[7]):
            server.call("pane.close", pane=p)
        time.sleep(1)
        rss["closed"] = rss_mib(pid)
        save_footprint(pid, footprint_dir, f"run{run}-closed")
    finally:
        server.stop()
        shutil.rmtree(workdir, ignore_errors=True)
    return rss, cpu, got


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("binary")
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--max-loaded-mib", type=float)
    parser.add_argument("--footprint-dir")
    args = parser.parse_args()
    binary = os.path.abspath(args.binary)

    datadir = tempfile.mkdtemp(prefix="aterm-bench-data-", dir="/tmp")
    data = []
    for i, lines in enumerate(PANE_LINES):
        path = os.path.join(datadir, f"pane{i}.txt")
        with open(path, "w") as f:
            # The screen holds the last 76 lines plus the empty line under the cursor.
            gen = [sys.executable, os.path.join(HERE, "gen.py"), str(lines + ROWS - 1), str(i + 1)]
            subprocess.run(gen, stdout=f, check=True)
        data.append(path)

    print(f"{binary} on {platform.system()} {platform.machine()}, {args.runs} runs")
    results, failures = [], 0
    try:
        for run in range(1, args.runs + 1):
            rss, cpu, got = run_once(binary, data, args.footprint_dir, run)
            ok = got == PANE_LINES
            failures += not ok
            cells = "  ".join(f"{s} {rss[s]:6.1f}" for s in STAGES)
            print(f"run {run}: RSS MiB  {cells}  | load CPU {cpu:.2f}s | scrollback {sum(got)}{'' if ok else ' MISMATCH ' + str(got)}")
            results.append((rss, cpu))
    finally:
        shutil.rmtree(datadir, ignore_errors=True)

    def summary(values, digits=1):
        median, lo, hi = statistics.median(values), min(values), max(values)
        return f"{median:.{digits}f} ({lo:.{digits}f}-{hi:.{digits}f})"

    for stage in STAGES:
        print(f"{stage:>8} RSS MiB median (range): {summary([r[stage] for r, _ in results])}")
    print(f"load CPU s median (range): {summary([c for _, c in results], 2)}")

    if failures:
        print(f"FAIL: {failures} run(s) did not reach {sum(PANE_LINES)} scrollback lines")
        sys.exit(1)
    loaded = statistics.median(r["loaded"] for r, _ in results)
    if args.max_loaded_mib is not None and loaded > args.max_loaded_mib:
        print(f"FAIL: loaded RSS {loaded:.1f} MiB > {args.max_loaded_mib} MiB")
        sys.exit(1)


if __name__ == "__main__":
    main()
