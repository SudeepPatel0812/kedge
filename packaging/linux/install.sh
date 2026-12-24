#!/bin/sh
# Install kedge from the release tarball (any systemd-based Linux).
#   sudo ./install.sh            installs to /usr/local
#   sudo PREFIX=/usr ./install.sh
set -eu

if [ "$(id -u)" -ne 0 ]; then
    exec sudo PREFIX="${PREFIX:-/usr/local}" "$0" "$@"
fi
PREFIX=${PREFIX:-/usr/local}
HERE=$(cd "$(dirname "$0")" && pwd)

echo "Installing kedge to $PREFIX"
install -D -m 0755 "$HERE/kedge" "$PREFIX/bin/kedge"
install -D -m 0644 "$HERE/kedge.desktop" "$PREFIX/share/applications/kedge.desktop"
install -D -m 0644 "$HERE/kedge.svg" "$PREFIX/share/icons/hicolor/scalable/apps/kedge.svg"
for f in README.md LICENSE-MIT LICENSE-APACHE THIRD-PARTY-NOTICES.txt; do
    [ -f "$HERE/$f" ] && install -D -m 0644 "$HERE/$f" "$PREFIX/share/doc/kedge/$f"
done
install -D -m 0644 "$HERE/kedge-ui.socket" /etc/systemd/system/kedge-ui.socket
sed "s#/usr/bin/kedge#$PREFIX/bin/kedge#" "$HERE/kedge-ui.service" > /etc/systemd/system/kedge-ui.service
sed "s#/usr/bin/kedge#$PREFIX/bin/kedge#" "$HERE/kedge-boot.service" > /etc/systemd/system/kedge-boot.service
chmod 0644 /etc/systemd/system/kedge-ui.service /etc/systemd/system/kedge-boot.service

getent group kedge >/dev/null || groupadd --system kedge
if [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != root ]; then
    usermod -aG kedge "$SUDO_USER"
    echo "Added $SUDO_USER to the kedge group."
fi

missing=""
for tool in ip iptables nsenter; do
    command -v "$tool" >/dev/null 2>&1 || missing="$missing $tool"
done
[ -z "$missing" ] || echo "Warning: missing$missing. Install iproute2, iptables and util-linux for container networking."

if [ -d /run/systemd/system ]; then
    systemctl daemon-reload
    systemctl enable --now kedge-ui.socket
    systemctl enable kedge-boot.service
else
    echo "systemd isn't running, so the dashboard won't start on demand. Use 'sudo kedge ui' instead."
fi
command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database -q "$PREFIX/share/applications" || true
command -v gtk-update-icon-cache >/dev/null 2>&1 && gtk-update-icon-cache -q "$PREFIX/share/icons/hicolor" || true

cat <<EOF

kedge is installed.
  - Open "Kedge" from your applications menu, or run: kedge open
  - Command line: sudo kedge run --rm alpine echo hello
If 'kedge open' says you need the kedge group, log out and back in first.
EOF
