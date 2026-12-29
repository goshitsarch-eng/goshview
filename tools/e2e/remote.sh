#!/bin/sh
# A computer being controlled: a coloured background, a tone, the host, and a
# program that reports the input it receives. Run by tools/e2e.sh.
#
# The first also checks that a viewer on it refuses to view it. The second, for
# the tabs, is silent. Usage: remote.sh OUT [second]
set -eu
out=$1
[ "${GOSHVIEW_HEADLESS:-}" = 1 ] || { echo "not a headless session" >&2; exit 1; }
if [ "${2:-}" = second ]; then
    colour='#9d2a72' port=17443 token=F3456E frequency=""
else
    colour='#2a9d55' port=17442 token=E2E234 frequency=440
fi

swaymsg -q "output HEADLESS-1 bg $colour solid_color"
# Quoted as one, or sway takes what follows a comma for a command of its own.
swaymsg -q 'for_window [app_id="wev"] "floating enable, resize set 400 300, move position 100 100"'
# Line by line, so that the log can be read while wev runs.
stdbuf -oL wev >"$out/wev.log" 2>&1 &
wev=$!
# Direct mode, bound to loopback: nothing on the network can reach it.
target/debug/goshview-host --direct --bind 127.0.0.1 --token "$token" --no-serve \
    --port "$port" >"$out/host.log" 2>&1 &
host=$!
tone=""
if [ -n "$frequency" ]; then
    target/debug/examples/tone play "$frequency" >"$out/tone.log" 2>&1 &
    tone=$!
fi
trap 'kill $host $wev $tone 2>/dev/null || true; wait 2>/dev/null || true' EXIT INT TERM

# A viewer on the computer it would be viewing must refuse: were it to connect,
# every key would go round in a loop.
i=0
until grep -qs 'is running' "$out/host.log"; do
    i=$((i + 1))
    [ "$i" -lt 50 ] || break
    sleep 0.2
done
if [ -z "${2:-}" ]; then
    target/debug/goshview http://127.0.0.1:17442/t/E2E234 >"$out/self.log" 2>&1 &
    self=$!
    sleep 4
    grim "$out/self.png"
    kill "$self" 2>/dev/null || true
    touch "$out/self.done"
fi

i=0
repainted=""
while [ ! -e "$out/done" ] && [ "$i" -lt 600 ]; do
    i=$((i + 1))
    if [ -z "$repainted" ] && [ -e "$out/repaint" ]; then
        swaymsg -q 'output HEADLESS-1 bg #1f5f8b solid_color'
        repainted=1
    fi
    # The clipboard, read or filled when the other side asks.
    if [ -e "$out/read-clipboard" ]; then
        wl-paste --no-newline >"$out/clipboard" 2>/dev/null || true
        rm "$out/read-clipboard"
    fi
    if [ -e "$out/fill-clipboard" ]; then
        wl-copy 'from the host: Zy9 !@#'
        rm "$out/fill-clipboard"
    fi
    # Two files copied as a file manager copies them: by their addresses.
    if [ -e "$out/copy-files" ]; then
        mkdir -p "$out/on host"
        printf 'the first of two' >"$out/on host/from the host.txt"
        head -c 2000000 /dev/zero | tr '\0' 'k' >"$out/on host/large.bin"
        address=$(printf '%s' "$out/on host" | sed 's/ /%20/g')
        printf 'file://%s/from%%20the%%20host.txt\r\nfile://%s/large.bin\r\n' \
            "$address" "$address" | wl-copy --type text/uri-list
        rm "$out/copy-files"
    fi
    sleep 0.2
done
