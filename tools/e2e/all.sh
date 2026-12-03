#!/usr/bin/env bash
# Drag a folder out of real archives into each file manager and compare the result.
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
    if EXPECT="$out/expect" DRAG_FROM="100 100" WAIT=40 timeout 100 tools/e2e/drag.sh "$2" "$out/$1" target/debug/eightzip "$out/$3" > "$out/$1.txt" 2>&1
    then echo "PASS $1"; else echo "FAIL $1 (see $out/$1.txt)"; return 1; fi
}
pids=()
for fm in nautilus thunar nemo; do for a in t.7z t.zip t.tar.gz; do t "$fm-$a" "$fm" "$a" & pids+=($!); done; done
AFTER_DROP='swaymsg "[app_id=dev.eightzip.EightZip] kill"' t close-after-drop nautilus t.tar.gz & pids+=($!)
SANDBOX=1 t sandboxed nautilus t.7z & pids+=($!)
for p in "${pids[@]}"; do wait "$p" || fail=1; done
exit $fail
