# How Glide works

```
 Mac (Glide.app)                     Cloudflare                     Windows PC (glide.exe)
 ─────────────────                   ──────────                     ──────────────────────
 SwiftUI home, session windows       Worker + one Durable           Service (LocalSystem, session 0)
 VideoToolbox → Metal                Object per PC ID                 networking, pairing, updates
 input, clipboard, sound    ◄─ WSS ─►  rendezvous and   ◄─ WSS ─►   Agent (SYSTEM, console session)
 Rust core (libglide_client)           relay of opaque               capture, encode, input,
                                       packets                       clipboard, sound
            ◄──────────────── QUIC over UDP, hole-punched, when possible ───────────────►
```

## Connecting

Both ends only make outgoing connections on port 443, which is what gets through
locked-down networks where RDP and inbound ports are blocked.

1. The PC keeps `wss://…/v1/h/{id}/listen` open. Its 9-digit ID is random; the
   relay binds it to the PC's Ed25519 key the first time it's used, and every request
   from the PC after that must be signed with that key.
2. The Mac opens `/v1/h/{id}/connect`; the Durable Object tells the PC, which
   opens `/accept`, and the object joins the two sockets.
3. Inside that pipe the ends run a Noise XX handshake. The relay only ever sees
   ciphertext.
4. First connection: the Mac proves it knows the PC password with SPAKE2, bound to
   the Noise handshake, so a malicious relay can't sit in the middle. The PC then
   remembers the Mac's key, and the Mac pins the PC's key. Later connections need no
   password. Wrong passwords are rate-limited on the PC.
5. In parallel the ends exchange UDP candidates (LAN addresses and a STUN mapping),
   punch, and open QUIC. Once a sealed `DirectReady` arrives, traffic moves to the
   direct path; the relay stays as a fallback. Sequence numbers make the switch
   lossless.

On the Mac, the device key and the optional Windows sign-in live in
`~/Library/Application Support/Glide/Secrets`, readable only by your user (like SSH
keys). The keychain would tie them to the exact build that saved them: without an
Apple team ID, every update would ask for the Mac's password again. On the PC, the
service keeps its key, the password check data and the trusted Macs in a folder only
SYSTEM and administrators can open, with the secrets encrypted by Windows (DPAPI).

On Windows the WebSocket first tries a direct TLS connection with `TCP_NODELAY`;
if that fails (proxy-only network, TLS inspection), it uses WinHTTP, which brings the
system proxy settings, proxy authentication and the Windows certificate store.

## Video

* **Capture**: DXGI Desktop Duplication on the adapter that owns the display, in the
  agent process, which runs as SYSTEM on the active console session. It follows the
  input desktop, so the lock screen, UAC prompts and Ctrl+Alt+Del screens are visible
  and usable.
* **Encode**: BGRA → P010 (10-bit HEVC Main10 when both ends and the GPU support
  it) or NV12 (8-bit fallback), in full-range BT.709 when accepted or studio range
  otherwise, on the GPU (D3D11 video processor), then the Media Foundation hardware
  encoder (Intel Quick Sync, AMD, NVIDIA) in low-latency CBR (`QualityVsSpeed = 42`,
  MinQP 4, MaxQP 38, no B-frames, on-demand keyframes). OpenH264 is the fallback.
  HEVC is used by default when both ends support it. The capture and input threads
  run at elevated MMCSS / real-time priority, and encoded frames cross the
  agent→service pipe in raw binary without extra copies.
* **Frame rate**: the Mac asks for its screen's rate (and updates it dynamically
  when moved between 60 Hz and 120 Hz ProMotion screens). On a ProMotion screen
  the virtual monitor runs at 120 Hz and up to 120 frames a second follow. A
  hardware encoder that refuses 120 is used at 60.
* **Only changes are sent**: an idle desktop sends nothing, then three refinement
  frames (at 120 ms, 400 ms and 1 s) sharpen the last image.
