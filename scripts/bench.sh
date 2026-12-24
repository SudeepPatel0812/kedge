#!/usr/bin/env bash
# Usage: sudo N=30 IMAGE=alpine ./scripts/bench.sh
# Needs the image in both kedge and Docker (`kedge pull alpine` and
# `docker pull alpine`, or `kedge import` / `docker import` the same tarball
# as "mini", the default) and a running Docker daemon.
# Memory benchmark: kedge vs Docker, N idle containers each.
# Reports RSS and PSS (proportional set size: shared pages split fairly)
# of the runtime's own processes, excluding the containers' workloads.
R=${KEDGE:-kedge}
N=${N:-10}
IMAGE=${IMAGE:-mini}

mem() { # sum RSS/PSS (kB) over the given pids
  local rss=0 pss=0
  for p in "$@"; do
    [ -r /proc/$p/smaps_rollup ] || continue
    rss=$((rss + $(awk '/^Rss:/{print $2}' /proc/$p/smaps_rollup)))
    pss=$((pss + $(awk '/^Pss:/{print $2}' /proc/$p/smaps_rollup)))
  done
  printf "%7.1f MB RSS  %7.1f MB PSS  (%d procs)\n" "$(echo "$rss/1024" | bc -l)" "$(echo "$pss/1024" | bc -l)" "$#"
}

kedge_procs() { # monitor processes = parents of container inits
  for s in /var/lib/kedge/containers/*/state.json; do
    pid=$(grep -o '"pid": [0-9]*' "$s" | grep -o '[0-9]*$')
    [ "$pid" -gt 0 ] 2>/dev/null && awk '{print $4}' /proc/$pid/stat 2>/dev/null
  done
}

echo "== kedge: $N detached containers (sleep), one with -p"
$R run -d --name rb0 -p 9000:80 "$IMAGE" sleep 1000 >/dev/null
for i in $(seq 1 $((N-1))); do $R run -d --name rb$i "$IMAGE" sleep 1000 >/dev/null; done
sleep 1
echo -n "kedge per-container monitors: "; mem $(kedge_procs)
echo -n "kedge daemon:                 "; echo "none"
for i in $(seq 0 $((N-1))); do $R rm -f rb$i >/dev/null; done

echo "== docker: $N detached containers (sleep), one with -p"
echo -n "dockerd+containerd idle:       "; mem $(pgrep -x dockerd) $(pgrep -x containerd)
docker run -d --name db0 -p 9001:80 "$IMAGE" sleep 1000 >/dev/null
for i in $(seq 1 $((N-1))); do docker run -d --name db$i "$IMAGE" sleep 1000 >/dev/null; done
sleep 1
echo -n "dockerd+containerd loaded:     "; mem $(pgrep -x dockerd) $(pgrep -x containerd)
echo -n "containerd-shims:              "; mem $(pgrep -f containerd-shim-runc-v2)
echo -n "docker-proxy:                  "; mem $(pgrep -x docker-proxy)
docker rm -f $(docker ps -aq --filter name=db) >/dev/null
