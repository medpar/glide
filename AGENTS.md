# AGENTS.md

Notes for AI coding agents working on Glide. People should start with [README.md](README.md)
and [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

Glide is a remote desktop from a Mac to a Windows 11 PC, for networks where RDP can't get
through. The Mac app looks and behaves like Microsoft's Windows App for Mac. The network side
works like AnyDesk: both ends dial out to a Cloudflare relay on port 443 and switch to a direct
QUIC path when the network allows it. In order of priority:

1. Nobody loses access to their PC: no update or crash may leave it unreachable.
2. Low latency and smooth motion.
3. A sharp picture.
4. A minimal, native Mac UI.

## Layout

| Path | What |
| --- | --- |
| `crates/glide-core` | Protocol, crypto (Noise, SPAKE2), relay client, sessions, QUIC, audio |
| `crates/glide-client` | Client library with a C API for the Mac app; `glide-cli`, a headless test client |
| `crates/glide-host` | `glide.exe`, the Windows service; Windows code is in `src/win`, plus a synthetic host for any OS |
| `crates/glide-host/driver` | Virtual Display Driver binaries (VirtualDrivers/Virtual-Display-Driver, MIT) |
| `crates/glide-camera` | Glide Camera, the Windows 11 virtual camera's media source (a DLL that `glide-host`'s build.rs builds and glide.exe carries) |
| `crates/glide-tools` | `glide-release`: signing keys, update manifests, opening health reports |
| `mac/` | SwiftUI/AppKit app. `mac/project.yml` generates the Xcode project |
| `server/` | Cloudflare Worker: relay (Durable Object `HostRoom`), download page, update files |
| `scripts/` | `release.sh`, `fetch-sparkle.sh`, `signing-setup.sh`, `make-icon.swift` |
| `.github/workflows` | Tests on real Windows and Mac machines (see below) |

## Build and test

```bash
cargo test -p glide-core -p glide-host                            # Rust tests (Windows code is skipped on macOS)
cargo xwin check -p glide-host --target x86_64-pc-windows-msvc    # type-check the Windows host from the Mac
cargo build --release -p glide-client --features cli              # target/release/glide-cli
cd server && npm ci && npm run typecheck                          # relay
```

A whole session on one machine, against a local relay rather than the production one. The
host here is synthetic: it streams a moving test pattern and echoes input instead of
capturing a screen.

```bash
(cd server && npx wrangler dev --port 8787 --ip 127.0.0.1) &
cargo run -p glide-host -- --console --synthetic --config /tmp/glide-host.json \
  --relay http://127.0.0.1:8787 --password test-pw    # host_id appears in the config file
target/release/glide-cli --relay http://127.0.0.1:8787 --id <host_id> --password test-pw \
  --seconds 5 --state /tmp/glide-cli --min-frames 2   # prints RESULT: OK
```

The same host checks the 1.3.0 features. Start it with `GLIDE_DROP_DIR=<dir>` (where dropped
files land) and `GLIDE_CLIPBOARD_FILES=<path>[:<path>…]` (files it offers as copied), then add
to the `glide-cli` command above:

- `--devices`: offers the microphone and camera and sends a tone and a test picture;
- `--extra-display 1920x1080`: asks for a second monitor, decodes it and clicks on it;
- `--files --send PATH`, `--paste PATH`, `--fetch-to DIR` or `--share DIR`: file transfer and a
  shared folder, whose WebDAV address `glide-cli` prints (try it with `curl -X PROPFIND`).

Stop the host and the relay when you're done. Without `--relay`, the host and `glide-cli` use
the relay they were built for: `GLIDE_RELAY_URL` at build time, or `https://relay.invalid`
when it wasn't set. The relay's URL is never in the code; `scripts/release.sh` supplies it.

Mac app. Edit `mac/project.yml`, never the `.xcodeproj`; regenerate it and commit both. Before
compiling, Xcode builds the Rust library (`glide-client`) for arm64.

```bash
scripts/fetch-sparkle.sh
(cd mac && xcodegen generate)
xcodebuild -quiet -project mac/Glide.xcodeproj -scheme Glide -configuration Release \
  -derivedDataPath mac/build/dev -destination 'platform=macOS,arch=arm64' CODE_SIGNING_ALLOWED=NO build
```

Build it, but don't run it on a Mac where Glide is installed (see Hard rules).

## Testing on real machines (GitHub Actions)

GitHub runners stand in for a real PC and Mac.