* **Fitting the Mac's window (Retina HiDPI)**: the Mac asks for its window's
  native pixel size (below the camera housing in full screen) and matching
  Windows DPI scale (200 % on 2× Retina Macs, 100 % on 1× displays, capped at
  3840 × 2400 with proportional DPI on 5K/6K screens). The host shows the
  desktop on a virtual monitor of exactly that size (Virtual Display Driver,
  MIT, signed by SignPath; see `crates/glide-host/driver`), and the PC's own
  screens go dark until 3 s after the Mac leaves. Software-only hosts (no GPU)
  step down to 1× at 100 % so motion stays fast. New sizes are added to the
  driver's list, which needs a restart of the virtual device (about a second).
  Without the driver the PC's own screen switches to its largest mode of the same
  shape. Video sizes are even, so the Mac asks for the next even size and crops
  the odd pixel rather than leave a black line; it draws the picture at a whole
  scale on whole pixels.
* **Lid closed**: the service sets the lid action to "do nothing" (the previous
  setting is restored on uninstall) and holds a system-required power request, so
  the PC stays reachable; with no screen on, the virtual monitor is the picture.
* **Order**: each frame travels on its own QUIC stream (with 256 KiB initial
  window, 2 ms max ACK delay, 4 MiB OS UDP buffers, and `send_fairness(false)`)
  and ranks below the frame before it, so frames finish in order. A frame that
  still arrives early waits a few round trips for the one before it; only a frame
  that never comes costs a keyframe.
* **Pacing**: the client acknowledges each frame directly as a QUIC datagram. The
  host timestamps acknowledgements on network arrival, keeps about one round trip
  of frames in flight, and adapts bitrate up to 120 Mbps on uncongested LAN links
  while backing off when acknowledgements show queueing. Packets are sealed with
  SIMD-accelerated ChaCha20-Poly1305 (`ring`).
* **Mac**: single-copy Annex-B → AVCC `CMBlockBuffer`, VideoToolbox hardware
  decode (`RealTime = true`, `MaximizePowerEfficiency = false`) to IOSurface-backed
  10-bit P010 or 8-bit NV12, then a Metal pass (exact 1:1 luma at native Retina,
  Catmull-Rom when enlarging, box filter when shrinking, joint-bilateral luma-guided
  upsampling for MPEG-2 left-sited 4:2:0 chroma, branchless 8/10-bit BT.709 → sRGB)
  into a 10-bit `bgr10a2Unorm` `CAMetalLayer` (with `bgra8Unorm` fallback) and two
  drawables, always showing the newest frame. Decode plus draw takes about 2 ms.

## Input

* Mouse moves travel as unreliable datagrams (the newest position wins); clicks,
  wheel and keys travel reliably and in order. On the PC they go from the pipe
  straight to the input thread, never waiting behind capture or encoding.
* `glide-cli --probe N` times input to picture: a key typed into Notepad until the
  frame that shows it. With the viewer on the PC itself and software encoding at
  1080p the median is about 28 ms.
* Keys are sent as set-1 scancodes, so the PC's own keyboard layout applies. In Mac
  mode, ⌘ shortcuts and ⌘-clicks become Ctrl ones, ⌘ arrow keys are the Windows key
  and arrows (window snapping), ⌥-characters are sent as text, and ⌃⌥⌦ sends
  Ctrl+Alt+Del (the real secure attention sequence). ⌘ alone opens Start, but not
  when it went with another modifier or a shortcut the Mac keeps (⌘⇧4 takes a
  screenshot). Modifiers let go while the Mac had the keyboard are let go on the PC
  with the next key or click.
