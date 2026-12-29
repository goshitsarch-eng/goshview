#!/bin/sh
# Builds goshview.app in target/release. Run on a Mac that can fetch GoshUI-GPUI.
set -eu
cd "$(dirname "$0")/../.."

cargo build --release --locked -p goshview-viewer -p goshview-host

app=target/release/goshview.app
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
sed "s/VERSION/$version/g" packaging/macos/Info.plist >"$app/Contents/Info.plist"
cp packaging/icon/goshview.icns "$app/Contents/Resources/"
# The window runs the host that sits beside it.
cp target/release/goshview target/release/goshview-host "$app/Contents/MacOS/"
# A signature of its own, so that macOS remembers what it was allowed to do.
codesign --force --deep --sign - "$app"
echo "Built $app"
