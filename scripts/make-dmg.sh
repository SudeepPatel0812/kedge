#!/usr/bin/env bash
# Turn Kedge.app into a drag-to-Applications disk image. Needs a Mac (hdiutil).
#   scripts/make-dmg.sh <path/to/Kedge.app> <out.dmg>
# Signing: with KEDGE_SIGN_IDENTITY="Developer ID Application: ..." the app is
# signed with that identity (hardened runtime); otherwise it gets an ad-hoc
# signature, which Apple Silicon needs to run it at all. Notarize a signed
# image with: xcrun notarytool submit <out.dmg> --keychain-profile <profile> --wait
set -euo pipefail
APP=$1 DMG=$2
[ "$(uname)" = Darwin ] || { echo "make-dmg.sh needs macOS (hdiutil)" >&2; exit 1; }
if [ -n "${KEDGE_SIGN_IDENTITY:-}" ]; then
    codesign --force --deep --options runtime --timestamp -s "$KEDGE_SIGN_IDENTITY" "$APP"
else
    codesign --force --deep -s - "$APP"
fi
codesign --verify --deep --strict "$APP"
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
cp -R "$APP" "$WORK/"
ln -s /Applications "$WORK/Applications"
rm -f "$DMG"
hdiutil create -volname Kedge -srcfolder "$WORK" -fs HFS+ -format UDZO -ov "$DMG"
if [ -n "${KEDGE_SIGN_IDENTITY:-}" ]; then
    codesign --force -s "$KEDGE_SIGN_IDENTITY" "$DMG"
fi
echo "$DMG"
