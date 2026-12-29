#!/bin/sh
# End to end: the viewer in one private compositor controls the host in another.
# Checks that the host's picture and sound reach the viewer and that clicks and
# keys reach a program on the host. Both sessions are tools/headless.sh ones.
#
# Screenshot of the viewer: target/e2e/viewer.png
set -eu
cd "$(dirname "$0")/.."

cargo build -q -p goshview-host -p goshview-viewer
cargo build -q -p goshview-input --example inject
cargo build -q -p goshview-audio --example tone

out=$PWD/target/e2e
rm -rf "$out"
mkdir -p "$out/second"

tools/headless.sh tools/e2e/remote.sh "$out" &
remote=$!
tools/headless.sh tools/e2e/remote.sh "$out/second" second &
second=$!
# Ask the remote sessions to end, whatever happens here.
trap 'touch "$out/done" "$out/second/done"; wait "$remote" "$second" || true' EXIT INT TERM

tools/headless.sh tools/e2e/local.sh "$out"
