#!/usr/bin/env bash
# Browse in Files, in an isolated headless sway: the Browse button mounts the archive and Nautilus shows it, with
# thumbnails; a file dragged out of Nautilus arrives whole; 8zip's progress has the time left and its Cancel takes the
# folder off the mount and removes the cache, and a toast says browsing ended; closing 8zip unmounts and removes the
# cache at once; quitting during an extraction cancels it and ends 8zip at once; after a crash the next start does; above
# 2 GB it asks first.
# Usage: tools/e2e/browse.sh [out-dir]   (screenshots and logs stay in out-dir)
set -euo pipefail
cd "$(dirname "$0")/../.."
[ -n "${E2E_SHELL:-}" ] || { nix develop -c cargo build -q --bins --examples; E2E_SHELL=1 exec nix develop .#e2e -c "$0" "$@"; }
out=${1:-$(mktemp -d)}
mkdir -p "$out"
out=$(realpath "$out")
# 24 PNG photos, some in folders, and a slow archive: PPMd decompresses 160 MB in several seconds.
rm -rf "${out:?}/photos" "${out:?}/slow" "${out:?}/dest" "${out:?}/large"
rm -rf "${out:?}/home/.cache"
mkdir -p "$out/photos/2025/summer" "$out/photos/2026" "$out/slow" "$out/dest" "$out/large"
python3 -I - "$out/photos" <<'PY'
import struct, sys, zlib
def png(path, w, h, seed):
    rows = b"".join(b"\0" + bytes((x * 7 + y * seed + c * 85) % 256 for x in range(w) for c in range(3)) for y in range(h))
    chunk = lambda t, d: struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d))
    with open(path, "wb") as f:
        f.write(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0))
                + chunk(b"IDAT", zlib.compress(rows, 1)) + chunk(b"IEND", b""))
for i in range(24):
    png(f"{sys.argv[1]}/{'.' if i < 16 else ['2025/summer', '2026'][i % 2]}/photo-{i:02}.png", 640, 480, i + 1)
PY
echo notes > "$out/photos/notes.txt"
(cd "$out/photos" && rm -f ../photos.7z && 7zz a -bso0 ../photos.7z .)
(cd "$out/slow" && head -c 120000000 /dev/urandom | base64 > big.txt && echo a > a.txt && rm -f ../slow.7z \
 && 7zz a -bso0 -m0=PPMd ../slow.7z .)
