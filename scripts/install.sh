#!/usr/bin/env sh
set -eu

REPO="${TABULA_REPO:-tyha2404/tabula}"
VERSION="${TABULA_VERSION:-latest}"
PREFIX="${TABULA_PREFIX:-$HOME/.local}"

OS="$(uname -s | tr '[:upper:]' '[:lower:]')"
ARCH="$(uname -m)"
case "$ARCH" in
  x86_64|amd64) ARCH="x86_64" ;;
  aarch64|arm64) ARCH="aarch64" ;;
  *) echo "Unsupported architecture: $ARCH" >&2; exit 1 ;;
esac

if [ "$VERSION" = "latest" ]; then
  TAG="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/$REPO/releases/latest" 2>/dev/null | sed 's#.*/##' || true)"
  case "$TAG" in
    v*) VERSION="$TAG" ;;
    *)
      echo "tabula: no release published yet at https://github.com/$REPO/releases." >&2
      echo "Build from source instead: cargo install --git https://github.com/$REPO tabula-app" >&2
      exit 1
      ;;
  esac
fi
VER="${VERSION#v}"
BASE_URL="https://github.com/$REPO/releases/download/v${VER}"

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

case "$OS" in
  linux)
    URL="${BASE_URL}/tabula-${VER}-linux-${ARCH}.tar.gz"
    echo "Downloading Tabula from $URL..."
    curl -fsSL "$URL" -o "$TMP_DIR/tabula.tar.gz"
    tar -xzf "$TMP_DIR/tabula.tar.gz" -C "$TMP_DIR"
    PREFIX="$PREFIX" sh "$TMP_DIR"/tabula-*/install.sh
    ;;
  darwin)
    MAC_ARCH="$ARCH"
    [ "$MAC_ARCH" = "aarch64" ] && MAC_ARCH="arm64"
    URL="${BASE_URL}/tabula-${VER}-macos-universal.zip"
    if ! curl -fsSL "$URL" -o "$TMP_DIR/tabula.zip" 2>/dev/null; then
      URL="${BASE_URL}/tabula-${VER}-macos-${MAC_ARCH}.zip"
      echo "Downloading Tabula from $URL..."
      curl -fsSL "$URL" -o "$TMP_DIR/tabula.zip"
    else
      echo "Downloaded Tabula from $URL"
    fi
    ditto -x -k "$TMP_DIR/tabula.zip" "$TMP_DIR/app"
    if [ -n "${TABULA_APP_DIR:-}" ]; then
      APP_DIR="$TABULA_APP_DIR"
    elif [ -w /Applications ]; then
      APP_DIR="/Applications"
    else
      APP_DIR="$HOME/Applications"
    fi
    mkdir -p "$APP_DIR"
    rm -rf "$APP_DIR/Tabula.app"
    mv "$TMP_DIR/app/Tabula.app" "$APP_DIR/Tabula.app"
    xattr -cr "$APP_DIR/Tabula.app" 2>/dev/null || true
    echo "Installed Tabula.app to $APP_DIR/Tabula.app"
    ;;
  *)
    echo "Unsupported OS: $OS" >&2
    exit 1
    ;;
esac
