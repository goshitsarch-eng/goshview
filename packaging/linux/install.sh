#!/bin/sh
# Installs goshview for this user from target/release. Build it first.
set -eu
cd "$(dirname "$0")/../.."

bin=$HOME/.local/bin
share=${XDG_DATA_HOME:-$HOME/.local/share}
for program in goshview goshview-host; do
    [ -x "target/release/$program" ] || {
        echo "target/release/$program is missing: cargo build --release" >&2
        exit 1
    }
done
# The window runs the host that sits beside it.
install -Dm755 -t "$bin" target/release/goshview target/release/goshview-host
for size in 16 24 32 48 64 128 256 512; do
    install -Dm644 "packaging/icon/png/$size.png" \
        "$share/icons/hicolor/${size}x$size/apps/goshview.png"
done
install -Dm644 packaging/icon/goshview.svg "$share/icons/hicolor/scalable/apps/goshview.svg"
# A desktop's own PATH may not have ~/.local/bin in it.
mkdir -p "$share/applications"
sed "s|^Exec=goshview|Exec=$bin/goshview|" packaging/linux/goshview.desktop \
    >"$share/applications/goshview.desktop"
if [ -f "$share/icons/hicolor/icon-theme.cache" ]; then
    gtk-update-icon-cache -q -t -f "$share/icons/hicolor" || true
fi
echo "Installed goshview in $bin"
