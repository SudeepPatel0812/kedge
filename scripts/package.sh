#!/usr/bin/env bash
# Build release packages into dist/:
#   kedge_<version>_<arch>.deb             Debian / Ubuntu (and WSL)
#   kedge-<version>-linux-<arch>.tar.gz    any systemd Linux (install.sh inside)
#   kedge-<version>-windows.zip            WSL2-based installer for Windows (PowerShell)
#   KedgeSetup-<version>.exe               the same as a Windows installer (needs makensis)
#   kedge-<version>-macos.tar.gz           Lima-VM-based installer for macOS (shell script)
#   Kedge-<version>-macos-app.zip          Kedge.app, which runs that setup on first open
#   Kedge-<version>.dmg                    Kedge.app as a disk image (only when run on a Mac)
#
# Native desktop app binaries built on Windows/macOS can be bundled in:
#   KEDGE_DESKTOP_EXE=path/to/kedge-desktop.exe   (goes into KedgeSetup.exe)
#   KEDGE_DESKTOP_MAC=path/to/kedge-desktop       (goes into Kedge.app)
#
# With cargo-zigbuild installed (`pip install ziglang && cargo install
# cargo-zigbuild`) the Linux binary targets glibc 2.31, so it runs on
# Ubuntu 20.04+, Debian 11+, RHEL 9+. Without it, it needs this machine's glibc.
set -euo pipefail
cd "$(dirname "$0")/.."
VERSION=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
MACHINE=$(uname -m)
case "$MACHINE" in
    x86_64) DEB_ARCH=amd64 ;;
    aarch64) DEB_ARCH=arm64 ;;
    *) DEB_ARCH=$MACHINE ;;
esac
TARGET="$MACHINE-unknown-linux-gnu"

if command -v cargo-zigbuild >/dev/null 2>&1 && [ -z "${NO_ZIG:-}" ]; then
    cargo zigbuild --release --target "$TARGET.2.31"
    BIN="target/$TARGET/release/kedge"
else
    echo "note: cargo-zigbuild not found; the binary will need glibc $(ldd --version | head -1 | grep -o '[0-9.]*$') or newer"
    cargo build --release
    BIN=target/release/kedge
fi

DIST=dist
STAGE="$DIST/stage"
rm -rf "$STAGE"
mkdir -p "$STAGE"

# Licence texts and the notices of every crate compiled into the binary.
NOTICES="$STAGE/THIRD-PARTY-NOTICES.txt"
python3 scripts/gen-notices.py . "$TARGET" "$NOTICES"
# The dashboard embeds the Roboto font (SIL Open Font License 1.1).
LEGAL="LICENSE-MIT LICENSE-APACHE ui/fonts/LICENSE-Roboto.txt $NOTICES"

# --- .deb --------------------------------------------------------------------
D="$STAGE/deb"
install -D -m 0755 "$BIN" "$D/usr/bin/kedge"
install -D -m 0644 packaging/linux/kedge-ui.socket "$D/usr/lib/systemd/system/kedge-ui.socket"
install -D -m 0644 packaging/linux/kedge-ui.service "$D/usr/lib/systemd/system/kedge-ui.service"
install -D -m 0644 packaging/linux/kedge-boot.service "$D/usr/lib/systemd/system/kedge-boot.service"
install -D -m 0644 packaging/linux/kedge.desktop "$D/usr/share/applications/kedge.desktop"
install -D -m 0644 packaging/linux/kedge.svg "$D/usr/share/icons/hicolor/scalable/apps/kedge.svg"
install -D -m 0644 README.md "$D/usr/share/doc/kedge/README.md"
install -m 0644 $LEGAL "$D/usr/share/doc/kedge/"
sed "s/@NAME@/kedge/g" packaging/deb/copyright > "$D/usr/share/doc/kedge/copyright"
mkdir -p "$D/DEBIAN"
SIZE=$(du -sk "$D/usr" | cut -f1)
sed -e "s/@VERSION@/$VERSION/" -e "s/@ARCH@/$DEB_ARCH/" -e "s/@SIZE@/$SIZE/" packaging/deb/control > "$D/DEBIAN/control"
for s in postinst prerm postrm; do install -m 0755 "packaging/deb/$s" "$D/DEBIAN/$s"; done
DEB="$DIST/kedge_${VERSION}_${DEB_ARCH}.deb"
dpkg-deb --root-owner-group --build "$D" "$DEB" >/dev/null

