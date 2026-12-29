#!/bin/sh
# The computer in front of the person. Run by tools/e2e.sh.
set -eu
out=$1
[ "${GOSHVIEW_HEADLESS:-}" = 1 ] || { echo "not a headless session" >&2; exit 1; }

viewer=""
keyboard=""
keyring=""
trap 'kill $viewer $keyboard $keyring 2>/dev/null || true' EXIT INT TERM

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
    target/debug/examples/inject move 0.41 0.028 sleep 200 click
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

# The clipboard, both ways, by the header's buttons.
sent='to the host: aB3 $~^|"'
wl-copy -- "$sent"
target/debug/examples/inject move 0.668 0.028 sleep 200 click
host_has_it() {
    : >"$out/read-clipboard"
    sleep 0.4
    [ -e "$out/clipboard" ] && [ "$(cat "$out/clipboard")" = "$sent" ]
}
until_true 10 host_has_it ||
    fail "Send clipboard did not reach the host: $(cat "$out/clipboard" 2>/dev/null)"
: >"$out/fill-clipboard"
sleep 1
target/debug/examples/inject move 0.763 0.028 sleep 200 click
have_the_hosts() {
    [ "$(wl-paste --no-newline 2>/dev/null)" = 'from the host: Zy9 !@#' ]
}
until_true 25 have_the_hosts || fail "Get clipboard brought: $(wl-paste --no-newline 2>&1)"

