#!/usr/bin/env bash
# Shallow-clone the reference sources into refs/ (gitignored, read-only study material).
# Usage: tools/fetch-refs.sh [name...]   (default: all; existing clones are kept)
set -u
cd "$(dirname "$0")/.." && mkdir -p refs
repos="
7zip         https://github.com/ip7z/7zip
p7zip        https://github.com/p7zip-project/p7zip
libarchive   https://github.com/libarchive/libarchive
ark          https://invent.kde.org/utilities/ark.git
file-roller  https://gitlab.gnome.org/GNOME/file-roller.git
xarchiver    https://github.com/ib/xarchiver
nautilus     https://gitlab.gnome.org/GNOME/nautilus.git
dolphin      https://invent.kde.org/system/dolphin.git
kio          https://invent.kde.org/frameworks/kio.git
nemo         https://github.com/linuxmint/nemo
thunar       https://gitlab.xfce.org/xfce/thunar.git
gtk          https://gitlab.gnome.org/GNOME/gtk.git
"
fail=0
while read -r name url; do
    [ -n "$name" ] || continue
    if [ $# -gt 0 ] && [[ " $* " != *" $name "* ]]; then continue; fi
    if [ -d "refs/$name/.git" ]; then echo "keep   $name"; continue; fi
    if GIT_TERMINAL_PROMPT=0 git clone -q --depth 1 "$url" "refs/$name" 2>/tmp/fetch-refs.$$; then
        echo "clone  $name"
    else
        echo "FAILED $name: $(tail -1 /tmp/fetch-refs.$$)"; fail=1
    fi
done <<< "$repos"
rm -f /tmp/fetch-refs.$$
# atool's git mirror is not reachable from here: use the release nixpkgs builds from.
if [ ! -d refs/atool ] && { [ $# -eq 0 ] || [[ " $* " == *" atool "* ]]; }; then
    src=$(nix build --no-link --print-out-paths nixpkgs#atool.src) && mkdir refs/atool &&
        tar -xf "$src" --strip-components=1 -C refs/atool && echo "fetch  atool" || fail=1
fi
exit $fail
