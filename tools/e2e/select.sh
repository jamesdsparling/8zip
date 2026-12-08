#!/usr/bin/env bash
# Pressing blank space in the list (see `add_background_click` in src/ui/list.rs), in an isolated headless sway: as in
# Nautilus, it unselects at once, before a rubber band starts, unless Ctrl is held; the right button is context.sh's.
# Usage: tools/e2e/select.sh [out-dir]   (screenshots of each step stay in out-dir)
set -euo pipefail
cd "$(dirname "$0")/../.."
[ -n "${E2E_SHELL:-}" ] || { nix develop -c cargo build -q --bins --examples; E2E_SHELL=1 exec nix develop .#e2e -c "$0" "$@"; }
out=${1:-$(mktemp -d)}
mkdir -p "$out"
out=$(realpath "$out")
rm -rf "${out:?}/tree" && mkdir -p "$out/tree/docs"
(cd "$out/tree" && echo b > docs/b.txt && echo hello > notes.txt && echo c > other.txt && rm -f ../t.7z && 7zz a -bso0 ../t.7z .)
. tools/e2e/session.sh
use_keyboard
pointer_start
target/debug/8z "$out/t.7z" >>"$out/app.log" 2>&1 &
wait_windows 1
wait_still
# The rows and the blank space below them, without the header bar and the column headers.
shot() { wait_still; grim "$out/$1.png"; grim -g "0,85 1600x400" -t ppm "$out/$1.rows.ppm"; }
# Text can be drawn a few pixels differently; another selection changes hundreds. Arguments: shot, shot.
alike() { [ "$(cmp -l "$out/$1.rows.ppm" "$out/$2.rows.ppm" | wc -l)" -lt 30 ]; }
same() { if alike "$@"; then echo "ok   $1 = $2"; else echo "FAIL $1 != $2"; fail=1; fi; }
differ() { if alike "$@"; then echo "FAIL $1 = $2"; fail=1; else echo "ok   $1 != $2"; fi; }
# Rows are 52 px apart from y 113 in the standard zoom: docs, notes.txt, other.txt. Clicks go to the name column.
row() { echo "move 40 $((113 + 52 * $1))"; }
click() { pointer "$(row "$1")" press release; }
blank() { pointer "move 800 700" press release; }
fail=0
blank; shot none
click 1; pointer "move 800 700"; shot one; differ one none
# Left and middle buttons on blank space unselect.
click 1; blank; shot blank-left; same blank-left none
click 1; pointer "move 800 700" "press 2" "release 2"; shot blank-middle; same blank-middle none
# Beside the rows, right of the Modified column.
click 1; pointer "move 1595 $((113 + 52))" press release; shot blank-beside; same blank-beside none
# A rubber band unselects as soon as it starts, before it reaches a row.
click 1; pointer "move 800 700" press "move 790 680" "move 780 660"; shot band-held; pointer release
same band-held none
# One across every row still selects them all, as Ctrl+A.
click 1; key ctrl+a; pointer "move 800 700"; shot all
blank; pointer "move 800 700" press "move 700 400" "move 400 100" release "move 800 700"; shot band-all; same band-all all
# Ctrl keeps the selection.
click 1; "$wtype" -M ctrl -s 1500 -m ctrl & sleep 0.5; blank; wait $!; shot blank-ctrl; same blank-ctrl one
# The column headers are not blank space: twice on Name, slower than a double click, sorts back with the row selected.
click 1; pointer "move 300 60" press release "sleep 700" press release; shot header; same header one
[ $fail = 0 ] && echo PASS
exit $fail
