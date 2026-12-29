#!/bin/sh
# Runs a command inside a private, headless Wayland session (sway, its own D-Bus
# and PipeWire), so that tests can capture, type and click without touching the
# desktop you are using.
#
# usage: tools/headless.sh COMMAND [ARGS...]
#
# A toolbox container shares the host's Wayland socket, session bus, PipeWire
# and runtime directory, so never run capture or input code without this.
# It does not isolate /dev/uinput or /dev/dri: tests must not open uinput.
#
# The sound cards in /dev/snd and the system bus (Bluetooth) are shared too, so
# the private PipeWire runs without any hardware monitor. Its only output is a
# null sink, and it reads none of your configuration or saved volumes.
#
# Files that a host or a viewer saves go to Downloads and Desktop folders of
# the session's own, which are gone when it ends, not to yours.
set -eu

if [ "${1:-}" != "--inside" ]; then
    [ $# -gt 0 ] || { echo "usage: $0 COMMAND [ARGS...]" >&2; exit 2; }
    runtime=$(mktemp -d "${TMPDIR:-/tmp}/goshview-headless.XXXXXX")
    chmod 700 "$runtime"
    trap 'rm -rf "$runtime"' EXIT INT TERM
    # A bus with no service directories: otherwise toolkits start desktop
    # portals on demand, which mount filesystems inside the runtime directory.
    cat >"$runtime/bus.conf" <<CONF
<busconfig>
  <type>session</type>
  <listen>unix:dir=$runtime</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
CONF
    status=0
    env -u WAYLAND_DISPLAY -u WAYLAND_SOCKET -u DISPLAY -u SWAYSOCK -u I3SOCK \
        -u HYPRLAND_INSTANCE_SIGNATURE -u DBUS_SESSION_BUS_ADDRESS \
        -u PIPEWIRE_REMOTE -u PULSE_SERVER -u XAUTHORITY -u LIBEI_SOCKET \
        -u PIPEWIRE_RUNTIME_DIR -u PIPEWIRE_CONFIG_DIR -u PIPEWIRE_CONFIG_PREFIX \
        -u PIPEWIRE_CONFIG_NAME -u WIREPLUMBER_CONFIG_DIR -u WIREPLUMBER_DATA_DIR \
        XDG_CONFIG_HOME="$runtime/config" XDG_STATE_HOME="$runtime/state" \
        XDG_DOWNLOAD_DIR="$runtime/Downloads" XDG_DESKTOP_DIR="$runtime/Desktop" \
        DBUS_SYSTEM_BUS_ADDRESS="unix:path=$runtime/no-system-bus" \
        XDG_RUNTIME_DIR="$runtime" XDG_CURRENT_DESKTOP=sway XDG_SESSION_TYPE=wayland \
        WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman \
        dbus-run-session --config-file="$runtime/bus.conf" -- "$0" --inside "$@" || status=$?
    exit "$status"
fi
shift

pids=""
cleanup() {
    for pid in $pids; do
        kill "$pid" 2>/dev/null || true
    done
    wait 2>/dev/null || true
}
trap cleanup EXIT INT TERM

printf 'output HEADLESS-1 resolution 1280x720 position 0 0\n' >"$XDG_RUNTIME_DIR/sway.conf"
sway -c "$XDG_RUNTIME_DIR/sway.conf" >"$XDG_RUNTIME_DIR/sway.log" 2>&1 &
pids="$pids $!"

i=0
until socket=$(ls "$XDG_RUNTIME_DIR" | grep -m1 '^wayland-[0-9]*$') &&
    sock=$(ls "$XDG_RUNTIME_DIR" | grep -m1 '^sway-ipc\..*\.sock$'); do
    i=$((i + 1))
    if [ "$i" -gt 100 ]; then
        cat "$XDG_RUNTIME_DIR/sway.log" >&2
        echo "headless.sh: sway did not start" >&2
        exit 1
    fi
    sleep 0.05
done
export WAYLAND_DISPLAY="$socket"
# Tests that capture or inject must refuse to run without this: the desktop you
# are using also sets WAYLAND_DISPLAY.
export GOSHVIEW_HEADLESS=1
export SWAYSOCK="$XDG_RUNTIME_DIR/$sock"

if command -v pipewire >/dev/null; then
    # The speakers: tests play into this sink and capture what it plays.
    mkdir -p "$XDG_CONFIG_HOME/pipewire/pipewire.conf.d"
    cat >"$XDG_CONFIG_HOME/pipewire/pipewire.conf.d/speakers.conf" <<CONF
context.objects = [
    { factory = adapter
      args = {
          factory.name = support.null-audio-sink
          node.name = headless-speakers
          media.class = Audio/Sink
          audio.position = [ FL FR ]
      }
    }
]
CONF
    pipewire >"$XDG_RUNTIME_DIR/pipewire.log" 2>&1 &
    pids="$pids $!"
    if command -v wireplumber >/dev/null; then
        # The default profile would open the real sound cards and Bluetooth.
        wireplumber --profile=policy >"$XDG_RUNTIME_DIR/wireplumber.log" 2>&1 &
        pids="$pids $!"
    fi
    sleep 0.3
fi

"$@"
