#!/usr/bin/env python3
"""Memory and startup benchmark: kedge vs Docker, as a report you can present.

    sudo python3 scripts/bench_report.py --image alpine
    sudo python3 scripts/bench_report.py --image alpine --sizes 0,10,30,50 --repeats 3
    sudo python3 scripts/bench_report.py --no-docker        # kedge only

For each runtime and container count N, it starts N idle containers (`sleep`,
one with a published port), waits for them to settle, and measures the
memory of the runtime's *own* processes, not the containers' workloads:

  kedge   the per-container `kedge-shim` processes (there is no daemon)
  Docker  dockerd + containerd + containerd-shim-runc-v2 + docker-proxy

PSS (proportional set size) is the headline: shared pages are split fairly
between the processes that map them, so summing PSS doesn't double-count.
RSS and private memory are recorded too. It also times `run -d` for every
container. Each point is the median of --repeats runs.

Writes to --out (default ./bench-report): report.html (charts, open it in a
browser), results.json and results.csv. Only the standard library is used.
"""
import argparse
import csv
import datetime
import json
import os
import platform
import re
import shutil
import statistics
import subprocess
import sys
import time

KEDGE_ROOT = os.environ.get("KEDGE_ROOT", "/var/lib/kedge")


def sh(cmd, check=True, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, check=check, **kw)


def mem(pid):
    """(rss, pss, private) in kB from /proc/<pid>/smaps_rollup."""
    try:
        text = open(f"/proc/{pid}/smaps_rollup").read()
    except OSError:
        return (0, 0, 0)
    get = lambda k: int(re.search(rf"^{k}:\s+(\d+)", text, re.M).group(1)) if re.search(rf"^{k}:", text, re.M) else 0
    return (get("Rss"), get("Pss"), get("Private_Clean") + get("Private_Dirty"))


def cmdline(pid):
    try:
        return open(f"/proc/{pid}/cmdline", "rb").read().split(b"\0")
    except OSError:
        return []


def pids():
    return [int(p) for p in os.listdir("/proc") if p.isdigit()]


def comm(pid):
    try:
        return open(f"/proc/{pid}/comm").read().strip()
    except OSError:
        return ""


def total(pidlist):
    out = [0, 0, 0]
    for p in pidlist:
        for i, v in enumerate(mem(p)):
            out[i] += v
    return {"rss_kb": out[0], "pss_kb": out[1], "private_kb": out[2], "procs": len(pidlist)}


# --------------------------------------------------------------------------
# kedge
# --------------------------------------------------------------------------

def kedge_ids(prefix):
    ids = []
    cdir = os.path.join(KEDGE_ROOT, "containers")
    for d in os.listdir(cdir) if os.path.isdir(cdir) else []:
        try:
            st = json.load(open(os.path.join(cdir, d, "state.json")))
        except (OSError, ValueError):
            continue
        if st.get("name", "").startswith(prefix):
            ids.append(st["id"])
    return ids


def kedge_shims(ids):
    want = set(i.encode() for i in ids)
    found = []
    for p in pids():
        c = cmdline(p)
        if len(c) > 2 and c[0] == b"kedge-shim" and c[2] in want:
            found.append(p)
    return found


def run_kedge(kedge, image, n, prefix, port):
    starts = []
    for i in range(n):
        args = [kedge, "run", "-d", "--name", f"{prefix}{i}"]
        if i == 0:
            args += ["-p", f"{port}:80"]
        t = time.perf_counter()
        sh(args + [image, "sleep", "3600"])
        starts.append((time.perf_counter() - t) * 1000)
    return starts


def clean_kedge(kedge, prefix):
    names = []
    cdir = os.path.join(KEDGE_ROOT, "containers")
    for d in os.listdir(cdir) if os.path.isdir(cdir) else []:
        try:
            st = json.load(open(os.path.join(cdir, d, "state.json")))
        except (OSError, ValueError):
            continue
        if st.get("name", "").startswith(prefix):
            names.append(st["name"])
    if names:
        sh([kedge, "rm", "-f", *names], check=False)


def measure_kedge(kedge, image, n, settle):
    prefix = "kbench-"
    clean_kedge(kedge, prefix)
    starts = run_kedge(kedge, image, n, prefix, 19080) if n else []
    time.sleep(settle)
    shims = kedge_shims(kedge_ids(prefix))
    if len(shims) != n:
        print(f"  warning: found {len(shims)} kedge shims for {n} containers", file=sys.stderr)
    m = total(shims)
    clean_kedge(kedge, prefix)
    return {"total": m, "parts": {"kedge-shim": m}, "start_ms": starts}