* In full screen, an event tap takes ⌘ arrow keys before other Mac apps' shortcuts
  (a window manager's, say) and hands them to the session. It needs
  Accessibility access, asked for once; it runs on its own thread, only while the
  session window is in front.
* The remote cursor's shape is shown as the Mac's own cursor, so pointing never lags.
* Trackpad scrolling sends its exact deltas (about 40 points of travel per notch)
  rather than whole notches. Pinching sends Ctrl+wheel, one notch per 8 % of zoom,
  and a three-finger swipe sends Win+Tab (up or down) or Ctrl+Win+arrow (left or
  right). Both can be turned off in Settings › Trackpad.

## Several monitors

With **Use all monitors** and more than one screen, the main window goes full
screen, and the Mac opens one more window per other screen (up to three), each full
screen in its own Space. It sends `ConfigureExtraDisplays` with each screen's pixel
size, DPI scale, refresh rate and place beside the main one, and again whenever the
screens change.

* The Virtual Display Driver runs as many monitors as asked (`<count>` in its
  settings); the main one becomes the primary display at 0, 0 and the others sit
  where the Mac's screens are. Each extra monitor has its own capture and encoder
  thread (8-bit, at most 60 fps, up to four frames unacknowledged), and its frames
  travel as `DISPLAY_VIDEO` packets that start with the display's number.
* Pointer input on an extra window is `InputOn { display, … }`, placed on that
  monitor; keys and the wheel go where the PC's focus and pointer are, as usual.
  The pointer's shape comes from the monitor it is on.
* Closing an extra window drops that monitor. Extra monitors only exist on the
  virtual display, so they need **Update the session resolution on resize**.

## Diagnostics

* The Mac keeps the last session's figures in
  `~/Library/Application Support/Glide/last-session.json`: the PC's version, the
  connection (direct or relay), round trip and latency, the highest frame rate,
  the encoder, the picture size asked for and received, and the PC's screen
  ("Virtual display" while Glide's virtual monitor is in use) with its refresh
  rate. No picture or typed text.
* `glide-cli --scroll-test S` scrolls a long document and reports the frame rate
  and the gaps between frames (hitches: gaps over three frame times). To a PC on
  another continent at 120 fps: 115 fps, median gap 8.4 ms, longest 26 ms, no
  hitches.
* Health report. About two minutes after the service starts (so after every
  update), a little after each session and once a day, the PC tests what Glide
  can use on it and posts the result to the relay, sealed (Noise N) to a key whose
  private half stays on the release Mac; the relay only holds ciphertext, and only
  the PC bound to the ID can replace it. It covers: the hardware encoders (HEVC
  and H.264 at 1920 × 1080, 120 and 60 fps, on synthetic frames, as SYSTEM in the
  console session like a real session) and the software one; the virtual display
  driver (installed version, device state, the last size it worked at, any
  failure); the lid action and Modern Standby; test signing, Secure Boot, memory
  integrity and Smart App Control; and Glide's log lines about displays,
  encoders, sessions and updates, without Mac names or IP addresses. Read it with
  `curl -s <relay>/v1/h/<id>/report | glide-release open-report <report key>`.

## Clipboard and sound

* Clipboard: text, HTML, RTF and pictures both ways, checked every 100 ms and
  flushed right before ⌘V / Ctrl+V so a fresh screenshot always pastes on the
  first try; concealed (password manager) items are never sent. Mac → PC items
  cross FFI in binary without JSON/base64 copies. Pictures travel as PNG. The PC
  offers them as `PNG`, `CF_DIBV5` (preserving alpha, sRGB and DPI) and `CF_DIB`
  (bottom-up BGRX laid on white), which Word and all Windows apps paste, and
  converts `CF_DIBV5` / `CF_DIB` back to PNG when a Windows app only offers a
  bitmap. A picture file copied in Finder goes as the picture. A clipboard of
  more than 30 MiB isn't sent: the relay takes messages of up to 32 MiB.
* Sound: WASAPI loopback of the PC's default real output (never capturing a
  virtual microphone cable), silent while that output is muted (loopback
  hears the mix before the mute), 48 kHz stereo, Opus in 10 ms packets (a pure-Rust
  libopus build) with a 500 ms silence hangover, out-of-order UDP reordering,
  a 20–75 ms zero-click jitter buffer with smooth clock-drift tracking, and
  `AVAudioEngine` with automatic AirPods A2DP ↔ HFP recovery.

## The Mac's microphone and camera

The Mac sends `OfferDevices` after connecting. The agent answers with `Devices`,
the state of the PC's end of each (unavailable, with a reason; ready; or in use),
and the Mac switches its microphone or camera on only while it is in use, so the
privacy lights mean what they say and AirPods keep their better sound until a call
starts.

* Microphone: Glide carries and installs a Microsoft-attestation-signed virtual
  audio cable on x64 Windows 10 2004+ and Windows 11 (UnitraMic, MIT / MS-PL;
  see `crates/glide-host/driver/audio`), and also supports VB-CABLE or Virtual
  Audio Cable when already installed. The Mac captures with a real-time
  `AVAudioSinkNode` and a phase-continuous 16-tap Blackman-windowed sinc
  resampler (16/24 kHz AirPods HFP → 48 kHz), encodes 64 kbps fullband Opus voice with in-band FEC
  in 10 ms packets, and the PC plays it into the cable's render end with a 20 ms
  WASAPI buffer and out-of-order recovery. Glide makes the cable's recording
  end the default microphone while the Mac is connected, keeps it from ever
  becoming the default speaker, and gives the old default back afterwards. A 3 s
  hold-over window keeps the mic and camera awake across brief lobby-to-call
  transitions (e.g. Microsoft Teams) so AirPods never bounce profiles mid-join.
* Camera: "Glide Camera" is a Windows 11 virtual camera (`MFCreateVirtualCamera`).
  Its media source (`crates/glide-camera`, a COM DLL that glide.exe carries and
  registers) runs in Frame Server, exposes BT.709 NV12 frames from shared memory
  with aspect-preserving bilinear center-crop scaling, or shows black while the
  Mac sends nothing. The Mac encodes its camera with VideoToolbox (H.264
  Constrained Baseline, BT.709, adaptive bitrate for direct vs relay, a keyframe
  every 2 s or when asked), frames are reordered across QUIC unidirectional
  streams on the host, and the agent decodes them with OpenH264 into NV12.

## Files

Files use a tunnel of their own (`OpenTunnel { service: "files" }`), so a large copy
never holds up the picture. The service starts `glide.exe --files-session` as the
signed-in user, and the two ends exchange length-prefixed `FileMsg` frames in
256 KiB pieces, with up to 8 MiB unacknowledged.

* Dropping files on the session window sends them to the folder of the Explorer
  window under the pointer (the visible tab), to the Desktop when the pointer is
  on it, and otherwise to Downloads. Names that are taken get " (2)" and so on.
* Copied files: on the Mac, ⌘V in the session first copies the Mac's clipboard
  files to the PC (`%LOCALAPPDATA%\Glide\Pasted`, cleared after a day), puts them on
  the PC's clipboard as `CF_HDROP`, then pastes. Files copied on the PC are
  announced to the Mac, which fetches them (up to 2 GB) when Glide goes to the
  background, so they are on the Mac's clipboard by the time you paste.
* Mac folders: the files helper runs a WebDAV server on 127.0.0.1 and maps it with
  `net use` to a free drive letter from Z: down, named after the Mac. Every request
  becomes a `Drive` operation that the Mac answers from the chosen folders (read-only
  ones refuse writes; nothing outside them can be reached). The service sets
  WebClient's file size limit to 4 GB and starts it.

## Wake on LAN

The PC sends `WakeInfo` after connecting: the MAC and IPv4 address of each wired
and Wi-Fi adapter, and whether Windows lets it wake the PC. The Mac keeps them with
the PC. **Wake** in the PC's menu, and **Wake and Connect** when the PC is offline,
send magic packets (UDP 9 and 7) to each subnet's broadcast address and to
255.255.255.255, then keep trying to connect for two minutes. It works when the Mac
is on the PC's network and the PC's firmware allows it.

## SSH

`ssh <name>` on the Mac reaches the PC without any port open on it:

* Glide's entry in `~/.ssh/config` makes `Glide --ssh-proxy <ID>` ssh's
  ProxyCommand. That mode of the app's executable reads the saved PCs and the device
  key, connects like a session, and sends `OpenTunnel { service: "ssh" }` instead of
  `Start`. From then on the session carries the SSH bytes as `TunnelData` both ways,
  over the relay or the direct path. The Mac rewrites its part of the file (at the
  top, ending in `Host *`) whenever the saved PCs change, and only that part.
* For each tunnel the service starts `glide.exe --ssh-session` as the user signed in
  on the console (`WTSQueryUserToken`), on pipes. That process is an SSH server
  (russh) on its stdin and stdout, with a host key derived from the PC's identity,
  so it stays the same across updates. Glide has already authenticated the Mac, so
  SSH asks for nothing.
* A terminal is PowerShell in a ConPTY. Commands run through
  `powershell -EncodedCommand`, with UTF-8 output and the command's exit code.
  SFTP (and `scp`) uses paths like Windows' OpenSSH (`/C:/Users/me`; `/` lists the
  drives). Port forwarding only reaches the PC's own localhost.
