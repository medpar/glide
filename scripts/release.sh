#!/bin/bash
# Builds, signs and publishes a Glide release; installed apps on Macs, PCs
# and Linux pick it up on their own.
#
#   scripts/release.sh 1.0.1
#
# Needs: the release secrets in ~/Library/Application Support/Glide Release
# (update key, signing keychain and its identity, the relay's URL), cargo-xwin,
# xcodegen, wrangler logged in, and gh logged in: the Linux builds and the
# Windows app's WinUI shell come from GitHub (release-artifacts.yml), built
# from main as pushed, so push it first.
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
# (The bare name relay.invalid is in every build: is_relay() looks for it.)
uses_relay() { grep -q -a -F "$RELAY" "$1" && ! grep -q -a -F https://relay.invalid "$1"; }

step() { printf '\n== %s\n' "$*"; }

# What GitHub builds (release-artifacts.yml), while this Mac builds the rest.
command -v gh > /dev/null || { echo "install gh and log in: the Linux and Windows apps are built on GitHub" >&2; exit 1; }
git fetch -q origin main
[ "$(git rev-parse HEAD)" = "$(git rev-parse origin/main)" ] ||
  { echo "push main first: GitHub builds the Linux and Windows apps from it" >&2; exit 1; }
HEAD_SHA=$(git rev-parse HEAD)
SINCE=$(date -u -v-2M +%Y-%m-%dT%H:%M:%SZ)
gh workflow run release-artifacts.yml --ref main -f version="$VERSION"
RUN=""
for i in $(seq 1 30); do
  RUN=$(gh run list --workflow release-artifacts.yml --event workflow_dispatch --limit 10 --json databaseId,headSha,createdAt \
    --jq "[.[] | select(.headSha == \"$HEAD_SHA\" and .createdAt >= \"$SINCE\")] | first | .databaseId // empty")
  [ -n "$RUN" ] && break
  sleep 4
done
[ -n "$RUN" ] || { echo "release-artifacts.yml didn't start" >&2; exit 1; }

step "Version $VERSION (build $BUILD)"
perl -0pi -e "s/(\\[workspace\\.package\\]\\nversion = \")[^\"]+/\${1}$VERSION/" Cargo.toml
for spec in mac/project.yml ios/project.yml; do
  sed -i '' -E "s/(MARKETING_VERSION: )\"[^\"]*\"/\\1\"$VERSION\"/; s/(CURRENT_PROJECT_VERSION: )\"[^\"]*\"/\\1\"$BUILD\"/" "$spec"
  (cd "$(dirname "$spec")" && xcodegen generate --quiet)
done
sed -i '' -E "s|(<span id=\"version\">)[^<]*|\\1$VERSION|" "$PUBLIC/index.html"

step "Tests"
cargo test --release -q -p glide-core

step "Windows"
cargo xwin build --release -q -p glide-host --target x86_64-pc-windows-msvc
EXE=target/x86_64-pc-windows-msvc/release/glide.exe
uses_relay "$EXE" || { echo "glide.exe wasn't built for $RELAY" >&2; exit 1; }
mkdir -p "$PUBLIC/dl" "$PUBLIC/update"
rm -f "$PUBLIC"/dl/*
# What installed services update to; GlideSetup.exe (below) carries it too.
cp "$EXE" "$PUBLIC/dl/glide-$VERSION.exe"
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
# Glide Host, the helper that shares the Mac: the hardened runtime keeps other
# code out of a process that may record the screen and control the Mac.
HOST_APP="$APP/Contents/Library/LoginItems/Glide Host.app"
sign --options runtime "$HOST_APP"
sign "$APP"
codesign --verify --deep --strict "$APP"
uses_relay "$APP/Contents/MacOS/Glide" || { echo "the Mac app wasn't built for $RELAY" >&2; exit 1; }
uses_relay "$HOST_APP/Contents/MacOS/glide-host" || { echo "Glide Host wasn't built for $RELAY" >&2; exit 1; }
[ "$(defaults read "$HOST_APP/Contents/Info" CFBundleShortVersionString)" = "$VERSION" ] || { echo "Glide Host version mismatch" >&2; exit 1; }
[ "$(defaults read "$APP/Contents/Info" SUFeedURL)" = "$RELAY/update/appcast.xml" ] ||
  { echo "the Mac app's update feed isn't on $RELAY" >&2; exit 1; }
[ "$(defaults read "$APP/Contents/Info" CFBundleShortVersionString)" = "$VERSION" ] || { echo "app version mismatch" >&2; exit 1; }
ZIP="$PUBLIC/dl/Glide-$VERSION.zip"
ditto -c -k --sequesterRsrc --keepParent "$APP" "$ZIP"
cp "$ZIP" "$PUBLIC/dl/Glide.zip"
target/release/glide-release sign-mac "$KEY" "$ZIP" "$VERSION" "$BUILD" "$RELAY/dl/Glide-$VERSION.zip" 14.0 > "$PUBLIC/update/appcast.xml"

step "Linux and the Windows app (GitHub run $RUN)"
gh run watch "$RUN" --exit-status > /dev/null || { echo "release-artifacts.yml failed: gh run view $RUN --log-failed" >&2; exit 1; }
ART=$(mktemp -d)
trap 'rm -rf "$ART"' EXIT
gh run download "$RUN" -D "$ART"
# The Windows app: its shell from GitHub, glide_native.dll built here for the
# relay, and glide.exe from above, which Settings › Sharing installs.
# GlideSetup.exe --install still installs only the service, as glide.exe did.
scripts/package-windows-client.sh "$ART/glide-connect-app/GlideConnect-app.zip" "$ART/connect" --host "$EXE"
cp "$ART/connect/GlideSetup.exe" "$PUBLIC/dl/GlideSetup-$VERSION.exe"
cp "$ART/connect/GlideSetup.exe" "$PUBLIC/dl/GlideSetup.exe"
target/release/glide-release sign windows-client "$KEY" "$PUBLIC/dl/GlideSetup-$VERSION.exe" "$VERSION" \
  "$RELAY/dl/GlideSetup-$VERSION.exe" > "$PUBLIC/update/windows-client.json"
# Linux: GitHub's binaries know no relay; a relay-url file beside them does.
for ARCH in x86_64 aarch64; do
  BIN="$ART/linux-$ARCH"
  chmod 755 "$BIN/glide" "$BIN/glide-linux"
  grep -q -a -F "$VERSION" "$BIN/glide" || { echo "the Linux $ARCH build isn't $VERSION" >&2; exit 1; }
  scripts/package-linux.sh "$ARCH" "$BIN/glide" "$BIN/glide-linux" "$ART/linux" --relay-url-file "$SECRETS/relay-url"
  TARBALL="glide-linux-$ARCH-$VERSION.tar.gz"
  cp "$ART/linux/glide-linux-$ARCH.tar.gz" "$PUBLIC/dl/$TARBALL"
  cp "$ART/linux/glide-linux-$ARCH.tar.gz" "$PUBLIC/dl/glide-linux-$ARCH.tar.gz"
  target/release/glide-release sign "linux-$ARCH" "$KEY" "$PUBLIC/dl/$TARBALL" "$VERSION" "$RELAY/dl/$TARBALL" > "$PUBLIC/update/linux-$ARCH.json"
done
# The relay serves each download as a Workers static asset: 25 MiB at most.
for f in "$PUBLIC"/dl/*; do
  [ "$(stat -f %z "$f")" -le $((25 * 1024 * 1024)) ] || { echo "$(basename "$f") is over 25 MiB, the most the relay serves" >&2; exit 1; }
done

step "Publish"
(cd server && npx wrangler deploy)
for i in $(seq 24); do  # up to 2 minutes: the edge can serve the old files for a while
  if curl -fsS "$RELAY/update/windows.json" | grep -q "\"$VERSION\"" &&
     curl -fsS "$RELAY/update/windows-client.json" | grep -q "\"$VERSION\"" &&
     curl -fsS "$RELAY/update/linux-x86_64.json" | grep -q "\"$VERSION\"" &&
     curl -fsS "$RELAY/update/linux-aarch64.json" | grep -q "\"$VERSION\"" &&
     curl -fsS "$RELAY/update/appcast.xml" | grep -q "<sparkle:shortVersionString>$VERSION<"; then
    break
  fi
  [ "$i" = 24 ] && { echo "published manifests don't show $VERSION yet" >&2; exit 1; }
  sleep 5
done

step "Commit"
git add Cargo.toml Cargo.lock mac/project.yml mac/Glide.xcodeproj ios/project.yml ios/GlideMobile.xcodeproj server/public/index.html
git diff --cached --quiet || TZ=UTC git commit -q -m "Release $VERSION" ${GLIDE_COMMIT_TRAILER:+-m "$GLIDE_COMMIT_TRAILER"}
git tag -f "v$VERSION"
git push -q origin HEAD
git push -q -f origin "v$VERSION"

echo
echo "Released $VERSION: $RELAY"
echo "Mac app: $APP"
