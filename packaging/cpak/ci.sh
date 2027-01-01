#!/usr/bin/env bash
set -euo pipefail
arch=$(dpkg --print-architecture)
case "$arch" in
    arm64) sha=ba12baea595db14c6aa9e344a42bfedeca4de07d9582df2fb80a89c88916516f ;;
    amd64) sha=5b3ed2510ffa86a4234d930dacb2a483bdafb0c931a46ca2f0e5c29237d311c0 ;;
    *) exit 2 ;;
esac
tools=$(mktemp -d)
trap 'rm -rf "$tools"' EXIT
curl -fsSL --retry 3 "https://github.com/Containerpak/cpak/releases/download/v2.14.29/cpak-linux-$arch" -o "$tools/cpak"
echo "$sha  $tools/cpak" | sha256sum -c -
chmod 755 "$tools/cpak"
export PATH="$tools:$PATH"
bash packaging/cpak/build.sh "$arch"
tar xf dist/goshview-*-"$arch"-cpak.tar -C "$tools"
python3 "$tools"/goshview-*-"$arch"-cpak/local.py test
