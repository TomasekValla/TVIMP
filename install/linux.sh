#!/bin/sh
# Installs TVIMP on Linux for the current user, no root needed:
#   curl -fsSL https://raw.githubusercontent.com/TomasekValla/TVIMP/main/install/linux.sh | sh
# Run it again to update (TVIMP also updates itself from Settings > About). The download is checked against the
# release's minisign signature when minisign is installed; TVIMP's own updater always checks it.
#
#   sh linux.sh ./TVIMP       installs this file instead of a download (your own build)
#   sh linux.sh --uninstall   removes TVIMP (settings and playlists stay)
set -eu

repo="TomasekValla/TVIMP"
key="RWT4CFhKLjKvCm0D9JuFGhocziSmUN+Gwpf2vnhPW/LVt2Ky/6yZp06Y"
asset="TVIMP-linux-x64"
data="${XDG_DATA_HOME:-$HOME/.local/share}"
dir="$HOME/.local/lib/tvimp"
bin="$HOME/.local/bin"

say() { printf '%s\n' "$*"; }
fail() { printf 'TVIMP: %s\n' "$*" >&2; exit 1; }

[ "$(uname -s)" = Linux ] || fail "this script is for Linux"

if [ "${1:-}" = "--uninstall" ]; then
    rm -f "$dir/TVIMP" "$dir/TVIMP.old" "$dir/TVIMP.new" "$data/applications/tvimp.desktop" "$data/kio/servicemenus/tvimp.desktop"
    [ "$(readlink "$bin/tvimp" 2>/dev/null)" = "$dir/TVIMP" ] && rm -f "$bin/tvimp"
    for s in 64 128 256; do rm -f "$data/icons/hicolor/${s}x${s}/apps/tvimp.png"; done
    rmdir "$dir" 2>/dev/null || true
    say "TVIMP is removed. Settings and playlists stay in ${XDG_CONFIG_HOME:-$HOME/.config}/tvimp."
    exit 0
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

if [ -n "${1:-}" ]; then
    [ -f "$1" ] || fail "there is no file $1"
    cp "$1" "$tmp/$asset"
else
    [ "$(uname -m)" = x86_64 ] || fail "the releases are for x86_64; build it yourself: cargo build --release"
    command -v curl >/dev/null || fail "curl is needed"
    url="https://github.com/$repo/releases/latest/download/$asset"
    say "Downloading TVIMP..."
    curl -fsSL -o "$tmp/$asset" "$url" || fail "the newest release has no Linux build (or GitHub did not answer)"
    curl -fsSL -o "$tmp/$asset.minisig" "$url.minisig" || fail "the release has no signature"
    if command -v minisign >/dev/null; then
        minisign -V -q -P "$key" -m "$tmp/$asset" -x "$tmp/$asset.minisig" || fail "the signature does not match, nothing was installed"
        grep -q "file:$asset[[:space:]]" "$tmp/$asset.minisig" || fail "the signature is for a different file, nothing was installed"
        say "Signature OK."
    else
        say "Note: minisign is not installed, so the signature was not checked."
    fi
fi

mkdir -p "$dir" "$bin"
chmod 755 "$tmp/$asset"
# a new file, then a rename: a running TVIMP keeps its old one
cp "$tmp/$asset" "$dir/TVIMP.new"
mv -f "$dir/TVIMP.new" "$dir/TVIMP"
ln -sf "$dir/TVIMP" "$bin/tvimp"
"$dir/TVIMP" --install-desktop || say "Note: the app menu entry could not be written."

say "TVIMP is installed: it is in the app menu, and as 'tvimp' in a terminal${PATH:+$(case ":$PATH:" in *":$bin:"*) ;; *) printf ' once %s is in PATH' "$bin" ;; esac)}."
command -v ffmpeg >/dev/null || say "Install ffmpeg for more detail (tags, covers, more formats)."
