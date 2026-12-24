#!/usr/bin/env bash
# Build a tiny rootfs tarball from binaries already on this host (plus the
# shared libraries they need). Handy for testing `kedge import` offline.
#
#   ./scripts/make-rootfs.sh mini.tar.gz
#   EXTRA="nc curl" ./scripts/make-rootfs.sh net.tar.gz   # add more host tools
#   sudo kedge import mini.tar.gz mini
set -euo pipefail
OUT=${1:-mini.tar.gz}
WORK=$(mktemp -d)
ROOT="$WORK/rootfs"
mkdir -p "$ROOT"/{bin,etc,tmp,root}
chmod 1777 "$ROOT/tmp"

for b in sh bash ls cat ps hostname id sleep echo mkdir touch mount whoami \
         head grep env cut sed wc yes timeout readlink kill tr tty stty ln cp mv rm chmod chown stat ${EXTRA:-}; do
  p=$(type -P "$b") || { echo "skipping $b (not found)"; continue; }
  cp -L "$p" "$ROOT/bin/"
  for lib in $(ldd "$p" 2>/dev/null | grep -o '/[^ ]*'); do
    mkdir -p "$ROOT$(dirname "$lib")"
    [ -e "$ROOT$lib" ] || cp -L "$lib" "$ROOT$lib"
  done
done
grep -E '^(root|nobody):' /etc/passwd > "$ROOT/etc/passwd"
grep -E '^(root|nogroup):' /etc/group > "$ROOT/etc/group"

tar -C "$ROOT" -czf "$OUT" .
echo "wrote $OUT ($(du -h "$OUT" | cut -f1)); temp dir: $WORK"
