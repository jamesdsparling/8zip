#!/usr/bin/env bash
# The mouse's back and forward buttons, and Alt+Left and Alt+Right, go through the folder history, in an isolated
# headless sway. Back and forward keep each folder's scroll position and selection, and Up selects the folder it came
# from, as in Nautilus.
# Usage: tools/e2e/history.sh [out-dir]   (screenshots of each step stay in out-dir)
set -euo pipefail
cd "$(dirname "$0")/../.."
[ -n "${E2E_SHELL:-}" ] || { nix develop -c cargo build -q --bins --examples; E2E_SHELL=1 exec nix develop .#e2e -c "$0" "$@"; }
out=${1:-$(mktemp -d)}
mkdir -p "$out"
out=$(realpath "$out")
mkdir -p "$out/tree/a/b"
echo c > "$out/tree/a/b/c.txt"
# Hundreds of folders after `a`, so that the rows of a restored position are far from those laid out first; z249 is
# long too.
for n in $(seq -w 0 299); do mkdir -p "$out/tree/z$n/y"; done
for n in $(seq -w 0 299); do echo "$n" > "$out/tree/z249/f$n"; done
(cd "$out/tree" && rm -f ../t.7z && 7zz a -bso0 ../t.7z a z*)
. tools/e2e/session.sh
use_keyboard
target/debug/8z "$out/t.7z" >"$out/app.log" 2>&1 &
wait_windows 1
wait_still
pointer_start
# The header shows the folder: its pixels tell the folders apart. From x 160, after the history buttons, as in keys.sh:
# back and forward are enabled or not by the history, not by the folder.
shot() { wait_still; grim "$out/$1.png"; grim -g "160,0 1440x47" -t ppm "$out/$1.ppm"; }
# The window up to the Size column, for the scroll position and the selection: that column is as wide as the longest
# size of the rows laid out so far.
whole() { wait_still; grim "$out/$1.png"; grim -g "0,0 1300x900" -t ppm "$out/$1.ppm"; }
open_first_row() { pointer "move 40 113" press release "sleep 100" press release; }
# Text can be drawn a few pixels differently; another folder changes hundreds.
# $3: how many bytes may differ (default 30). Icons of a whole window can be drawn a few pixels differently too; a list
# scrolled a row away, or rows not drawn, differs by tens of thousands.
alike() { [ "$(cmp -l "$out/$1.ppm" "$out/$2.ppm" | wc -l)" -lt "${3:-30}" ]; }
same() { if alike "$1" "$2" "${3:-}"; then echo "ok   $1 = $2"; else echo "FAIL $1 != $2"; fail=1; fi; }
differ() { if alike "$1" "$2"; then echo "FAIL $1 = $2"; fail=1; else echo "ok   $1 != $2"; fi; }
fail=0
shot root
open_first_row; shot a
open_first_row; shot ab
differ root a; differ a ab
pointer "press 8" "release 8"; shot back1; same back1 a
pointer "press 8" "release 8"; shot back2; same back2 root
# Where nothing may change, the screen is still at once: give the app a second to get it wrong.
pointer "press 8" "release 8"; sleep 1; shot back3; same back3 root
pointer "press 9" "release 9"; shot fwd1; same fwd1 a
pointer "press 9" "release 9"; shot fwd2; same fwd2 ab
pointer "press 9" "release 9"; sleep 1; shot fwd3; same fwd3 ab
# Going somewhere new drops the folders ahead.
pointer "press 8" "release 8" "press 8" "release 8"; open_first_row; shot new; same new a
pointer "press 9" "release 9"; sleep 1; shot fwd4; same fwd4 a
pointer "press 8" "release 8"; shot back4; same back4 root
# Alt+Left and Alt+Right do the same.
key alt+Right; shot alt1; same alt1 a
key alt+Left; shot alt2; same alt2 root
key alt+Right; shot alt3; same alt3 a
# Back up to the top selects the folder it came from; Return opens it again.
key alt+Left; key Return; shot reopen; same reopen a
key alt+Left
# Away from the rows: a hovered row would differ.
pointer "move 800 30"
# z249, at the top of a list scrolled far down; then the end of z249. The whole window also shows that the rows
# below the selection are drawn.
# GTK 4.22 hides the focus ring the keys drew 3 to 4 s later (a whole-second timeout); as in Nautilus, a folder gone
# back, forward or up to shows none.
key End; for _ in $(seq 50); do key Up; done; sleep 4; whole picked
key Return; shot z249; key End; sleep 4; whole child
key alt+Left; whole restored; same restored picked 1000
key alt+Right; whole fwd5; same fwd5 child 1000
# Up gives the folder back its scroll position too, as the back button would.
key alt+Up; whole upped; same upped picked 1000
key Return; shot up; same up z249
# The same with a short folder in between: z200 at the top.
key alt+Left; for _ in $(seq 49); do key Up; done; sleep 4; whole picked2
key Return; key alt+Left; whole restored2; same restored2 picked2 1000
# Leaving a folder before its scroll position is back keeps that position, not the previous folder's.
key alt+Right; "$wtype" -M alt -k Left -k Right -k Left -m alt
key alt+Right; key alt+Left; whole rapid; same rapid picked2 1000
[ $fail = 0 ] && echo PASS
exit $fail
