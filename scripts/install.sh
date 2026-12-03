#!/usr/bin/env sh
set -eu

REPO="${TABULA_REPO:-trung-pc/Tabula}"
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
  URL="https://github.com/$REPO/releases/latest/download/tabula-0.1.0-${OS}-${ARCH}.tar.gz"
else
  URL="https://github.com/$REPO/releases/download/${VERSION}/tabula-${VERSION#v}-${OS}-${ARCH}.tar.gz"
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

echo "Downloading Tabula from $URL..."
curl -fsSL "$URL" -o "$TMP_DIR/tabula.tar.gz"
tar -xzf "$TMP_DIR/tabula.tar.gz" -C "$TMP_DIR"
TABULA_PREFIX="$PREFIX" sh "$TMP_DIR"/tabula-*/install.sh
