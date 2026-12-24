#!/usr/bin/env bash
# Assemble Kedge.app (runs on any OS).
#   scripts/make-macos-app.sh <setup-dir> <out-dir> <version> [kedge-desktop binary]
# <setup-dir> holds the macOS installer files (install-macos.sh, the .deb, ...);
# they go in Contents/Resources/setup and run the first time Kedge is opened.
# With a macOS kedge-desktop binary (built on a Mac; see the release workflow)
# the app opens the native desktop app, otherwise the dashboard window.
set -euo pipefail
SETUP=$1 OUT=$2 VERSION=$3 DESKTOP=${4:-}
ROOT=$(cd "$(dirname "$0")/.." && pwd)
APP="$OUT/Kedge.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources/setup"
sed "s/@VERSION@/$VERSION/g" "$ROOT/packaging/macos/app/Info.plist" > "$APP/Contents/Info.plist"
printf 'APPL????' > "$APP/Contents/PkgInfo"
install -m 0755 "$ROOT/packaging/macos/app/launcher" "$APP/Contents/MacOS/Kedge"
install -m 0644 "$ROOT/packaging/macos/app/kedge.icns" "$APP/Contents/Resources/kedge.icns"
cp -R "$SETUP"/. "$APP/Contents/Resources/setup/"
if [ -n "$DESKTOP" ]; then
    install -m 0755 "$DESKTOP" "$APP/Contents/MacOS/kedge-desktop"
fi
echo "$APP"