# --- Linux tarball -------------------------------------------------------------
NAME="kedge-$VERSION-linux-$MACHINE"
T="$STAGE/$NAME"
mkdir -p "$T"
install -m 0755 "$BIN" "$T/kedge"
install -m 0755 packaging/linux/install.sh packaging/linux/uninstall.sh "$T/"
install -m 0644 packaging/linux/kedge-ui.socket packaging/linux/kedge-ui.service packaging/linux/kedge-boot.service \
    packaging/linux/kedge.desktop packaging/linux/kedge.svg README.md $LEGAL "$T/"
tar -C "$STAGE" -czf "$DIST/$NAME.tar.gz" "$NAME"

if [ -n "${ONLY_LINUX:-}" ]; then
    rm -rf "$STAGE"
    ls -la "$DIST"
    exit 0
fi

# --- Windows (WSL2) ------------------------------------------------------------
W="$STAGE/kedge-$VERSION-windows"
mkdir -p "$W"
cp "$DEB" packaging/vm-install.sh $LEGAL "$W/"
cp packaging/windows/{README.txt,install-windows.ps1,uninstall-windows.ps1,open-kedge.ps1,kedge-diagnose.ps1,kedge-keepalive.ps1,kedge.cmd,kedge.ico} "$W/"
if [ -n "${KEDGE_DESKTOP_EXE:-}" ]; then
    cp "$KEDGE_DESKTOP_EXE" "$W/kedge-desktop.exe"
    python3 scripts/gen-notices.py desktop x86_64-pc-windows-msvc "$W/THIRD-PARTY-NOTICES-desktop.txt"
fi
# Source too, so ARM64 Windows can build kedge inside WSL.
tar --exclude=./target --exclude=./desktop/target --exclude=./dist --exclude=./.git -czf "$STAGE/kedge-src.tar.gz" .
mv "$STAGE/kedge-src.tar.gz" "$W/"
(cd "$STAGE" && rm -f "../kedge-$VERSION-windows.zip" && python3 -m zipfile -c "../kedge-$VERSION-windows.zip" "kedge-$VERSION-windows")
if command -v makensis >/dev/null 2>&1; then
    # The installer's licence page shows both licences.
    { echo "kedge is licensed under either of the MIT licence or the Apache License 2.0, at your option."
      echo "Third-party notices are in THIRD-PARTY-NOTICES.txt."; echo
      cat LICENSE-MIT; echo; echo "----------------------------------------------------------------------"; echo
      cat LICENSE-APACHE; } > "$STAGE/LICENSE.txt"
    NSIS_IN="$STAGE/nsis"
    rm -rf "$NSIS_IN" && cp -R "$W" "$NSIS_IN" && mv "$STAGE/LICENSE.txt" "$NSIS_IN/"
    makensis -V2 -DVERSION="$VERSION" -DPAYLOAD="$(pwd)/$NSIS_IN" -DOUTFILE="$(pwd)/$DIST/KedgeSetup-$VERSION.exe" packaging/windows/kedge.nsi
else
    echo "note: makensis not found; skipping KedgeSetup.exe (apt install nsis / brew install makensis)"
fi

# --- macOS (Lima VM) -----------------------------------------------------------
M="$STAGE/kedge-$VERSION-macos"
mkdir -p "$M"
cp "$DEB" "$M/"
install -m 0755 packaging/macos/install-macos.sh packaging/macos/uninstall-macos.sh packaging/macos/kedge "$M/"
install -m 0644 packaging/macos/kedge-lima.yaml packaging/macos/README.txt $LEGAL "$M/"
install -m 0755 packaging/vm-install.sh "$M/"
cp "$W/kedge-src.tar.gz" "$M/"
tar -C "$STAGE" -czf "$DIST/kedge-$VERSION-macos.tar.gz" "kedge-$VERSION-macos"

# Kedge.app: the same setup inside an app bundle that runs it on first open.
scripts/make-macos-app.sh "$M" "$STAGE" "$VERSION" "${KEDGE_DESKTOP_MAC:-}" >/dev/null
if [ -n "${KEDGE_DESKTOP_MAC:-}" ]; then
    python3 scripts/gen-notices.py desktop aarch64-apple-darwin "$STAGE/Kedge.app/Contents/Resources/THIRD-PARTY-NOTICES-desktop.txt"
fi
rm -f "$DIST/Kedge-$VERSION-macos-app.zip"
if [ "$(uname)" = Darwin ]; then
    scripts/make-dmg.sh "$STAGE/Kedge.app" "$DIST/Kedge-$VERSION.dmg"   # signs the app too
    ditto -c -k --keepParent "$STAGE/Kedge.app" "$DIST/Kedge-$VERSION-macos-app.zip"
else
    (cd "$STAGE" && zip -qry "../Kedge-$VERSION-macos-app.zip" Kedge.app)
fi

rm -rf "$STAGE"
ls -la "$DIST"
