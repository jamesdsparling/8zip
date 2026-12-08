#!/usr/bin/env bash
# The context menus of the list (see src/ui/context.rs), in an isolated headless sway: each item is checked against what
# its key or button gives, and the Menu key and Shift+F10 against a right click.
# Usage: tools/e2e/context.sh [out-dir]   (screenshots of each step stay in out-dir)
set -euo pipefail
cd "$(dirname "$0")/../.."
[ -n "${E2E_SHELL:-}" ] || { nix develop -c cargo build -q --bins --examples; E2E_SHELL=1 exec nix develop .#e2e -c "$0" "$@"; }
out=${1:-$(mktemp -d)}
mkdir -p "$out"
out=$(realpath "$out")
rm -rf "${out:?}/tree" "${out:?}/dest" && mkdir -p "$out/tree/docs" "$out/dest"
(cd "$out/tree" && echo b > docs/b.txt && echo hello > notes.txt && echo h > .hidden.txt && rm -f ../t.7z && 7zz a -bso0 ../t.7z .)
# GTK's own file chooser (the session's portal has no FileChooser) needs GTK's schemas, which the shell doesn't list.
mkdir -p "$out/schemas"
for d in ${XDG_DATA_DIRS//:/ }; do cp "$d"/gsettings-schemas/gtk4-*/glib-2.0/schemas/*.gschema.xml "$out/schemas/" 2>/dev/null || true; done
glib-compile-schemas "$out/schemas"
export GSETTINGS_SCHEMA_DIR=$out/schemas
. tools/e2e/session.sh
use_keyboard
pointer_start
# The default app for text files only leaves a mark, and the portal remembers it as chosen often enough to open it
# without asking: so the chooser appears only because Open With… always asks.
mkdir -p "$XDG_DATA_HOME/applications"
printf '[Desktop Entry]\nType=Application\nName=Mark\nExec=touch %s %%f\nMimeType=text/plain;\n' "$out/marked" \
    > "$XDG_DATA_HOME/applications/e2e-mark.desktop"
printf '[MIME Cache]\ntext/plain=e2e-mark.desktop;\n' > "$XDG_DATA_HOME/applications/mimeinfo.cache"
rm -f "${out:?}/marked"
app_chooser_portal
for a in dev.eightzip.EightZip ""; do
    dbus-send --session --print-reply --dest=org.freedesktop.impl.portal.PermissionStore \
        /org/freedesktop/impl/portal/PermissionStore org.freedesktop.impl.portal.PermissionStore.SetPermission \
        string:desktop-used-apps boolean:true string:text/plain string:"$a" array:string:e2e-mark,3,3 >/dev/null
done
target/debug/8z "$out/t.7z" >>"$out/app.log" 2>&1 &
wait_windows 1
wait_still
shot() {
    wait_still; grim "$out/$1.png"; grim -t ppm "$out/$1.all.ppm"
    grim -g "0,0 1600x47" -t ppm "$out/$1.head.ppm"; grim -g "0,195 1600x200" -t ppm "$out/$1.rows.ppm"
}
# Text can be drawn a few pixels differently; another screen changes hundreds. Arguments: part, shot, shot.
alike() { [ "$(cmp -l "$out/$2.$1.ppm" "$out/$3.$1.ppm" | wc -l)" -lt 30 ]; }
same() { if alike "$@"; then echo "ok   $2 = $3 ($1)"; else echo "FAIL $2 != $3 ($1)"; fail=1; fi; }
differ() { if alike "$@"; then echo "FAIL $2 = $3 ($1)"; fail=1; else echo "ok   $2 != $3 ($1)"; fi; }
gone() { ! has_app "$1"; }
check() { if "$@"; then echo "ok   $*"; else echo "FAIL $*"; fail=1; fi; }
# Rows are 52 px apart from y 113 in the standard zoom: docs, then notes.txt. Clicks go to the name column.
row() { echo "move 40 $((113 + 52 * $1))"; }
click() { pointer "$(row "$1")" press release; }
right() { pointer "$1" "press 3" "release 3"; wait_still; }
# Escape, once whatever it closes has gone.
esc() { key Escape; wait_still; }
# Clicking empty space below the rows gives the list the focus without a selection.
blank() { pointer "move 800 700" press release; }
fail=0
blank; shot root
# Right-clicking an item selects it, as a left click does, and shows the selection menu; Escape closes it.
click 1; shot left-1
blank; right "$(row 1)"; shot menu-file; differ all menu-file left-1
esc; key ctrl+i; shot right-1
# Folders have no Open With….
right "$(row 0)"; shot menu-dir; differ all menu-dir menu-file
esc
# The Menu key and Shift+F10 show the same menu at the selected row.
click 1; key Menu; shot menu-key; differ all menu-key left-1
esc; key shift+F10; shot menu-shift-f10; same all menu-shift-f10 menu-key
esc
# Properties: as Ctrl+I.
click 1; key ctrl+i; shot props-key; same all props-key right-1
esc; right "$(row 1)"; key r; shot props-menu; same all props-menu props-key
esc
# Open on a folder: as a double click.
pointer "$(row 0)" press release "sleep 100" press release; shot opened
key alt+Up; right "$(row 0)"; key o; shot open-menu; same head open-menu opened
key alt+Up
# Right-clicking blank space unselects, and shows the background menu: Ctrl+I then shows the archive.
click 1; right "move 800 700"; shot menu-blank; differ all menu-blank left-1
esc; key ctrl+i; shot blank-props; esc
# Its Select All, Show Hidden Files and Properties: as Ctrl+A, Ctrl+H and Ctrl+I with nothing selected.
blank; key ctrl+a; shot all-key
blank; right "move 800 700"; key a; shot all-menu; same all all-menu all-key
blank; key ctrl+h; shot hidden-key; differ rows hidden-key root
key ctrl+h; blank; right "move 800 700"; key h; shot hidden-menu; same rows hidden-menu hidden-key
key ctrl+h; blank; key ctrl+i; shot archive-key; same all archive-key blank-props
esc; blank; right "move 800 700"; key r; shot archive-menu; same all archive-menu archive-key
esc
# With nothing selected, the Menu key shows the background menu.
blank; key Menu; shot menu-key-blank; differ all menu-key-blank menu-key
esc
# Copy: the file is published on the mount, not yet extracted.
right "$(row 1)"; key c; sleep 1
check [ -n "$(ls -A "$run/8zip")" ]
# Extract To…: the folder chooser, then the file in that folder.
right "$(row 1)"; key x; sleep 1; shot extract-chooser
key ctrl+l; "$wtype" "$out/dest/"; sleep 0.5; key Return; sleep 1; shot extract-in-dest
check wait_for 10 test -f "$out/dest/notes.txt"
check cmp -s "$out/dest/notes.txt" "$out/tree/notes.txt"
# Open With…: the app chooser.
click 1; shot before-with
right "$(row 1)"; key w; check wait_for 10 has_app xdg-desktop-portal-gtk; shot open-with; differ all open-with before-with
# Its Cancel (Escape doesn't close it here) closes it without opening anything.
pointer "move 635 298" press release; check wait_for 5 gone xdg-desktop-portal-gtk; check [ "$(windows)" = 1 ]
sleep 1; check [ ! -e "$out/marked" ]
[ $fail = 0 ] && echo PASS
exit $fail