# --------------------------------------------------------------------------
# Docker
# --------------------------------------------------------------------------

def docker_procs(ids):
    want = set(ids)
    out = {"dockerd": [], "containerd": [], "containerd-shim": [], "docker-proxy": []}
    for p in pids():
        name = comm(p)
        if name == "dockerd":
            out["dockerd"].append(p)
        elif name == "containerd":
            out["containerd"].append(p)
        elif name.startswith("containerd-shim"):
            c = b" ".join(cmdline(p)).decode(errors="replace")
            if any(i in c for i in want):
                out["containerd-shim"].append(p)
        elif name == "docker-proxy":
            out["docker-proxy"].append(p)
    return out


def clean_docker(prefix):
    ids = sh(["docker", "ps", "-aq", "--filter", f"name=^{prefix}"], check=False).stdout.split()
    if ids:
        sh(["docker", "rm", "-f", *ids], check=False)


def measure_docker(image, n, settle):
    prefix = "dbench-"
    clean_docker(prefix)
    starts, ids = [], []
    for i in range(n):
        args = ["docker", "run", "-d", "--name", f"{prefix}{i}"]
        if i == 0:
            args += ["-p", "19081:80"]
        t = time.perf_counter()
        r = sh(args + [image, "sleep", "3600"])
        starts.append((time.perf_counter() - t) * 1000)
        ids.append(r.stdout.strip())
    time.sleep(settle)
    procs = docker_procs(ids)
    parts = {k: total(v) for k, v in procs.items()}
    allp = [p for v in procs.values() for p in v]
    m = total(allp)
    clean_docker(prefix)
    return {"total": m, "parts": parts, "start_ms": starts}


# --------------------------------------------------------------------------

def binary_sizes(kedge):
    def size(name):
        p = shutil.which(name)
        return os.path.getsize(os.path.realpath(p)) if p else None

    kedge_path = shutil.which(kedge) or kedge
    docker = {n: size(n) for n in ["docker", "dockerd", "containerd", "containerd-shim-runc-v2", "runc", "docker-proxy"]}
    return {
        "kedge": {"kedge": os.path.getsize(os.path.realpath(kedge_path)) if os.path.exists(kedge_path) else None},
        "docker": {k: v for k, v in docker.items() if v},
    }


def environment(kedge, use_docker, image):
    def first(cmd):
        try:
            return sh(cmd, check=False).stdout.strip().splitlines()[0]
        except (IndexError, OSError):
            return None

    cpu = None
    try:
        cpu = next(l.split(":", 1)[1].strip() for l in open("/proc/cpuinfo") if l.startswith("model name"))
    except (OSError, StopIteration):
        pass
    memtotal = None
    try:
        memtotal = int(re.search(r"MemTotal:\s+(\d+)", open("/proc/meminfo").read()).group(1))
    except (OSError, AttributeError):
        pass
    return {
        "date": datetime.datetime.now().astimezone().isoformat(timespec="seconds"),
        "host": platform.node(),
        "kernel": platform.release(),
        "os": first(["sh", "-c", ". /etc/os-release 2>/dev/null && echo \"$PRETTY_NAME\""]),
        "cpu": cpu,
        "cpus": os.cpu_count(),
        "mem_total_kb": memtotal,
        "kedge_version": first([kedge, "--version"]),
        "docker_version": first(["docker", "version", "--format", "{{.Server.Version}}"]) if use_docker else None,
        "image": image,
    }


def median(xs):
    return statistics.median(xs) if xs else None


