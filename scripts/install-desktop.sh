#!/usr/bin/env bash
# Install the app for the current user: binary, icon and menu entry.
# Usage: scripts/install-desktop.sh [path-to-binary]
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
bin="${1:-$root/target/release/msweb-scraper}"

[ -x "$bin" ] || { echo "no binary at $bin — run 'cargo build --release' first" >&2; exit 1; }

bindir="$HOME/.local/bin"
appdir="$HOME/.local/share/applications"
icondir="$HOME/.local/share/icons/hicolor"
mkdir -p "$bindir" "$appdir" "$icondir/1024x1024/apps" "$icondir/256x256/apps" "$icondir/48x48/apps"

install -m 755 "$bin" "$bindir/msweb-scraper"
install -m 644 "$root/assets/icon-1024.png" "$icondir/1024x1024/apps/msweb-scraper.png"
install -m 644 "$root/assets/icon-256.png"  "$icondir/256x256/apps/msweb-scraper.png"
install -m 644 "$root/assets/icon-48.png"   "$icondir/48x48/apps/msweb-scraper.png"
sed "s|^Exec=.*|Exec=$bindir/msweb-scraper|" "$root/packaging/msweb-scraper.desktop" > "$appdir/msweb-scraper.desktop"
chmod 644 "$appdir/msweb-scraper.desktop"

gtk-update-icon-cache -f -t "$icondir" >/dev/null 2>&1 || true
update-desktop-database "$appdir" >/dev/null 2>&1 || true

echo "installed: $bindir/msweb-scraper"
echo "menu entry: $appdir/msweb-scraper.desktop"
