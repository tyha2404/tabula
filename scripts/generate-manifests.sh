#!/usr/bin/env bash
# Generate Homebrew Cask, Scoop, and Winget manifests from dist/SHA256SUMS.
# Usage: scripts/generate-manifests.sh [version]
set -euo pipefail

cd "$(dirname "$0")/.."
ROOT=$PWD
VERSION=${1:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)}
VERSION=${VERSION#v}
DIST=$ROOT/dist
SUMS=$DIST/SHA256SUMS

if [ ! -f "$SUMS" ]; then
  echo "Missing $SUMS (run packaging or generate SHA256SUMS first)" >&2
  exit 1
fi

lookup_sha() {
  local pattern=$1
  awk -v pat="$pattern" '$2 ~ pat { print $1; exit }' "$SUMS"
}

MACOS_DMG_SHA=$(lookup_sha "tabula-${VERSION}-macos-universal\\.dmg$")
WIN_ZIP_SHA=$(lookup_sha "tabula-${VERSION}-windows-x86_64\\.zip$")
WIN_SETUP_SHA=$(lookup_sha "tabula-${VERSION}-windows-x86_64-setup\\.exe$")

OUT=$DIST/manifests
mkdir -p "$OUT/homebrew/Casks" "$OUT/scoop" "$OUT/winget"

if [ -n "$MACOS_DMG_SHA" ]; then
  sed -e "s/@VERSION@/$VERSION/g" \
      -e "s/@MACOS_DMG_SHA256@/$MACOS_DMG_SHA/g" \
      packaging/homebrew/tabula.rb.tmpl > "$OUT/homebrew/Casks/tabula.rb"
  echo "generated $OUT/homebrew/Casks/tabula.rb"
else
  echo "skipping Homebrew Cask (macOS universal DMG checksum not found)"
fi

if [ -n "$WIN_ZIP_SHA" ]; then
  sed -e "s/@VERSION@/$VERSION/g" \
      -e "s/@WINDOWS_ZIP_SHA256@/$WIN_ZIP_SHA/g" \
      packaging/scoop/tabula.json.tmpl > "$OUT/scoop/tabula.json"
  echo "generated $OUT/scoop/tabula.json"
else
  echo "skipping Scoop manifest (Windows zip checksum not found)"
fi

if [ -n "$WIN_SETUP_SHA" ]; then
  WIN_SETUP_SHA_UPPER=$(printf '%s' "$WIN_SETUP_SHA" | tr '[:lower:]' '[:upper:]')
  sed -e "s/@VERSION@/$VERSION/g" \
      -e "s/@WINDOWS_SETUP_SHA256@/$WIN_SETUP_SHA_UPPER/g" \
      packaging/winget/Tabula.Tabula.yaml.tmpl > "$OUT/winget/Tabula.Tabula.yaml"
  echo "generated $OUT/winget/Tabula.Tabula.yaml"
else
  echo "skipping Winget manifest (Windows setup.exe checksum not found)"
fi
