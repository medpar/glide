<p align="center">
  <img src="mac/Glide/Resources/Assets.xcassets/AppIcon.appiconset/icon_256@2x.png" width="96" alt="Glide's icon">
</p>

<h1 align="center">Glide</h1>

<p align="center">
  <b>Your Mac, PC and Linux computers, from any of the others, and from your iPhone.</b><br>
  A fast, private remote desktop that gets through firewalls, proxies and hotel Wi‑Fi.
</p>

<p align="center">
  <a href="https://github.com/medpar/glide/releases/latest"><img src="https://img.shields.io/github/v/release/medpar/glide?label=download&color=2f6fed" alt="Latest release"></a>
  <img src="https://img.shields.io/badge/macOS-14%2B-555" alt="macOS 14 or later">
  <img src="https://img.shields.io/badge/Windows-10%20%7C%2011-555" alt="Windows 10 and 11">
  <img src="https://img.shields.io/badge/Linux-GNOME%20%7C%20servers-555" alt="Linux">
  <img src="https://img.shields.io/badge/iPhone%20%26%20iPad-iOS%2017%2B-555" alt="iPhone and iPad">
</p>

<p align="center">
  <a href="https://medpar.github.io/glide/"><b>Website</b></a> ·
  <a href="#download"><b>Download</b></a> ·
  <a href="#get-started-in-3-minutes"><b>Get started</b></a> ·
  <a href="docs/ARCHITECTURE.md"><b>How it works</b></a>
</p>

<p align="center">
  <img src="docs/images/hero.png" width="900" alt="Glide on Linux, Windows, the Mac and the iPhone, each showing its saved computers">
</p>

## Why Glide

|   |   |
| --- | --- |
| ⚡️ **Fast** | Hardware video encoding, a direct QUIC link whenever the network allows it, and up to 120 frames a second. Input-to-picture latency is measured on real PCs on every change. |
| 🔒 **Private** | End-to-end encrypted. The relay you run only ever sees ciphertext, and a device pairs once with a password. |
| 🌍 **Works anywhere** | Both ends dial out over HTTPS on port 443, so there are no ports to open, no VPN and no RDP. |
| 🖥 **Native everywhere** | SwiftUI on the Mac and iPhone, WinUI 3 on Windows, GTK 4 on Linux. Each app looks and feels like it belongs. |
| ✨ **Sharp** | The remote computer gets a virtual screen the exact size of your window, Retina included. No black bars, no blur. |
| 🧰 **Everything comes along** | Sound, the clipboard, files by drag and drop, your camera and microphone in Teams or Zoom, every monitor, and `ssh` built in. |

## Download

One app on each computer reaches your other computers and, if you turn it on, shares this one.

