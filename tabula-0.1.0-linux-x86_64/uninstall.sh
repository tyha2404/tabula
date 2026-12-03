#!/usr/bin/env sh
# Remove what install.sh installed. Settings in ~/.config/tabula are kept.
set -eu
PREFIX=${PREFIX:-$HOME/.local}
rm -f "$PREFIX/bin/tabula" "$PREFIX/share/applications/tabula.desktop"
rm -f "$PREFIX"/share/icons/hicolor/*/apps/tabula.png "$PREFIX/share/icons/hicolor/scalable/apps/tabula.svg"
rm -rf "$PREFIX/share/doc/tabula"
echo "Removed Tabula from $PREFIX"
