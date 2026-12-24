#!/usr/bin/env bash
# Install kedge on macOS.
#
# Containers need a Linux kernel, so, like Docker Desktop, kedge runs in a
# small Linux VM. This uses Lima (Apple's Virtualization framework): it
# creates the VM, installs kedge inside it, and adds a `kedge` command
# and a Kedge app to your Mac.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
VM=kedge

if ! command -v limactl >/dev/null 2>&1; then
    if command -v brew >/dev/null 2>&1; then
        echo "Installing Lima with Homebrew..."
        brew install lima
    else
        echo "kedge needs Lima to run its Linux VM. Install Homebrew from https://brew.sh, then run this again."
        exit 1
    fi
fi

if ! limactl list -q 2>/dev/null | grep -qx "$VM"; then
    echo "Creating the kedge VM (downloads Ubuntu, about 600 MB, first time only)..."
    limactl create --name="$VM" --tty=false "$HERE/kedge-lima.yaml"
fi
if [ "$(limactl list --format '{{.Status}}' "$VM")" != "Running" ]; then
    limactl start "$VM"
fi

echo "Installing kedge inside the VM..."
limactl copy "$HERE"/kedge_*.deb "$HERE/vm-install.sh" "$HERE/kedge-src.tar.gz" "$VM:/tmp/"
VM_USER=$(limactl shell "$VM" whoami)
limactl shell "$VM" sudo env KEDGE_USER="$VM_USER" bash /tmp/vm-install.sh

# The `kedge` command on your Mac.
if [ -w /usr/local/bin ]; then
    BIN_DIR=/usr/local/bin
else
    BIN_DIR="$HOME/.local/bin"
    mkdir -p "$BIN_DIR"
fi
install -m 0755 "$HERE/kedge" "$BIN_DIR/kedge"

# Kedge.app from the .dmg already is the app; nothing more to add.
if [ -n "${KEDGE_APP_BUNDLE:-}" ]; then
    echo
    echo "kedge is installed. Open Kedge again to see your containers."
    echo "  - In a terminal: kedge run --rm alpine echo hello"
    case ":$PATH:" in *":$BIN_DIR:"*) ;; *) echo "  - Add $BIN_DIR to your PATH to use the kedge command." ;; esac
    exit 0
fi

# A small Kedge.app so it can be opened from Launchpad/Spotlight.
APP="$HOME/Applications/Kedge.app"
mkdir -p "$APP/Contents/MacOS"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>Kedge</string>
  <key>CFBundleIdentifier</key><string>dev.kedge.launcher</string>
  <key>CFBundleExecutable</key><string>kedge-open</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>LSUIElement</key><true/>
</dict></plist>
PLIST
cat > "$APP/Contents/MacOS/kedge-open" <<LAUNCH
#!/bin/bash
export PATH="/opt/homebrew/bin:/usr/local/bin:\$PATH"
exec "$BIN_DIR/kedge" open
LAUNCH
chmod +x "$APP/Contents/MacOS/kedge-open"

echo
echo "kedge is installed."
echo "  - Open Kedge from Spotlight or ~/Applications to see the dashboard."
echo "  - In a terminal: kedge run --rm alpine echo hello"
case ":$PATH:" in *":$BIN_DIR:"*) ;; *) echo "  - Add $BIN_DIR to your PATH to use the kedge command." ;; esac
