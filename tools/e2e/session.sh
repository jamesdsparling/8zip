# An isolated headless sway for the e2e scripts: sourced, never run. Inside `nix develop .#e2e`.
# Before sourcing, set `out` to an existing absolute directory. Optional: E2E_SIZE "WxH" of the output (default 1600x900),
# DARK=1 for the dark style.
# Afterwards: a private D-Bus that activates nothing, XDG_RUNTIME_DIR=$run (a new directory), HOME=$out/home,
# WAYLAND_DISPLAY and SWAYSOCK of the new sway, logs in $out/sway.log, the portal services on the private bus (see
# `portals`); everything stops and $run goes away on exit, and cleanup stops any other process started in the session
# (listed in $out/strays.log). `root` is the checkout.
# Helpers: windows, wait_windows, has_app, wait_for, wait_still, use_keyboard, key, owned, owner, app_chooser_portal,
# pointer_start, pointer.
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
size=${E2E_SIZE:-1600x900} width=${size%x*} height=${size#*x}
run=$(mktemp -d "${XDG_RUNTIME_DIR:-/tmp}/8zip-e2e.XXXX")
mkdir -p "$out/home"
# The processes started in this session that are still running, whoever their parent is (helpers that daemonize, such
# as `podman pause` started by a terminal that Open With launched): all have XDG_RUNTIME_DIR=$run.
strays() {
    local p
    for p in $(pgrep -u "$(id -u)"); do
        [ "$p" != $$ ] && [ "$p" != "$BASHPID" ] || continue
        { tr '\0' '\n' < "/proc/$p/environ"; } 2>/dev/null | grep -qxF "XDG_RUNTIME_DIR=$run" && echo "$p"
    done
    return 0
}
cleanup() {
    kill $(jobs -p) ${vpointer:-} $(cat "$run/buspid" 2>/dev/null) 2>/dev/null || true
    sleep 0.5
    local left
    left=$(strays)
    if [ -n "$left" ]; then
        echo "stopping $(echo $left | wc -w) stray processes:" >> "$out/strays.log"
        ps -o pid=,ppid=,args= -p "$(echo $left | tr ' ' ,)" >> "$out/strays.log" 2>&1 || true
        kill $left 2>/dev/null || true; sleep 0.5
        left=$(strays); [ -z "$left" ] || kill -9 $left 2>/dev/null || true
    fi
    # Helpers (gvfs, document portal, our own mount) may have mounted FUSE filesystems in here: never delete through them.
    awk -v r="$run/" 'index($2, r) == 1 { print $2 }' /proc/mounts | while read -r m; do fusermount3 -uz "$m" || true; done
    if grep -q " $run/" /proc/mounts; then echo "still mounted, leaving $run" >&2; else rm -rf --one-file-system "${run:?}"; fi
}
trap cleanup EXIT
cat > "$run/sway.conf" <<CONF
output HEADLESS-1 resolution ${width}x$height position 0 0
default_border none
xwayland disable
exec sh -c 'echo "\$WAYLAND_DISPLAY \$SWAYSOCK" > $run/ready'
CONF
export XDG_RUNTIME_DIR=$run HOME=$out/home GSETTINGS_BACKEND=memory GTK_A11Y=none GDK_BACKEND=wayland QT_QPA_PLATFORM=wayland
# Not udisks: Nautilus would list the host's disks.
export GIO_USE_VOLUME_MONITOR=unix
export XDG_CONFIG_HOME=$HOME/.config XDG_CACHE_HOME=$HOME/.cache XDG_DATA_HOME=$HOME/.local/share XDG_STATE_HOME=$HOME/.local/state
[ -z "${DARK:-}" ] || export ADW_DEBUG_COLOR_SCHEME=prefer-dark
unset WAYLAND_DISPLAY SWAYSOCK DISPLAY DBUS_SESSION_BUS_ADDRESS
# GTK's schemas, which its own file chooser needs (the session's portal has no FileChooser; without them the app aborts
# when a file dialog opens). The shell lists them only under share/gsettings-schemas/gtk4-*, where GLib doesn't look, so
# they are compiled into $run/share, which goes first in XDG_DATA_DIRS: a script's own GSETTINGS_SCHEMA_DIR adds to them.
mkdir -p "$run/share/glib-2.0/schemas"
for d in ${XDG_DATA_DIRS//:/ }; do cp "$d"/gsettings-schemas/gtk4-*/glib-2.0/schemas/*.gschema.xml "$run/share/glib-2.0/schemas/" 2>/dev/null || true; done
[ -e "$run/share/glib-2.0/schemas/org.gtk.gtk4.Settings.FileChooser.gschema.xml" ] || echo "session.sh: GTK 4's schemas not found in XDG_DATA_DIRS" >&2
glib-compile-schemas "$run/share/glib-2.0/schemas"
export XDG_DATA_DIRS=$run/share:$XDG_DATA_DIRS
# A session bus without the host's service files: nothing is D-Bus-activated from the host profile (gvfs, goa,
# localsearch, apps), as activated services outlive the session. What the tests need is started as a job (see
# `portals`). GTK uses the portal only if the bus lists it as activatable, so its only service file names a command that
# fails: activating it starts nothing.
mkdir -p "$run/services"
printf '[D-BUS Service]\nName=org.freedesktop.portal.Desktop\nExec=%s\n' "$(command -v false)" \
    > "$run/services/org.freedesktop.portal.Desktop.service"
cat > "$run/bus.conf" <<CONF
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <keep_umask/>
  <listen>unix:dir=$run</listen>
  <auth>EXTERNAL</auth>
  <servicedir>$run/services</servicedir>
  <policy context="default"><allow send_destination="*" eavesdrop="true"/><allow eavesdrop="true"/><allow own="*"/></policy>
</busconfig>
CONF
dbus-daemon --config-file="$run/bus.conf" --fork --print-address=3 --print-pid=4 3>"$run/bus" 4>"$run/buspid"
export DBUS_SESSION_BUS_ADDRESS; DBUS_SESSION_BUS_ADDRESS=$(cat "$run/bus")
WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 sway -c "$run/sway.conf" >"$out/sway.log" 2>&1 &
for _ in $(seq 50); do [ -s "$run/ready" ] && break; sleep 0.1; done
read -r WAYLAND_DISPLAY SWAYSOCK < "$run/ready"; export WAYLAND_DISPLAY SWAYSOCK

# The number of windows.
windows() { swaymsg -t get_tree | jq '[.. | objects | select(.pid? and .app_id?)] | length'; }
# Waits up to 15 s until there are at least $1 windows.
wait_windows() { for _ in $(seq 150); do [ "$(windows)" -ge "$1" ] && return; sleep 0.1; done; echo "window $1 never appeared"; return 1; }
# Whether a window with app id $1 is open.
has_app() { swaymsg -t get_tree | jq -e --arg a "$1" 'any(.. | objects; .app_id? == $a)' >/dev/null; }
# Runs a command every 0.1 s until it succeeds, for up to $1 seconds; fails if it never does.
wait_for() {
    local deadline=$((SECONDS + $1)); shift
    until "$@"; do [ $SECONDS -lt $deadline ] || return 1; sleep 0.1; done
}
# Waits until the screen stops changing (two equal frames 0.3 s apart), for up to $1 seconds (default 5), so that
# windows have drawn their contents. A blinking text cursor or a spinner can keep it waiting the whole time. If grim
# fails, waits the whole time. Logs how long it waited in $out/still.log.
wait_still() {
    local start=${EPOCHREALTIME/./} deadline=$((SECONDS + ${1:-5})) a=$run/still-a.ppm b=$run/still-b.ppm r=timeout
    if ! grim -t ppm "$a" 2>/dev/null; then
        r="grim failed, slept"; sleep "${1:-5}"
    else
        while [ $SECONDS -lt $deadline ]; do
            sleep 0.3
            grim -t ppm "$b" 2>/dev/null || { r="grim failed, slept"; [ $SECONDS -ge $deadline ] || sleep $((deadline - SECONDS)); break; }
            cmp -s "$a" "$b" && { r=still; break; }
            mv "$b" "$a"
        done
    fi
    echo "$r after $(((${EPOCHREALTIME/./} - start) / 1000)) ms (${FUNCNAME[1]}:${BASH_LINENO[0]})" >> "$out/still.log"
}

# Sets `wtype` and keeps one virtual keyboard for the whole run: without it, the seat loses its keyboard after each
# `wtype` and clients can miss the next key presses.
use_keyboard() {
    wtype=$(command -v wtype || echo "$(nix build --no-link --print-out-paths nixpkgs#wtype)/bin/wtype")
    "$wtype" -k Escape -s 6000000 &
}
# Presses one key combination written as in `ctrl+shift+t`, `alt+Left`, `Escape` (key names are xkb keysyms), with
# pauses around the modifiers, which apps can miss otherwise.
key() {
    local parts m args=() up=()
    IFS=+ read -ra parts <<< "$1"
    for m in "${parts[@]:0:${#parts[@]}-1}"; do args+=(-M "$m"); up=(-m "$m" "${up[@]}"); done
    [ ${#up[@]} = 0 ] || args+=(-s 300)
    args+=(-k "${parts[-1]}")
    [ ${#up[@]} = 0 ] || args+=(-s 300 "${up[@]}")
    "$wtype" "${args[@]}"
}
# Whether D-Bus name $1 has an owner (without starting it).
owned() {
    dbus-send --session --print-reply --dest=org.freedesktop.DBus / org.freedesktop.DBus.NameHasOwner string:"$1" |
        grep -q 'boolean true'
}
# The portal services, started by every session on the private bus: the permission store, the document portal (the
# sandboxed drags need it; it mounts in $run/doc, which cleanup unmounts) and xdg-desktop-portal without backends (GTK
# asks it for Settings; other portals stay absent, so GTK keeps its own file chooser). Each is started directly and
# waited for by name: a call to a name nobody owns yet would D-Bus-activate the host's, which the session can't stop.
# Their output goes to $out/portals.log.
portal=$(nix build --no-link --print-out-paths nixpkgs#xdg-desktop-portal)
portals() {
    # With XDG_DESKTOP_PORTAL_DIR set, the frontend reads portals.conf and *.portal only from that directory.
    mkdir -p "$run/portals"
    printf '[preferred]\ndefault=none\n' > "$run/portals/portals.conf"
    "$portal/libexec/xdg-permission-store" >>"$out/portals.log" 2>&1 &
    wait_for 10 owned org.freedesktop.impl.portal.PermissionStore
    "$portal/libexec/xdg-document-portal" >>"$out/portals.log" 2>&1 &
    wait_for 10 owned org.freedesktop.portal.Documents
    XDG_DESKTOP_PORTAL_DIR=$run/portals "$portal/libexec/xdg-desktop-portal" >>"$out/portals.log" 2>&1 &
    wait_for 10 owned org.freedesktop.portal.Desktop
}
# The unique name that owns D-Bus name $1.
owner() {
    dbus-send --session --print-reply=literal --dest=org.freedesktop.DBus / org.freedesktop.DBus.GetNameOwner string:"$1" |
        tr -d ' '
}
# Adds the AppChooser of xdg-desktop-portal-gtk (fetched from nixpkgs) to the session's xdg-desktop-portal, so that
# Open With… shows the portal's app chooser (app id xdg-desktop-portal-gtk). Its permission store keeps the app choices
# in $HOME. Call it before starting the app.
app_chooser_portal() {
    local backend old new
    backend=$(nix build --no-link --print-out-paths nixpkgs#xdg-desktop-portal-gtk)
    ln -sf "$backend/share/xdg-desktop-portal/portals/gtk.portal" "$run/portals/"
    printf '[preferred]\ndefault=none\norg.freedesktop.impl.portal.AppChooser=gtk\n' > "$run/portals/portals.conf"
    # GTK 3 without its accessibility bridge, which would D-Bus-activate the AT-SPI bus.
    NO_AT_BRIDGE=1 "$backend/libexec/xdg-desktop-portal-gtk" >>"$out/portals.log" 2>&1 &
    wait_for 10 owned org.freedesktop.impl.portal.desktop.gtk
    # The frontend reads its backends only at startup: a new one takes the name over, so it never goes unowned.
    old=$(owner org.freedesktop.portal.Desktop)
    XDG_DESKTOP_PORTAL_DIR=$run/portals "$portal/libexec/xdg-desktop-portal" --replace >>"$out/portals.log" 2>&1 &
    wait_for 10 eval 'new=$(owner org.freedesktop.portal.Desktop 2>/dev/null); [ -n "$new" ] && [ "$new" != "$old" ]'
}
# Starts one virtual pointer for the whole run (a new one per click loses presses in sway).
pointer_start() {
    exec 5> >("$root/target/debug/examples/vpointer" "$width" "$height" >>"$out/pointer.log" 2>&1)
    vpointer=$!
}
# Sends `examples/vpointer` commands (`move X Y`, `press [BUTTON]`, `release [BUTTON]`, `sleep MS`), one per argument,
# and returns after the time they should take (their sleeps plus 20 ms each and 100 ms): vpointer sends no
# acknowledgement, so this is an estimate.
pointer() {
    local c ms=100
    for c in "$@"; do case $c in "sleep "*) ms=$((ms + ${c#sleep })) ;; *) ms=$((ms + 20)) ;; esac; done
    printf '%s\n' "$@" >&5
    sleep "$((ms / 1000)).$(printf %03d $((ms % 1000)))"
}

portals
