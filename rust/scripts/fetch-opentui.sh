#!/bin/sh
# Download OpenTUI's prebuilt native library into vendor/opentui-native,
# needed only for `cargo build --features opentui`. Verifies the asset's
# SHA-256 against the digest GitHub records for the release asset.
set -eu
VERSION="${OPENTUI_VERSION:-0.9.15}"
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) PLATFORM=linux-x64 ;;
  Linux-aarch64) PLATFORM=linux-arm64 ;;
  Darwin-arm64) PLATFORM=darwin-arm64 ;;
  Darwin-x86_64) PLATFORM=darwin-x64 ;;
  *) echo "unsupported platform: $(uname -s)-$(uname -m)" >&2; exit 1 ;;
esac
ASSET="opentui-native-v$VERSION-$PLATFORM.zip"
URL="https://github.com/anomalyco/opentui/releases/download/v$VERSION/$ASSET"
DEST="$(cd "$(dirname "$0")/.." && pwd)/vendor/opentui-native"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

curl -fsSL -o "$TMP/$ASSET" "$URL"
EXPECTED="$(curl -fsSL "https://api.github.com/repos/anomalyco/opentui/releases/tags/v$VERSION" \
  | tr ',' '\n' | grep -A80 "\"name\": *\"$ASSET\"" | grep -m1 '"digest"' | sed 's/.*sha256:\([0-9a-f]*\).*/\1/')"
ACTUAL="$(sha256sum "$TMP/$ASSET" 2>/dev/null || shasum -a 256 "$TMP/$ASSET")"
ACTUAL="${ACTUAL%% *}"
if [ -z "$EXPECTED" ] || [ "$EXPECTED" != "$ACTUAL" ]; then
  echo "checksum mismatch for $ASSET (expected '${EXPECTED:-none}', got $ACTUAL)" >&2
  exit 1
fi

rm -rf "$DEST"
mkdir -p "$DEST"
unzip -q "$TMP/$ASSET" -d "$DEST"
echo "OpenTUI v$VERSION ($PLATFORM) in $DEST"
