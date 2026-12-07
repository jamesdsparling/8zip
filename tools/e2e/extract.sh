#!/usr/bin/env bash
# `8z -x` and `8z -X` extract archives with one and several top-level items next to themselves, in an isolated headless
# sway, without replacing anything.
# Usage: tools/e2e/extract.sh [out-dir]   (the results, a screenshot of the progress and logs stay in out-dir)
set -euo pipefail
cd "$(dirname "$0")/../.."
[ -n "${E2E_SHELL:-}" ] || { nix develop -c cargo build -q --bins; E2E_SHELL=1 exec nix develop .#e2e -c "$0" "$@"; }
out=${1:-$(mktemp -d)}
mkdir -p "$out"
out=$(realpath "$out")
mkdir -p "$out/home" "$out/one/top/d" "$out/several/d"
echo a > "$out/one/top/d/a.txt"
(cd "$out/several" && echo a > a.txt && echo b > b.txt && echo c > d/c.txt && head -c 40000000 /dev/urandom | base64 > big.bin)
(cd "$out/one" && rm -f ../one.7z && 7zz a -bso0 ../one.7z top)
(cd "$out/several" && rm -f ../several.7z && 7zz a -bso0 -m0=PPMd ../several.7z .)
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
fail=0
# Extracts archive $3 with flag $2 into a new folder $1 holding files $4..., and lists what is there afterwards in
# $out/$1.list.
extract() {
    local name=$1 dir=$out/$1 flag=$2 archive=$3; shift 3
    rm -rf "${dir:?}"; mkdir -p "$dir"
    for f in "$@"; do echo mine > "$dir/$f"; done
    cp "$out/$archive" "$dir/"
    timeout 60 target/debug/8z "$flag" "$dir/$archive" >>"$out/app.log" 2>&1 &
    local pid=$!
    # A screenshot of the progress once it has estimated the time left. PPMd extracts slowly enough.
    for _ in $(seq 50); do swaymsg -t get_tree | grep -q dev.eightzip.EightZip && break; sleep 0.1; done
    sleep 2.5
    grim "$out/$name-progress.png" 2>/dev/null || true
    # The window closes, and with it the application, once the files are in place.
    wait "$pid" || { echo "FAIL $name: 8z exited with $?"; fail=1; }
    (cd "$dir" && find . -mindepth 1 ! -name "$archive" | LC_ALL=C sort | tr '\n' ' ') > "$out/$name.list"
}
check() { # name, expected listing
    local got; got=$(cat "$out/$1.list")
    if [ "$2" = "$got" ]; then echo "ok   $1"; else printf 'FAIL %s\n  want %s\n  got  %s\n' "$1" "$2" "$got"; fail=1; fi
}
mine() { # name, file that must be unchanged
    if [ "$(cat "$out/$1/$2")" = mine ]; then echo "ok   $1: $2 kept"; else echo "FAIL $1: $2 changed"; fail=1; fi
}
extract x-one -x one.7z
check x-one "./top ./top/d ./top/d/a.txt "
extract x-several -x several.7z
check x-several "./several ./several/a.txt ./several/b.txt ./several/big.bin ./several/d ./several/d/c.txt "
extract X-one -X one.7z
check X-one "./top ./top/d ./top/d/a.txt "
extract X-several -X several.7z
check X-several "./a.txt ./b.txt ./big.bin ./d ./d/c.txt "
extract X-taken -X several.7z a.txt d
check X-taken "./a (2).txt ./a.txt ./b.txt ./big.bin ./d ./d (2) ./d (2)/c.txt "
mine X-taken a.txt; mine X-taken d
extract X-one-taken -X one.7z top
check X-one-taken "./top ./top (2) ./top (2)/d ./top (2)/d/a.txt "
mine X-one-taken top
cmp -s "$out/several/big.bin" "$out/X-several/big.bin" && echo "ok   X-several: contents" || { echo "FAIL X-several: contents"; fail=1; }
exit $fail
