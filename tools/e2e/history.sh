#!/usr/bin/env bash
# The mouse's back and forward buttons, and Alt+Left and Alt+Right, go through the folder history, in an isolated
# headless sway.
# Usage: tools/e2e/history.sh [out-dir]   (screenshots of each step stay in out-dir)
set -euo pipefail
cd "$(dirname "$0")/../.."
[ -n "${E2E_SHELL:-}" ] || { nix develop -c cargo build -q --bins --examples; E2E_SHELL=1 exec nix develop .#e2e -c "$0" "$@"; }
root=$(pwd)
# Not in the e2e shell, which only the flake can change.
wtype=$(nix build --no-link --print-out-paths nixpkgs#wtype)/bin/wtype
out=${1:-$(mktemp -d)}
mkdir -p "$out"
out=$(realpath "$out")
mkdir -p "$out/home" "$out/tree/a/b"
echo c > "$out/tree/a/b/c.txt"
(cd "$out/tree" && rm -f ../t.7z && 7zz a -bso0 ../t.7z a)
run=$(mktemp -d "${XDG_RUNTIME_DIR:-/tmp}/8zip-e2e.XXXX")
cleanup() {
    kill $(jobs -p) $(cat "$run/buspid" 2>/dev/null) 2>/dev/null || true
    sleep 0.5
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
export XDG_RUNTIME_DIR=$run HOME=$out/home GSETTINGS_BACKEND=memory GTK_A11Y=none GDK_BACKEND=wayland
export XDG_CONFIG_HOME=$HOME/.config XDG_CACHE_HOME=$HOME/.cache XDG_DATA_HOME=$HOME/.local/share XDG_STATE_HOME=$HOME/.local/state
unset WAYLAND_DISPLAY SWAYSOCK DISPLAY DBUS_SESSION_BUS_ADDRESS
dbus-daemon --session --fork --print-address=3 --print-pid=4 3>"$run/bus" 4>"$run/buspid"
export DBUS_SESSION_BUS_ADDRESS; DBUS_SESSION_BUS_ADDRESS=$(cat "$run/bus")
WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 sway -c "$run/sway.conf" >"$out/sway.log" 2>&1 &
for _ in $(seq 50); do [ -s "$run/ready" ] && break; sleep 0.1; done
read -r WAYLAND_DISPLAY SWAYSOCK < "$run/ready"; export WAYLAND_DISPLAY SWAYSOCK
target/debug/eightzip "$out/t.7z" >"$out/app.log" 2>&1 &
sleep 3
# One pointer for the whole test.
exec 5> >("$root/target/debug/examples/vpointer" 1600 900 >"$out/pointer.log" 2>&1)
pointer() { printf '%s\n' "$@" "sleep 100" >&5; sleep 1; }
# The header shows the folder: its pixels tell the folders apart.
shot() { grim "$out/$1.png"; grim -g "0,0 1600x47" -t ppm "$out/$1.ppm"; }
open_first_row() { pointer "move 40 91" press release "sleep 100" press release; }
# Text can be drawn a few pixels differently; another folder changes hundreds.
alike() { [ "$(cmp -l "$out/$1.ppm" "$out/$2.ppm" | wc -l)" -lt 30 ]; }
same() { if alike "$1" "$2"; then echo "ok   $1 = $2"; else echo "FAIL $1 != $2"; fail=1; fi; }
differ() { if alike "$1" "$2"; then echo "FAIL $1 = $2"; fail=1; else echo "ok   $1 != $2"; fi; }
fail=0
shot root
open_first_row; shot a
open_first_row; shot ab
differ root a; differ a ab
pointer "press 8" "release 8"; shot back1; same back1 a
pointer "press 8" "release 8"; shot back2; same back2 root
pointer "press 8" "release 8"; shot back3; same back3 root
pointer "press 9" "release 9"; shot fwd1; same fwd1 a
pointer "press 9" "release 9"; shot fwd2; same fwd2 ab
pointer "press 9" "release 9"; shot fwd3; same fwd3 ab
# Going somewhere new drops the folders ahead.
pointer "press 8" "release 8" "press 8" "release 8"; open_first_row; shot new; same new a
pointer "press 9" "release 9"; shot fwd4; same fwd4 a
pointer "press 8" "release 8"; shot back4; same back4 root
# Alt+Left and Alt+Right do the same.
# Without the pauses, the app can miss Alt.
keys() { "$wtype" -M alt -s 300 -k "$1" -s 300 -m alt; sleep 1; }
keys Right; shot alt1; same alt1 a
keys Left; shot alt2; same alt2 root
keys Right; shot alt3; same alt3 a
[ $fail = 0 ] && echo PASS
exit $fail