# Files copied on the host are saved here by the same button, in a Downloads
# folder that is this session's own.
case $XDG_DOWNLOAD_DIR in
    "$XDG_RUNTIME_DIR"/*) ;;
    *) fail "files would be saved outside the session: $XDG_DOWNLOAD_DIR" ;;
esac
: >"$out/copy-files"
until_true 25 test ! -e "$out/copy-files" || fail "the host did not copy its files"
sleep 1
target/debug/examples/inject move 0.763 0.028 sleep 200 click
saved_the_hosts() {
    [ "$(cat "$XDG_DOWNLOAD_DIR/from the host.txt" 2>/dev/null)" = 'the first of two' ] &&
        cmp -s "$XDG_DOWNLOAD_DIR/large.bin" "$out/on host/large.bin"
}
until_true 50 saved_the_hosts ||
    fail "Get clipboard did not save the host's files: $(ls -la "$XDG_DOWNLOAD_DIR" 2>&1)"
# Nothing half done is left beside them.
[ "$(ls -A "$XDG_DOWNLOAD_DIR" | wc -l)" = 2 ] ||
    fail "more than the two files was saved: $(ls -A "$XDG_DOWNLOAD_DIR")"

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
# With a GPU that encodes and decodes it, the two agree on H.265 by themselves.
# GOSHVIEW_REQUIRE_H265=1 says that this computer has one.
if [ -n "${GOSHVIEW_REQUIRE_H265:-}" ]; then
    grep -q 'H.265 video, decoded on the GPU' "$out/viewer.log" ||
        fail "the session was not H.265 on the GPU: $(grep 'video, decoded' "$out/viewer.log")"
    until_true 25 grep -q 'the host encodes with vaapi' "$out/viewer.log" ||
        fail "the host did not encode on the GPU: $(grep 'host encodes' "$out/viewer.log")"
fi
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

# Two hosts at once, each in a tab.
shows_second() {
    set -- $(pixel "1000,600")
    [ "$1" -ge 149 ] && [ "$1" -le 165 ] &&
        [ "$2" -ge 34 ] && [ "$2" -le 50 ] &&
        [ "$3" -ge 106 ] && [ "$3" -le 122 ]
}
# Ctrl+Alt+Shift and a key: the window's own chords.
own() {
    target/debug/examples/inject down ControlLeft down AltLeft down ShiftLeft key "$1" \
        up ShiftLeft up AltLeft up ControlLeft sleep 300
}
# Types the second host's address, key by key.
type_address() {
    keys="down ControlLeft key KeyA up ControlLeft"
    keys="$keys key KeyH key KeyT key KeyT key KeyP"
    keys="$keys down ShiftLeft key Semicolon up ShiftLeft key Slash key Slash"
    for digit in 1 2 7; do keys="$keys key Digit$digit"; done
    for digit in 0 0 1; do keys="$keys key Period key Digit$digit"; done
    keys="$keys down ShiftLeft key Semicolon up ShiftLeft"
    for digit in 1 7 4 4 3; do keys="$keys key Digit$digit"; done
    keys="$keys key Slash key KeyT key Slash down ShiftLeft key KeyF up ShiftLeft"
    for digit in 3 4 5 6; do keys="$keys key Digit$digit"; done
    keys="$keys down ShiftLeft key KeyE up ShiftLeft key Enter"
    target/debug/examples/inject $keys
}
got() {
    grep -q "sym: $2 " "$1/wev.log"
}

until_true 50 grep -qs 'is running' "$out/second/host.log" || fail "the second host did not start"
target/debug/examples/inject key Enter
until_true 100 shows_remote || fail "could not connect a third time"
until_true 10 hears_tone || fail "no sound in the first tab: $(heard)"
own KeyT
until_true 25 shows_chooser || fail "Ctrl+Alt+Shift+T did not show the pages"
until_true 10 silent || fail "a hidden tab is still heard: $(heard)"
type_address
until_true 100 shows_second || fail "the second host did not appear in a tab of its own"
silent || fail "the first tab is heard behind the second: $(heard)"
# While nobody looks, the first screen changes and then holds still.
shows_repainted() {
    set -- $(pixel "1000,600")
    [ "$1" -ge 23 ] && [ "$1" -le 39 ] &&
        [ "$2" -ge 87 ] && [ "$2" -le 103 ] &&
        [ "$3" -ge 131 ] && [ "$3" -le 147 ]
}
touch "$out/repaint"
sleep 1
target/debug/examples/inject key KeyB
until_true 50 got "$out/second" b || fail "keys did not reach the second host"
own KeyP
until_true 25 shows_repainted ||
    fail "back in the first tab, its screen is not as it now is: $(pixel "1000,600")"
until_true 10 hears_tone || fail "the first tab's sound did not come back: $(heard)"
target/debug/examples/inject key KeyJ
until_true 50 got "$out" j || fail "keys did not reach the first host again"
! got "$out" b || fail "the second tab's key reached the first host"
! got "$out/second" j || fail "the first tab's key reached the second host"
grim "$out/tabs.png"
# Closing a tab shows the other, and closing the last the pages.
own KeyN
until_true 25 shows_second || fail "Ctrl+Alt+Shift+N did not go to the next tab"
own KeyQ
until_true 25 shows_repainted || fail "closing a tab did not show its neighbour"
own KeyQ
until_true 25 shows_chooser || fail "closing the last tab did not show the pages"

# A password saved in the window and typed at the host by it. The keyring is
# this session's own, thrown away with it: never the person's. (oo7-daemon does
# not start for a user mapped to root, as `unshare -r` maps one.)
if [ ! -x /usr/libexec/oo7-daemon ]; then
    echo "e2e: no oo7-daemon, so saved passwords were not tried" >&2
else
    home=$XDG_RUNTIME_DIR/home
    mkdir -p "$home/data"
    printf 'e2e' | env HOME="$home" XDG_DATA_HOME="$home/data" \
        /usr/libexec/oo7-daemon --login >"$out/keyring.log" 2>&1 &
    keyring=$!
    sleep 1
    # The address used last is the second host's.
    target/debug/examples/inject key Enter
    until_true 100 shows_second || fail "could not connect a fourth time"
    sleep 0.5
    # "Save password", and in its dialog "xY7 !~z".
    target/debug/examples/inject move 0.496 0.028 sleep 200 click sleep 800 \
        key KeyX down ShiftLeft key KeyY up ShiftLeft key Digit7 key Space \
        down ShiftLeft key Digit1 key Backquote up ShiftLeft key KeyZ sleep 300 \
        key Enter sleep 1500
    ! got "$out/second" x || fail "what was typed into the dialog reached the host"
    [ -n "$(find "$home/data" -name '*.keyring')" ] || fail "nothing was saved in the keyring"
    grep -q logins "$XDG_CONFIG_HOME/goshview/viewer.json" ||
        fail "the window does not remember that there is a password"
    ! grep -q 'xY7' "$XDG_CONFIG_HOME/goshview/viewer.json" ||
        fail "the password is in the config file"
    from=$(($(wc -l <"$out/second/wev.log") + 1))
    own KeyK
    # What the keys pressed on the host since then spell there.
    spelled() {
        tail -n "+$from" "$out/second/wev.log" | awk '
            /wl_keyboard.*key: / { pressed = /[(]pressed[)]/; next }
            pressed && /utf8:/ {
                sub(/.*utf8: \047/, ""); sub(/\047$/, ""); printf "%s", $0; pressed = 0
            }'
    }
    typed_the_password() {
        [ "$(spelled)" = 'xY7 !~z' ]
    }
    until_true 25 typed_the_password || fail "the host got '$(spelled)' for the saved password"
    grim "$out/password.png"
fi

echo "e2e: picture, sound, click, keys, the clipboard and its files, reconnection, the chords, two tabs and a saved password all work"
