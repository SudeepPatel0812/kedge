#!/usr/bin/env bash
# Build the native app and package it as dist/kedge-desktop_<version>_<arch>.deb.
# It's a separate package so servers never need GPU or desktop libraries.
#
# Needs: libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libvulkan-dev
#        libx11-xcb-dev libxcb1-dev libfontconfig-dev libfreetype-dev
# The binary needs the glibc of the machine it's built on; build on the
# oldest distro you want to support.
set -euo pipefail
cd "$(dirname "$0")/.."
VERSION=$(grep -m1 '^version' desktop/Cargo.toml | cut -d'"' -f2)
case "$(uname -m)" in x86_64) ARCH=amd64 ;; aarch64) ARCH=arm64 ;; *) ARCH=$(uname -m) ;; esac
(cd desktop && cargo build --release)
TARGET_DIR=${CARGO_TARGET_DIR:-desktop/target}
BIN="$TARGET_DIR/release/kedge-desktop"
STAGE=dist/stage-desktop
rm -rf "$STAGE"
install -D -m 0755 "$BIN" "$STAGE/usr/bin/kedge-desktop"
DOC="$STAGE/usr/share/doc/kedge-desktop"
mkdir -p "$DOC"
python3 scripts/gen-notices.py desktop "$(uname -m)-unknown-linux-gnu" "$DOC/THIRD-PARTY-NOTICES.txt"
install -m 0644 LICENSE-MIT LICENSE-APACHE desktop/assets/fonts/LICENSE-Roboto.txt "$DOC/"
sed "s/@NAME@/kedge-desktop/g" packaging/deb/copyright > "$DOC/copyright"
mkdir -p "$STAGE/DEBIAN"
SIZE=$(du -sk "$STAGE/usr" | cut -f1)
sed -e "s/@VERSION@/$VERSION/g" -e "s/@ARCH@/$ARCH/" -e "s/@SIZE@/$SIZE/" packaging/desktop/control > "$STAGE/DEBIAN/control"
mkdir -p dist
dpkg-deb --root-owner-group --build "$STAGE" "dist/kedge-desktop_${VERSION}_${ARCH}.deb" >/dev/null
rm -rf "$STAGE"
ls -la "dist/kedge-desktop_${VERSION}_${ARCH}.deb"
