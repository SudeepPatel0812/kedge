#!/usr/bin/env bash
# Remove kedge from macOS: deletes the kedge VM (and every image and
# container in it), the kedge command and Kedge.app.
set -euo pipefail
export PATH="/opt/homebrew/bin:/usr/local/bin:$PATH"
read -r -p "This deletes the kedge VM with all its images and containers. Continue? [y/N] " answer
[ "$answer" = y ] || [ "$answer" = Y ] || exit 0
command -v limactl >/dev/null 2>&1 && limactl delete -f kedge 2>/dev/null || true
rm -f /usr/local/bin/kedge "$HOME/.local/bin/kedge"
rm -rf "$HOME/Applications/Kedge.app"
echo "kedge removed. Lima itself is still installed (brew uninstall lima to remove it)."
