#!/bin/sh
# Remove kedge installed by install.sh.
#   sudo ./uninstall.sh          keeps images, containers and volumes
#   sudo ./uninstall.sh --purge  also deletes /var/lib/kedge and the kedge group
set -eu
if [ "$(id -u)" -ne 0 ]; then
    exec sudo PREFIX="${PREFIX:-/usr/local}" "$0" "$@"
fi
PREFIX=${PREFIX:-/usr/local}

if [ -d /run/systemd/system ]; then
    systemctl disable --now kedge-ui.socket kedge-ui.service kedge-boot.service 2>/dev/null || true
fi
rm -f /etc/systemd/system/kedge-ui.socket /etc/systemd/system/kedge-ui.service /etc/systemd/system/kedge-boot.service
[ -d /run/systemd/system ] && systemctl daemon-reload || true

if [ "${1:-}" = "--purge" ]; then
    # Stop containers first so nothing is left running from deleted files.
    if [ -x "$PREFIX/bin/kedge" ]; then
        "$PREFIX/bin/kedge" ps -a 2>/dev/null | awk 'NR > 1 {print $NF}' | while read -r name; do
            "$PREFIX/bin/kedge" rm -f "$name" >/dev/null 2>&1 || true
        done
    fi
    rm -rf /var/lib/kedge /run/kedge /etc/kedge
    getent group kedge >/dev/null && groupdel kedge || true
fi
rm -f "$PREFIX/bin/kedge" "$PREFIX/share/applications/kedge.desktop" "$PREFIX/share/icons/hicolor/scalable/apps/kedge.svg"
rm -rf "$PREFIX/share/doc/kedge"
echo "kedge removed."
