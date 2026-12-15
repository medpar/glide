<p align="center">
  <img src="mac/Glide/Resources/Assets.xcassets/AppIcon.appiconset/icon_256@2x.png" width="112" alt="Glide's icon">
</p>

<h1 align="center">Glide</h1>

<p align="center">
  A fast remote desktop from your Mac to your Windows PC.<br>
  As simple as Windows App, and it gets through firewalls and proxies.
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/home-dark.png">
    <img src="docs/images/home-light.png" width="780" alt="Glide's main window with three saved PCs">
  </picture>
</p>

On the PC, Glide is a small Windows service that dials out over HTTPS to a relay you host
on Cloudflare. The Mac dials the same relay, and once the two have met they switch to a
direct QUIC connection whenever the network allows it. Nothing on the PC waits for incoming
connections: no open ports, no VPN, no RDP.

## What it does

- **Native on the Mac.** SwiftUI and AppKit, hardware video decoding drawn with Metal, and
  the PC's pointer shown as the Mac's own, so pointing never lags.
- **Fits any screen, Retina sharp.** The PC gets a virtual monitor the exact pixel size of
  your window or Retina display (at matching 200 % Windows DPI on Retina Macs, 100 % on 1×
  screens) and up to 120 Hz, and follows as you resize or move between displays. No black bars.
- **Fast.** Hardware H.264 or HEVC on the PC (Intel, AMD, NVIDIA, with OpenH264 as the
  fallback), frames paced by acknowledgements, mouse moves sent as datagrams. Input-to-picture
  latency is measured on real Windows machines in CI.
- **Every monitor.** With **Use all monitors**, the PC gets one virtual monitor per Mac
  screen, each full screen in its own Space and laid out as your screens are.
- **Mac keyboard and trackpad.** ⌘C becomes Ctrl+C, ⌘ arrow keys snap windows, the PC's own
  keyboard layout applies, and ⌃⌥⌦ sends Ctrl+Alt+Del. Scrolling is smooth to the pixel,
  pinching zooms (Ctrl+wheel), and a three-finger swipe opens Task View or moves between
  desktops.
- **Your camera and microphone in calls.** Teams, Zoom and other apps on the PC see the Mac's
  camera ("Glide Camera") and microphone, AirPods included. They turn on only while an app on
  the PC uses them.
- **Files, clipboard and sound.** Files dropped from Finder land in the Explorer folder under
  the pointer (or on the Desktop, or in Downloads), and copied files paste either way, at any
  size. Text, rich text and pictures go both ways, screenshots included; the PC's sound in Opus.
- **Mac folders on the PC.** Folders you choose appear on the PC as a drive, so Word and Excel
  open and save your Mac's files in place.
- **Locked, asleep or lid closed.** The lock screen and UAC prompts work, Glide can type your
  saved Windows PIN, the PC stays reachable with its lid closed, and **Wake** sends a Wake on
  LAN packet when the Mac is on the PC's network.
- **SSH built in.** `ssh my-pc` opens PowerShell on the PC through the same connection, with
  `scp`, `sftp` and port forwarding to the PC's localhost. Command-line tools that work over
  SSH work too.
- **End-to-end encrypted.** The relay only ever sees ciphertext (Noise). A Mac pairs once with
  the PC's password (SPAKE2); after that the keys are pinned and it reconnects without asking.
- **Updates itself.** Both apps install signed updates on their own.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/edit-dark.png">
    <img src="docs/images/edit-light.png" width="780" alt="Editing a PC: its ID, the Windows sign-in and the display options">
  </picture>
</p>

## How it works

```mermaid
flowchart LR
    mac["Mac<br>Glide.app"] <-- "WebSocket, port 443" --> relay["Relay<br>Cloudflare Worker"]
    relay <-- "WebSocket, port 443" --> pc["Windows PC<br>glide.exe service"]
    mac <-. "direct QUIC when possible" .-> pc
```

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) follows a frame from the PC's screen to the
Mac's, and a key press the other way.

## Use

1. On the PC, run `GlideSetup.exe` as an administrator and choose a password. Glide shows a
   9-digit ID.
2. On the Mac, open Glide, click **+**, enter the ID and connect. The password is asked once.
3. Optionally, save your Windows PIN or password under **Windows sign-in** in the PC's
   settings, so Glide can unlock the PC for you.
4. For SSH, run `ssh <name>` in Terminal, where `<name>` is the PC's name in Glide (**Copy SSH
   Command** in the PC's menu gives it). Someone must be signed in to Windows; a locked PC is
   fine.

The Mac's microphone and camera work out of the box with nothing extra to install on x64 Windows 11:
Glide installs a Microsoft-signed virtual audio cable (and also works with VB-CABLE or Virtual
Audio Cable when already installed), makes it the PC's default microphone while you're connected,
and registers "Glide Camera". Mac folders use Windows' WebClient service, which Glide turns on.

Glide needs a Mac with Apple silicon and macOS 14 or later, and a Windows 11 PC.

## Build your own

There's no shared service: you deploy the relay to your own Cloudflare account (Workers and
a SQLite-backed Durable Object, both on the free plan) and build the apps against it.

```bash
(cd server && npm ci && npx wrangler deploy)      # shows your relay's URL
export GLIDE_RELAY_URL=https://glide-relay.<your-subdomain>.workers.dev

cargo xwin build --release -p glide-host --target x86_64-pc-windows-msvc   # glide.exe
scripts/fetch-sparkle.sh && (cd mac && xcodegen generate)
xcodebuild -project mac/Glide.xcodeproj -scheme Glide -configuration Release \
  -destination 'platform=macOS,arch=arm64' CODE_SIGNING_ALLOWED=NO GLIDE_RELAY_URL="$GLIDE_RELAY_URL" build
```

Without `GLIDE_RELAY_URL`, builds point at `https://relay.invalid`. `scripts/release.sh`
does all of this, signs both apps and publishes them with their update manifests on the
relay; its signing keys live outside the repository, and `GLIDE_UPDATE_KEY` and
`SUPublicEDKey` in `mac/Glide/Resources/Info.plist` are where your own would go.

## Develop

```bash
cargo test -p glide-core -p glide-host            # Rust tests; the Windows code is skipped on macOS
(cd server && npx wrangler dev --port 8787)       # a local relay
cargo run -p glide-host -- --console --synthetic --config /tmp/glide-host.json \
  --relay http://127.0.0.1:8787 --password test-pw   # a test PC; its ID is in the config file
```

The synthetic host runs on any OS: it streams a test pattern and echoes input, so a whole
session works on one machine. GitHub Actions tests the rest on real machines: on every push,
the Windows host (screen capture, the installed service, clipboard, SSH, the lock screen and
an automatic update); on demand, every window of the Mac app and full sessions between a Mac
and a PC. [AGENTS.md](AGENTS.md) has the details.

## Built with

[Virtual Display Driver](https://github.com/VirtualDrivers/Virtual-Display-Driver) (MIT,
included in `crates/glide-host/driver`), [Sparkle](https://sparkle-project.org),
[quinn](https://github.com/quinn-rs/quinn), [snow](https://github.com/mcginty/snow),
[russh](https://github.com/Eugeny/russh) and [OpenH264](https://www.openh264.org).
