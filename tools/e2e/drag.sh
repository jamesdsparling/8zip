#!/usr/bin/env bash
# Drag from a source app into a real file manager, in an isolated headless sway.
# Usage (inside `nix develop .#e2e`): tools/e2e/drag.sh <nautilus|thunar|nemo|dolphin> <out-dir> <source command...>
# Env: SETTLE seconds before the drag (default 3)
#      WAIT  seconds to wait for files after the drop (default 10)
#      SANDBOX=1 runs the file manager like a Flatpak: it cannot see our mount and gets files through the document portal
#      AFTER_DROP command to run just after the drop
#      SELECT "x1 y1 x2 y2" first drag a selection rectangle between these points
#      DRAG_FROM "x y" drag start (default "400 450"), DRAG_TO "x y" (default "1400 750"), EXPECT directory the destination must become identical to
set -euo pipefail
: "${EXPECT:?directory with the expected result}"
EXPECT=$(realpath "$EXPECT")
fm=$1 out=$2; shift 2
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
unset WAYLAND_DISPLAY SWAYSOCK DISPLAY DBUS_SESSION_BUS_ADDRESS
dbus-daemon --session --fork --print-address=3 --print-pid=4 3>"$run/bus" 4>"$run/buspid"
export DBUS_SESSION_BUS_ADDRESS; DBUS_SESSION_BUS_ADDRESS=$(cat "$run/bus")
WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 sway -c "$run/sway.conf" >"$out/sway.log" 2>&1 &
for _ in $(seq 50); do [ -s "$run/ready" ] && break; sleep 0.1; done
read -r WAYLAND_DISPLAY SWAYSOCK < "$run/ready"; export WAYLAND_DISPLAY SWAYSOCK
windows() { swaymsg -t get_tree | jq '[.. | objects | select(.pid? and .app_id?)] | length'; }
wait_windows() { for _ in $(seq 150); do [ "$(windows)" -ge "$1" ] && return; sleep 0.1; done; echo "window $1 never appeared"; return 1; }
"$@" >"$out/source.log" 2>&1 &
wait_windows 1
box=()
if [ -n "${SANDBOX:-}" ]; then
    app=org.example.Target
    gdbus call --session -d org.freedesktop.portal.Documents -o /org/freedesktop/portal/documents \
        -m org.freedesktop.portal.Documents.GetMountPoint >"$out/portal.log"
    mkdir -p "$run/.flatpak/1"
    printf '[Application]\nname=%s\n[Instance]\ninstance-id=1\n' $app > "$run/flatpak-info"
    box=(bwrap --die-with-parent --info-fd 11)
    for d in /*; do if [ -L "$d" ]; then box+=(--symlink "$(readlink "$d")" "$d"); else box+=(--dev-bind "$d" "$d"); fi; done
    box+=(--ro-bind "$run/flatpak-info" /.flatpak-info --bind "$run/doc/by-app/$app" "$run/doc" --tmpfs "$run/8zip")
fi
case $fm in
nautilus) "${box[@]}" nautilus --new-window "$out/dest" ;;
thunar) "${box[@]}" thunar "$out/dest" ;;
nemo) "${box[@]}" nemo --no-desktop "$out/dest" ;;
dolphin) "${box[@]}" dolphin --new-window "$out/dest" ;;
esac >"$out/target.log" 2>&1 11>"$run/${SANDBOX:+.flatpak/1/}bwrapinfo.json" &
wait_windows 2 || true
sleep "${SETTLE:-3}"
read -r fx fy <<< "${DRAG_FROM:-400 450}"; read -r tx ty <<< "${DRAG_TO:-1400 750}"
{
    if [ -n "${SELECT:-}" ]; then
        read -r ax ay bx by <<< "$SELECT"
        echo "move $ax $ay"; echo "sleep 300"; echo press
        for i in $(seq 1 10); do echo "move $((ax + (bx - ax) * i / 10)) $((ay + (by - ay) * i / 10))"; echo "sleep 40"; done
        echo release; echo "sleep 300"
    fi
    echo "move $fx $fy"; echo "sleep 300"; echo press; echo "sleep 200"
    for i in $(seq 1 20); do echo "move $((fx + (tx - fx) * i / 20)) $((fy + (ty - fy) * i / 20))"; echo "sleep 40"; done
    for i in 1 2 3 4 5; do echo "move $((tx + i)) $ty"; echo "sleep 200"; done
    echo release; echo "sleep $((${WAIT:-10} * 1000))"
} | "$root/target/debug/examples/vpointer" 1600 900 >"$out/pointer.log" 2>&1 &
pointer=$!
sleep 4; grim "$out/dropped.png" || true
eval "${AFTER_DROP:-}" || true
deadline=$((SECONDS + ${WAIT:-10}))
while [ $SECONDS -lt $deadline ]; do diff -r "$EXPECT" "$out/dest" >/dev/null 2>&1 && break; sleep 0.2; done
grim "$out/after.png" || true
kill $pointer 2>/dev/null || true
echo "== $fm: dest contains:"; (cd "$out/dest" && find . -mindepth 1 | sort)
echo "-- source log"; grep -v WARNING "$out/source.log" | tail -20
diff -r "$EXPECT" "$out/dest" && echo PASS
