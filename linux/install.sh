#!/bin/sh
# Installs Glide for this user, from the folder this script is in (the
# tarball's glide/ folder):
#
#   ~/.local/lib/glide/            everything in that folder (glide, glide-linux, …)
#   ~/.local/bin/glide             the host's command line, for headless servers
#   ~/.local/share/applications/   Glide in the applications menu, with its icons
#   ~/.config/systemd/user/        glide-host.service, the sharing service
#
#   ./install.sh               install or update
#   ./install.sh --update      the same, silently (glide --self-update runs this)
#   ./install.sh --uninstall   remove Glide; your settings in ~/.config/glide stay
#
# A running sharing service is restarted on the new version. A relay-url
# that is already installed is kept on --update.

set -eu

APP_ID=io.github.medpar.Glide
UNIT=glide-host.service

usage() {
    sed -n '2,15s/^# \{0,1\}//p' "$0"
}

mode=install
case "${1:-}" in
    "") ;;
    --update) mode=update ;;
    --uninstall) mode=uninstall ;;
    -h | --help) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
esac

say() {
    if [ "$mode" != update ]; then
        printf '%s\n' "$*"
    fi
}

[ -n "${HOME:-}" ] || { echo "install.sh: HOME isn't set" >&2; exit 1; }
src=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
lib=$HOME/.local/lib/glide
bin=$HOME/.local/bin
data=${XDG_DATA_HOME:-$HOME/.local/share}
config=${XDG_CONFIG_HOME:-$HOME/.config}
units=$config/systemd/user
apps=$data/applications
icons=$data/icons/hicolor

# systemctl --user, when this session has a user manager.
user_systemd() {
    command -v systemctl > /dev/null 2>&1 && systemctl --user show-environment > /dev/null 2>&1
}

refresh_menus() {
    if command -v update-desktop-database > /dev/null 2>&1; then
        update-desktop-database -q "$apps" 2> /dev/null || true
    fi
    if command -v gtk-update-icon-cache > /dev/null 2>&1 && [ -f "$icons/index.theme" ]; then
        gtk-update-icon-cache -q -t -f "$icons" 2> /dev/null || true
    fi
}

if [ "$mode" = uninstall ]; then
    if user_systemd; then
        systemctl --user disable --now "$UNIT" > /dev/null 2>&1 || true
    fi
    rm -f "$units/$UNIT"
    if user_systemd; then
        systemctl --user daemon-reload > /dev/null 2>&1 || true
    fi
    rm -f "$apps/$APP_ID.desktop" \
        "$icons/scalable/apps/$APP_ID.svg" \
        "$icons/symbolic/apps/$APP_ID-symbolic.svg" \
        "$data/metainfo/$APP_ID.metainfo.xml"
    # Only our own link: a different glide on the PATH stays.
    if [ -L "$bin/glide" ] && [ "$(readlink "$bin/glide")" = "$lib/glide" ]; then
        rm -f "$bin/glide"
    fi
    rm -rf "$lib"
    refresh_menus
    say "Glide is uninstalled. Your settings and saved PCs are still in $config/glide."
    exit 0
fi

for f in glide glide-linux; do
    [ -f "$src/$f" ] || { echo "install.sh: $src/$f is missing" >&2; exit 1; }
done

was_running=no
if user_systemd && systemctl --user --quiet is-active "$UNIT" 2> /dev/null; then
    was_running=yes
fi

# Replaces $2 with $1 without touching a running copy: the new file goes in
# next to it and is renamed over it.
put() {
    cp -f "$1" "$2.new.$$"
    chmod "$3" "$2.new.$$"
    mv -f "$2.new.$$" "$2"
}

mkdir -p "$lib"
if [ "$src" != "$(cd "$lib" && pwd -P)" ]; then
    for path in "$src"/* "$src"/.[!.]*; do
        [ -e "$path" ] || continue
        name=$(basename "$path")
        if [ -d "$path" ]; then
            rm -rf "$lib/$name.new.$$"
            cp -R "$path" "$lib/$name.new.$$"
            rm -rf "$lib/$name"
            mv "$lib/$name.new.$$" "$lib/$name"
        elif [ "$name" = relay-url ] && [ "$mode" = update ] && [ -s "$lib/relay-url" ]; then
            : # keep the relay this computer was set up with
        elif [ -x "$path" ]; then
            put "$path" "$lib/$name" 755
        else
            put "$path" "$lib/$name" 644
        fi
    done
fi

mkdir -p "$bin"
ln -sfn "$lib/glide" "$bin/glide"

# The applications menu, with absolute paths (~/.local/bin is often not on the PATH).
mkdir -p "$apps" "$icons/scalable/apps" "$icons/symbolic/apps" "$data/metainfo"
share=$lib/share
if [ -f "$share/applications/$APP_ID.desktop" ]; then
    sed -e "s|^Exec=.*|Exec=\"$lib/glide-linux\"|" \
        -e "s|^TryExec=.*|TryExec=$lib/glide-linux|" \
        "$share/applications/$APP_ID.desktop" > "$apps/$APP_ID.desktop.new.$$"
    chmod 644 "$apps/$APP_ID.desktop.new.$$"
    mv -f "$apps/$APP_ID.desktop.new.$$" "$apps/$APP_ID.desktop"
fi
for icon in "scalable/apps/$APP_ID.svg" "symbolic/apps/$APP_ID-symbolic.svg"; do
    if [ -f "$share/icons/hicolor/$icon" ]; then
        put "$share/icons/hicolor/$icon" "$icons/$icon" 644
    fi
done
if [ -f "$share/metainfo/$APP_ID.metainfo.xml" ]; then
    put "$share/metainfo/$APP_ID.metainfo.xml" "$data/metainfo/$APP_ID.metainfo.xml" 644
fi
refresh_menus

# The sharing service. It runs only when sharing is turned on in Glide.
if [ -f "$lib/$UNIT" ]; then
    mkdir -p "$units"
    put "$lib/$UNIT" "$units/$UNIT" 644
fi
if user_systemd; then
    systemctl --user daemon-reload > /dev/null 2>&1 || true
    if [ "$was_running" = yes ]; then
        # Last, and without waiting: the service may be what runs this script.
        systemctl --user --no-block restart "$UNIT" > /dev/null 2>&1 || true
    fi
fi

version=$(cat "$lib/version" 2> /dev/null || echo "")
say "Glide${version:+ $version} is installed. Open it from the applications menu."
case ":$PATH:" in
    *":$bin:"*) ;;
    *) say "The command line is $bin/glide (that folder isn't on your PATH)." ;;
esac
