#!/bin/sh
# Packs Glide for Linux into OUT-DIR/glide-linux-ARCH.tar.gz, one tarball for
# the host and the app, whose glide/ folder install.sh installs from.
#
#   scripts/package-linux.sh ARCH GLIDE GLIDE-LINUX OUT-DIR [--relay-url-file PATH]
#
# ARCH is x86_64 or aarch64; GLIDE and GLIDE-LINUX are the release binaries
# of glide-host and glide-linux built for it. --relay-url-file puts that file
# in as glide/relay-url, the relay a build without GLIDE_RELAY_URL uses; it
# never goes into git or into CI artifacts. The sharing service's unit is
# linux/glide-host.service.

set -eu

usage() {
    sed -n '2,12s/^# \{0,1\}//p' "$0" >&2
    exit 2
}

[ $# -ge 4 ] || usage
arch=$1 glide=$2 app=$3 out=$4
shift 4
relay_file=
while [ $# -gt 0 ]; do
    case $1 in
        --relay-url-file) [ $# -ge 2 ] || usage; relay_file=$2; shift 2 ;;
        *) usage ;;
    esac
done
case $arch in
    x86_64 | aarch64) ;;
    *) echo "package-linux.sh: ARCH must be x86_64 or aarch64" >&2; exit 2 ;;
esac

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd -P)
unit=$root/linux/glide-host.service
for f in "$glide" "$app" "$unit"; do
    [ -f "$f" ] || { echo "package-linux.sh: $f is missing" >&2; exit 1; }
done
if [ -n "$relay_file" ] && ! [ -s "$relay_file" ]; then
    echo "package-linux.sh: $relay_file is missing or empty" >&2
    exit 1
fi
version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version *= *"\(.*\)"/\1/p' "$root/Cargo.toml" | head -n 1)
[ -n "$version" ] || { echo "package-linux.sh: no version in Cargo.toml" >&2; exit 1; }

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
dir=$stage/glide
mkdir -p "$dir/share/applications" "$dir/share/icons/hicolor/scalable/apps" \
    "$dir/share/icons/hicolor/symbolic/apps" "$dir/share/metainfo"
cp "$glide" "$dir/glide"
cp "$app" "$dir/glide-linux"
cp "$root/linux/install.sh" "$dir/install.sh"
chmod 755 "$dir/glide" "$dir/glide-linux" "$dir/install.sh"
cp "$unit" "$dir/glide-host.service"
cp "$root/linux/io.github.medpar.Glide.desktop" "$dir/share/applications/"
cp "$root/linux/icons/io.github.medpar.Glide.svg" "$dir/share/icons/hicolor/scalable/apps/"
cp "$root/linux/icons/io.github.medpar.Glide-symbolic.svg" "$dir/share/icons/hicolor/symbolic/apps/"
cp "$root/linux/io.github.medpar.Glide.metainfo.xml" "$dir/share/metainfo/"
printf '%s\n' "$version" > "$dir/version"
if [ -n "$relay_file" ]; then
    tr -d ' \t\r\n' < "$relay_file" > "$dir/relay-url"
    printf '\n' >> "$dir/relay-url"
fi
find "$dir" -type d -exec chmod 755 {} +
find "$dir" -type f ! -perm -u+x -exec chmod 644 {} +

mkdir -p "$out"
tarball=$(CDPATH= cd -- "$out" && pwd -P)/glide-linux-$arch.tar.gz
# Owned by root in the archive, without macOS metadata when packed on a Mac.
if tar --version 2> /dev/null | grep -q GNU; then
    tar -C "$stage" --owner=0 --group=0 --numeric-owner -czf "$tarball" glide
else
    COPYFILE_DISABLE=1 tar -C "$stage" --uid 0 --gid 0 -czf "$tarball" glide
fi
if command -v sha256sum > /dev/null 2>&1; then
    sum=$(sha256sum "$tarball" | cut -d' ' -f1)
else
    sum=$(shasum -a 256 "$tarball" | cut -d' ' -f1)
fi
echo "$tarball"
echo "version $version, sha256 $sum"
