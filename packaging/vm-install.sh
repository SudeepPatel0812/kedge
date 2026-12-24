#!/usr/bin/env bash
# Runs as root inside the Linux VM that hosts kedge on macOS (Lima) or
# Windows (WSL2). Installs the bundled .deb for this CPU, or builds kedge
# from source when there isn't one (Apple Silicon Macs, ARM64 Windows).
#   KEDGE_USER=<name> bash vm-install.sh     # also adds <name> to the kedge group
#   bash vm-install.sh enable-systemd         # WSL: exits 3 if WSL must restart
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
export DEBIAN_FRONTEND=noninteractive

if [ "${1:-}" = "enable-systemd" ]; then
    if [ -d /run/systemd/system ]; then exit 0; fi
    if ! grep -qs '^systemd=true' /etc/wsl.conf; then
        printf '\n[boot]\nsystemd=true\n' >> /etc/wsl.conf
    fi
    exit 3
fi

ARCH=$(dpkg --print-architecture)
DEB=$(ls "$HERE"/kedge_*_"$ARCH".deb 2>/dev/null | head -1 || true)
if [ -z "$DEB" ]; then
    echo "No prebuilt kedge for $ARCH; building it from source (a few minutes, first time only)."
    apt-get update -q
    apt-get install -y -q build-essential curl ca-certificates python3
    if ! command -v cargo >/dev/null 2>&1; then
        curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
    fi
    export PATH="$HOME/.cargo/bin:$PATH"
    SRC=$(mktemp -d)
    tar -xzf "$HERE/kedge-src.tar.gz" -C "$SRC"
    (cd "$SRC" && NO_ZIG=1 ONLY_LINUX=1 bash scripts/package.sh)
    DEB=$(ls "$SRC"/dist/kedge_*_"$ARCH".deb | head -1)
fi

apt-get install -y -q "$DEB"

# Inside a VM, published ports must be real listening sockets so Lima/WSL
# forward them to the host; this tells kedge to proxy them (like docker-proxy).
mkdir -p /etc/kedge
touch /etc/kedge/userland-proxy

if [ -n "${KEDGE_USER:-}" ] && id "$KEDGE_USER" >/dev/null 2>&1; then
    usermod -aG kedge "$KEDGE_USER"
fi
if [ -d /run/systemd/system ]; then
    systemctl enable --now kedge-ui.socket
    systemctl enable kedge-boot.service
fi
echo "kedge $(kedge --version | awk '{print $2}') is installed in the VM."
