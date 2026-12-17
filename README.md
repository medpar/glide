<p align="center">
  <img src="mac/Glide/Resources/Assets.xcassets/AppIcon.appiconset/icon_256@2x.png" width="112" alt="Glide's icon">
</p>

<h1 align="center">Glide</h1>

<p align="center">
  A fast remote desktop between your Macs, Windows PCs and Linux computers, and from your iPhone.<br>
  As simple as Windows App, and it gets through firewalls and proxies.
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/home-dark.png">
    <img src="docs/images/home-light.png" width="780" alt="Glide's main window with three saved PCs">
  </picture>
</p>

On the computer you share, Glide is a small service that dials out over HTTPS to a relay
you host on Cloudflare. The computer you're at dials the same relay, and once the two have
met they switch to a direct QUIC connection whenever the network allows it. Nothing waits for
incoming connections: no open ports, no VPN, no RDP.

## What it does

- **Every combination.** Share a Windows PC, a Mac, or a Linux computer (GNOME on Wayland, or
  a server or VM with no screen at all), and reach it from a Mac, a PC (Glide Connect), Linux
  or an iPhone or iPad. Each app is native to its system: SwiftUI and Metal on Apple devices,
  WinUI 3 and Direct3D 11 on Windows, GTK 4 and libadwaita on Linux. Every host encodes on its
  GPU (VideoToolbox, Media Foundation, VA-API) and every viewer decodes on its own.
- **On your iPhone.** Use the screen as a trackpad or touch the PC directly, pinch to zoom
  into any part of it, type with the keyboard bar's Esc, Tab and modifier keys, or plug in
  a keyboard and mouse. Sound and the clipboard come along.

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
- **Locked, asleep or lid closed.** The lock screen and UAC prompts work, Glide signs in to
  Windows with your saved PIN or password (on the lock screen and after a restart), the PC
  stays reachable with its lid closed, and **Wake** sends a Wake on LAN packet when the Mac is
  on the PC's network.
- **Take the PC back.** Pressing Ctrl three times on the PC's own keyboard ends the session,
  even with its screen off; keys typed from the other end never count.
- **SSH built in.** `ssh my-pc` opens PowerShell on the PC through the same connection, with
  `scp`, `sftp` and port forwarding to the PC's localhost. Command-line tools that work over
  SSH work too.
- **End-to-end encrypted.** The relay only ever sees ciphertext (Noise). A Mac pairs once with
  the PC's password (SPAKE2); after that the keys are pinned and it reconnects without asking.
- **Updates itself.** Every app installs signed updates on its own.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/edit-dark.png">
    <img src="docs/images/edit-light.png" width="780" alt="Editing a PC: its ID, the Windows sign-in and the display options">
  </picture>
</p>

## How it works

```mermaid
flowchart LR
    viewer["Mac, PC, Linux or iPhone<br>Glide"] <-- "WebSocket, port 443" --> relay["Relay<br>Cloudflare Worker"]
    relay <-- "WebSocket, port 443" --> host["PC, Mac or Linux<br>sharing service"]
    viewer <-. "direct QUIC when possible" .-> host
```

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) follows a frame from the PC's screen to the
Mac's, and a key press the other way.

## Use

1. On the computer you want to reach, turn on sharing and choose a password. Glide shows a
   9-digit ID.
   - **Windows:** run `GlideSetup.exe` as an administrator.
   - **Mac:** open Glide › Settings › Sharing and turn on **Share this Mac**. Glide Host, a
     helper inside Glide, runs in the background; macOS asks once to let it record the screen
     and control the Mac.
   - **Linux:** unpack the download and run `glide/install.sh`, then turn on sharing in Glide ›
     Preferences › Sharing. On a server or VM: `glide --set-password`, then `systemctl --user
     enable --now glide-host.service` and `sudo loginctl enable-linger $USER`.
2. On the computer you're at, open Glide (Glide Connect on Windows), add the ID and connect.
   The password is asked once.
3. Optionally, save your Windows PIN or password under **Windows sign-in** in a PC's settings,
   so Glide signs in for you. Without one, Glide asks for it the first time it finds the PC
   locked.
4. For SSH, run `ssh <name>` in Terminal, where `<name>` is the PC's name in Glide (**Copy SSH
   Command** in the PC's menu gives it). Someone must be signed in to Windows; a locked PC is
   fine.

The Mac's microphone and camera work out of the box with nothing extra to install on x64 Windows 11:
Glide installs a Microsoft-signed virtual audio cable (and also works with VB-CABLE or Virtual
Audio Cable when already installed), makes it the PC's default microphone while you're connected,
and registers "Glide Camera". Mac folders use Windows' WebClient service, which Glide turns on.

Glide needs a Mac with Apple silicon and macOS 14 or later; a Windows 11 PC to share it
(Glide Connect runs on Windows 10 and 11, 64-bit); GNOME 46 or later on Wayland for Linux
(Ubuntu 24.04, Fedora 40, Debian 13 or later; x86-64 or ARM64); and iOS or iPadOS 17 or later.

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
scripts/ios-install.sh       # the iPhone app, signed with your Apple ID, onto the connected iPhone
```

Without `GLIDE_RELAY_URL`, builds point at `https://relay.invalid`; Linux builds also read
the relay from a `relay-url` file next to them. `scripts/release.sh` does all of this, has
GitHub build the Linux apps and Glide Connect (`release-artifacts.yml`), signs everything and
publishes it with the update manifests on the relay. Its signing keys live outside the
repository, and `GLIDE_UPDATE_KEY` and `SUPublicEDKey` in `mac/Glide/Resources/Info.plist`
are where your own would go.

## Develop

```bash
cargo test -p glide-core -p glide-host            # Rust tests; the Windows code is skipped on macOS
(cd server && npx wrangler dev --port 8787)       # a local relay
cargo run -p glide-host -- --console --synthetic --config /tmp/glide-host.json \
  --relay http://127.0.0.1:8787 --password test-pw   # a test PC; its ID is in the config file
```

The synthetic host runs on any OS: it streams a test pattern and echoes input, so a whole
session works on one machine. GitHub Actions tests the rest on real machines: the Windows,
Mac and Linux hosts (capture, input, sound, clipboard, files, SSH, updates), every app
against a host, and sessions between every pair of systems through the relay.
[AGENTS.md](AGENTS.md) has the details.

## Built with

[Virtual Display Driver](https://github.com/VirtualDrivers/Virtual-Display-Driver) (MIT,
included in `crates/glide-host/driver`), [Sparkle](https://sparkle-project.org),
[quinn](https://github.com/quinn-rs/quinn), [snow](https://github.com/mcginty/snow),
[russh](https://github.com/Eugeny/russh) and [OpenH264](https://www.openh264.org).
