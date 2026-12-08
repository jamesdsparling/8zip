#!/usr/bin/env bash
# Screenshots of 8zip, Nautilus, or both side by side, after each step of a list, in an isolated headless sway.
# Usage: tools/e2e/shots.sh <out-dir> <app>... -- <step>...
#   app   8zip=<archive> or nautilus=<folder>. With both, 8zip is on the left and Nautilus on the right.
#   step  [NAME:] [@8zip|@nautilus] ACTION, one argument each:
#           key COMBO...        keys one after the other, e.g. `key ctrl+minus`, `key Down Down Return` (xkb names)
#           type TEXT           types the text
#           click X Y [BUTTON]  clicks (BUTTON as in GDK: 1 left, 3 right, 8 back, 9 forward)
#           dclick X Y          double-clicks
#           drag X1 Y1 X2 Y2    drags with the left button
#           move X Y            moves the pointer
#           wait SECONDS        waits
#           shot                does nothing: only the screenshot
#         Coordinates are inside the window of the step's app. @APP focuses that app's window first, and later steps
#         go to it too; the first app is the default.
# Writes out-dir/00-start.png once the windows have drawn, then out-dir/NN-NAME.png after each step, once the screen
# is still. NAME defaults to the action and its arguments. Logs and the session's HOME go to out-dir/session/.
# Env: E2E_SIZE "WxH" of each app's window (default 960x560), DARK=1 for the dark style.
# Example: tools/e2e/shots.sh /tmp/shots 8zip=a.7z nautilus=a/ -- 'zoom-in: key ctrl+plus' '@nautilus key ctrl+plus'
set -euo pipefail
self=$(realpath "$0") out=$(realpath -m "${1:?out-dir}"); shift
apps=() paths=() specs=()
while [ $# -gt 0 ] && [ "$1" != -- ]; do
    case $1 in 8zip=* | nautilus=*) apps+=("${1%%=*}") paths+=("$(realpath "${1#*=}")") specs+=("${apps[-1]}=${paths[-1]}") ;; *) echo "unknown app: $1" >&2; exit 2 ;; esac
    shift
done
[ $# -gt 0 ] && shift
[ ${#apps[@]} -gt 0 ] || { echo "no app: give 8zip=<archive> and/or nautilus=<folder>" >&2; exit 2; }
cd "$(dirname "$0")/../.."
if [ -z "${E2E_SHELL:-}" ]; then
    nix develop -c cargo build -q --bins --examples
    E2E_SHELL=1 exec nix develop .#e2e -c "$self" "$out" "${specs[@]}" -- "$@"
fi
size=${E2E_SIZE:-960x560}
E2E_SIZE=$((${size%x*} * ${#apps[@]}))x${size#*x}
shots=$out out=$out/session
mkdir -p "$out"
. tools/e2e/session.sh
use_keyboard
app_id() { case $1 in 8zip) echo dev.eightzip.EightZip ;; nautilus) echo org.gnome.Nautilus ;; esac; }
for i in "${!apps[@]}"; do
    case ${apps[$i]} in
    8zip) target/debug/8z "${paths[$i]}" ;;
    nautilus) nautilus --new-window "${paths[$i]}" ;;
    esac >"$out/${apps[$i]}.log" 2>&1 &
    # One at a time, so that the first opens on the left.
    wait_windows $((i + 1))
done
pointer_start
# Out of the way, so that no tooltip shows.
pointer "move $((width - 1)) $((height - 1))"
wait_still 10
grim "$shots/00-start.png"
current=${apps[0]}
# Where the current app's window is: "X Y".
origin() { swaymsg -t get_tree | jq -r --arg a "$(app_id "$current")" 'first(.. | objects | select(.app_id? == $a)) | "\(.rect.x) \(.rect.y)"'; }
n=0
for step in "$@"; do
    n=$((n + 1))
    name= action=$step
    if [[ $action =~ ^([A-Za-z0-9_.-]+):\ *(.*)$ ]]; then name=${BASH_REMATCH[1]} action=${BASH_REMATCH[2]}; fi
    if [[ $action =~ ^@([a-z0-9]+)\ +(.*)$ ]]; then
        current=${BASH_REMATCH[1]} action=${BASH_REMATCH[2]}
        [ -n "$(app_id "$current")" ] || { echo "unknown app in step $n: $step" >&2; exit 2; }
    fi
    [ -n "$name" ] || name=$(tr -cs 'A-Za-z0-9' - <<< "$action" | sed 's/^-//; s/-$//')
    [ ${#apps[@]} = 1 ] || swaymsg "[app_id=$(app_id "$current")] focus" >/dev/null
    read -r ox oy <<< "$(origin)"
    read -ra a <<< "$action"
    case ${a[0]} in
    key) for k in "${a[@]:1}"; do key "$k"; sleep 0.2; done ;;
    type) "$wtype" "${action#type }" ;;
    click) pointer "move $((ox + a[1])) $((oy + a[2]))" "sleep 100" "press ${a[3]:-1}" "sleep 50" "release ${a[3]:-1}" ;;
    dclick) pointer "move $((ox + a[1])) $((oy + a[2]))" "sleep 100" press release "sleep 100" press release ;;
    drag)
        cmds=("move $((ox + a[1])) $((oy + a[2]))" "sleep 200" press "sleep 200")
        for j in $(seq 1 10); do
            cmds+=("move $((ox + a[1] + (a[3] - a[1]) * j / 10)) $((oy + a[2] + (a[4] - a[2]) * j / 10))" "sleep 40")
        done
        pointer "${cmds[@]}" "sleep 300" release
        ;;
    move) pointer "move $((ox + a[1])) $((oy + a[2]))" ;;
    wait) sleep "${a[1]}" ;;
    shot) ;;
    *) echo "unknown action in step $n: $step" >&2; exit 2 ;;
    esac
    wait_still
    grim "$shots/$(printf %02d $n)-$name.png"
done
echo "screenshots in $shots"
