#!/usr/bin/env bash
# Sorting by the column headers (see src/ui/list.rs), in an isolated headless sway: as in Nautilus, the selected row
# stays in view when the list is sorted again, and a reversed sort reverses files with equal keys too.
# Usage: tools/e2e/sort.sh [out-dir]   (screenshots of each step stay in out-dir)
set -euo pipefail
cd "$(dirname "$0")/../.."
[ -n "${E2E_SHELL:-}" ] || { nix develop -c cargo build -q --bins --examples; E2E_SHELL=1 exec nix develop .#e2e -c "$0" "$@"; }
out=${1:-$(mktemp -d)}
mkdir -p "$out"
out=$(realpath "$out")
# many: file01 to file40 of 1, 2 or 3 bytes, more than the window shows. equal: twelve files of the same size.
rm -rf "${out:?}/many" "${out:?}/equal" && mkdir -p "$out/many" "$out/equal"
(cd "$out/many" && for i in $(seq -w 1 40); do head -c $((10#$i % 3 + 1)) /dev/zero > "file$i"; done \
 && rm -f ../many.7z && 7zz a -bso0 ../many.7z .)
(cd "$out/equal" && for i in $(seq -w 1 12); do echo same > "file$i"; done && rm -f ../equal.7z && 7zz a -bso0 ../equal.7z .)
. tools/e2e/session.sh
use_keyboard
pointer_start
start() { target/debug/8z "$out/$1" >>"$out/app.log" 2>&1 & wait_windows 1; wait_still; }
quit() { swaymsg -q "[app_id=dev.eightzip.EightZip] kill"; for _ in $(seq 50); do [ "$(windows)" = 0 ] && return; sleep 0.1; done; }
# The rows, without the header bar and the column headers.
shot() { wait_still; grim "$out/$1.png"; grim -g "0,85 1600x815" -t ppm "$out/$1.rows.ppm"; }
alike() { [ "$(cmp -l "$out/$1.rows.ppm" "$out/$2.rows.ppm" | wc -l)" -lt 30 ]; }
same() { if alike "$@"; then echo "ok   $1 = $2"; else echo "FAIL $1 != $2"; fail=1; fi; }
differ() { if alike "$@"; then echo "FAIL $1 = $2"; fail=1; else echo "ok   $1 != $2"; fi; }
# Whether the grey of a selected row, (228,228,228), is somewhere in the rows at x 300 in shot $1.
selected_shown() {
    grim -g "300,85 1x815" -t ppm "$out/$1.column.ppm"
    tail -c 2445 "$out/$1.column.ppm" | od -An -tu1 -v | tr -s ' \n' '\n\n' | sed '/^$/d' | paste -d, - - - |
        grep -qx '228,228,228'
}
shown() { if selected_shown "$1"; then echo "ok   selection in view ($1)"; else echo "FAIL selection out of view ($1)"; fail=1; fi; }
header() { pointer "move $1 60" press release "move 500 300"; }
name=60 size=1433
fail=0

# file35 selected near the end; sorting by size moves it far below the rows at the top.
start many.7z
pointer "move 40 113" press release
key End; key Up; key Up; key Up; key Up; key Up
shot selected; shown selected
header $size; shot size; shown size
header $size; shot size-reversed; shown size-reversed
header $name; shot name; shown name
quit

# With equal sizes the name orders the files: Size gives the order of Name, reversed Size the order of reversed Name.
start equal.7z
shot name-asc
header $name; shot name-desc
header $size; shot size-asc
header $size; shot size-desc
differ name-asc name-desc
same name-asc size-asc
same name-desc size-desc
quit
exit $fail
