#!/bin/bash
# Builds Glide for iPhone and iPad, signed with your Apple ID, and installs it
# on the device connected to this Mac.
#
#   scripts/ios-install.sh [TEAM_ID] [DEVICE]
#
# TEAM_ID: your team in Xcode > Settings > Accounts; found there when there's
# only one. A free Apple ID works: its apps run for 7 days, then run this again.
# DEVICE: the device's name or UDID, when more than one is connected.
#
# Needs: Xcode signed in to your Apple ID, Developer Mode on the device, and the
# relay's URL in ~/Library/Application Support/Glide Release/relay-url, as for
# scripts/release.sh.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SECRETS="$HOME/Library/Application Support/Glide Release"
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"
cd "$ROOT"

# The relay's URL stays out of the repository; the build gets it from here.
RELAY=$(tr -d '[:space:]' < "$SECRETS/relay-url" 2>/dev/null || true)
[[ "$RELAY" =~ ^https://[^/]+$ ]] || { echo "put your relay's URL (https://host) in $SECRETS/relay-url" >&2; exit 1; }

VERSION=$(perl -0ne 'print $1 if /\[workspace\.package\]\nversion = "([^"]+)"/' Cargo.toml)
[[ "$VERSION" =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)$ ]] || { echo "no version in Cargo.toml" >&2; exit 1; }
BUILD=$(( BASH_REMATCH[1] * 10000 + BASH_REMATCH[2] * 100 + BASH_REMATCH[3] ))

TEAM="${1:-}"
if [ -z "$TEAM" ]; then
  # Xcode lists the teams of the Apple IDs in Settings > Accounts; a free
  # Apple ID has a Personal Team.
  TEAM=$(defaults export com.apple.dt.Xcode - 2>/dev/null | python3 -I -c '
import plistlib, sys
try:
    prefs = plistlib.loads(sys.stdin.buffer.read())  # plistlib.load seeks, and stdin is a pipe
except Exception:
    sys.exit()
teams = {}
for key, accounts in prefs.items():
    if key.startswith("IDEProvisioningTeam") and isinstance(accounts, dict):
        for team_list in accounts.values():
            for t in team_list if isinstance(team_list, list) else []:
                if isinstance(t, dict) and t.get("teamID"):
                    teams[t["teamID"]] = bool(t.get("isFreeProvisioningTeam"))
free = [t for t, f in teams.items() if f]
pick = free if len(free) == 1 else list(teams)
if len(pick) == 1:
    print(pick[0])
elif pick:
    print("several teams in Xcode: " + " ".join(sorted(pick)), file=sys.stderr)
') || true
  [ -n "$TEAM" ] || { echo "sign in to your Apple ID in Xcode > Settings > Accounts, or pass your team ID: $0 TEAM_ID" >&2; exit 1; }
fi

# The device: the one paired with this Mac, or the one named.
DEVICES=$(mktemp)
trap 'rm -f "$DEVICES"' EXIT
xcrun devicectl list devices --json-output "$DEVICES" > /dev/null
UDID=$(python3 -I -c '
import json, sys
want = sys.argv[2]
found = []
for d in json.load(open(sys.argv[1]))["result"]["devices"]:
    hw, conn = d.get("hardwareProperties", {}), d.get("connectionProperties", {})
    name = d.get("deviceProperties", {}).get("name", "")
    if hw.get("platform") != "iOS" or conn.get("pairingState") != "paired":
        continue
    if want:
        if want in (name, hw.get("udid"), d.get("identifier")):
            found.append((hw.get("udid"), name))
    elif conn.get("tunnelState") != "unavailable":
        found.append((hw.get("udid"), name))
if len(found) == 1:
    print(found[0][0])
elif found:
    print("connected: " + ", ".join(n for _, n in found) + "; name one", file=sys.stderr)
' "$DEVICES" "${2:-}")
[ -n "$UDID" ] || { echo "connect your iPhone or iPad, unlocked and trusting this Mac (or name it: $0 TEAM_ID DEVICE)" >&2; exit 1; }

rustup target add aarch64-apple-ios > /dev/null
DERIVED="$ROOT/ios/build/device"
# Registers the device with the team and makes a provisioning profile when needed.
xcodebuild -quiet -project ios/GlideMobile.xcodeproj -scheme Glide -configuration Release \
  -derivedDataPath "$DERIVED" -destination "id=$UDID" \
  -allowProvisioningUpdates -allowProvisioningDeviceRegistration \
  DEVELOPMENT_TEAM="$TEAM" GLIDE_RELAY_URL="$RELAY" MARKETING_VERSION="$VERSION" CURRENT_PROJECT_VERSION="$BUILD" build
APP="$DERIVED/Build/Products/Release-iphoneos/Glide.app"
grep -q -a -F "$RELAY" "$APP/Glide" && ! grep -q -a -F relay.invalid "$APP/Glide" ||
  { echo "Glide wasn't built for $RELAY" >&2; exit 1; }

xcrun devicectl device install app --device "$UDID" "$APP"
echo "Installed Glide $VERSION. The first time, trust your Apple ID on the device:"
echo "Settings > General > VPN & Device Management."
