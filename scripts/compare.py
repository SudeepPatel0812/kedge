#!/usr/bin/env python3
"""Same app, two runtimes: run N copies of a real server image in kedge and
in Docker, and compare what each costs end to end.

    sudo python3 scripts/compare.py                                   # nginx, 5 copies
    sudo python3 scripts/compare.py --image kennethreitz/httpbin --copies 3

For each runtime it measures:

  ready     time from `run -d` until the app answers HTTP on its published port
  runtime   memory (PSS) of the runtime's own processes, as in bench_report.py
  app       memory (PSS) of the processes inside the containers
  latency   median and p95 of --requests sequential GETs to the first copy

The image is pulled into both first, so ready times don't include downloads.
Needs Docker Engine running in this same Linux: Docker Desktop's engine runs
in its own VM or WSL distro, where its processes can't be measured from here.
"""
import argparse
import http.client
import json
import os
import shutil
import statistics
import sys
import time
import urllib.error
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from bench_report import KEDGE_ROOT, clean_docker, clean_kedge, docker_procs, kedge_ids, kedge_shims, pids, sh, total

OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))  # never via an HTTP proxy


def get(port):
    try:
        OPENER.open(f"http://127.0.0.1:{port}/", timeout=5).read()
    except urllib.error.HTTPError:
        pass  # any HTTP answer, even 404, means the app is serving


def wait_http(port, timeout=60):
    deadline = time.perf_counter() + timeout
    while time.perf_counter() < deadline:
        try:
            get(port)
            return True
        except (OSError, http.client.HTTPException):
            time.sleep(0.02)
    return False


def pid_ns(pid):
    try:
        return os.readlink(f"/proc/{pid}/ns/pid")
    except OSError:
        return None


def app_procs(init_pids):
    """Every process inside the containers: those sharing an init's PID namespace."""
    want = {pid_ns(p) for p in init_pids} - {None}
    return [p for p in pids() if pid_ns(p) in want]


def latency(port, n):
    times = []
    for _ in range(n):
        t = time.perf_counter()
        get(port)
        times.append((time.perf_counter() - t) * 1000)
    times.sort()
    return {
        "median_ms": statistics.median(times),
        "p95_ms": times[min(len(times) - 1, int(len(times) * 0.95))],
        "req_per_s": n / (sum(times) / 1000),
    }


def measure(runtime, kedge, image, n, cport, requests, settle):
    prefix = f"cmp-{runtime}-"
    if runtime == "kedge":
        cli, port0, clean = [kedge], 20000, lambda: clean_kedge(kedge, prefix)
    else:
        cli, port0, clean = ["docker"], 21000, lambda: clean_docker(prefix)
    clean()
    try:
        ready = []
        for i in range(n):
            t = time.perf_counter()
            r = sh(cli + ["run", "-d", "--name", f"{prefix}{i}", "-p", f"{port0 + i}:{cport}", image], check=False)
            if r.returncode:
                sys.exit(f"{runtime} run failed: {r.stderr.strip()}")
            if not wait_http(port0 + i):
                sys.exit(f"{prefix}{i} never answered HTTP on port {port0 + i} (is --port right?)")
            ready.append((time.perf_counter() - t) * 1000)
        time.sleep(settle)
        if runtime == "kedge":
            ids = kedge_ids(prefix)
            overhead = total(kedge_shims(ids))
            inits = [json.load(open(f"{KEDGE_ROOT}/containers/{i}/state.json"))["pid"] for i in ids]
        else:
            ids = sh(["docker", "ps", "-q", "--no-trunc", "--filter", f"name=^{prefix}"]).stdout.split()
            overhead = total([p for procs in docker_procs(ids).values() for p in procs])
            inits = [int(x) for x in sh(["docker", "inspect", "-f", "{{.State.Pid}}", *ids]).stdout.split()]
        app = total(app_procs(inits))
        lat = latency(port0, requests)
    finally:
        clean()
    return {"ready_ms": statistics.median(ready), "runtime": overhead, "app": app, **lat}


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--image", default="nginx", help="server image to run in both (default: nginx)")
    ap.add_argument("--port", type=int, default=80, help="port the app listens on inside the container (default: 80)")
    ap.add_argument("--copies", type=int, default=5, help="containers per runtime (default: 5)")
    ap.add_argument("--requests", type=int, default=500, help="GETs for the latency test (default: 500)")
    ap.add_argument("--settle", type=float, default=3.0, help="seconds to wait before measuring memory (default: 3)")
    ap.add_argument("--kedge", default="kedge", help="kedge binary (default: kedge on PATH)")
    ap.add_argument("--out", default="compare.json", help="results file (default: compare.json)")
    a = ap.parse_args()
    if os.geteuid() != 0:
        sys.exit("run as root (sudo): kedge needs it, and reading other processes' memory does too")
    if not shutil.which("docker") or sh(["docker", "info"], check=False).returncode:
        sys.exit("Docker Engine isn't running here; install it in this Linux (e.g. apt install docker.io)")

    print(f"Pulling {a.image} into both...")
    sh([a.kedge, "pull", a.image])
    sh(["docker", "pull", "-q", a.image])
    res = {}
    for rt in ("kedge", "docker"):
        print(f"Running {a.copies} x {a.image} in {rt}...")
        res[rt] = measure(rt, a.kedge, a.image, a.copies, a.port, a.requests, a.settle)

    mb = lambda kb: f"{kb / 1024:.1f} MB"
    rows = [
        ("Ready (run -d to first HTTP answer)", lambda r: f"{r['ready_ms']:.0f} ms"),
        ("Runtime memory (PSS)", lambda r: mb(r["runtime"]["pss_kb"])),
        ("  runtime processes", lambda r: str(r["runtime"]["procs"])),
        ("App memory (PSS)", lambda r: mb(r["app"]["pss_kb"])),
        ("Total memory", lambda r: mb(r["runtime"]["pss_kb"] + r["app"]["pss_kb"])),
        ("Latency median", lambda r: f"{r['median_ms']:.2f} ms"),
        ("Latency p95", lambda r: f"{r['p95_ms']:.2f} ms"),
        ("Requests/s (one client)", lambda r: f"{r['req_per_s']:.0f}"),
    ]
    print(f"\n{a.copies} x {a.image}, {a.requests} requests\n")
    print(f"{'':38}{'kedge':>14}{'docker':>14}")
    for label, fmt in rows:
        print(f"{label:38}{fmt(res['kedge']):>14}{fmt(res['docker']):>14}")
    with open(a.out, "w") as f:
        json.dump({"image": a.image, "copies": a.copies, "requests": a.requests, "results": res}, f, indent=2)
    print(f"\nWrote {a.out}")


if __name__ == "__main__":
    main()
