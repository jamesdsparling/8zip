#!/usr/bin/env bash
# Copy with Ctrl+C in 8zip, paste with Ctrl+V into a real file manager, in an isolated headless sway.
# Usage (inside `nix develop .#e2e`): tools/e2e/copy.sh <nautilus|dolphin|thunar|nemo> <out-dir> <archive>
# Env: EXPECT directory the destination must become identical to
#      CLICK "x y" the row to select (default "40 91")
#      WAIT  seconds to wait for files after the paste (default 30)
#      DARK=1 dark style, for screenshots
# Checks that Ctrl+C in the location entry copies no files, that nothing is extracted before the paste, that the files
# arrive, and that the mount drops them once the clipboard holds something else.
set -euo pipefail
command -v wtype >/dev/null || exec nix shell nixpkgs#wtype -c "$0" "$@"
: "${EXPECT:?directory with the expected result}"
EXPECT=$(realpath "$EXPECT")
fm=$1 out=$2 archive=$(realpath "$3")
root=$(cd "$(dirname "$0")/../.." && pwd)
out=$(mkdir -p "$out" && cd "$out" && pwd)
run=$(mktemp -d "${XDG_RUNTIME_DIR:-/tmp}/8zip-e2e.XXXX")
mkdir -p "$out/home" "$out/dest"
cleanup() {
    kill $(jobs -p) $(cat "$run/buspid" 2>/dev/null) 2>/dev/null || true
    sleep 0.5
    # Helpers (gvfs, document portal, our own mount) may have mounted FUSE filesystems in here: never delete through them.
    awk -v r="$run/" 'index($2, r) == 1 { print $2 }' /proc/mounts | while read -r m; do fusermount3 -uz "$m" || true; done
    if grep -q " $run/" /proc/mounts; then echo "still mounted, leaving $run" >&2; else rm -rf --one-file-system "$run"; fi
}
trap cleanup EXIT
cat > "$run/sway.conf" <<CONF
output HEADLESS-1 resolution 1600x900 position 0 0
default_border none
xwayland disable
exec sh -c 'echo "\$WAYLAND_DISPLAY \$SWAYSOCK" > $run/ready'
CONF
export XDG_RUNTIME_DIR=$run HOME=$out/home GSETTINGS_BACKEND=memory GTK_A11Y=none GDK_BACKEND=wayland QT_QPA_PLATFORM=wayland
export XDG_CONFIG_HOME=$HOME/.config XDG_CACHE_HOME=$HOME/.cache XDG_DATA_HOME=$HOME/.local/share XDG_STATE_HOME=$HOME/.local/state
[ -z "${DARK:-}" ] || export ADW_DEBUG_COLOR_SCHEME=prefer-dark
unset WAYLAND_DISPLAY SWAYSOCK DISPLAY DBUS_SESSION_BUS_ADDRESS
dbus-daemon --session --fork --print-address=3 --print-pid=4 3>"$run/bus" 4>"$run/buspid"
export DBUS_SESSION_BUS_ADDRESS; DBUS_SESSION_BUS_ADDRESS=$(cat "$run/bus")
WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 sway -c "$run/sway.conf" >"$out/sway.log" 2>&1 &
for _ in $(seq 50); do [ -s "$run/ready" ] && break; sleep 0.1; done
read -r WAYLAND_DISPLAY SWAYSOCK < "$run/ready"; export WAYLAND_DISPLAY SWAYSOCK
windows() { swaymsg -t get_tree | jq '[.. | objects | select(.pid? and .app_id?)] | length'; }
wait_windows() { for _ in $(seq 150); do [ "$(windows)" -ge "$1" ] && return; sleep 0.1; done; echo "window $1 never appeared"; return 1; }
click() { printf 'move %s %s\nsleep 200\npress\nsleep 100\nrelease\nsleep 300\n' "$1" "$2" | "$root/target/debug/examples/vpointer" 1600 900 >/dev/null; }
key() { wtype -M ctrl -k "$1" -m ctrl; sleep 0.5; }
fail() { echo "FAIL: $*"; exit 1; }
# A keyboard for the whole run: without one, the seat loses its keyboard after each `wtype`, and clients can miss the next.
wtype -k Escape -s 600000 &
"$root/target/debug/8z" "$archive" >"$out/source.log" 2>&1 &
wait_windows 1
case $fm in
nautilus) nautilus --new-window "$out/dest" ;;
thunar) thunar "$out/dest" ;;
nemo) nemo --no-desktop "$out/dest" ;;
dolphin) dolphin --new-window "$out/dest" ;;
esac >"$out/target.log" 2>&1 &
wait_windows 2
sleep 3
read -r cx cy <<< "${CLICK:-40 91}"
click "$cx" "$cy"
# Ctrl+C in the location entry copies its text, not the files.
key l
key c
sleep 0.5
[ -z "$(ls -A "$run/8zip")" ] || fail "Ctrl+C in the location entry copied files"
wtype -k Escape
click "$cx" "$cy"
key c
grim "$out/copied.png" || true
cache=$HOME/.cache/8zip/drag
sleep 1
[ -z "$(ls -A "$cache" 2>/dev/null)" ] || fail "extracted before the paste: $(ls -A "$cache")"
[ -n "$(ls -A "$run/8zip")" ] || fail "nothing published on the mount"
click 1400 750
key v
deadline=$((SECONDS + ${WAIT:-30}))
while [ $SECONDS -lt $deadline ]; do diff -r "$EXPECT" "$out/dest" >/dev/null 2>&1 && break; sleep 0.2; done
sleep 1
grim "$out/pasted.png" || true
echo "== $fm: dest contains:"; (cd "$out/dest" && find . -mindepth 1 | sort)
echo "-- source log"; grep -v WARNING "$out/source.log" | tail -20
diff -r "$EXPECT" "$out/dest" || fail "contents differ"
# The file manager's own copy replaces ours: the mount must drop it once unused (10 s idle, then eviction).
click 1400 750
wtype -M ctrl -k a -k c -m ctrl
deadline=$((SECONDS + 30))
while [ $SECONDS -lt $deadline ] && [ -n "$(ls -A "$run/8zip")" ]; do sleep 0.5; done
[ -z "$(ls -A "$run/8zip")" ] || fail "still published after the clipboard changed: $(ls -A "$run/8zip")"
[ -z "$(ls -A "$cache" 2>/dev/null)" ] || fail "cache left: $(ls -A "$cache")"
echo PASS