* `SSH_CONNECTION` is set, so tools that sign in through a browser print the link
  instead of opening a browser on the PC.

A PC older than 1.1.0 can't read the tunnel messages, so the Mac checks
`HostInfo.version` first and says the PC needs to update.

## Other systems

The Windows host and the Mac app above are where Glide started. Every other combination
uses the same protocol, relay, pairing, pacing and refinement; only what touches the system
differs.

**Sharing a Mac.** Glide.app carries Glide Host (`Contents/Library/LoginItems/Glide
Host.app`), whose executable is the host from `crates/glide-host` built for arm64. Settings ›
Sharing registers `Contents/Library/LaunchAgents/io.github.medpar.glide.host.plist` with
`SMAppService.agent`; launchd runs `glide-host --service` in the user's session and restarts
it if it exits. ScreenCaptureKit captures one screen, scaled on the GPU to the viewer's
window (a Mac has no virtual monitor of any size) and without the pointer, which goes as a
shape as on Windows. VideoToolbox encodes the IOSurfaces as they are, with its low-latency
rate control; input goes in as Quartz events at the HID tap, and the sound comes from
ScreenCaptureKit too. The app and the service talk over
`~/Library/Application Support/Glide/Host/control.sock`, one JSON line each way, as
`glide-host --status` does. When Sparkle replaces Glide.app, the helper notices that its
executable changed and exits once no session is open, and launchd starts the new one. It is
signed with the hardened runtime under Glide's identity, so its Screen Recording and
Accessibility permissions survive updates.

