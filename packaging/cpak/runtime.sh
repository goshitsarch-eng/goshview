#!/usr/bin/env bash
# Run on Ubuntu 24.04, with the target's apt indexes available.
set -euo pipefail
arch=${1:?amd64 or arm64}
case "$arch" in amd64|arm64) ;; *) exit 2;; esac
dest=${2:?runtime directory}
mkdir -p "$dest"
cache=$(mktemp -d)
trap 'rm -rf "$cache"' EXIT
mkdir "$cache/partial"
touch "$cache/status"
apt-get -o "APT::Architecture=$arch" -o "Dir::State::status=$cache/status" \
    -o "Dir::Cache::archives=$cache" -o "Dir::Cache::pkgcache=" -o "Dir::Cache::srcpkgcache=" \
    --download-only --no-install-recommends -y install \
    libwayland-client0 libwayland-cursor0 libxkbcommon-x11-0 libxcb1 libxcb-render0 \
    libxcb-shape0 libxcb-xfixes0 libx11-6 libx11-xcb1 libxcursor1 libxi6 libxrandr2 \
    libssl3t64 libpipewire-0.3-0t64 libspa-0.2-modules libfontconfig1 fonts-dejavu-core \
    libfreetype6 libasound2t64 libvulkan1 mesa-vulkan-drivers libegl-mesa0 \
    libopenh264-7 libx264-164 libva2 libva-drm2 libdbus-1-3 xkb-data
for file in "$cache"/*.deb; do
    pkgarch=$(dpkg-deb -f "$file" Architecture)
    [[ "$pkgarch" == all || "$pkgarch" == "$arch" ]]
    dpkg-deb -x "$file" "$dest"
done
