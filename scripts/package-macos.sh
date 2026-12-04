#!/usr/bin/env bash
# Build macOS release packages into dist/:
#   Tabula.app
#   tabula-<version>-macos-<arch>.zip
#   tabula-<version>-macos-<arch>.dmg
#   SHA256SUMS
#
# Usage: scripts/package-macos.sh [--no-build] [--universal]
set -euo pipefail

cd "$(dirname "$0")/.."
ROOT=$PWD
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
CARGO=${CARGO:-cargo}
[ -x "$HOME/.cargo/bin/cargo" ] && CARGO=${CARGO_OVERRIDE:-$HOME/.cargo/bin/cargo}

NO_BUILD=0
UNIVERSAL=0
for arg in "$@"; do
  case "$arg" in
    --no-build) NO_BUILD=1 ;;
    --universal) UNIVERSAL=1 ;;
    *) echo "Unknown option: $arg" >&2; exit 1 ;;
  esac
done

DIST=$ROOT/dist
APP_BUNDLE=$DIST/Tabula.app
APP=$APP_BUNDLE/Contents
rm -rf "$APP_BUNDLE"
mkdir -p "$APP/MacOS" "$APP/Resources"

if [ "$UNIVERSAL" -eq 1 ]; then
  ARCH=universal
  if [ "$NO_BUILD" -eq 0 ]; then
    "$CARGO" build --release --target aarch64-apple-darwin -p tabula-app
    "$CARGO" build --release --target x86_64-apple-darwin -p tabula-app
  fi
  ARM_BIN=$ROOT/target/aarch64-apple-darwin/release/tabula
  X64_BIN=$ROOT/target/x86_64-apple-darwin/release/tabula
  [ -x "$ARM_BIN" ] || { echo "missing $ARM_BIN" >&2; exit 1; }
  [ -x "$X64_BIN" ] || { echo "missing $X64_BIN" >&2; exit 1; }
  lipo -create "$ARM_BIN" "$X64_BIN" -output "$APP/MacOS/tabula"
else
  HOST_ARCH=$(uname -m)
  case "$HOST_ARCH" in
    arm64|aarch64) ARCH=arm64 ;;
    x86_64) ARCH=x86_64 ;;
    *) ARCH=$HOST_ARCH ;;
  esac
  if [ "$NO_BUILD" -eq 0 ]; then
    "$CARGO" build --release -p tabula-app
  fi
  BIN=$ROOT/target/release/tabula
  [ -x "$BIN" ] || { echo "missing $BIN (build first)" >&2; exit 1; }
  cp "$BIN" "$APP/MacOS/tabula"
fi

chmod +x "$APP/MacOS/tabula"
sed "s/@VERSION@/$VERSION/g" packaging/macos/Info.plist > "$APP/Info.plist"

# Generate Tabula.icns from packaging/icons/tabula.svg if a renderer + iconutil exist.
if command -v iconutil >/dev/null; then
  ICONSET=$(mktemp -d)/Tabula.iconset
  mkdir -p "$ICONSET"
  render_png() {
    local size=$1 out=$2
    if command -v rsvg-convert >/dev/null; then
      rsvg-convert -w "$size" -h "$size" packaging/icons/tabula.svg -o "$out"
    elif command -v magick >/dev/null; then
      magick -background none packaging/icons/tabula.svg -resize "${size}x${size}" "$out"
    else
      return 1
    fi
  }
  if render_png 1024 "$ICONSET/icon_512x512@2x.png"; then
    for pair in "16 16x16" "32 16x16@2x" "32 32x32" "64 32x32@2x" "128 128x128" "256 128x128@2x" "256 256x256" "512 256x256@2x" "512 512x512"; do
      set -- $pair
      sips -z "$1" "$1" "$ICONSET/icon_512x512@2x.png" --out "$ICONSET/icon_${2}.png" >/dev/null
    done
    iconutil -c icns "$ICONSET" -o "$APP/Resources/Tabula.icns"
  fi
  rm -rf "$(dirname "$ICONSET")"
fi

# Optional code signing when APPLE_SIGNING_IDENTITY is provided.
if [ -n "${APPLE_SIGNING_IDENTITY:-}" ]; then
  echo "Signing Tabula.app with identity: $APPLE_SIGNING_IDENTITY"
  codesign --force --deep --options runtime --timestamp \
    --sign "$APPLE_SIGNING_IDENTITY" "$APP_BUNDLE"
  codesign --verify --deep --strict --verbose=2 "$APP_BUNDLE"
fi

ZIP_NAME="tabula-$VERSION-macos-$ARCH.zip"
(cd "$DIST" && ditto -c -k --keepParent Tabula.app "$ZIP_NAME")
echo "built $DIST/$ZIP_NAME"

# Optional notarization when App Store Connect API credentials are provided.
NOTARIZED=0
if [ -n "${APPLE_SIGNING_IDENTITY:-}" ] \
  && [ -n "${APPLE_NOTARY_KEY_PATH:-}" ] \
  && [ -n "${APPLE_NOTARY_KEY_ID:-}" ] \
  && [ -n "${APPLE_NOTARY_ISSUER_ID:-}" ]; then
  echo "Notarizing Tabula.app..."
  xcrun notarytool submit "$DIST/$ZIP_NAME" \
    --key "$APPLE_NOTARY_KEY_PATH" \
    --key-id "$APPLE_NOTARY_KEY_ID" \
    --issuer "$APPLE_NOTARY_ISSUER_ID" \
    --wait
  xcrun stapler staple "$APP_BUNDLE"
  # Re-zip so the distributed archive includes the stapled ticket.
  rm -f "$DIST/$ZIP_NAME"
  (cd "$DIST" && ditto -c -k --keepParent Tabula.app "$ZIP_NAME")
  NOTARIZED=1
fi

if command -v hdiutil >/dev/null; then
  DMG_NAME="tabula-$VERSION-macos-$ARCH.dmg"
  DMG_STAGE=$(mktemp -d)
  cp -R "$APP_BUNDLE" "$DMG_STAGE/"
  ln -s /Applications "$DMG_STAGE/Applications"
  hdiutil create -volname "Tabula" -srcfolder "$DMG_STAGE" -ov -format UDZO "$DIST/$DMG_NAME" >/dev/null
  rm -rf "$DMG_STAGE"
  if [ -n "${APPLE_SIGNING_IDENTITY:-}" ]; then
    codesign --force --timestamp --sign "$APPLE_SIGNING_IDENTITY" "$DIST/$DMG_NAME"
  fi
  if [ "$NOTARIZED" -eq 1 ]; then
    echo "Notarizing $DMG_NAME..."
    xcrun notarytool submit "$DIST/$DMG_NAME" \
      --key "$APPLE_NOTARY_KEY_PATH" \
      --key-id "$APPLE_NOTARY_KEY_ID" \
      --issuer "$APPLE_NOTARY_ISSUER_ID" \
      --wait
    xcrun stapler staple "$DIST/$DMG_NAME"
  fi
  echo "built $DIST/$DMG_NAME"
fi

if command -v shasum >/dev/null; then
  (cd "$DIST" && shasum -a 256 ./*.zip ./*.dmg 2>/dev/null > SHA256SUMS)
  echo "checksums in $DIST/SHA256SUMS"
fi
