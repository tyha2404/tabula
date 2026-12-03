#!/usr/bin/env sh
# Install Tabula for the current user (or PREFIX=/usr/local sudo ./install.sh).
set -eu
PREFIX=${PREFIX:-$HOME/.local}
HERE=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$PREFIX"
cp -R "$HERE/bin" "$HERE/share" "$PREFIX/"
command -v update-desktop-database >/dev/null && update-desktop-database -q "$PREFIX/share/applications" || true
command -v gtk-update-icon-cache >/dev/null && gtk-update-icon-cache -q -t "$PREFIX/share/icons/hicolor" || true
echo "Installed to $PREFIX (run: $PREFIX/bin/tabula)"
case ":$PATH:" in *":$PREFIX/bin:"*) ;; *) echo "Note: $PREFIX/bin is not on your PATH." ;; esac