def slope(points):
    """Least-squares MB per container over (n, mb) points with n > 0."""
    pts = [(n, y) for n, y in points if n > 0 and y is not None]
    if len(pts) < 2:
        return None
    mx = sum(n for n, _ in pts) / len(pts)
    my = sum(y for _, y in pts) / len(pts)
    den = sum((n - mx) ** 2 for n, _ in pts)
    return sum((n - mx) * (y - my) for n, y in pts) / den if den else None


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--image", default="mini", help="image to run in both (default: mini)")
    ap.add_argument("--sizes", default="0,10,30,50", help="container counts (default: 0,10,30,50)")
    ap.add_argument("--repeats", type=int, default=3, help="runs per point; the median is reported (default: 3)")
    ap.add_argument("--settle", type=float, default=3.0, help="seconds to wait before measuring (default: 3)")
    ap.add_argument("--kedge", default="kedge", help="kedge binary (default: kedge on PATH)")
    ap.add_argument("--no-docker", action="store_true", help="measure kedge only")
    ap.add_argument("--out", default="bench-report", help="output folder (default: ./bench-report)")
    a = ap.parse_args()

    if os.geteuid() != 0:
        sys.exit("run as root: sudo python3 scripts/bench_report.py ...")
    sizes = sorted({int(s) for s in a.sizes.split(",") if s.strip()})
    use_docker = not a.no_docker
    if use_docker and sh(["docker", "info"], check=False).returncode != 0:
        sys.exit("Docker isn't running (start it, or pass --no-docker to measure kedge only)")
    for tool in (["kedge"] + (["docker"] if use_docker else [])):
        listing = sh([a.kedge if tool == "kedge" else "docker", "images"], check=False).stdout
        img = a.image.split(":")[0]
        if not re.search(rf"(^|\s|/){re.escape(img)}[\s:]", listing, re.M):
            sys.exit(f"{tool} doesn't have the image {a.image}; pull or import it first")

    runtimes = ["kedge"] + (["docker"] if use_docker else [])
    raw = {rt: {str(n): [] for n in sizes} for rt in runtimes}
    for r in range(a.repeats):
        for n in sizes:
            for rt in runtimes:
                print(f"run {r + 1}/{a.repeats}  {rt:<6} {n:>3} containers ...", end=" ", flush=True)
                res = measure_kedge(a.kedge, a.image, n, a.settle) if rt == "kedge" else measure_docker(a.image, n, a.settle)
                raw[rt][str(n)].append(res)
                print(f"{res['total']['pss_kb'] / 1024:7.1f} MB PSS")

    summary = {}
    for rt in runtimes:
        pts = []
        for n in sizes:
            runs = raw[rt][str(n)]
            parts = {}
            for part in runs[0]["parts"]:
                parts[part] = round(median([x["parts"][part]["pss_kb"] for x in runs]) / 1024, 2)
            starts = [s for x in runs for s in x["start_ms"]]
            pts.append({
                "n": n,
                "pss_mb": round(median([x["total"]["pss_kb"] for x in runs]) / 1024, 2),
                "rss_mb": round(median([x["total"]["rss_kb"] for x in runs]) / 1024, 2),
                "private_mb": round(median([x["total"]["private_kb"] for x in runs]) / 1024, 2),
                "procs": int(median([x["total"]["procs"] for x in runs])),
                "start_ms_median": round(median(starts), 1) if starts else None,
                "parts_pss_mb": parts,
            })
        idle = next((p["pss_mb"] for p in pts if p["n"] == 0), None)
        summary[rt] = {
            "points": pts,
            "idle_mb": idle,
            "per_container_mb": round(slope([(p["n"], p["pss_mb"]) for p in pts]) or 0, 3),
            "start_ms_median": round(median([s for n in sizes for x in raw[rt][str(n)] for s in x["start_ms"]]) or 0, 1),
        }

    result = {
        "environment": environment(a.kedge, use_docker, a.image),
        "settings": {"sizes": sizes, "repeats": a.repeats, "settle_s": a.settle},
        "binaries_bytes": binary_sizes(a.kedge),
        "summary": summary,
        "raw": raw,
    }
    os.makedirs(a.out, exist_ok=True)
    with open(os.path.join(a.out, "results.json"), "w") as f:
        json.dump(result, f, indent=2)
    with open(os.path.join(a.out, "results.csv"), "w", newline="") as f:
        w = csv.writer(f)
        w.writerow(["runtime", "containers", "pss_mb", "rss_mb", "private_mb", "processes", "start_ms_median"])
        for rt in runtimes:
            for p in summary[rt]["points"]:
                w.writerow([rt, p["n"], p["pss_mb"], p["rss_mb"], p["private_mb"], p["procs"], p["start_ms_median"]])
    template = open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "bench_report.html")).read()
    data = json.dumps({k: result[k] for k in ("environment", "settings", "binaries_bytes", "summary")})
    with open(os.path.join(a.out, "report.html"), "w") as f:
        f.write(template.replace("/*__DATA__*/null", data.replace("</", "<\\/")))

    print()
    print(f"{'':<8}{'idle':>10}{'per container':>16}{'start (median)':>17}")
    for rt in runtimes:
        s = summary[rt]
        print(f"{rt:<8}{s['idle_mb']:>8.1f} MB{s['per_container_mb']:>13.2f} MB{s['start_ms_median']:>14.0f} ms")
    print(f"\nWrote {a.out}/report.html, results.json and results.csv")


if __name__ == "__main__":
    main()