| System | Download |
| --- | --- |
| **Mac** (Apple silicon, macOS 14+) | [Glide-mac.zip](https://github.com/medpar/glide/releases/latest/download/Glide-mac.zip) |
| **Windows** 10 / 11 (x64) | [GlideSetup.exe](https://github.com/medpar/glide/releases/latest/download/GlideSetup.exe) |
| **Linux** (GNOME 46+ or a server) | [x86‑64](https://github.com/medpar/glide/releases/latest/download/glide-linux-x86_64.tar.gz) · [ARM64](https://github.com/medpar/glide/releases/latest/download/glide-linux-aarch64.tar.gz) |
| **iPhone & iPad** (iOS 17+) | [Build with Xcode](#build-it-yourself) (reaches your computers; doesn't share) |

The apps aren't signed by Apple or Microsoft yet. The first time you open one on a Mac, choose
**Open Anyway** in System Settings › Privacy & Security. On Windows, choose **More info ›
Run anyway**.

## Get started in 3 minutes

**1. Deploy your relay.** It's free, and nobody else's server is in the middle. It runs on
Cloudflare's free plan.

[![Deploy to Cloudflare](https://deploy.workers.cloudflare.com/button)](https://deploy.workers.cloudflare.com/?url=https://github.com/medpar/glide/tree/main/server)

or from a terminal: `cd server && npm ci && npx wrangler deploy`. Either way you get an address
like `https://glide-relay.you.workers.dev`.

**2. Share a computer.** Install Glide on it, enter your relay's address, and set a password.
Glide shows the computer's 9-digit ID.

- **Windows:** run `GlideSetup.exe` and open Glide's **Settings**. Enter the relay under
  **Advanced**, then turn on **Share this PC** under **Sharing** and allow it as an
  administrator. On a PC nobody sits at, `GlideSetup.exe --install` installs only the sharing
  service; then run `"C:\Program Files\Glide\glide.exe" --set-relay <address>` and
  `--set-password <password>`.
- **Mac:** open Glide › Settings. Enter the relay under **Advanced**, then turn on **Share this
  Mac** under **Sharing**.
- **Linux:** unpack the download, run `glide/install.sh`, then use Preferences ›
  **Advanced** and **Sharing**. On a server with no screen, run
  `glide --set-relay <address>`, `glide --set-password`, then
  `systemctl --user enable --now glide-host.service`.

**3. Connect.** On the computer you're at, enter the same relay in Settings, add the ID, and
connect. The password is asked only once.

<p align="center">
  <img src="docs/images/windows.png" width="420" alt="Glide on Windows">
  <img src="docs/images/linux.png" width="400" alt="Glide on Linux">
</p>

## Made for real work

- **Every combination.** Mac ⇄ Windows ⇄ Linux, in any direction, plus iPhone and iPad. A
  Linux server or VM with no monitor works too.
- **On your iPhone.** Use the screen as a trackpad or touch the PC directly, pinch to zoom, and
  type with a keyboard bar that has Esc, Tab and the modifier keys. A keyboard and mouse work too.
- **Mac keyboard, Windows PC.** ⌘C becomes Ctrl+C, ⌘ arrow keys snap windows, and trackpad
  gestures open Task View.
- **Locked, asleep or lid closed.** Glide signs in to Windows for you, even after a restart,
  and wakes a sleeping PC on the same network.
- **Take the PC back.** Press Ctrl three times on its own keyboard to end the session.
- **SSH built in.** `ssh my-pc` opens a shell through the same connection, with `scp`, `sftp`
  and port forwarding.
- **Updates.** Builds from this page don't update themselves: install the new release over
  the old one when one comes out. On Windows that updates sharing too.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/edit-dark.png">
    <img src="docs/images/edit-light.png" width="640" alt="A PC's settings on the Mac: its ID, the Windows sign-in and the display options">
  </picture>
  <img src="docs/images/iphone.png" width="190" alt="Glide on the iPhone">
</p>

## How it works

```mermaid
flowchart LR
    viewer["Your Mac, PC, Linux or iPhone"] <-- "HTTPS, port 443" --> relay["Your relay<br>Cloudflare Worker"]
    relay <-- "HTTPS, port 443" --> host["The computer you share"]
    viewer <-. "direct QUIC when possible" .-> host
```

Both computers dial out to your relay, so nothing waits for incoming connections. Once they
meet, they switch to a direct, encrypted QUIC connection whenever the network allows it.
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) follows a frame from one screen to the other.

## Build it yourself

<details>
<summary>Apps with your relay built in, the iPhone app, and development</summary>

Builds made with `GLIDE_RELAY_URL` set need no relay setting. Without it, they ask for one,
as the downloads above do.

```bash
export GLIDE_RELAY_URL=https://glide-relay.<your-subdomain>.workers.dev
cargo xwin build --release -p glide-host --target x86_64-pc-windows-msvc   # glide.exe
scripts/fetch-sparkle.sh && (cd mac && xcodegen generate)
xcodebuild -project mac/Glide.xcodeproj -scheme Glide -configuration Release \
  -destination 'platform=macOS,arch=arm64' CODE_SIGNING_ALLOWED=NO GLIDE_RELAY_URL="$GLIDE_RELAY_URL" build
scripts/ios-install.sh       # the iPhone app, signed with your Apple ID, onto the connected iPhone
```

`scripts/release.sh` builds and signs everything and publishes it, with signed update
manifests, on the relay. Its keys live outside the repository; `GLIDE_UPDATE_KEY` and
`SUPublicEDKey` in `mac/Glide/Resources/Info.plist` are where your own would go.

To develop, run the tests, a local relay, and a synthetic test PC that streams a test pattern
and echoes input, so a whole session works on one machine:

```bash
cargo test -p glide-core -p glide-host
(cd server && npx wrangler dev --port 8787)
cargo run -p glide-host -- --console --synthetic --config /tmp/glide-host.json \
  --relay http://127.0.0.1:8787 --password test-pw
```

GitHub Actions tests the rest on real Windows, Mac and Linux machines. [AGENTS.md](AGENTS.md)
has the details.

</details>

## Built with

[Virtual Display Driver](https://github.com/VirtualDrivers/Virtual-Display-Driver) (MIT,
included in `crates/glide-host/driver`), [Sparkle](https://sparkle-project.org),
[quinn](https://github.com/quinn-rs/quinn), [snow](https://github.com/mcginty/snow),
[russh](https://github.com/Eugeny/russh) and [OpenH264](https://www.openh264.org).
