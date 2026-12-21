#!/bin/bash
# Packs Glide for Windows, the app that reaches other computers and shares
# this one, into GlideSetup.exe:
#
#   scripts/package-windows-client.sh <app-zip> <out-dir> [--host <glide.exe>]
#
# <app-zip> is the app as the windows-client workflow builds it (its
# glide-connect-app artifact), with GlideConnect.exe at its top. This builds
# glide_native.dll and the setup program for x86-64 Windows (with cargo-xwin on
# a Mac, cargo on Windows) against the relay in GLIDE_RELAY_URL, puts the DLL
# and glide.exe (the host, which Settings › Sharing installs as a service)
# into the app and appends the app to the setup. GLIDE_VERSION and
# GLIDE_UPDATE_KEY pass through to the build, as for glide.exe.
set -euo pipefail

if [ $# -ne 2 ] && { [ $# -ne 4 ] || [ "$3" != --host ]; }; then
  echo "usage: $0 <app-zip> <out-dir> [--host <glide.exe>]" >&2
  exit 2
fi
APP_ZIP=$1
OUT=$2
HOST_EXE=${4:-}
[ -f "$APP_ZIP" ] || { echo "$APP_ZIP: no such file" >&2; exit 1; }
[ -z "$HOST_EXE" ] || [ -f "$HOST_EXE" ] || { echo "$HOST_EXE: no such file" >&2; exit 1; }
ROOT=$(cd "$(dirname "$0")/.." && pwd)
TARGET=x86_64-pc-windows-msvc

# The C runtime goes inside the DLL and the setup, so a PC without the Visual
# C++ runtime runs them. Their own target folder keeps the rest of the
# workspace's builds as they are.
export RUSTFLAGS="-C target-feature=+crt-static"
BUILD=(build --release -p glide-native -p glide-winsetup --target "$TARGET"
  --manifest-path "$ROOT/Cargo.toml" --target-dir "$ROOT/target/connect")
case "$(uname -s)" in
  MINGW* | MSYS* | CYGWIN*) cargo "${BUILD[@]}" ;;
  *) cargo xwin "${BUILD[@]}" ;;
esac
BIN="$ROOT/target/connect/$TARGET/release"

if [ -n "${GLIDE_RELAY_URL:-}" ]; then
  # Built in, as release.sh checks for glide.exe; never printed.
  for f in "$BIN/glide_native.dll" ${HOST_EXE:+"$HOST_EXE"}; do
    if ! LC_ALL=C grep -q -F "$GLIDE_RELAY_URL" "$f"; then
      echo "$(basename "$f") doesn't have the relay in GLIDE_RELAY_URL" >&2
      exit 1
    fi
  done
else
  echo "GLIDE_RELAY_URL isn't set: this setup connects through https://relay.invalid"
fi

mkdir -p "$OUT"
PYTHON=python3
"$PYTHON" -c "" 2>/dev/null || PYTHON=python
"$PYTHON" - "$APP_ZIP" "$BIN/glide_native.dll" "$BIN/glide-connect-setup.exe" "$OUT/GlideSetup.exe" "$HOST_EXE" <<'EOF'
# The setup program, then the app as a zip, its length (u64 LE) and a tag:
# crates/glide-winsetup/src/payload.rs reads it back. The zip stores its
# files and is compressed whole with xz, a third smaller than a deflated zip.
import hashlib, io, lzma, struct, sys, zipfile

app_zip, dll, setup, out, host = sys.argv[1:]
files = {}
with zipfile.ZipFile(app_zip) as src:
    for info in src.infolist():
        name = info.filename.replace("\\", "/")
        # Debugging symbols stay out of the download.
        if not name.endswith("/") and not name.lower().endswith(".pdb"):
            files[name] = src.read(info)
if "GlideConnect.exe" not in files:
    sys.exit(f"{app_zip}: GlideConnect.exe isn't at its top")
with open(dll, "rb") as f:
    files["glide_native.dll"] = f.read()
if host:
    with open(host, "rb") as f:
        files["glide.exe"] = f.read()

buf = io.BytesIO()
with zipfile.ZipFile(buf, "w") as z:
    for name in sorted(files):
        info = zipfile.ZipInfo(name, date_time=(2020, 1, 1, 0, 0, 0))
        info.compress_type = zipfile.ZIP_STORED
        z.writestr(info, files[name])
# One block, CRC32: what the setup's decoder (lzma-rs) reads.
payload = lzma.compress(buf.getvalue(), format=lzma.FORMAT_XZ, check=lzma.CHECK_CRC32, preset=9 | lzma.PRESET_EXTREME)
with open(setup, "rb") as f:
    data = f.read() + payload + struct.pack("<Q", len(payload)) + b"GlideApp"
with open(out, "wb") as f:
    f.write(data)
print(f"{out}: {len(files)} files, {len(data) / 2**20:.1f} MiB, sha256 {hashlib.sha256(data).hexdigest()}")
# The relay serves downloads as Workers static assets, 25 MiB at most each.
if len(data) > 25 * 2**20:
    sys.exit("larger than the 25 MiB the relay can serve as one file")
EOF