**Sharing Linux.** `glide --service` runs as a systemd user service (`glide-host.service`)
and uses GNOME's own remote desktop interfaces: Mutter's ScreenCast and RemoteDesktop over
D-Bus, with frames over PipeWire, which GNOME grants the user's own programs without asking.
Frames carry their damage, so only what changed is converted; the GPU encodes through
GStreamer and VA-API, else OpenH264. With nobody signed in at the computer (a server, a VM),
the service starts `gnome-shell --headless` itself and gives each viewer a virtual monitor of
its window's exact size. GNOME shows no pointer there (it has no pointing device), so the host
sends viewers a plain arrow until GNOME sends a picture of its own. An encoder that ignores
keyframe requests (x264enc) gets a new pipeline for each one, whose first picture is a
keyframe. The sound is the default output's monitor, through PipeWire. The
download is one tarball with the host and the app; `install.sh` puts them in `~/.local`, and
a `relay-url` file beside them names the relay, so the binaries GitHub builds carry no
address.

**One app on Windows.** `GlideSetup.exe` (`crates/glide-winsetup`) installs Glide for the
person running it, without administrator rights, in `%LOCALAPPDATA%\Programs\Glide Connect`
(its files keep the name Glide Connect, which it had when it only reached other computers).
`glide.exe`, the host above, comes in the same folder. Settings › Sharing › Share this PC runs
it as `glide.exe --install --with-app`, with one prompt for administrator rights: the same
service, agent and drivers as ever, without a Start menu shortcut or an entry in Installed
apps of its own (`SystemComponent`), since the app is both. The app then shows the ID, the
status, the password and the paired devices through the service's control pipe
(`\\.\pipe\glide-control`, the JSON the tray icon uses), and hands a build without a relay
the one in Settings › Advanced, as the Mac does. The tray icon opens Settings › Sharing.
Turning sharing off runs `glide.exe --uninstall --keep-data`: the service goes, and the ID,
password and paired devices stay for when it's turned on again. Uninstalling the app removes
sharing it turned on. `GlideSetup.exe --install` installs only the service, for a PC nobody
sits at, and an interactive setup brings an older service up to its own version.

**The other viewers** are native too, on glide-client, the Rust session core the Mac app uses:

* Glide for Windows: a WinUI 3 app (`windows/`) for the list of PCs, the windows and
  Settings › Sharing, and `glide_native.dll` (`crates/glide-native`) for everything on the
  hot path: Media Foundation decoding on the GPU into a flip-model composition swap chain
  with one frame of latency, WASAPI sound, the clipboard and the keyboard. No frame, sample
  or key press passes through managed code.
* Glide for Linux (`crates/glide-linux`): GTK 4 and libadwaita. VA-API decodes into DMA-BUF
  textures that GNOME can scan out directly; GStreamer or OpenH264 decode in software
  otherwise.
* Glide for iPhone and iPad (`ios/`): VideoToolbox into a CAMetalLayer, on its own thread;
  zooming and panning resample the PC's own pixels. Fingers drive the pointer like a trackpad
  or touch the screen directly, and hardware keyboards and an iPad's mouse work as on a
  computer.

