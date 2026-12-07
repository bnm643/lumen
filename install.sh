#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
# Install Lumen into ~/.local so it shows up in the app launcher and can be pinned.
set -eu
cd "$(dirname "$0")"
cargo build --release
prefix="${HOME}/.local"
bindir="$prefix/bin"
appdir="$prefix/share/applications"
icondir="$prefix/share/icons/hicolor/scalable/apps"
install -d "$bindir" "$appdir" "$icondir"
install -m 755 target/release/lumen "$bindir/lumen"
# Absolute Exec so a dock launch works when ~/.local/bin is not on PATH.
awk -v bin="$bindir/lumen" '
  $0 == "Exec=lumen" { print "Exec=" bin; next }
  { print }
' data/app.lumen.AgentViewer.desktop > "$appdir/app.lumen.AgentViewer.desktop"
chmod 644 "$appdir/app.lumen.AgentViewer.desktop"
install -m 644 assets/lumen.svg "$icondir/app.lumen.AgentViewer.svg"
if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$appdir" || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -f -t "$prefix/share/icons/hicolor" || true
fi
printf 'Installed %s\n' "$bindir/lumen"
printf 'Desktop file: %s\n' "$appdir/app.lumen.AgentViewer.desktop"
printf 'Pin Lumen from the COSMIC app library.\n'
