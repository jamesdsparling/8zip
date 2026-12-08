#!/usr/bin/env bash
# Copy with Ctrl+C in 8zip, paste with Ctrl+V into a real file manager, in an isolated headless sway.
# Usage (inside `nix develop .#e2e`): tools/e2e/copy.sh <nautilus|dolphin|thunar|nemo> <out-dir> <archive>
# Env: EXPECT directory the destination must become identical to
#      CLICK "x y" the row to select (default "40 113")
#      WAIT  seconds to wait for files after the paste (default 30)
#      DARK=1 dark style, for screenshots
# Checks that Ctrl+C in the location entry copies no files, that nothing is extracted before the paste, that the files
# arrive, and that the mount drops them once the clipboard holds something else.
set -euo pipefail
: "${EXPECT:?directory with the expected result}"
EXPECT=$(realpath "$EXPECT")
fm=$1 out=$2 archive=$(realpath "$3")
out=$(mkdir -p "$out" && cd "$out" && pwd)
mkdir -p "$out/dest"
. "$(dirname "$0")/session.sh"
use_keyboard
pointer_start
click() { pointer "move $1 $2" "sleep 200" press "sleep 100" release "sleep 300"; }
fail() { echo "FAIL: $*"; exit 1; }
"$root/target/debug/8z" "$archive" >"$out/source.log" 2>&1 &
wait_windows 1
case $fm in
nautilus) nautilus --new-window "$out/dest" ;;
thunar) thunar "$out/dest" ;;
nemo) nemo --no-desktop "$out/dest" ;;
dolphin) dolphin --new-window "$out/dest" ;;
esac >"$out/target.log" 2>&1 &
wait_windows 2
wait_still
read -r cx cy <<< "${CLICK:-40 113}"
click "$cx" "$cy"
# Ctrl+C in the location entry copies its text, not the files.
key ctrl+l; sleep 0.5
key ctrl+c; sleep 1
[ -z "$(ls -A "$run/8zip")" ] || fail "Ctrl+C in the location entry copied files"
key Escape
click "$cx" "$cy"
key ctrl+c; sleep 0.5
grim "$out/copied.png" || true
cache=$HOME/.cache/8zip/drag
sleep 1
[ -z "$(ls -A "$cache" 2>/dev/null)" ] || fail "extracted before the paste: $(ls -A "$cache")"
[ -n "$(ls -A "$run/8zip")" ] || fail "nothing published on the mount"
click 1400 750
key ctrl+v
deadline=$((SECONDS + ${WAIT:-30}))
while [ $SECONDS -lt $deadline ]; do diff -r "$EXPECT" "$out/dest" >/dev/null 2>&1 && break; sleep 0.2; done
wait_still
grim "$out/pasted.png" || true
echo "== $fm: dest contains:"; (cd "$out/dest" && find . -mindepth 1 | sort)
echo "-- source log"; { grep -v WARNING "$out/source.log" || true; } | tail -20
diff -r "$EXPECT" "$out/dest" || fail "contents differ"
# The file manager's own copy replaces ours: the mount must drop it once unused (10 s idle, then eviction).
click 1400 750
key ctrl+a; key ctrl+c
deadline=$((SECONDS + 30))
while [ $SECONDS -lt $deadline ] && [ -n "$(ls -A "$run/8zip")" ]; do sleep 0.5; done
[ -z "$(ls -A "$run/8zip")" ] || fail "still published after the clipboard changed: $(ls -A "$run/8zip")"
[ -z "$(ls -A "$cache" 2>/dev/null)" ] || fail "cache left: $(ls -A "$cache")"
echo PASS
