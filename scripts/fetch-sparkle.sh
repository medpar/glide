#!/bin/bash
# Downloads the pinned Sparkle release into mac/Vendor (not committed).
set -euo pipefail
VERSION=2.11.0
SIZE=16349972
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
[ -d "$ROOT/mac/Vendor/Sparkle.framework" ] && exit 0
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
curl -sL -o "$TMP/s.tar.xz" "https://github.com/sparkle-project/Sparkle/releases/download/$VERSION/Sparkle-$VERSION.tar.xz"
[ "$(stat -f%z "$TMP/s.tar.xz")" = "$SIZE" ] || { echo "unexpected Sparkle download size" >&2; exit 1; }
mkdir -p "$TMP/x" "$ROOT/mac/Vendor"
tar -xJf "$TMP/s.tar.xz" -C "$TMP/x"
cp -R "$TMP/x/Sparkle.framework" "$ROOT/mac/Vendor/"
