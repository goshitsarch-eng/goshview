#!/bin/sh
# The computer being controlled: a coloured background, a tone, the host, and a
# program that reports the input it receives. Run by tools/e2e.sh.
set -eu
out=$1
[ "${GOSHVIEW_HEADLESS:-}" = 1 ] || { echo "not a headless session" >&2; exit 1; }

swaymsg -q 'output HEADLESS-1 bg #2a9d55 solid_color'
# Quoted as one, or sway takes what follows a comma for a command of its own.
swaymsg -q 'for_window [app_id="wev"] "floating enable, resize set 400 300, move position 100 100"'
# Line by line, so that the log can be read while wev runs.
stdbuf -oL wev >"$out/wev.log" 2>&1 &
wev=$!
# Direct mode, bound to loopback: nothing on the network can reach it.
target/debug/goshview-host --direct --bind 127.0.0.1 --token E2E234 --no-serve \
    --port 17442 >"$out/host.log" 2>&1 &
host=$!
target/debug/examples/tone play 440 >"$out/tone.log" 2>&1 &
tone=$!
trap 'kill "$host" "$wev" "$tone" 2>/dev/null || true; wait 2>/dev/null || true' EXIT INT TERM

# A viewer on the computer it would be viewing must refuse: were it to connect,
# every key would go round in a loop.
i=0
until grep -qs 'is running' "$out/host.log"; do
    i=$((i + 1))
    [ "$i" -lt 50 ] || break
    sleep 0.2
done
target/debug/goshview http://127.0.0.1:17442/t/E2E234 >"$out/self.log" 2>&1 &
self=$!
sleep 4
grim "$out/self.png"
kill "$self" 2>/dev/null || true
touch "$out/self.done"

i=0
while [ ! -e "$out/done" ] && [ "$i" -lt 600 ]; do
    i=$((i + 1))
    sleep 0.2
done
