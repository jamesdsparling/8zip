#!/usr/bin/env bash
# Drag a folder out of real archives into each file manager and compare the result; copy and paste one; then `extract.sh`, `keys.sh`, `context.sh`, `select.sh`, `browse.sh`, `sort.sh` and `history.sh`.
# Usage: tools/e2e/all.sh [out-dir]   (takes about a minute; screenshots and logs stay in out-dir)
set -euo pipefail
cd "$(dirname "$0")/../.."
[ -n "${E2E_SHELL:-}" ] || { nix develop -c cargo build -q --bins --examples; E2E_SHELL=1 exec nix develop .#e2e -c "$0" "$@"; }
out=${1:-$(mktemp -d)}
mkdir -p "$out/expect/top/sub dir"
out=$(realpath "$out")
(cd "$out/expect" && echo odd > "top/sub dir/naïve [x] *.txt" && echo a > top/a.txt && ln -sf a.txt top/link && head -c 50000000 /dev/urandom > top/big.bin
 rm -f ../t.7z ../t.zip; 7zz a -bso0 -mx1 -snl ../t.7z top; 7zz a -bso0 -mx1 -snl ../t.zip top; bsdtar -czf ../t.tar.gz top)
fail=0
t() { # name, file manager, archive
    if EXPECT="${EXPECT:-$out/expect}" DRAG_FROM="${DRAG_FROM:-40 113}" WAIT=40 timeout 100 tools/e2e/drag.sh "$2" "$out/$1" target/debug/8z "$out/$3" > "$out/$1.txt" 2>&1
    then echo "PASS $1"; else echo "FAIL $1 (see $out/$1.txt)"; return 1; fi
}
mkdir -p "$out/several/d"
(cd "$out/several" && echo a > a.txt && echo b > b.txt && echo c > d/c.txt && rm -f ../several.7z && 7zz a -bso0 ../several.7z .)
mkdir -p "$out/links" "$out/no-links"
(cd "$out/links" && echo a > a && ln -sf a l && cp a ../no-links && rm -f ../links.7z && 7zz a -bso0 -snl ../links.7z .)
pids=()
for fm in nautilus thunar nemo; do for a in t.7z t.zip t.tar.gz; do t "$fm-$a" "$fm" "$a" & pids+=($!); done; done
AFTER_DROP='swaymsg "[app_id=dev.eightzip.EightZip] kill"' t close-after-drop nautilus t.tar.gz & pids+=($!)
# Selects every row with a rectangle that starts below the list, then drags them out by the empty part of a row.
EXPECT="$out/several" SELECT="500 500 400 85" DRAG_FROM="450 123" t select-several nautilus several.7z & pids+=($!)
SANDBOX=1 t sandboxed nautilus t.7z & pids+=($!)
# A selected link next to a file: the document portal takes no links, but the file must arrive.
links() { SELECT="500 500 400 85" DRAG_FROM="450 123" t "links-$1" "$2" links.7z; }
EXPECT="$out/no-links" links nautilus nautilus & pids+=($!)
EXPECT="$out/no-links" SANDBOX=1 links sandboxed nautilus & pids+=($!)
for fm in thunar nemo; do EXPECT="$out/links" links $fm $fm & pids+=($!); done
# Ctrl+C in 8zip, Ctrl+V in the file manager. Thunar and Nemo (GTK 3) never enable Paste in the headless sway, not even
# for files copied in Nautilus.
c() { # name, file manager, archive
    if EXPECT="${EXPECT:-$out/expect}" timeout 120 tools/e2e/copy.sh "$2" "$out/$1" "$out/$3" > "$out/$1.txt" 2>&1
    then echo "PASS $1"; else echo "FAIL $1 (see $out/$1.txt)"; return 1; fi
}
for fm in nautilus dolphin; do for a in t.7z t.tar.gz; do c "copy-$fm-$a" "$fm" "$a" & pids+=($!); done; done
{ if tools/e2e/extract.sh "$out/extract" > "$out/extract.txt" 2>&1; then echo "PASS extract"
  else echo "FAIL extract (see $out/extract.txt)"; false; fi; } & pids+=($!)
{ if tools/e2e/keys.sh "$out/keys" > "$out/keys.txt" 2>&1; then echo "PASS keys"
  else echo "FAIL keys (see $out/keys.txt)"; false; fi; } & pids+=($!)
{ if tools/e2e/context.sh "$out/context" > "$out/context.txt" 2>&1; then echo "PASS context"
  else echo "FAIL context (see $out/context.txt)"; false; fi; } & pids+=($!)
{ if tools/e2e/select.sh "$out/select" > "$out/select.txt" 2>&1; then echo "PASS select"
  else echo "FAIL select (see $out/select.txt)"; false; fi; } & pids+=($!)
{ if tools/e2e/browse.sh "$out/browse" > "$out/browse.txt" 2>&1; then echo "PASS browse"
  else echo "FAIL browse (see $out/browse.txt)"; false; fi; } & pids+=($!)
{ if tools/e2e/sort.sh "$out/sort" > "$out/sort.txt" 2>&1; then echo "PASS sort"
  else echo "FAIL sort (see $out/sort.txt)"; false; fi; } & pids+=($!)
{ if tools/e2e/history.sh "$out/history" > "$out/history.txt" 2>&1; then echo "PASS history"
  else echo "FAIL history (see $out/history.txt)"; false; fi; } & pids+=($!)
for p in "${pids[@]}"; do wait "$p" || fail=1; done
exit $fail