| Workflow | Runs | Checks |
| --- | --- | --- |
| `windows.yml` | every push to `main` that touches `crates/`, `server/src/` or `Cargo.*` | the installed service, capture, clipboard both ways, SSH (commands, a terminal, sftp, scp), the lock screen, an automatic update, unit tests |
| `pc-check.yml` | on demand | the published release and this commit over the production relay: input-to-picture latency, scrolling at 60 and 120 fps, the virtual display (fit, resize, unlock), the health report |
| `e2e.yml` | on demand (`id`, `password`, `from`, `expect`, `minutes`) | a PC starts on an older release and must update itself; a Mac runner builds this commit's app, connects full screen and in a resized window, and measures latency |
| `mac-ui.yml` | on demand | screenshots of every window, light and dark, with sample PCs; `ssh` through the app to a synthetic PC |

```bash
ID=$(python3 -c "import secrets; print(secrets.randbelow(9 * 10**8) + 10**8)")
PW=$(python3 -c "import secrets; print(secrets.token_urlsafe(12))")
# from: the release tag the PC starts on; expect: the version published on the relay
gh workflow run e2e.yml -f id=$ID -f password="$PW" -f from=v1.1.0 -f expect=1.1.1
gh run download <run-id>    # artifacts: pc-logs, mac-shots (last-session-fullscreen.txt)
```

- The repository is public, and so are workflow logs and artifacts. `pc-check.yml` and
  `e2e.yml` reach the production relay through the `GLIDE_RELAY_URL` secret. GitHub masks
  its exact value in logs; the workflows also mask its bare hostname, and strip it from
  artifacts before uploading them. Never pass a real PC's ID or password to a workflow.
- Give every run a new random 9-digit ID. The relay ties an ID to the first PC that claims it
  and turns away any other PC with 403.
- Job logs can only be read once the job has ended:
  `gh api repos/medpar/glide/actions/jobs/<job-id>/logs`.
- Windows runners have no GPU, so only the software encoder (OpenH264) runs there and the
  hardware encoder can't be tested. They also have test signing on and Secure Boot off. The
  macOS runner's screen is 1024×768.
- `glide.exe` is a GUI-subsystem program: in PowerShell, pipe it (`| Out-Host`), or the call
  returns before it has finished.
- In `pc-check`, the probe of this commit can show a few decode errors at 1080p, because the
  host and `glide-cli` share 4 CPUs. Run it again before blaming the code.

## Releases and updates

`scripts/release.sh X.Y.Z` runs on the release Mac. It:

- bumps the versions;
- runs the `glide-core` tests;
- cross-builds `glide.exe`, then builds and signs the Mac app, both against the relay in
  `Glide Release/relay-url`, and checks that both have it built in;
- signs the update manifests and deploys the relay;
- checks that the live manifests show the new version;
- commits `Release X.Y.Z`, tags `vX.Y.Z` and pushes.

`GLIDE_COMMIT_TRAILER` adds a trailer to that commit. The script needs the secrets in
`~/Library/Application Support/Glide Release` (keys, signing keychain, `signing-identity` and
`relay-url`), plus `cargo-xwin`, `xcodegen` and a wrangler login.

A release reaches every installed copy within minutes, so release only when asked:

- The PC checks 90 s after the service starts, then every 15 minutes. It installs only when no
  session or SSH connection is open, so one left open keeps it on the old version.
- The Mac checks every hour and installs when Glide is idle in the background or quits.

## Mixed versions

The Mac and the PC update separately. Every release has to work with older versions on the
other end.

- **Wire protocol** (`crates/glide-core/src/proto.rs`). It is encoded with postcard, which
  doesn't describe its own fields.
  - Never change, reorder or remove existing `Msg` variants or their fields. That includes the
    structs they carry, such as `StartParams` and `HostInfo`.
  - Add new variants only at the end. Send them only to a peer whose version understands them:
    the PC's is in `HostInfo.version`, the Mac's in `Hello.version`.
  - An older peer can't decode a new variant. A reliable message it can't decode blocks every
    later control message for the rest of the session (`Reorder` in `session.rs`).
  - Bump `PROTO_VERSION` only for a deliberate break. Peers on different protocol versions
    refuse to connect.
- **Saved data has to keep loading what older versions wrote.** If the PC can't read its
  config, its service doesn't start, and nobody can reach the PC until someone is at it.
  - On the PC, `HostConfig` in `crates/glide-host/src/config.rs` is JSON with
    `#[serde(default)]`. You can add fields, but never rename one or change its type.
  - On the Mac, new keys in `pcs.json` are decoded with a fallback (`PC.init(from:)` in
    `mac/Glide/Core/Models.swift`).