# Unpacked above 2 GB: zeros, packed small.
(cd "$out/large" && truncate -s 2100M zeros.bin && rm -f ../large.7z && 7zz a -bso0 -mx1 ../large.7z . && rm zeros.bin)
. tools/e2e/session.sh
use_keyboard
pointer_start
fail=0
ok() { echo "ok   $*"; }
bad() { echo "FAIL $*"; fail=1; }
check() { if "$@"; then ok "$*"; else bad "$*"; fi; }
not() { ! "$@"; }
mounted() { grep -q " $run/8zip " /proc/mounts; }
cache=$HOME/.cache/8zip/drag
cached() { [ -n "$(ls -A "$cache" 2>/dev/null)" ]; }
# The folder of archive $1 on the mount.
folder() { ls -d "$run"/8zip/*/"$1" 2>/dev/null | head -1; }
thumbs() { find "$HOME/.cache/thumbnails" -type f -path '*/large/*' -o -type f -path '*/normal/*' 2>/dev/null | wc -l; }
app=dev.eightzip.EightZip
start() { target/debug/8z "$out/$1" >>"$out/app.log" 2>&1 & pid=$!; wait_for 10 has_app $app; wait_still; }
# The Browse button, left of Extract… at the right end of the header bar: in a window filling the screen, and with
# Nautilus beside it.
browse_full() { pointer "move $((width - 271)) 23" press release; }
browse_half() { pointer "move $((width / 2 - 271)) 23" press release; }
close_nautilus() { swaymsg "[app_id=org.gnome.Nautilus] kill" >/dev/null; wait_for 5 not has_app org.gnome.Nautilus; wait_still; }
# The private bus was started before sway, so D-Bus activation would start Nautilus without a display.
nautilus --gapplication-service >"$out/nautilus.log" 2>&1 &
wait_for 10 gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus -m org.freedesktop.DBus.GetNameOwner \
    org.freedesktop.FileManager1 >/dev/null 2>&1

echo "== mount, folder, thumbnails"
start photos.7z
grim "$out/1-start.png"
browse_full
wait_for 15 has_app org.gnome.Nautilus || bad "no Nautilus window"
dir=$(folder photos.7z)
check test -d "$dir"
want=$(cd "$out/photos" && find . -mindepth 1 | LC_ALL=C sort | tr '\n' ' ')
got=$(cd "$dir" && find . -mindepth 1 | LC_ALL=C sort | tr '\n' ' ')
[ "$want" = "$got" ] && ok "the folder lists the archive" || { bad "listing"; printf '  want %s\n  got  %s\n' "$want" "$got"; }
wait_for 30 sh -c "[ \$(find '$HOME/.cache/thumbnails' -type f -path '*/normal/*' -o -type f -path '*/large/*' 2>/dev/null | wc -l) -ge 12 ]" \
    && ok "thumbnails: $(thumbs)" || bad "thumbnails: $(thumbs)"
wait_still
grim "$out/2-browsing.png"

echo "== drag out of Nautilus"
# 8zip goes to another workspace, so that the two Nautilus windows share the screen: the folder left, dest right.
swaymsg "[app_id=$app] move container to workspace 2" >/dev/null
nautilus --new-window "$out/dest" >>"$out/nautilus.log" 2>&1
wait_for 10 sh -c "[ \$(swaymsg -t get_tree | jq '[.. | objects | select(.app_id? == \"org.gnome.Nautilus\")] | length') -ge 2 ]"
wait_still
grim "$out/3-before-drag.png"
read -r fx fy <<< "${DRAG_FROM:-300 260}"; read -r tx ty <<< "${DRAG_TO:-1200 600}"
moves=(); for i in $(seq 1 20); do moves+=("move $((fx + (tx - fx) * i / 20)) $((fy + (ty - fy) * i / 20))" "sleep 40"); done
pointer "move $fx $fy" "sleep 300" press "sleep 200" "${moves[@]}" "move $((tx + 3)) $ty" "sleep 400" release
wait_for 15 cmp -s "$out/photos/photo-00.png" "$out/dest/photo-00.png" && ok "dragged file arrived whole" || bad "drag: $(ls "$out/dest")"
wait_still
grim "$out/4-dragged.png"

echo "== closing 8zip unmounts at once, with Nautilus showing the folder"
# Nothing has read the mount for 10 s, so it isn't kept running for a drop target.
sleep 11
t0=${EPOCHREALTIME/./}
swaymsg "[app_id=$app] kill" >/dev/null
wait_for 15 sh -c "! kill -0 $pid 2>/dev/null"
ms=$(((${EPOCHREALTIME/./} - t0) / 1000))
[ $ms -lt 2000 ] && ok "8zip ended ${ms} ms after its window closed" || bad "8zip ended ${ms} ms after its window closed"
check not mounted
check not cached
close_nautilus

echo "== progress with the time left, and Cancel"
start slow.7z
browse_full
wait_for 15 has_app org.gnome.Nautilus || bad "no Nautilus window"
dir=$(folder slow.7z)
wait_still
cat "$dir/big.txt" > /dev/null 2>"$out/cat.log" & reader=$!
sleep 2
grim "$out/5-progress.png"
pointer "move $((width / 2 - 36)) $((height - 30))" press release
wait_still
grim "$out/6-cancelled.png"
if wait "$reader"; then bad "the read succeeded after Cancel"; else ok "the read failed after Cancel"; fi
check test ! -e "$dir"
wait_for 5 sh -c "! ls -A '$cache' | grep -q ." && ok "cache removed" || bad "cache left: $(ls "$cache")"
check not pgrep -f "7zz .*$out/slow[.]7z"
kill -0 $pid && ok "8zip still runs"

echo "== Ctrl+Q while Nautilus waits on the extraction cancels it and ends 8zip at once"
close_nautilus
browse_full
wait_for 15 has_app org.gnome.Nautilus || bad "no Nautilus window"
dir=$(folder slow.7z)
cat "$dir/big.txt" > /dev/null 2>>"$out/cat.log" & reader=$!
sleep 2
pgrep -f "7zz .*$out/slow[.]7z" >/dev/null && ok "extracting" || bad "not extracting"
swaymsg "[app_id=$app] focus" >/dev/null
t0=${EPOCHREALTIME/./}
key ctrl+q
wait_for 15 sh -c "! kill -0 $pid 2>/dev/null"
ms=$(((${EPOCHREALTIME/./} - t0) / 1000))
[ $ms -lt 1500 ] && ok "8zip ended ${ms} ms after Ctrl+Q" || bad "8zip ended ${ms} ms after Ctrl+Q"
if wait "$reader"; then bad "the read succeeded after quitting"; else ok "the read failed after quitting"; fi
check not mounted
check not cached
check not pgrep -f "7zz .*$out/slow[.]7z"

echo "== after a crash, the next start unmounts and removes the cache"
close_nautilus
start slow.7z
browse_full
wait_for 15 has_app org.gnome.Nautilus || bad "no Nautilus window"
cat "$(folder slow.7z)/big.txt" > /dev/null 2>&1 &
sleep 1.5
kill -9 $pid
sleep 0.5
stat "$run/8zip" >"$out/stale.log" 2>&1 && bad "the mount works after kill -9" || ok "stale mount: $(cat "$out/stale.log")"
check cached
pkill -f "7zz .*$out/slow[.]7z" || true
close_nautilus
start photos.7z
check ls "$run/8zip"
check not cached

echo "== once the window is closed and nothing reads the folder for 10 s, it goes"
browse_full
wait_for 15 has_app org.gnome.Nautilus || bad "no Nautilus window"
dir=$(folder photos.7z)
wait_for 30 cached || bad "nothing extracted"
close_nautilus
target/debug/8z "$out/large.7z" >>"$out/app.log" 2>&1
wait_for 10 sh -c "[ \$(swaymsg -t get_tree | jq '[.. | objects | select(.app_id? == \"$app\")] | length') -ge 2 ]"
first=$(swaymsg -t get_tree | jq "[.. | objects | select(.app_id? == \"$app\") | .id] | min")
swaymsg "[con_id=$first] kill" >/dev/null
check test -d "$dir"
wait_for 20 not test -e "$dir" && ok "folder gone" || bad "folder still there"
wait_for 5 not cached && ok "cache removed" || bad "cache left: $(ls "$cache")"
wait_still

echo "== above 2 GB it asks first"
browse_full
wait_still
grim "$out/7-large.png"
key Escape
wait_still
[ -z "$(folder large.7z)" ] && ok "nothing mounted after Cancel" || bad "mounted after Cancel"
has_app org.gnome.Nautilus && bad "Nautilus opened" || ok "Nautilus not opened"
swaymsg "[app_id=$app] kill" >/dev/null
wait_for 15 sh -c "! kill -0 $pid 2>/dev/null"
check not mounted
exit $fail