Keys travel as PC scancodes everywhere (`glide_core::keys` maps each system's key codes), and
`HostInfo.os` tells a viewer what it is driving (`glide_core::Platform`): a Mac gets ⌘
shortcuts as they are, and Ctrl+Alt+Del and the Windows sign-in exist only for Windows.

**Windows sign-in.** Within 10 s of connecting to a PC on its lock screen, or (from 1.4.0) on
its sign-in screen after a restart, every app sends the saved PIN or password as `Unlock`, or
asks for it once per window. The service sends Ctrl+Alt+Del (`SendSAS`), and the agent lifts
the curtain with Ctrl, types the secret and presses Enter only if Windows is still locked, so
a PIN that signed in by itself never sends Enter to an app.

**Ctrl three times.** During a session the agent watches the PC's own keyboards through raw
input (`win/localkeys.rs`, a hidden window registered with `RIDEV_INPUTSINK` on the input
desktop): keys Glide injects come from no device and never count, and no key is delayed, as a
keyboard hook would. Three quick Ctrl taps within 2 s, with no other key in between
(`gesture.rs`), end the session with `ENDED_AT_PC`: viewers from 1.4.0 show it and don't
reconnect. For 10 s the PC then turns viewers away, as busy for older ones, which would
otherwise reconnect at once. Windows stays signed in.

## Updates

`scripts/release.sh x.y.z` builds every app, signs them and publishes on the relay (GitHub
builds the Linux apps and the Windows app's WinUI shell, `release-artifacts.yml`):

* `update/windows.json`: version, SHA-256 and an Ed25519 signature. The service checks
  90 s after it starts and then every 15 minutes, downloads, verifies, waits until
  no session or SSH connection is open, swaps its executable and lets the service
  manager restart it. The service updates itself this way whether it came with the app or
  on its own.
* `update/appcast.xml`: a Sparkle feed signed with the same key (EdDSA). The Mac app
  checks every hour, downloads updates silently and installs them when Glide is idle
  in the background, or when it quits.
* `update/windows-client.json` and `update/linux-<arch>.json`: signed manifests of the
  same kind as the PC's (`glide_core::update`). The Windows app installs a new
  `GlideSetup.exe` when it quits. On Linux the sharing service checks as the PC does and runs the new tarball's
  `install.sh --update`; the app runs `glide --self-update` when sharing is off.

The Mac app is signed with a self-signed certificate kept in a dedicated keychain, so
its code identity stays the same from one release to the next.

The relay's address isn't in the repository. Builds take it from `GLIDE_RELAY_URL`
(`https://relay.invalid` without it); `scripts/release.sh` reads it from the release
secrets and checks that every app and the update feed have it before publishing.

The release tag makes `downloads.yml` build every app again without a relay
(`glide_core::BUILT_IN_RELAY` is false) and publish them on GitHub: `Glide-mac.zip`,
`GlideSetup.exe` and the Linux tarballs. Those ask for a relay in Settings and don't update
themselves; a newer download installed over them updates them, sharing included.

## Repository

| Path | What |
| --- | --- |
| `crates/glide-core` | protocol, crypto, relay client, sessions, QUIC, audio codec |
| `crates/glide-client` | client library with a C API (`include/glide.h`) and `glide-cli` |
| `crates/glide-host` | the host: Windows (`src/win`), Mac (`src/mac`), Linux (`src/linux`), and a synthetic test host on any OS |
| `crates/glide-native` | `glide_native.dll`, the Windows app's native half |
| `crates/glide-winsetup` | `GlideSetup.exe`: the Windows app, with `glide.exe` inside |
| `crates/glide-linux` | Glide for Linux (GTK 4) |
| `crates/glide-camera` | Glide Camera, the virtual camera's media source (a Windows DLL) |
| `crates/glide-tools` | `glide-release`: signing keys and update manifests |
| `mac/` | Mac app with Glide Host (XcodeGen project) |
| `windows/` | Glide for Windows, the WinUI 3 app |
| `ios/` | iPhone and iPad app (XcodeGen project) |
| `linux/` | Linux installer, desktop file, icons and the sharing service's unit |
| `server/` | Cloudflare Worker: relay, download page, update files |
