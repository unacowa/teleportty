#!/bin/sh
# teleportty: first install on Linux x86_64. No root, no package manager.
#
#   sh install.sh               install (or reinstall) the latest release
#   sh install.sh --uninstall   remove what this script installed
#
# What it does (the same steps are written out in README.md):
#   1. checks the machine: x86_64, the WebKitGTK 4.1 runtime, zmx; says what is missing
#   2. downloads the executable to  $PREFIX/bin/teleportty        (PREFIX: default ~/.local)
#   3. writes the menu entry        $XDG_DATA_HOME/applications/teleportty.desktop
#      and its icon                 $XDG_DATA_HOME/icons/hicolor/512x512/apps/teleportty.png
#                                                                 (XDG_DATA_HOME: default ~/.local/share)
# --uninstall removes exactly these three files. Settings (~/.config/teleportty)
# and state (~/.local/state/teleportty) are never touched.
#
# Trust: this first download is protected by HTTPS only (you trust GitHub and
# this repository). Later updates are done by teleportty itself, and it only
# accepts a file signed with the release key whose public half is built into
# the program.
#
# For testing, files on this machine can be used instead of the downloads:
#   TELEPORTTY_BINARY=/path/to/teleportty-x86_64-linux  TELEPORTTY_ICON=/path/to/icon.png

set -eu

# The one place that names where releases come from.
REPO="unacowa/teleportty"
BINARY_URL="https://github.com/$REPO/releases/latest/download/teleportty-x86_64-linux"
ICON_URL="https://raw.githubusercontent.com/$REPO/main/src-tauri/icons/icon.png"
ZMX_URL="https://zmx.sh"

PREFIX="${PREFIX:-$HOME/.local}"
DATA="${XDG_DATA_HOME:-$HOME/.local/share}"
BIN_DIR="$PREFIX/bin"
BIN="$BIN_DIR/teleportty"
DESKTOP="$DATA/applications/teleportty.desktop"
ICON="$DATA/icons/hicolor/512x512/apps/teleportty.png"

say() { printf '%s\n' "$*"; }
die() { printf 'install.sh: %s\n' "$*" >&2; exit 1; }

if [ "${1:-}" = "--uninstall" ]; then
    for f in "$BIN" "$DESKTOP" "$ICON"; do
        if [ -e "$f" ] || [ -L "$f" ]; then
            rm -f -- "$f"
            say "removed $f"
        fi
    done
    say "Settings and state were left alone (~/.config/teleportty, ~/.local/state/teleportty)."
    say "The zmx sessions keep running; end them with: zmx kill NAME"
    exit 0
fi
[ $# -eq 0 ] || die "usage: install.sh [--uninstall]"

# ---- 1. the machine

[ "$(uname -s)" = "Linux" ] || die "only Linux is supported (this is $(uname -s))"
[ "$(uname -m)" = "x86_64" ] || die "only x86_64 is published (this is $(uname -m)); build from source instead"

missing=""

has_webkit() {
    if command -v ldconfig >/dev/null 2>&1 && ldconfig -p 2>/dev/null | grep -q 'libwebkit2gtk-4\.1\.so\.0'; then
        return 0
    fi
    for d in /usr/lib /usr/lib64 /usr/lib/x86_64-linux-gnu /usr/local/lib; do
        [ -e "$d/libwebkit2gtk-4.1.so.0" ] && return 0
    done
    return 1
}

if ! has_webkit; then
    missing="$missing webkit"
    say "MISSING (required): the WebKitGTK 4.1 runtime (libwebkit2gtk-4.1.so.0)"
    say "    Arch:           sudo pacman -S webkit2gtk-4.1"
    say "    Debian/Ubuntu:  sudo apt install libwebkit2gtk-4.1-0"
    say "    Fedora:         sudo dnf install webkit2gtk4.1"
fi
if ! command -v zmx >/dev/null 2>&1; then
    missing="$missing zmx"
    say "MISSING (required): zmx (every terminal in teleportty is a zmx session)"
    say "    $ZMX_URL"
    say "    It must be on the PATH of the session teleportty is started from."
fi
if ! command -v ssh >/dev/null 2>&1; then
    say "not found (optional): ssh, needed only for sessions on other machines"
fi
if ! command -v notify-send >/dev/null 2>&1; then
    say "not found (optional): notify-send (libnotify), needed only for desktop notifications"
fi

# ---- 2. the executable

# fetch URL FILE
fetch() {
    if command -v curl >/dev/null 2>&1; then
        curl --proto '=https' --tlsv1.2 -fL --progress-bar -o "$2" "$1"
    elif command -v wget >/dev/null 2>&1; then
        wget --https-only -O "$2" "$1"
    else
        die "curl or wget is needed to download"
    fi
}

mkdir -p "$BIN_DIR"
# next to the destination, then renamed: a download that stops half way
# leaves the installed file as it was
tmp="$BIN_DIR/.teleportty.download.$$"
trap 'rm -f -- "$tmp"' EXIT
if [ -n "${TELEPORTTY_BINARY:-}" ]; then
    cp -- "$TELEPORTTY_BINARY" "$tmp"
else
    say "downloading $BINARY_URL"
    fetch "$BINARY_URL" "$tmp"
fi
# an ELF file, not an error page
[ "$(head -c 4 "$tmp" | od -An -c | tr -d ' \n')" = "177ELF" ] || die "what was downloaded is not an executable"
chmod 755 "$tmp"
mv -f -- "$tmp" "$BIN"
trap - EXIT
say "installed $BIN"

# ---- 3. the menu entry

mkdir -p "$(dirname "$DESKTOP")" "$(dirname "$ICON")"
if [ -n "${TELEPORTTY_ICON:-}" ]; then
    cp -- "$TELEPORTTY_ICON" "$ICON"
    say "installed $ICON"
elif fetch "$ICON_URL" "$ICON.tmp" 2>/dev/null; then
    mv -f -- "$ICON.tmp" "$ICON"
    say "installed $ICON"
else
    rm -f -- "$ICON.tmp"
    say "could not download the icon (the menu entry will have none)"
fi
cat > "$DESKTOP" <<EOF
[Desktop Entry]
Type=Application
Name=teleportty
Comment=Terminal workspace on zmx sessions
Exec=$BIN
Icon=teleportty
Terminal=false
Categories=System;TerminalEmulator;
EOF
say "installed $DESKTOP"

# ---- done

case ":$PATH:" in
    *":$BIN_DIR:"*) ;;
    *) say "NOTE: $BIN_DIR is not on your PATH. Add it, or start teleportty as $BIN" ;;
esac

if [ -n "$missing" ]; then
    say "teleportty is installed but will not work until the MISSING items above are installed."
elif version=$("$BIN" --version 2>&1); then
    say "ready: $version"
else
    say "installed, but the executable does not start on this machine:"
    say "    $version"
fi
say "Updates: teleportty checks for a newer release itself and replaces $BIN when you ask it to."
