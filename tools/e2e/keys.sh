#!/usr/bin/env bash
# The keyboard shortcuts of Nautilus in 8zip (see src/ui/keys.rs), in an isolated headless sway: each key is checked
# against the screen that another way of doing the same thing gives.
# Usage: tools/e2e/keys.sh [out-dir]   (screenshots of each step stay in out-dir)
set -euo pipefail
cd "$(dirname "$0")/../.."
[ -n "${E2E_SHELL:-}" ] || { nix develop -c cargo build -q --bins --examples; E2E_SHELL=1 exec nix develop .#e2e -c "$0" "$@"; }
out=${1:-$(mktemp -d)}
mkdir -p "$out"
out=$(realpath "$out")
rm -rf "${out:?}/tree" && mkdir -p "$out/tree/a/b" "$out/tree/z"
(cd "$out/tree" && echo i > a/inner.txt && echo c > a/b/c.txt && echo z > z/z.txt && echo h > .hidden.txt \
 && echo n > 'notes.txt~' && rm -f ../t.7z && 7zz a -bso0 ../t.7z .)
# The schema, so that the hidden files choice is kept in a settings file between runs.
mkdir -p "$out/schemas"
cp data/*.gschema.xml "$out/schemas/"
glib-compile-schemas "$out/schemas"
. tools/e2e/session.sh
export GSETTINGS_SCHEMA_DIR=$out/schemas GSETTINGS_BACKEND=keyfile
use_keyboard
pointer_start
start() { target/debug/8z "$out/t.7z" >>"$out/app.log" 2>&1 & wait_windows 1; wait_still; }
start
# Each shot keeps three parts to compare: the whole screen (all), the header bar right of the back, forward and up
# buttons, whose path bar shows the folder (head; those buttons show the history, which differs by route), and the
# rows below the second one, where the hidden files appear (rows). The rows above can be selected or have the focus
# ring, which the header and those rows never show.
shot() {
    wait_still; grim "$out/$1.png"; grim -t ppm "$out/$1.all.ppm"
    grim -g "160,0 1440x47" -t ppm "$out/$1.head.ppm"; grim -g "0,195 1600x200" -t ppm "$out/$1.rows.ppm"
}
# Text can be drawn a few pixels differently; another screen changes hundreds. Arguments: part, shot, shot.
alike() { [ "$(cmp -l "$out/$2.$1.ppm" "$out/$3.$1.ppm" | wc -l)" -lt 30 ]; }
same() { if alike "$@"; then echo "ok   $2 = $3 ($1)"; else echo "FAIL $2 != $3 ($1)"; fail=1; fi; }
differ() { if alike "$@"; then echo "FAIL $2 = $3 ($1)"; fail=1; else echo "ok   $2 != $3 ($1)"; fi; }
check() { if "$@"; then echo "ok   $*"; else echo "FAIL $*"; fail=1; fi; }
# Rows are 52 px apart from y 113 in the standard zoom; clicks go to the name column.
row() { echo "move 40 $((113 + 52 * $1))"; }
fail=0
# Return first thing after the start, with the focus in the list and nothing selected, opens nothing.
shot start; key Return; sleep 1; shot start-return; same all start-return start; check [ "$(windows)" = 1 ]
# Clicking empty space below the rows gives the list the focus without a selection.
focus_list() { pointer "move 800 700" press release; }
focus_list; shot root
# Enter opens the selected folder, as a double click does.
pointer "$(row 0)" press release "sleep 100" press release; shot a-clicked
key alt+Left; shot back; same head back root
pointer "$(row 0)" press release; key Return; shot a-enter; same head a-enter a-clicked
# As in Nautilus, no row of the folder entered has the focus ring, as after a double click; Down then shows it.
same all a-enter a-clicked
key Down; shot a-down; differ all a-down a-enter
# With no row focused, the Menu key points the menu at the selection, as Nautilus: as when the first row has the focus.
key ctrl+a; key Menu; shot menu-focused; key Escape
key alt+Up; key Return; key ctrl+a; key Menu; shot menu-unfocused; same rows menu-unfocused menu-focused; key Escape
# Up: Backspace in the list, Alt+Up anywhere.
key BackSpace; shot up-backspace; same head up-backspace back
pointer "$(row 0)" press release; key Return; key alt+Up; shot up-alt; same head up-alt back
# At the top of the archive there is no folder above.
key alt+Up; sleep 1; shot up-top; same all up-top up-alt
# Backspace in the location entry edits the text.
key Return; wait_still; key ctrl+l; key BackSpace; key Escape; shot entry; same head entry a-enter
key alt+Up
# Select all, invert: none; invert again: all.
focus_list; key ctrl+a; shot all; differ all all root
# wtype can't send a Ctrl+Shift+letter that GTK matches (Nautilus's own Ctrl+Shift+I fails the same way here), so the
# action of Ctrl+Shift+I is activated through D-Bus instead.
invert() { gdbus call -e -d dev.eightzip.EightZip -o /dev/eightzip/EightZip/window/1 -m org.gtk.Actions.Activate invert-selection [] {} >/dev/null; }
invert; shot none; differ all none all
invert; shot all2; same all all2 all
# Several selected rows open together: two folders do nothing.
key Return; sleep 1; shot several; same all several all2
# Space as in Nautilus: with a selection it does nothing (Nautilus previews the selection with Sushi); without one it
# selects the focused row. Ctrl+Space toggles the focused row.
focus_list; pointer "$(row 0)" press release; key ctrl+Down; shot space-moved
key space; shot space-kept; same all space-kept space-moved
key ctrl+Up; shot space-back; key ctrl+space; shot space-none; differ all space-none space-back
key space; shot space-select; same all space-select space-back
# Hidden files: hidden by default, shown with Ctrl+H, and still shown after a restart.
focus_list; shot hidden-off
key ctrl+h; shot hidden-on; differ rows hidden-on hidden-off
key ctrl+h; shot hidden-off2; same rows hidden-off2 hidden-off
key ctrl+h; shot hidden-on2; same rows hidden-on2 hidden-on
key ctrl+w
wait_for 10 sh -c '[ "$(swaymsg -t get_tree | jq "[.. | objects | select(.pid? and .app_id?)] | length")" = 0 ]'
check [ "$(windows)" = 0 ]
check grep -q "show-hidden=true" "$XDG_CONFIG_HOME/glib-2.0/settings/keyfile"
start; focus_list; shot restarted; same rows restarted hidden-on
# F10 opens the main menu, with the hidden files item checked.
key F10; shot menu; differ all menu restarted
key Escape; key ctrl+h; focus_list; shot hidden-off3; same rows hidden-off3 hidden-off
# Ctrl+? shows the shortcuts. wtype sends "?" without Shift.
key ctrl+question; shot shortcuts; differ all shortcuts hidden-off3
key Escape; shot shortcuts-closed; same all shortcuts-closed hidden-off3
# Ctrl+I and Alt+Enter show the properties: of the archive with nothing selected, else of the selection, the same
# dialog for both keys.
key ctrl+i; shot props-archive; differ all props-archive shortcuts-closed
key Escape; shot props-closed; same all props-closed shortcuts-closed
pointer "$(row 0)" press release; shot props-selected
key alt+Return; shot props-alt; differ all props-alt props-selected; differ all props-alt props-archive
key Escape; key ctrl+i; shot props-ctrl; same all props-ctrl props-alt
key Escape; shot props-closed2; same all props-closed2 props-selected
# Ctrl+Q closes every window.
target/debug/8z "$out/t.7z" >>"$out/app.log" 2>&1 &
wait_windows 2
key ctrl+q
check wait_for 10 sh -c '[ "$(swaymsg -t get_tree | jq "[.. | objects | select(.pid? and .app_id?)] | length")" = 0 ]'
[ $fail = 0 ] && echo PASS
exit $fail
