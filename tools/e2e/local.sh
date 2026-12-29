#!/bin/sh
# The computer in front of the person. Run by tools/e2e.sh.
set -eu
out=$1
[ "${GOSHVIEW_HEADLESS:-}" = 1 ] || { echo "not a headless session" >&2; exit 1; }

viewer=""
keyboard=""
trap 'kill $viewer $keyboard 2>/dev/null || true' EXIT INT TERM

# Waits up to $1 fifths of a second for the rest to succeed.
until_true() {
    tries=$1
    shift
    while ! "$@"; do
        tries=$((tries - 1))
        [ "$tries" -gt 0 ] || return 1
        sleep 0.2
    done
}

fail() {
    echo "e2e: $1" >&2
    grim "$out/viewer.png" || true
    for log in host viewer wev; do
        echo "--- $log.log" >&2
        tail -n 20 "$out/$log.log" >&2 || true
    done
    exit 1
}

pixel() {
    grim -g "$1 1x1" -t ppm - | tail -c 3 | od -An -tu1 | tr -s ' ' | sed 's/^ //'
}

# The host's background seen through the video, as colour conversion leaves it.
shows_remote() {
    set -- $(pixel "1000,600")
    [ "$1" -ge 34 ] && [ "$1" -le 50 ] &&
        [ "$2" -ge 149 ] && [ "$2" -le 165 ] &&
        [ "$3" -ge 77 ] && [ "$3" -le 93 ]
}

# No title bar or border, so that window and screen positions are the same.
swaymsg -q 'for_window [app_id="goshview"] border none'
# What the viewer's speakers play: the host plays 440 Hz.
heard() {
    target/debug/examples/tone listen 1
}
hears_tone() {
    heard | awk '{ exit !($1 > 0.2 && $2 > 425 && $2 < 455) }'
}
silent() {
    heard | awk '{ exit !($1 < 0.01) }'
}
# The header's sound switch.
sound_switch() {
    target/debug/examples/inject move 0.6 0.028 sleep 200 click
}

until_true 50 grep -qs 'is running' "$out/host.log" || fail "the host did not start"
# Wait out the remote session's own attempt, which would otherwise take over.
until_true 100 test -e "$out/self.done" || fail "the remote session did not finish its check"
grep -q 'shares this very screen' "$out/self.log" ||
    fail "the viewer agreed to view its own screen"
# A headless compositor has a keyboard only while something provides one.
target/debug/examples/inject sleep 600000 &
keyboard=$!
target/debug/goshview http://127.0.0.1:17442/t/E2E234 >"$out/viewer.log" 2>&1 &
viewer=$!
until_true 100 shows_remote || fail "the host's picture did not appear"
until_true 10 hears_tone || fail "the host's sound did not arrive: $(heard)"
grim "$out/viewer.png"
sound_switch
until_true 10 silent || fail "the sound did not stop: $(heard)"

# The picture is 1280x720 fitted below a 40 pixel header: 1209x680 at (36, 40).
# The host's (300, 250), inside wev, is therefore at (319, 276) here.
target/debug/examples/inject move 0.249 0.383 sleep 300 click sleep 300 \
    key KeyH key KeyI down ShiftRight key KeyA up ShiftRight

typed() {
    grep -q 'sym: h ' "$out/wev.log" &&
        grep -q 'sym: i ' "$out/wev.log" &&
        grep -q 'sym: A ' "$out/wev.log"
}
until_true 50 typed || fail "typed keys did not reach the host"
# Only physical key codes can tell the right shift key from the left.
grep -q 'sym: Shift_R ' "$out/wev.log" || fail "the viewer is not reading physical keys"
# Where wev saw the pointer, within its window: the host's (300, 250) less the
# window's (100, 100).
at=$(grep -E 'wl_pointer.*(enter|motion)' "$out/wev.log" | tail -n 1 | sed 's/.*x, y: //')
echo "$at" | awk -F', ' '{ exit !($1 > 197 && $1 < 203 && $2 > 147 && $2 < 153) }' ||
    fail "the pointer arrived at $at, not 200, 150"
grep -q 'button: 272' "$out/wev.log" || fail "the click did not reach the host"
sleep 0.5
grim "$out/viewer.png"

# Disconnect, by the button at the right end of the header.
shows_chooser() {
    # The page's background in the light theme, which a session without a
    # desktop portal starts in.
    [ "$(pixel "1000,600")" = "244 244 244" ]
}
target/debug/examples/inject move 0.955 0.028 sleep 200 click
until_true 25 shows_chooser || fail "the Disconnect button did nothing"

# What is typed while not connected, a token for instance, is not for the host.
# (On loopback the viewer would pass this even if it kept such keys, since they
# come out before the data channel opens.)
target/debug/examples/inject key KeyZ key Backspace key Enter
until_true 100 shows_remote || fail "could not connect a second time"
sleep 0.5
# The choice was remembered, so this session started without sound.
silent || fail "sound played although switched off: $(heard)"
sound_switch
until_true 10 hears_tone || fail "sound could not be added to the session: $(heard)"
target/debug/examples/inject move 0.249 0.383 sleep 300 click sleep 300 key KeyQ
until_true 50 grep -q 'sym: q ' "$out/wev.log" || fail "no keys after reconnecting"
! grep -qE 'sym: (z|Return) ' "$out/wev.log" ||
    fail "keys typed while disconnected reached the host"

# Keys that the window would act on elsewhere are the host's during a session:
# Tab would move to a button, Enter press it, and Ctrl+Q quit.
target/debug/examples/inject key Tab key Enter down ControlLeft key KeyQ up ControlLeft sleep 800
until_true 25 grep -q 'sym: Return ' "$out/wev.log" || fail "Enter did not reach the host"
grep -q 'sym: Tab ' "$out/wev.log" || fail "Tab did not reach the host"
kill -0 "$viewer" 2>/dev/null || fail "Ctrl+Q quit the viewer instead of reaching the host"
shows_remote || fail "Tab and Enter ended the session"

# The window's own way out, from the keyboard alone.
target/debug/examples/inject down ControlLeft down AltLeft down ShiftLeft key KeyQ \
    up ShiftLeft up AltLeft up ControlLeft
until_true 25 shows_chooser || fail "Ctrl+Alt+Shift+Q did not disconnect"

echo "e2e: picture, sound, click, keys, reconnection and the disconnect chord all work"
