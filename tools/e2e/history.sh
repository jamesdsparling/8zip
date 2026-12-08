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
# Enough folders after `a` to scroll.
for n in $(seq -w 0 39); do mkdir -p "$out/tree/z$n/y"; done
(cd "$out/tree" && rm -f ../t.7z && 7zz a -bso0 ../t.7z a z*)
. tools/e2e/session.sh
use_keyboard
target/debug/8z "$out/t.7z" >"$out/app.log" 2>&1 &
wait_windows 1
wait_still
pointer_start
# The header shows the folder: its pixels tell the folders apart.
shot() { wait_still; grim "$out/$1.png"; grim -g "0,0 1600x47" -t ppm "$out/$1.ppm"; }
# The whole window, for the scroll position and the selection.
whole() { wait_still; grim "$out/$1.png"; grim -t ppm "$out/$1.ppm"; }
open_first_row() { pointer "move 40 113" press release "sleep 100" press release; }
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
# z19, at the top of a list scrolled halfway.
key End; for _ in $(seq 20); do key Up; done; whole picked
key Return; shot z19
key alt+Left; whole restored; same restored picked
key alt+Right; shot fwd5; same fwd5 z19
# Up gives the folder back its scroll position too, as the back button would.
key alt+Up; whole upped; same upped picked
key Return; shot up; same up z19
[ $fail = 0 ] && echo PASS
exit $fail
