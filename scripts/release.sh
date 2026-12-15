#!/bin/bash
# Builds, signs and publishes a Glide release; installed apps on the Mac and
# the PC pick it up on their own.
#
#   scripts/release.sh 1.0.1
#
# Needs: the release secrets in ~/Library/Application Support/Glide Release
# (update key, signing keychain and its identity, the relay's URL), cargo-xwin,
# xcodegen, wrangler logged in.
set -euo pipefail

VERSION="${1:?usage: scripts/release.sh <x.y.z>}"
[[ "$VERSION" =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)$ ]] || { echo "version must look like 1.2.3" >&2; exit 1; }
BUILD=$(( BASH_REMATCH[1] * 10000 + BASH_REMATCH[2] * 100 + BASH_REMATCH[3] ))
# Features check the other end's version (`TUNNELS_SINCE` and the like), so
# never publish one older than the version the code is already at.
CURRENT=$(perl -0ne 'print $1 if /\[workspace\.package\]\nversion = "([^"]+)"/' "$(dirname "$0")/../Cargo.toml")
[ "$(printf '%s\n%s\n' "$CURRENT" "$VERSION" | sort -V | head -1)" = "$CURRENT" ] ||
  { echo "version must be at least $CURRENT, the version in Cargo.toml" >&2; exit 1; }

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SECRETS="$HOME/Library/Application Support/Glide Release"
KEY="$SECRETS/update-ed25519.key"
KEYCHAIN="$SECRETS/glide-signing.keychain-db"
IDENTITY=$(tr -d '[:space:]' < "$SECRETS/signing-identity" 2>/dev/null || true)
PUBLIC="$ROOT/server/public"
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"
cd "$ROOT"

# The relay's URL stays out of the repository; the builds below get it from here.
RELAY=$(tr -d '[:space:]' < "$SECRETS/relay-url" 2>/dev/null || true)
[[ "$RELAY" =~ ^https://[^/]+$ ]] || { echo "put your relay's URL (https://host) in $SECRETS/relay-url" >&2; exit 1; }
export GLIDE_RELAY_URL="$RELAY"
[ -f "$KEY" ] || { echo "missing $KEY" >&2; exit 1; }
[ -n "$IDENTITY" ] || { echo "put the signing certificate's SHA-1 in $SECRETS/signing-identity" >&2; exit 1; }
# An app built without the relay could never reach the PC or update again.
uses_relay() { grep -q -a -F "$RELAY" "$1" && ! grep -q -a -F relay.invalid "$1"; }

step() { printf '\n== %s\n' "$*"; }

step "Version $VERSION (build $BUILD)"
perl -0pi -e "s/(\\[workspace\\.package\\]\\nversion = \")[^\"]+/\${1}$VERSION/" Cargo.toml
sed -i '' -E "s/(MARKETING_VERSION: )\"[^\"]*\"/\\1\"$VERSION\"/; s/(CURRENT_PROJECT_VERSION: )\"[^\"]*\"/\\1\"$BUILD\"/" mac/project.yml
(cd mac && xcodegen generate --quiet)
sed -i '' -E "s|(<span id=\"version\">)[^<]*|\\1$VERSION|" "$PUBLIC/index.html"

step "Tests"
cargo test --release -q -p glide-core

step "Windows"
cargo xwin build --release -q -p glide-host --target x86_64-pc-windows-msvc
EXE=target/x86_64-pc-windows-msvc/release/glide.exe
uses_relay "$EXE" || { echo "glide.exe wasn't built for $RELAY" >&2; exit 1; }
mkdir -p "$PUBLIC/dl" "$PUBLIC/update"
rm -f "$PUBLIC"/dl/*
cp "$EXE" "$PUBLIC/dl/glide-$VERSION.exe"
cp "$EXE" "$PUBLIC/dl/GlideSetup.exe"
cargo build --release -q -p glide-tools
target/release/glide-release sign-windows "$KEY" "$EXE" "$VERSION" "$RELAY/dl/glide-$VERSION.exe" > "$PUBLIC/update/windows.json"

step "Mac"
scripts/fetch-sparkle.sh
DERIVED="$ROOT/mac/build/release"
rm -rf "$DERIVED/Build/Products/Release/Glide.app"
xcodebuild -quiet -project mac/Glide.xcodeproj -scheme Glide -configuration Release \
  -derivedDataPath "$DERIVED" -destination 'platform=macOS,arch=arm64' CODE_SIGNING_ALLOWED=NO \
  GLIDE_RELAY_URL="$RELAY" build
APP="$DERIVED/Build/Products/Release/Glide.app"
security unlock-keychain -p "$(cat "$SECRETS/keychain-password")" "$KEYCHAIN"
sign() { codesign --force --timestamp=none --keychain "$KEYCHAIN" -s "$IDENTITY" "$@"; }
SPARKLE="$APP/Contents/Frameworks/Sparkle.framework"
sign "$SPARKLE/Versions/B/XPCServices/Installer.xpc"
sign --preserve-metadata=entitlements "$SPARKLE/Versions/B/XPCServices/Downloader.xpc"
sign "$SPARKLE/Versions/B/Autoupdate"
sign "$SPARKLE/Versions/B/Updater.app"
sign "$SPARKLE"
sign "$APP"
codesign --verify --deep --strict "$APP"
uses_relay "$APP/Contents/MacOS/Glide" || { echo "the Mac app wasn't built for $RELAY" >&2; exit 1; }
[ "$(defaults read "$APP/Contents/Info" SUFeedURL)" = "$RELAY/update/appcast.xml" ] ||
  { echo "the Mac app's update feed isn't on $RELAY" >&2; exit 1; }
[ "$(defaults read "$APP/Contents/Info" CFBundleShortVersionString)" = "$VERSION" ] || { echo "app version mismatch" >&2; exit 1; }
ZIP="$PUBLIC/dl/Glide-$VERSION.zip"
ditto -c -k --sequesterRsrc --keepParent "$APP" "$ZIP"
cp "$ZIP" "$PUBLIC/dl/Glide.zip"
target/release/glide-release sign-mac "$KEY" "$ZIP" "$VERSION" "$BUILD" "$RELAY/dl/Glide-$VERSION.zip" 14.0 > "$PUBLIC/update/appcast.xml"

step "Publish"
(cd server && npx wrangler deploy)
for i in 1 2 3 4 5 6; do
  if curl -fsS "$RELAY/update/windows.json" | grep -q "\"$VERSION\"" &&
     curl -fsS "$RELAY/update/appcast.xml" | grep -q "<sparkle:shortVersionString>$VERSION<"; then
    break
  fi
  [ "$i" = 6 ] && { echo "published manifests don't show $VERSION yet" >&2; exit 1; }
  sleep 5
done

step "Commit"
git add Cargo.toml Cargo.lock mac/project.yml mac/Glide.xcodeproj server/public/index.html
git diff --cached --quiet || TZ=UTC git commit -q -m "Release $VERSION" ${GLIDE_COMMIT_TRAILER:+-m "$GLIDE_COMMIT_TRAILER"}
git tag -f "v$VERSION"
git push -q origin HEAD
git push -q -f origin "v$VERSION"

echo
echo "Released $VERSION: $RELAY"
echo "Mac app: $APP"
