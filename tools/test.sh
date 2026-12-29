#!/bin/sh
# Runs every test, including those that need a compositor.
#
# Each compositor crate gets a headless session of its own: sway numbers outputs
# as they are created and never reuses a number, and the tests count on names.
set -eu
cd "$(dirname "$0")/.."

cargo test --workspace
for crate in goshview-audio goshview-capture goshview-input goshview-portal goshview-host; do
    tools/headless.sh cargo test -p "$crate" -- --include-ignored
done
# The viewer against the host, each in its own session.
tools/e2e.sh