- Test an upgrade path with `e2e.yml` and `from=<old tag>`.
- Gate on the version with `glide_core::version_at_least`, as SSH does with `TUNNELS_SINCE`.
  `release.sh` refuses a version older than the one in `Cargo.toml`, so bump `Cargo.toml`
  when you add such a gate.

## SSH

`ssh <name>` reaches the PC through a Glide tunnel; `docs/ARCHITECTURE.md` explains it.
Test it locally against the synthetic host, which runs your `$SHELL` instead of PowerShell:

```bash
ssh -o ProxyCommand="$PWD/target/release/glide-cli --relay http://127.0.0.1:8787 \
  --password test-pw --state /tmp/glide-cli --ssh-proxy <host_id>" \
  -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null x 'echo hi'
```

OpenSSH reads a bare 9-digit host as an IPv4 address in integer form, so `%h` arrives as
`36.182.27.204`; the proxy turns it back into the ID, and the Mac's config entries put the
ID in the ProxyCommand itself.

## Health report

When the service starts, the PC tests its hardware encoders. It then posts a sealed report to
the relay:

- about 150 s after the service starts, if no session is open;
- 10 s after each session;
- once a day.

The report has the encoder test, the virtual display state, power and driver-signing settings,
and filtered log lines. It contains no Mac names and no IP addresses. Only the key in
`Glide Release/report-x25519.key` opens it:

```bash
G="$HOME/Library/Application Support/Glide Release"
curl -s "$(cat "$G/relay-url")/v1/h/<id>/report" | target/release/glide-release open-report "$G/report-x25519.key"
```

## Hard rules

- **Real PCs.** The PCs saved in the Glide app on this Mac
  (`~/Library/Application Support/Glide/pcs.json`) are machines people rely on. Never connect
  to them, type on them or change their settings. Read-only GETs of `/v1/h/<id>/status` and
  `/v1/h/<id>/report` on the relay are fine.
- **Passwords.** Never type a Glide or Windows password anywhere.
- **The installed Glide app.** Don't quit, replace or relaunch it. Don't launch local builds
  of it either. They share its bundle ID, settings, Sparkle state and keychain
  items, and an unsigned build triggers keychain prompts. For screenshots and test runs, use
  `mac-ui.yml` and `e2e.yml`.
- **macOS permission prompts.** Avoid anything that raises one: keychain, Accessibility, Input
  Monitoring or Screen Recording.
- **Secrets.** The update and report keys, the signing keychain and its identity, and the
  relay's URL live in `~/Library/Application Support/Glide Release`. Never commit, print or
  upload them.
- **Public repository.** Everything committed is public, and so is every workflow log and
  artifact. Never commit or print personal details: names, email addresses, Mac or PC names,
  PC IDs, IP addresses, the relay's URL, or logs and screenshots from real machines. Sample
  data in code and tests is made up. Commit with the GitHub no-reply identity this clone is
  set up with, and with `TZ=UTC` set, so commits carry no time zone.
- **Relay deploys.** Deploy only through `scripts/release.sh`. `server/public/dl` and
  `server/public/update` aren't in git, so a deploy without them takes the downloads and
  update manifests offline for every installed copy.
- **Microsoft assets.** Don't copy Microsoft's icons, images or fonts.
- **Ask first** before anything that touches real machines, publishes a release or costs
  money.

## UI

- **Match Windows App for Mac.** Take its exact wording from the installed app:
  `plutil -p "/Applications/Windows App.app/Contents/Resources/en.lproj/<Name>.strings"`.
  The useful files are `EditBookmarkView`, `MobiusDevicesCollectionViewThumbnailItem`,
  `Localizable` and `MainMenu`.
- **Deliberate differences:**
  - "PC ID" instead of a PC name;
  - "Windows sign-in" instead of credentials;
  - no folders, apps, gateways or accounts.
- **Keep it native and minimal:** standard SwiftUI/AppKit controls, no decorative cards,
  eyebrows or explanatory text.
- **Check UI changes** in the `mac-ui.yml` screenshots.

## Conventions

- Code, comments, docs and UI text are in English.
- **Commit subject:** one sentence-case line that says what now works, for example
  "The virtual display keeps the Mac's size on the lock screen".
- Keep `README.md` and `docs/ARCHITECTURE.md` accurate when behaviour changes.
